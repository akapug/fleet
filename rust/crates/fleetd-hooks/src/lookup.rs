//! `inject.seat_lookup`: the step a seat's model was left to remember. A word per seat, `SEAT=/absolute/program`;
//! at each prompt of that seat fleet runs the program with the question's words as ONE argument (no shell) and adds
//! what it prints to that prompt's context only.
//!
//! The question is what a person typed, or the text of the chat rows that woke the seat (a row the line cut is read whole
//! from the store by the id the line names). A schedule's own firing, a watch's expiry notice, a bare ack, a stop-hook
//! line and any other machine envelope ask nothing: the program is not run. The program stays silent on words that are
//! no question, so no further test is made here. Fails open: a late or failing program leaves the prompt as it was, and
//! only a program that cannot be run at all is named in one line.

use std::collections::BTreeMap;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::time::Duration;

use serde_json::Value;

pub(crate) const KEY: &str = "inject.seat_lookup";
/// The longest one run may take: the prompt waits for it, the program it was built for answers in 0.6 s, and the
/// prompt hook's whole budget is 10 s.
const WALL: Duration = Duration::from_secs(2);
/// Kept back from the hook's deadline, so a slow program costs its own answer and never the prompt's.
const MARGIN: Duration = Duration::from_millis(500);
/// The most of the program's answer a prompt carries: about 900 tokens, under half the harness's bound on one hook's
/// context (`inject.answer_limit`), so the seat's own rules still fit beside it.
const ANSWER_CHARS: usize = 3500;
/// The most of the question the program is given: a question is a sentence or two, and a pasted page is no lookup.
const WORDS_CHARS: usize = 300;
/// The most bytes read from the program; past it its pipe is closed and what was read is what it said.
const OUTPUT_CAP: usize = 64 << 10;
/// A row that is only one of these words asks nothing.
const ACKS: &[&str] = &["ack", "acked", "ok", "okay", "noted", "thanks", "thank you", "got it"];

/// The program `seat`'s word names. The name is matched whole, without case.
pub(crate) fn program(value: Option<&Value>, seat: Option<&str>) -> Option<PathBuf> {
    let seat = seat?.trim();
    value?.as_array()?.iter().filter_map(Value::as_str).filter_map(|w| w.split_once('='))
        .find(|(name, _)| !seat.is_empty() && name.trim().eq_ignore_ascii_case(seat))
        .map(|(_, path)| PathBuf::from(path.trim()))
        .filter(|p| !p.as_os_str().is_empty())
}

fn head(text: &str, chars: usize) -> &str {
    text.char_indices().nth(chars).map_or(text, |(at, _)| &text[..at])
}

/// A person's typed words as the program gets them: unchanged but for the ends, NUL (no argument holds one) and length.
pub(crate) fn typed(text: &str) -> Option<String> {
    let text = text.replace('\0', "");
    let text = text.trim();
    if text.starts_with('<') || text.starts_with("[ghost tip]") || text.starts_with("Stop hook ") {
        return None;
    }
    (!text.is_empty()).then(|| head(text, WORDS_CHARS).to_owned())
}

