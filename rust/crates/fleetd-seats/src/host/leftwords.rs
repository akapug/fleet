//! A PERSON'S FORGOTTEN WORDS IN AN AGENT'S INPUT LINE, for the one door every typer goes through ([`super::Gated`]).
//!
//! Fleet never types over a person's words, so words somebody left there and forgot kept every message out for
//! ever. Here words that stood unchanged for `seats.left_words_min` are lifted out, the line goes in alone, and
//! they are put back as they stood, unsent.
//!
//! WHAT IS LIFTED is only what is read whole for certain ([`plain`], [`orca::one_row_box`]), and one key proves it:
//! it shows right behind the words, so the cursor stands at their end, nothing hides past them and no page over the
//! box takes the keys. The box is emptied by backspaces, one for each letter, and read again. Seen so in OpenCode
//! 2.5.1 and pi 1.12.0. Codex 0.180 takes a line and its Enter in one go for a paste, and nobody looked at the
//! others: there the line waits and whoever asked is told why.
//!
//! A BOX LEFT TAKING A COMMAND FOR THE SHELL is lifted the same way: its one word is the `!` that somebody pressed
//! ([`SHELL_SIGN`]). One backspace ends it, the line goes in as a message, and `!` is pressed again.

use super::{a_choice, orca, text_is_line, BoxClock, PaneHost, BOX_BACKSPACE, KEY_SETTLE_S, SHELL_SIGN, SUBMIT_TAIL_LINES};
use std::collections::BTreeMap;
use std::io::Write as _;
use std::os::unix::fs::OpenOptionsExt as _;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant};

/// How words left in a box are lifted.
pub struct Lift<'a> {
    /// How long they stand unchanged first, in seconds. 0 lifts none.
    pub after_s: f64,
    /// Where they are kept while they are out of the box: one file for each agent.
    pub keep: PathBuf,
    /// Say words that could not be put back where people read them. False: nobody has them yet, and the file stays.
    pub tell: Box<dyn Fn(&str) -> bool + 'a>,
}

/// What the door met in one pane.
struct Left {
    text: String,
    /// Since when this very text was seen there.
    since: Instant,
    /// Since when a line was refused there, whatever the words were.
    first: Instant,
    last: Instant,
    /// A line has waited behind them past the minutes, or none is ever lifted.
    stays: bool,
}

/// Two looks further apart say nothing of the time between them. A line that waits is tried again every 15 s.
const UNSEEN_S: u64 = 300;
/// How long after its last refusal a line is still said to wait.
const WAITS_S: u64 = 90;
/// More letters than this are no forgotten word.
const LETTERS_MAX: usize = 300;
/// How long the box may take to show itself empty behind the line that went in.
const PUT_BACK_S: f64 = 10.0;

fn left() -> MutexGuard<'static, BTreeMap<String, Left>> {
    static LEFT: Mutex<BTreeMap<String, Left>> = Mutex::new(BTreeMap::new());
    LEFT.lock().unwrap_or_else(PoisonError::into_inner)
}

/// Note `text` in pane `handle`'s box; whether it has stood there for `after_s`.
pub(super) fn seen(handle: &str, text: &str, after_s: f64) -> bool {
    let now = Instant::now();
    let mut all = left();
    let at = all.entry(handle.to_owned()).or_insert_with(|| Left { text: text.to_owned(), since: now, first: now, last: now, stays: false });
    if now.duration_since(at.last) > Duration::from_secs(UNSEEN_S) { (at.since, at.first, at.stays) = (now, now, false); }
    if at.text != text { (at.text, at.since) = (text.to_owned(), now); }
    at.last = now;
    after_s > 0.0 && now.duration_since(at.since).as_secs_f64() >= after_s
}

/// The line was refused at them.
pub(super) fn refused(handle: &str, after_s: f64) {
    if let Some(at) = left().get_mut(handle) { at.stays = at.last.duration_since(at.first).as_secs_f64() >= after_s; }
}

/// The box holds none, or the line went in past them.
pub(super) fn gone(handle: &str) { left().remove(handle); }

/// Whether a line waits behind words in pane `handle`'s box that fleet does not lift: whoever asked is told so.
pub fn stands(handle: &str) -> bool {
    left().get(handle).is_some_and(|at| at.stays && at.last.elapsed() <= Duration::from_secs(WAITS_S))
}

/// Whether `words`, one row of a box, are plain words a hand can type back: no mark of a paste or a picture (`[`), no name of a
/// file (`@`), no command (`/`, or `!` with words behind it), no row of a menu, no gap a panel beside the box could stand behind, and not `line` itself.
fn plain(words: &str, line: &str) -> bool {
    !words.trim().is_empty()
        && words.chars().count() <= LETTERS_MAX
        && (words == SHELL_SIGN || !words.starts_with(['/', '!']))
        && !words.contains(['[', '@'])
        && !words.contains("  ")
        && !words.chars().any(char::is_control)
        && !a_choice(words, &[])
        && !text_is_line(words, line)
}

