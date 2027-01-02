//! The conversation's own tail is the one record. A cut is over at a person's next prompt, at fleet's own line, and when
//! the agent works again. A line fleet types is recorded as a person's too, so
//! [`fleetd_infra::programtext::typed_part`] tells them apart.
use std::path::{Path, PathBuf};

use serde_json::{Map, Value};

/// A person who presses Esc to change his text goes on typing at once: the cut is said only after this.
const SAY_AFTER_S: f64 = 180.0;
/// An older cut is history: it is neither said nor answered. Past the largest wait the setting takes.
pub(crate) const NEWS_S: f64 = 7200.0;
/// Minutes after an Esc-cut turn with nobody writing before telling the agent to carry on (prior default of seats.hand_stop_wait_min).
pub const WAIT_MIN: f64 = 10.0;
const MARK: &str = "[Request interrupted by user";
/// What fleet's line opens with, by which the tail shows that it went in.
const LINE: &str = "Your turn was cut by Esc at";
/// An entry this long after (or a clock's step before) an Escape of fleet's is that press.
const PRESS_AFTER_S: f64 = 120.0;
const PRESS_BEFORE_S: f64 = 5.0;
const TAIL_BYTES: u64 = 256 << 10;
/// An agent that has made this many tool calls after a cut works again.
const WORKS_AGAIN_CALLS: usize = 5;

enum Row {
    Cut(f64),
    /// A person's words, or fleet's own line about the cut.
    Answered,
    Calls(usize),
}

fn row(line: &str) -> Option<Row> {
    let of_user = line.contains("\"user\"") || line.contains("queued_command");
    if !(line.contains("\"tool_use\"") || of_user && !line.contains("\"tool_result\"")) {
        return None;
    }
    // Typed, or through the agent's inbox, whose entry says "peer" and not "human".
    if of_user && line.contains(LINE) { return Some(Row::Answered); }
    let row = serde_json::from_str::<Value>(line).ok()?;
    if ["isSidechain", "isMeta", "isCompactSummary"].iter().any(|k| row.get(*k).and_then(Value::as_bool) == Some(true)) {
        return None;
    }
    let (content, origin) = match row.get("type").and_then(Value::as_str)? {
        "assistant" => {
            let blocks = row.pointer("/message/content").and_then(Value::as_array)?;
            return Some(Row::Calls(blocks.iter().filter(|b| b.get("type").and_then(Value::as_str) == Some("tool_use")).count()));
        }
        "user" => (row.pointer("/message/content"), row.pointer("/origin/kind")),
        "attachment" if row.pointer("/attachment/type").and_then(Value::as_str) == Some("queued_command") => {
            (row.pointer("/attachment/prompt"), row.pointer("/attachment/origin/kind"))
        }
        _ => return None,
    };
    if origin.and_then(Value::as_str).is_some_and(|kind| kind != "human") {
        return None;
    }
    let text = match content? {
        Value::String(s) => s.clone(),
        Value::Array(blocks) => blocks.iter().filter_map(|b| b.get("text").and_then(Value::as_str)).collect::<Vec<_>>().join("\n"),
        _ => return None,
    };
    let words = text.trim_start();
    if words.starts_with(MARK) {
        // The program's own end of a turn (a shutdown, a system stop) is nobody's hand.
        if row.get("interruptedBySystem").is_some() || row.get("interruptedByShutdown").is_some() {
            return None;
        }
        let at = crate::fold::epoch_ms(row.get("timestamp").and_then(Value::as_str)) as f64 / 1000.0;
        return (at > 0.0).then_some(Row::Cut(at));
    }
    // A slash command's record says nothing either way: fleet types them too.
    if ["<command-", "<local-command", "<bash-"].iter().any(|head| words.starts_with(head)) {
        return None;
    }
    fleetd_infra::programtext::typed_part(&text).is_some_and(|part| !part.trim().is_empty()).then_some(Row::Answered)
}

/// The newest cut in `lines` that nobody answered and after which the agent does not work again.
#[cfg(test)]
fn standing(lines: &[String]) -> Option<f64> { newest(lines).flatten() }

/// What the newest line that decides says; `None`: none of these lines does.
fn newest(lines: &[String]) -> Option<Option<f64>> {
    let mut calls = 0;
    for line in lines.iter().rev() {
        match row(line) {
            Some(Row::Cut(at)) => return Some(Some(at)),
            Some(Row::Answered) => return Some(None),
            Some(Row::Calls(made)) => {
                calls += made;
                if calls >= WORKS_AGAIN_CALLS {
                    return Some(None);
                }
            }
            None => {}
        }
    }
    None
}