/// A chat row's text as a question: without the speaker header, the read command of a cut row, @names, the [ACT] family
/// of marks and row ids. None when nothing is left to ask, or the row is a bare ack or a stop hook's line.
pub(crate) fn row_words(text: &str) -> Option<String> {
    let mut text = text.replace('\0', "");
    if let Some(rest) = text.trim_start().strip_prefix(fleetd_chat::names::PHONE_MARK) {
        if rest.is_empty() || rest.starts_with(char::is_whitespace) {
            text = rest.trim_start().to_owned();
        }
    }
    for header in [fleetd_chat::names::PEER_HEADER, fleetd_chat::names::UNPROVEN_HEADER, fleetd_chat::names::SERVICE_HEADER] {
        text = text.replace(header, "");
    }
    for (open, close) in [("[fleet chat read --id ", ']'), ("[fab chat read --id ", ']'), (fleetd_chat::names::OWNER_HEADER, ')'), (fleetd_chat::names::QUOTING_HEADER, ')'), (fleetd_chat::names::CARD_HEADER, ')'), (fleetd_chat::names::PRESS_HEADER, ')')] {
        while let Some(at) = text.find(open) {
            let end = text[at..].find(close).map_or(text.len(), |n| at + n + 1);
            text.replace_range(at..end, "");
        }
    }
    if text.contains("[ACK]") {
        return None;
    }
    let id = |w: &str| {
        let w = w.trim_matches(|c: char| !c.is_ascii_alphanumeric());
        w.len() >= 8 && w.bytes().all(|b| b.is_ascii_hexdigit()) && w.bytes().any(|b| b.is_ascii_digit())
    };
    let words = text
        .split_whitespace()
        .filter(|w| !(w.starts_with('@') || matches!(*w, "[ACT]" | "[FYI]" | "\u{2026}" | "\u{23ce}") || id(w)))
        .collect::<Vec<_>>()
        .join(" ");
    let bare = words.trim_matches(|c: char| !c.is_alphanumeric()).to_lowercase();
    if bare.is_empty() || ACKS.contains(&bare.as_str()) || words.starts_with("Stop hook ") {
        return None;
    }
    Some(head(&words, WORDS_CHARS).to_owned())
}

/// What one run came to: the outcome the inject ledger counts and what the prompt is told.
pub(crate) struct Looked {
    /// "answered", "silent", "failed", "timed_out" or "missing".
    pub(crate) outcome: &'static str,
    pub(crate) note: Option<String>,
}

impl Looked {
    fn quiet(outcome: &'static str) -> Self {
        Self { outcome, note: None }
    }

    fn missing(path: &Path) -> Self {
        Self {
            outcome: "missing",
            note: Some(format!("[fleet lookup] not run: {} is missing, or is not a plain file of this user that others cannot write ({KEY}).", path.display())),
        }
    }
}

/// Run `path` with `words` as its one argument under the seat's environment. `left` is what remains of the hook's
/// deadline, `at` the time the heading says.
pub(crate) fn run(path: &Path, words: &str, environ: &BTreeMap<String, String>, left: Option<Duration>, at: &str) -> Looked {
    let safe = path.is_absolute()
        && std::fs::symlink_metadata(path).is_ok_and(|m| m.is_file() && m.uid() == fleetd_infra::fs::current_uid() && m.mode() & 0o022 == 0);
    if !safe {
        return Looked::missing(path);
    }
    let wall = left.map_or(WALL, |left| WALL.min(left.saturating_sub(MARGIN)));
    if wall.is_zero() {
        return Looked::quiet("timed_out");
    }
    let mut cmd = std::process::Command::new(path);
    cmd.arg(words).env_clear().envs(environ).current_dir("/");
    let Ok(ran) = fleetd_infra::child::capped(&mut cmd, None, wall, OUTPUT_CAP) else { return Looked::quiet("failed") };
    if !ran.finished() {
        return Looked::quiet("timed_out");
    }
    if !ran.ok() && ran.out.len() < OUTPUT_CAP {
        return Looked::quiet("failed");
    }
    let said = ran.out_text().replace('\0', "");
    let said = said.trim_end();
    if said.trim().is_empty() {
        return Looked::quiet("silent");
    }
    let mut kept = head(said, ANSWER_CHARS);
    let cut = kept.len() < said.len();
    if cut {
        kept = kept.rfind('\n').filter(|at| *at > 0).map_or(kept, |at| &kept[..at]);
    }
    let marker = if cut { "\n[cut by fleet at 3,500 characters]" } else { "" };
    Looked { outcome: "answered", note: Some(format!("Looked up by fleet at {at} for this question:\n{kept}{marker}")) }
}
