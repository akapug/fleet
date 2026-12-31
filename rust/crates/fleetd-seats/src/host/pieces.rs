
use super::*;

/// The most characters Claude Code reads in one piece as keys.
const PASTE_OVER: usize = 800;
/// Half of it: two pieces read as one are still keys.
const PIECE: usize = 400;
/// Looks at the box before it is taken to hold what it holds, [`KEY_SETTLE_S`] apart.
const LOOKS: usize = 10;
/// The fewest characters a scrolled box's window must show of the line's end to be read as ours.
const WINDOW_MIN: usize = 200;
const PASTE_MARK: &str = "[Pastedtext#";

/// Whether `text`, about to go into `handle` with its Enter, is a command Claude Code would read as a paste.
/// A screen that does not read is an error: the line sent whole would be the paste this is here to keep out.
pub(super) fn wanted(host: &dyn PaneHost, handle: &str, text: &str) -> Result<bool, HostError> {
    if !text.starts_with('/') || text.encode_utf16().count() <= PASTE_OVER {
        return Ok(false);
    }
    let screen = host.tail(handle, SUBMIT_TAIL_LINES)?;
    Ok(claude_box_live(&screen) || scrolled(&screen).is_some())
}

/// What the input box holds now.
enum Held {
    All(String),
    /// A box taller than its pane shows its end alone, under `↑ N more`.
    End(String),
    Unread,
}

fn scrolled(screen: &str) -> Option<String> {
    let rows: Vec<&str> = screen.lines().map(str::trim).collect();
    let top = rows.iter().rposition(|row| row.starts_with('\u{2500}') && row.contains(" \u{2191} ") && row.contains(" more "))?;
    let end = (top + 1..rows.len()).find(|&i| !rows[i].is_empty() && rows[i].chars().all(|c| c == '\u{2500}'))?;
    only_a_footer(&rows[end + 1..]).then(|| rows[top + 1..end].join(" "))
}

fn held(host: &dyn PaneHost, handle: &str) -> Held {
    let Ok((screen, draft)) = host.look(handle, SUBMIT_TAIL_LINES) else { return Held::Unread };
    if let Some(end) = scrolled(&screen) {
        return Held::End(end);
    }
    // Orca draws its box bare and names what it holds.
    match draft {
        Ok((words, DraftState::String)) if host.reads_composer() && holds_text(&words) => Held::All(words),
        _ if claude_box_live(&screen) => claude_box(&screen).map_or_else(|| Held::All(String::new()), Held::All),
        _ => Held::Unread,
    }
}