/// Evaluate the standing cut in a transcript path already resolved (used by both [`cut`] and `HealthReadCache::handstop_cut_cached`).
/// Returns `Err(())` when reading transcript metadata or tail fails so callers do not cache a read error as "no cut".
pub(crate) fn cut_at_path(path: &Path, now: f64) -> Result<Option<f64>, ()> {
    // A conversation nobody wrote to lately holds no news, so an idle agent's is not read.
    let written = std::fs::metadata(path)
        .and_then(|m| m.modified())
        .map_err(|_| ())?
        .duration_since(std::time::UNIX_EPOCH)
        .map_err(|_| ())?
        .as_secs_f64();
    if now - written >= NEWS_S {
        return Ok(None);
    }
    // Mostly the last tenth of the tail decides: each wider look reads only what the one before it did not.
    let mut tail = crate::gather::TAIL_NEAR;
    loop {
        let said = newest(&crate::gather::tail_lines(path, tail).ok_or(())?);
        if said.is_some() || tail >= TAIL_BYTES {
            return Ok(said.flatten().filter(|at| now - at < NEWS_S));
        }
        tail = (tail * 2).min(TAIL_BYTES);
    }
}

/// The standing cut of a Claude agent, and its conversation.
fn cut(record: &Map<String, Value>, now: f64) -> Option<(f64, PathBuf)> {
    let word = |k: &str| record.get(k).and_then(Value::as_str).filter(|v| !v.is_empty());
    if !crate::duty::claude_harness(record) {
        return None;
    }
    let path = crate::facts::newest_transcript(word("config_home")?, word("session")?)?;
    let at = cut_at_path(&path, now).ok()??;
    Some((at, path))
}

/// The cut's hour on the owner's clock.
fn hour(global: &Path, at: f64) -> String {
    crate::exemptions::hour_on_owners_clock(&crate::duty::read_settings_map(global).unwrap_or_default(), at)
}

/// What the state surfaces say of an agent whose turn was cut and whom nobody wrote to since.
pub fn said(global: &Path, record: &Map<String, Value>, now: f64) -> Option<String> {
    let (at, _) = cut(record, now)?;
    (now - at >= SAY_AFTER_S).then(|| format!("cut by Esc at {}, and nobody has written to it since", hour(global, at)))
}

/// The one line for an agent cut `wait_s` ago or longer that does nothing. None for a cut fleet made itself (the typed
/// record names its Escape, and a start after the cut answers it) and while a turn runs.
#[cfg(test)]
pub(crate) fn line(global: &Path, record: &Map<String, Value>, now: f64, wait_s: f64) -> Option<String> {
    if wait_s <= 0.0 {
        return None;
    }
    let (at, path) = cut(record, now).filter(|(at, _)| now - at >= wait_s)?;
    line_from_cut(global, record, at, &path)
}