/// Whether `words` may be lifted out of the box that stands in pane `handle` now.
pub(super) fn liftable(host: &dyn PaneHost, handle: &str, words: &str, line: &str) -> bool {
    plain(words, line) && row(host, handle).as_deref() == Some(words)
}

/// The box's one row now, empty for an empty box; None where it is no box this lifts from.
fn row(host: &dyn PaneHost, handle: &str) -> Option<String> {
    host.tail(handle, SUBMIT_TAIL_LINES).ok().and_then(|screen| orca::one_row_box(&screen))
}

/// Take `words` out of the box: what was taken, blanks at its end with it, once the box is seen empty. None: they stand there, or
/// somebody typed in that very moment, and [`told`] sees to the ones `lift.keep` holds.
pub(super) fn out(host: &dyn PaneHost, handle: &str, words: &str, lift: &Lift<'_>, clock: &mut BoxClock<'_>) -> Option<String> {
    // A letter the words do not hold, so where it shows tells where the cursor stands.
    let key = ["x", "q", "z", "j", "w"].into_iter().find(|key| !words.contains(key))?;
    host.send(handle, key, false).ok()?;
    (clock.sleep)(KEY_SETTLE_S);
    let shown = row(host, handle);
    host.take_back(handle, BOX_BACKSPACE).ok()?;
    (clock.sleep)(KEY_SETTLE_S);
    let blanks = shown.as_deref()?.strip_prefix(words)?.strip_suffix(key)?.to_owned();
    if !blanks.chars().all(|c| c == ' ') { return None; }
    let whole = format!("{words}{blanks}");
    keep(&lift.keep, &whole).map_err(|e| eprintln!("fleet: words left in pane {handle} stay there, for they could not be kept in {}: {e}", lift.keep.display())).ok()?;
    if row(host, handle).as_deref() != Some(words) { return None; }
    host.take_back(handle, &BOX_BACKSPACE.repeat(whole.chars().count())).ok()?;
    // A box still drawn as it was is looked at again: the keys may be on their way.
    for _ in 0..3 {
        (clock.sleep)(KEY_SETTLE_S);
        match row(host, handle).as_deref() {
            Some("") => return Some(whole),
            Some(still) if still == words => {}
            _ => break,
        }
    }
    None
}

/// Keep `words` for this user alone, on the disk before the first of them leaves the box. Never over words kept before.
fn keep(path: &Path, words: &str) -> std::io::Result<()> {
    if let Some(dir) = path.parent() { fleetd_infra::fs::create_private_dirs(dir)?; }
    let mut file = std::fs::OpenOptions::new().write(true).create_new(true).mode(0o600).open(path)?; // fail-open-allow: a write open; its error leaves the words in the box
    file.write_all(words.as_bytes()).and_then(|()| file.sync_all()).inspect_err(|_| { let _ = std::fs::remove_file(path); })
}

/// Put `words` back, unsent, once the box shows itself empty behind the line. A box that holds a person's new letters by then, or
/// is gone behind a question, gets nothing typed: the words are told.
pub(super) fn back(host: &dyn PaneHost, handle: &str, words: &str, lift: &Lift<'_>, clock: &mut BoxClock<'_>) {
    let until = (clock.now)() + PUT_BACK_S;
    while row(host, handle).as_deref() != Some("") {
        if (clock.now)() >= until { return told(host, handle, lift); }
        (clock.sleep)(KEY_SETTLE_S);
    }
    if host.put_back(handle, words).is_ok() {
        for _ in 0..5 {
            (clock.sleep)(KEY_SETTLE_S);
            if stand_again(host, handle, words) { let _ = std::fs::remove_file(&lift.keep); return; }
        }
    }
    told(host, handle, lift);
}

fn stand_again(host: &dyn PaneHost, handle: &str, words: &str) -> bool {
    row(host, handle).is_some_and(|now| now.contains(words.trim_end()))
}

/// Words still kept are in no box: a put back that failed, or a fleet that ended between the two. They are told, and the file goes
/// only when somebody has them.
pub(super) fn told(host: &dyn PaneHost, handle: &str, lift: &Lift<'_>) {
    let words = match std::fs::read_to_string(&lift.keep) { // fail-open-allow: an unread file is said, stays, and lets no lift write over it
        Ok(words) => words,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return,
        Err(e) => return eprintln!("fleet: words out of pane {handle}'s input line are kept in {}, which does not read: {e}", lift.keep.display()),
    };
    if stand_again(host, handle, &words) || (lift.tell)(&words) { let _ = std::fs::remove_file(&lift.keep); }
}
