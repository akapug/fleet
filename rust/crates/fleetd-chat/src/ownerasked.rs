//! What the seat had said when the owner answered: his "just delete it" has a size only in the question it answers. The
//! record places each prompt in its seat's transcript, so the text before it is read there, back from the prompt's own line.

use crate::ownerrelay::OwnerRow;
use fleetd_infra::fs::open_no_follow;
use fleetd_infra::ownerwords::{find_span, fold, lower_in_place, strip_pasted};
use fleetd_infra::regex::{python, Regex};
use serde_json::Value;
use std::fs::{File, OpenOptions};
use std::io::{BufRead, BufReader, Read, Seek, SeekFrom};
use std::sync::OnceLock;

/// How far back from his prompt the transcript is read: first the near part, then as far as a numbered question may
/// stand behind the tool output between.
const WINDOWS: [u64; 2] = [1 << 20, 16 << 20];
/// The longest line taken for his prompt's own: a pasted picture stands in it whole.
const PROMPT_LINE_MAX: u64 = 32 << 20;

/// What stood before a prompt.
pub(crate) struct Asked {
    pub(crate) at: String,
    /// The message whole, for the secret scan.
    pub(crate) message: String,
    /// The part of it he answered.
    pub(crate) part: String,
    /// The part is the numbered items his answer points to, not only the last words before it.
    pub(crate) numbered: bool,
}

/// The numbered items of a text: each number with its words, up to the next number or, for the last, the paragraph's end.
fn items(text: &str) -> Vec<(u32, &str)> {
    static RX: OnceLock<Regex> = OnceLock::new();
    let rx = RX.get_or_init(|| python(r"(?m)^[ \t>*_#-]*\(?(\d{1,2})[.)][ \t*_]").expect("a fixed pattern compiles"));
    let starts: Vec<(usize, u32)> = rx.captures_iter(text).filter_map(|c| Some((c.get(0)?.start(), c.get(1)?.as_str().parse().ok()?))).collect();
    let end = |k: usize| match starts.get(k + 1) {
        Some((next, _)) => *next,
        None => text[starts[k].0..].find("\n\n").map_or(text.len(), |p| starts[k].0 + p),
    };
    starts.iter().enumerate().map(|(k, (at, n))| (*n, text[*at..end(k)].trim())).collect()
}

/// The seat's texts in `data` (whole transcript lines), newest first, each with its stamp.
fn texts(data: &[u8]) -> Vec<(String, String)> {
    const SEAT: &[u8] = b"\"type\":\"assistant\"";
    let mut out = Vec::new();
    for line in data.rsplit(|b| *b == b'\n').filter(|l| l.windows(SEAT.len()).any(|w| w == SEAT)) {
        let Ok(row) = serde_json::from_slice::<Value>(line) else { continue };
        if row.get("type").and_then(Value::as_str) != Some("assistant") || row.get("isSidechain").and_then(Value::as_bool) == Some(true) {
            continue;
        }
        let text = match row.get("message").and_then(|m| m.get("content")) {
            Some(Value::String(s)) => s.clone(),
            Some(Value::Array(blocks)) => blocks.iter().filter_map(|b| b.get("text").and_then(Value::as_str)).collect::<Vec<_>>().join("\n"),
            _ => continue,
        };
        if text.chars().any(char::is_alphanumeric) {
            out.push((row.get("timestamp").and_then(Value::as_str).unwrap_or("").to_string(), text));
        }
    }
    out
}

/// The line of `file` at `offset` is still the prompt the record placed there: a rewritten transcript names no question.
fn stands(file: &mut File, offset: u64, record: &str) -> Option<bool> {
    file.seek(SeekFrom::Start(offset)).ok()?;
    let mut line = Vec::new();
    BufReader::new(file.take(PROMPT_LINE_MAX)).read_until(b'\n', &mut line).ok()?;
    let row: Value = serde_json::from_slice(&line).ok()?;
    Some(row.get("uuid").and_then(Value::as_str) == Some(record))
}

/// What the seat had asked when he typed `row`: the numbered items his answer numbers (those the quotes stand in, else all),
/// from the newest message numbering them; for an answer without numbers, the last message before it. None when the
/// transcript does not read, or no longer holds his prompt where the record placed it.
pub(crate) fn asked(row: &OwnerRow, quotes: &[String]) -> Option<Asked> {
    let (path, offset) = row.line.as_ref()?;
    // fail-open-allow: the transcript is the harness's file; unread, the proof prints the command that reads it and names no question
    let mut file = open_no_follow(path, OpenOptions::new().read(true), true).ok()?;
    if !file.metadata().ok()?.is_file() || stands(&mut file, *offset, &row.place) != Some(true) {
        return None;
    }
    let his = strip_pasted(&row.text);
    let answers = items(&his);
    let all: Vec<u32> = answers.iter().map(|(n, _)| *n).collect();
    let quoted = |words: &str| {
        let low = lower_in_place(&fold(words));
        quotes.iter().any(|q| find_span(&low, q).is_some())
    };
    let mut want: Vec<u32> = answers.iter().filter(|(_, words)| quoted(words)).map(|(n, _)| *n).collect();
    if want.is_empty() {
        want.clone_from(&all);
    }
    let mut last = None;
    for window in WINDOWS {
        let start = offset.saturating_sub(window);
        file.seek(SeekFrom::Start(start)).ok()?;
        let mut data = Vec::new();
        (&mut file).take(offset - start).read_to_end(&mut data).ok()?;
        let whole = if start == 0 { 0 } else { data.iter().position(|b| *b == b'\n').map_or(data.len(), |p| p + 1) };
        let said = texts(&data[whole..]);
        let numbering = |numbers: &[u32]| {
            said.iter().find(|(_, text)| {
                let has: Vec<u32> = items(text).iter().map(|(n, _)| *n).collect();
                !numbers.is_empty() && numbers.iter().all(|n| has.contains(n))
            })
        };
        if let Some((at, text)) = numbering(&all).or_else(|| numbering(&want)) {
            let part: Vec<&str> = items(text).into_iter().filter(|(n, _)| want.contains(n)).map(|(_, words)| words).collect();
            return Some(Asked { at: at.clone(), message: text.clone(), part: part.join("\n"), numbered: true });
        }
        last = said.into_iter().next();
        if start == 0 || (all.is_empty() && last.is_some()) {
            break;
        }
    }
    last.map(|(at, text)| Asked { at, part: text.clone(), message: text, numbered: false })
}