/// [`line`] given an already-evaluated `(at, path)` cut with `now - at >= wait_s`.
pub(crate) fn line_from_cut(global: &Path, record: &Map<String, Value>, at: f64, path: &Path) -> Option<String> {
    if record.get("started_at").and_then(Value::as_f64).is_some_and(|started| started > at)
        || !matches!(crate::working::ending(path, TAIL_BYTES), Some(crate::working::Ending::Ended))
    {
        return None;
    }
    let pane = record.get("handle").and_then(Value::as_str)?;
    if fleetd_infra::panetyped::sent_between(global, pane, crate::atrest::ESCAPE, at - PRESS_AFTER_S, at + PRESS_BEFORE_S) {
        return None;
    }
    Some(format!("{LINE} {} and nobody has said why. Carry on: look first at what the cut call did, then go on with your work.", hour(global, at)))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    // danger: reached-people: a cut agent is told to carry on over a person's word, or never, since fleet's own lines read as his.
    #[test]
    fn a_stop_stands_past_fleets_lines_and_ends_at_a_persons_word() {
        let row = |text: &str, more: Value| {
            let mut row = json!({"type": "user", "timestamp": "2026-12-26T12:57:43Z", "message": {"role": "user", "content": text}});
            row.as_object_mut().unwrap().extend(more.as_object().unwrap().clone());
            row.to_string()
        };
        let cut = row("[Request interrupted by user for tool use]", json!({}));
        let read = |rows: &[&String]| standing(&rows.iter().map(|r| (*r).clone()).collect::<Vec<_>>()).is_some();
        let fleets = [
            row("\n\n<pasted_content id=\"a9ed\">\n[from beacons] [reach] row 1\n</pasted_content id=\"a9ed\">", json!({"origin": {"kind": "human"}})),
            row("Stop hook feedback:\n[FIRST]", json!({"isMeta": true})),
            row("<task-notification>\n</task-notification>", json!({"origin": {"kind": "task-notification"}})),
        ];
        assert!(read(&[&cut, &fleets[0], &fleets[1], &fleets[2]]));
        assert!(!read(&[&cut, &row("go on", json!({"origin": {"kind": "human"}})), &fleets[0]]));
        assert!(!read(&[&cut, &row(&format!("[from seat-health] {LINE} 04:57 PST"), json!({}))]), "told once");
        let inbox = format!("Another Claude session sent a message:\n[fleet chat inbox → me]\n[from seat-health] {LINE} 04:57 PST");
        assert!(!read(&[&cut, &row(&inbox, json!({"isMeta": true, "origin": {"kind": "peer"}}))]), "told once, through its inbox");
        assert!(!read(&[&row("[Request interrupted by user]", json!({"interruptedByShutdown": true}))]));
        let call = json!({"type": "assistant", "message": {"content": [{"type": "tool_use", "name": "Bash"}]}}).to_string();
        let helpers = call.replacen('{', "{\"isSidechain\":true,", 1);
        assert!(read(&[&cut, &call, &call, &call, &call, &helpers]), "the agent's own calls alone");
        assert!(!read(&[&cut, &call, &call, &call, &call, &call]), "it works again");
    }

    #[test]
    fn a_cut_agent_is_told_once_to_carry_on_past_the_wait() {
        let root = std::env::temp_dir().join(format!(
            "fleet-handstop-line-{}-{}",
            std::process::id(),
            std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_nanos())
        ));
        let _ = std::fs::remove_dir_all(&root);
        let global = root.join("global");
        let config_home = root.join("home");
        let session = "esc-cut";
        std::fs::create_dir_all(global.join("projects")).unwrap();
        let proj = config_home.join("projects").join("p");
        std::fs::create_dir_all(&proj).unwrap();
        let transcript = proj.join(format!("{session}.jsonl"));

        let now = fleetd_infra::time::UtcTimestamp::now().expect("a clock").as_unix_f64();
        let cut_at = now - 700.0;
        let stamp = fleetd_infra::time::UtcTimestamp::from_unix_parts(cut_at as i64, 0).expect("stamp").format_utc_seconds();
        // A turn cut by a person's Esc: the "[Request interrupted by user]" record, and the assistant's own end after it,
        // so the ending reads Ended and the agent does nothing.
        std::fs::write(&transcript, format!(
            "{}\n{}\n",
            json!({"type": "user", "timestamp": stamp, "message": {"role": "user", "content": "[Request interrupted by user for tool use]"}}),
            json!({"type": "assistant", "timestamp": stamp, "message": {"role": "assistant", "content": [], "stop_reason": "end_turn"}}),
        )).unwrap();

        let mut record = Map::new();
        record.insert("harness".to_owned(), Value::String(crate::recipe::CLAUDE_NATIVE.to_owned()));
        record.insert("config_home".to_owned(), Value::String(config_home.to_string_lossy().into_owned()));
        record.insert("session".to_owned(), Value::String(session.to_owned()));
        record.insert("handle".to_owned(), Value::String("pane-1".to_owned()));

        // Past the wait (seats.hand_stop_wait_min), a cut nobody answered gets the one carry-on line.
        let said_line = line(&global, &record, now, 600.0).expect("a carry-on line past the wait");
        assert!(said_line.contains(LINE), "the line names the cut: {said_line}");
        assert!(said_line.contains("Carry on"), "it tells the agent to carry on: {said_line}");
        // Claude Code in front of another family's model writes the same conversation.
        let mut proxied = record.clone();
        proxied.insert("harness".to_owned(), Value::String(crate::recipe::CLAUDE_PROXY.to_owned()));
        assert_eq!(line(&global, &proxied, now, 600.0).as_ref(), Some(&said_line));
        // ONE ANSWER to "is this a Claude Code seat" ([`crate::duty::claude_harness`]): the legacy word, and a record
        // naming none, are the same question answered the same way here as everywhere else.
        for harness in ["claude", crate::recipe::CLAUDE_NATIVE, crate::recipe::CLAUDE_PROXY] {
            let mut worded = record.clone();
            worded.insert("harness".to_owned(), Value::String(harness.to_owned()));
            assert_eq!(line(&global, &worded, now, 600.0).as_ref(), Some(&said_line), "the harness {harness} is read");
        }
        let mut wordless = record.clone();
        wordless.remove("harness");
        assert_eq!(line(&global, &wordless, now, 600.0).as_ref(), Some(&said_line), "a record naming no harness is native");
        // A vendor's own CLI is not a Claude Code seat: its cut is not fleet's to answer.
        let mut vendor = record.clone();
        vendor.insert("harness".to_owned(), Value::String(crate::recipe::VENDOR_CLI.to_owned()));
        assert!(line(&global, &vendor, now, 600.0).is_none(), "a vendor CLI is left alone");

        // Before the wait has passed, nothing is typed.
        assert!(line(&global, &record, now, 1000.0).is_none(), "the cut is younger than the wait");
        // The setting 0 types no such line.
        assert!(line(&global, &record, now, 0.0).is_none(), "wait 0 types nothing");
        // An agent fleet itself relaunched after the cut answers it: no line.
        let mut relaunched = record.clone();
        relaunched.insert("started_at".to_owned(), Value::from(cut_at + 100.0));
        assert!(line(&global, &relaunched, now, 600.0).is_none(), "a start after the cut answers it");

        let _ = std::fs::remove_dir_all(&root);
    }
}