/// How the box stands to the line's first characters `typed`, the last piece of which follows `before`.
#[derive(PartialEq)]
enum Stands {
    Typed,
    /// Nothing but our own: a piece not (wholly) drawn, or drawn as a paste.
    OursShort(&'static str),
    Other,
    Unread,
}

fn stands(held: &Held, before: &str, typed: &str) -> Stands {
    let (before, typed) = (squeeze(before), squeeze(typed));
    let folded = |seen: &str| seen.strip_prefix(before.as_str()).is_some_and(|rest| rest.starts_with(PASTE_MARK) && rest.find(']') == Some(rest.len() - 1));
    match held {
        Held::Unread => Stands::Unread,
        Held::All(seen) => match squeeze(seen) {
            seen if seen == typed => Stands::Typed,
            seen if typed.starts_with(&seen) => Stands::OursShort("the box took only part of it"),
            seen if folded(&seen) => Stands::OursShort("the box folded it to [Pasted text]"),
            _ => Stands::Other,
        },
        Held::End(seen) => match squeeze(seen) {
            seen if seen.chars().count() >= WINDOW_MIN.min(typed.chars().count()) && typed.ends_with(&seen) => Stands::Typed,
            seen if !seen.is_empty() && typed.contains(&seen) => Stands::OursShort("the box took only part of it"),
            _ => Stands::Other,
        },
    }
}

/// `text` cut into pieces; none begins with a `-`, which a host's command would read as one of its flags.
fn pieces(text: &str) -> Vec<&str> {
    let (mut out, mut rest) = (Vec::new(), text);
    while !rest.is_empty() {
        let mut cut = rest.char_indices().nth(PIECE).map_or(rest.len(), |(at, _)| at);
        while cut < rest.len() && cut > 1 && (rest[cut..].starts_with('-') || !rest.is_char_boundary(cut)) {
            cut -= 1;
        }
        out.push(&rest[..cut]);
        rest = &rest[cut..];
    }
    out
}

/// Wait for the box to read `typed`; how it stands after the last look.
fn look_for(host: &dyn PaneHost, handle: &str, before: &str, typed: &str) -> Stands {
    let mut seen = Stands::Unread;
    for _ in 0..LOOKS {
        sleep_short(KEY_SETTLE_S);
        seen = stands(&held(host, handle), before, typed);
        if seen == Stands::Typed {
            break;
        }
    }
    seen
}

/// Type `text` into Claude Code's box in pieces and press Enter only while the box reads all of it. `safe` refuses a pane
/// that waits on a question of its own: it is asked before every key. A box that holds anything not ours gets no further key.
pub(super) fn send(host: &dyn PaneHost, handle: &str, text: &str, safe: &dyn Fn() -> Result<(), HostError>) -> Result<(), HostError> {
    safe()?;
    if host.reads_composer() && matches!(host.draft(handle), Some(Ok((words, DraftState::String))) if holds_text(&words)) {
        return Err(HostError::refused(format!("{PERSONS_LINE}; nothing was typed")));
    }
    let mut typed = 0;
    for piece in pieces(text) {
        safe()?;
        let before = &text[..typed];
        typed += piece.len();
        let sent = host.send(handle, piece, false);
        let stands = look_for(host, handle, before, &text[..typed]);
        match (sent, stands) {
            (Ok(()), Stands::Typed) => {}
            (sent, stands) => return Err(stop(host, handle, &text[..typed], stands, sent.err())),
        }
    }
    safe()?;
    match stands(&held(host, handle), &text[..text.len() - pieces(text).last().map_or(0, |p| p.len())], text) {
        Stands::Typed => host.send(handle, "\r", false),
        stands => Err(stop(host, handle, text, stands, None)),
    }
}

/// Why the line did not go, after taking our own characters out again where the box holds nothing else.
fn stop(host: &dyn PaneHost, handle: &str, typed: &str, stands: Stands, failed: Option<HostError>) -> HostError {
    let why = match stands {
        Stands::Other => return HostError::refused(format!("{PERSONS_LINE}, or other text than the long command being typed; no Enter and no further key was pressed, the part typed stands there")),
        Stands::Unread => return HostError::refused("the input box did not read while a long command was typed; no Enter and no further key was pressed"),
        Stands::OursShort(why) => why.to_owned(),
        Stands::Typed => failed.map_or_else(String::new, |e| e.to_string()),
    };
    let mut left = typed.chars().count();
    while left > 0 {
        let keys = left.min(PIECE);
        if let Err(e) = host.take_back(handle, &BOX_BACKSPACE.repeat(keys)) {
            return HostError::refused(format!("a long command did not go in ({why}) and could not be taken out again ({e}); no Enter was pressed"));
        }
        left -= keys;
    }
    HostError::refused(format!("a long command did not go in ({why}); what was typed was taken out again, no Enter was pressed"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::{Arc, Mutex};

    /// Claude Code's box: one send of more than `wraps` characters is drawn as a paste.
    #[derive(Default)]
    struct Box_ {
        wraps: usize,
        /// A person types this after the first piece.
        person: &'static str,
        held: Mutex<String>,
        submitted: Mutex<Vec<String>>,
    }
    struct Fake(Arc<Box_>);
    impl PaneHost for Fake {
        fn name(&self) -> &str { "fake" }
        fn present(&self) -> bool { true }
        fn list(&self, _: Option<f64>) -> Result<Vec<Pane>, HostError> { Ok(Vec::new()) }
        fn start(&self, _: &Start) -> Result<String, HostError> { Err(HostError::refused("no")) }
        fn stop(&self, _: &str) -> Result<(), HostError> { Ok(()) }
        fn reads_composer(&self) -> bool { false }
        fn tail(&self, _: &str, _: usize) -> Result<String, HostError> {
            let rule = "\u{2500}".repeat(40);
            Ok(format!("{rule}\n\u{276f} {}\n{rule}\n  footer", self.0.held.lock().unwrap()))
        }
        fn send(&self, _: &str, text: &str, enter: bool) -> Result<(), HostError> {
            let mut held = self.0.held.lock().unwrap();
            if text.starts_with(BOX_BACKSPACE) {
                for _ in text.chars() {
                    match held.rfind("[Pasted text #1]") {
                        Some(at) if at + "[Pasted text #1]".len() == held.len() => held.truncate(at),
                        _ => drop(held.pop()),
                    }
                }
            } else {
                if text != "\r" {
                    let first = held.is_empty();
                    held.push_str(if text.chars().count() > self.0.wraps { "[Pasted text #1]" } else { text });
                    if first { held.push_str(self.0.person); }
                }
                if (text == "\r" || enter) && !held.is_empty() {
                    self.0.submitted.lock().unwrap().push(std::mem::take(&mut *held));
                }
            }
            Ok(())
        }
    }

    fn goal() -> String { format!("/goal {}", "a-word of the goal ".repeat(60).chars().take(922).collect::<String>().trim_end()) }

    fn typed(pane: Box_, tag: &str) -> (Result<(), HostError>, Arc<Box_>) {
        let dir = std::env::temp_dir().join(format!("pieces-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let pane = Arc::new(pane);
        let host = Typing { inner: Box::new(Fake(pane.clone())), global: dir.clone(), submit: Submit { settle_s: 0.001, enters: 1 }, questions: Vec::new(), ledger: fleetd_infra::panetyped::Cap::default() };
        let sent = host.send("p", &goal(), true);
        let _ = std::fs::remove_dir_all(&dir);
        (sent, pane)
    }

    // danger: reached-people: his goal arrives as an ordinary message and fleet calls it set.
    #[test]
    fn a_long_goal_goes_in_as_a_command_into_a_box_that_folds_a_long_send() {
        let (sent, pane) = typed(Box_ { wraps: PASTE_OVER, ..Box_::default() }, "whole");
        sent.unwrap();
        assert_eq!(*pane.submitted.lock().unwrap(), vec![goal()]);
    }

    // danger: refusal: an Enter on a folded line, or beside what a person typed, sends words nobody meant to send.
    #[test]
    fn a_long_goal_the_box_folds_or_shares_with_a_person_gets_no_enter() {
        let (sent, pane) = typed(Box_ { wraps: 100, ..Box_::default() }, "folds");
        assert!(sent.unwrap_err().to_string().contains("taken out again"));
        assert!(pane.submitted.lock().unwrap().is_empty() && pane.held.lock().unwrap().is_empty(), "{:?}", pane.held);
        let (sent, pane) = typed(Box_ { wraps: PASTE_OVER, person: "wait", ..Box_::default() }, "person");
        assert!(sent.unwrap_err().to_string().contains(PERSONS_LINE));
        assert!(pane.submitted.lock().unwrap().is_empty());
        assert_eq!(*pane.held.lock().unwrap(), format!("{}wait", pieces(&goal())[0]), "nothing of the person's is removed");
    }

    #[test]
    fn a_scrolled_box_is_ours_only_by_its_end() {
        let line = goal();
        let end: String = squeeze(&line).chars().rev().take(300).collect::<String>().chars().rev().collect();
        assert!(stands(&Held::End(end.clone()), "", &line) == Stands::Typed);
        assert!(stands(&Held::End(format!("{end}x")), "", &line) == Stands::Other);
        let rule = "\u{2500}".repeat(40);
        assert_eq!(scrolled(&format!("\u{2500}\u{2500}\u{2500} \u{2191} 21 more {rule}\n  tail of it\n{rule}\n  footer")).as_deref(), Some("tail of it"));
    }
}
