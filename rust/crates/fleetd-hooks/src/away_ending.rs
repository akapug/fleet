//! Reads:
//! - `away.ending_mode`
//! - `away.ending_refuses_idle_act`

use std::cell::OnceCell;
use std::collections::BTreeMap;
use std::path::Path;

use serde_json::Value;

use crate::facts::setting;
use crate::settle::owner_provenance::{StopTurn, StopTurnProvenance};
use crate::Object;

type Settings = BTreeMap<String, Value>;

fn setting_str(settings: &Settings, key: &str) -> String {
    setting(settings, key)
        .and_then(Value::as_str)
        .map(str::to_string)
        .unwrap_or_else(|| fleetd_infra::settings_read::fleet_default_text(key))
}

fn setting_bool(settings: &Settings, key: &str) -> bool {
    setting(settings, key)
        .and_then(Value::as_bool)
        .unwrap_or_else(|| fleetd_infra::settings_read::fleet_default_bool(key))
}

/// The one ending a turn without a word of the owner's may be taught: `off` teaches nothing; `marker` (alias `dots`,
/// and every retired shaped spelling — journal, headline, time, count, custom — which a stored old value still reads as)
/// teaches the bare `.` line (`turn_marker`).
pub(crate) fn ending_mode(settings: &Settings) -> String {
    let raw = setting_str(settings, "away.ending_mode");
    let trimmed = raw.trim();
    if trimmed.is_empty() || trimmed == "off" {
        "off".to_string()
    } else {
        "marker".to_string()
    }
}

pub(crate) fn turn_marker(_settings: &Settings) -> String {
    ".".to_string()
}

pub(crate) const HEADLESS_ENTRYPOINTS: &[&str] = &["sdk-cli", "sdk-ts", "sdk-py"];

pub(crate) fn is_headless_entrypoint(entry: &str) -> bool {
    !entry.is_empty() && HEADLESS_ENTRYPOINTS.contains(&entry)
}

pub(crate) fn owner_door(_settings: &Settings, environ: &BTreeMap<String, String>) -> bool {
    let entry = environ.get("CLAUDE_CODE_ENTRYPOINT").map(|s| s.trim()).unwrap_or("");
    !is_headless_entrypoint(entry)
}

pub(crate) fn ending_directive(settings: &Settings) -> String {
    match ending_mode(settings).as_str() {
        "off" => "choose the final response format appropriate to the task".to_string(),
        _ => {
            let m = turn_marker(settings);
            format!("whole text is {m} alone (prose then {m} fails)")
        }
    }
}

/// Whether a turn a machine opened, in a context taught to end such a turn without text, ended with some. Nothing is
/// refused: the seat hears its ending again on its next prompt (`settle::prompt::forget_ending`).
pub(crate) fn missed_silence(global_dir: &Path, settings: &Settings, payload: &Object) -> bool {
    let text = payload.get("last_assistant_message").and_then(Value::as_str).unwrap_or("").trim();
    !text.is_empty()
        && text != turn_marker(settings)
        && StopTurn::read(payload, settings)
            .is_some_and(|t| t.provenance(global_dir, settings, true) == StopTurnProvenance::Machine)
}

fn strip_from_mark(s: &str) -> &str {
    let t = s.trim_start();
    if let Some(rest) = t.strip_prefix("[from ") {
        if let Some(close) = rest.find(']').filter(|&c| c > 0) {
            return rest[close + 1..].trim_start();
        }
    }
    t
}

fn strip_lead_mention_cut(s: &str) -> &str {
    let t = s.trim_start();
    if let Some(after_at) = t.strip_prefix('@') {
        if let Some((token, rest)) = after_at.split_once(", named past the cut: ") {
            if !token.is_empty() && !token.chars().any(char::is_whitespace) {
                return rest.trim_start();
            }
        }
    }
    t
}

/// Extract the row body from one chat delivery line (`[fleet chat... → ...] sender: [header]<body>`).
fn chat_delivery_body(line: &str) -> Option<&str> {
    let t = line.trim();
    if !(t.starts_with("[fleet chat") || t.starts_with("[fab chat")) {
        return None;
    }
    let close = t.find(']')?;
    if !t[..close].contains('\u{2192}') {
        return None;
    }
    let after_bracket = t[close + 1..].trim_start();
    let (_, after_sender) = after_bracket.split_once(": ")?;
    let body = after_sender
        .strip_prefix(fleetd_chat::names::PEER_HEADER)
        .or_else(|| after_sender.strip_prefix(fleetd_chat::names::UNPROVEN_HEADER))
        .or_else(|| after_sender.strip_prefix(fleetd_chat::names::SERVICE_HEADER))
        .or_else(|| {
            after_sender
                .strip_prefix(fleetd_chat::names::PHONE_MARK)
                .and_then(|rest| rest.strip_prefix(' '))
        })
        .unwrap_or_else(|| {
            let quoting = fleetd_chat::names::backed_header(after_sender).len();
            &after_sender[quoting.max(fleetd_chat::names::owner_header(after_sender).len())..]
        });
    Some(strip_lead_mention_cut(body))
}

fn says_no_part(body: &str, names: &[String]) -> bool {
    let lower = body.to_lowercase();
    names.iter().any(|name| {
        let needle = format!("@{}", name.to_lowercase());
        let mut from = 0;
        while let Some(off) = lower[from..].find(&needle) {
            let at = from + off;
            let after = &lower[at + needle.len()..];
            let whole = !after.chars().next().is_some_and(|c| c.is_alphanumeric() || matches!(c, '.' | '_' | '-' | '/'));
            let sentence = after.split(['.', ';', '\n']).next().unwrap_or("");
            if whole && sentence.trim_start().starts_with("no part in it") {
                return true;
            }
            from = at + needle.len();
        }
        false
    })
}

fn act_for_names(body: &str, names: &[String]) -> bool {
    if names.is_empty() {
        return true;
    }
    if says_no_part(body, names) {
        return false;
    }
    let (act, fyi) = fleetd_chat::address::lead_act_fyi(body);
    if !act.is_empty() {
        return fleetd_chat::address::lead_names_match(&act, names);
    }
    if !fyi.is_empty() && fleetd_chat::address::lead_names_match(&fyi, names) {
        return false;
    }
    true
}

fn chat_lines_ask_act(block: &str, names: &[String]) -> bool {
    block
        .lines()
        .filter_map(chat_delivery_body)
        .any(|body| {
            let body = body.trim_start();
            fleetd_chat::address::declared_act(body) && act_for_names(body, names)
        })
}

fn extract_tag_inner<'a>(mut rest: &'a str, open: &str, close: &str) -> Vec<&'a str> {
    let mut out = Vec::new();
    while let Some(start) = rest.find(open) {
        let after = &rest[start + open.len()..];
        if let Some(end) = after.find(close) {
            out.push(&after[..end]);
            rest = &after[end + close.len()..];
        } else {
            out.push(after);
            break;
        }
    }
    out
}

/// The act markers a turn's opening prompt carries when it owes an act this turn: a declared `[ACT]` row in a doorbell/beacon chat delivery (`fleetd_chat::address::declared_act`, never quoted prose in `[FYI]`/`[READY]` rows or non-chat notifications), or the seat-events assignment line (`idleassigned::LINE_LEAD`) at the prompt's start.
pub(crate) fn asks_an_act(prompt: &str, names: &[String]) -> bool {
    let trimmed = prompt.trim_start();
    if trimmed.starts_with("<task-notification>") {
        return extract_tag_inner(trimmed, "<event>", "</event>")
            .into_iter()
            .chain(extract_tag_inner(trimmed, "<result>", "</result>"))
            .any(|block| chat_lines_ask_act(block, names));
    }
    let lead = strip_from_mark(trimmed);
    if lead.starts_with(fleetd_tasks::resident::idleassigned::LINE_LEAD) {
        return true;
    }
    if fleetd_chat::address::declared_act(lead) && act_for_names(lead, names) {
        return true;
    }
    chat_lines_ask_act(lead, names)
}

pub(crate) fn stop_ending_in(
    global_dir: &Path,
    settings: &Settings,
    environ: &BTreeMap<String, String>,
    payload: &Object,
    seat: Option<&str>,
    store: impl FnOnce() -> fleetd_chat::ChatStore,
) -> Option<String> {
    let mode = ending_mode(settings);
    if mode == "off" || payload.get("stop_hook_active").and_then(Value::as_bool) == Some(true) {
        return None;
    }
    if !setting_bool(settings, "away.ending_refuses_idle_act") {
        return None;
    }
    let text = payload.get("last_assistant_message").and_then(Value::as_str)?;
    if !owner_door(settings, environ) {
        return None;
    }
    let admit_midturn = true;
    let turn = OnceCell::new();
    let read_turn = || turn.get_or_init(|| StopTurn::read(payload, settings));
    let machine = OnceCell::new();
    let machine_opened = || {
        *machine.get_or_init(|| {
            read_turn()
                .as_ref()
                .is_some_and(|t| t.provenance(global_dir, settings, admit_midturn) == StopTurnProvenance::Machine)
        })
    };
    // The ending is taught when the turn opens; a word he types while it runs must not be met with the marker.
    let marker = turn_marker(settings);
    let bare = text.trim();
    if bare.is_empty() || bare == marker {
        if let Some(turn) = read_turn() {
            if turn.leaves_owner_unanswered(global_dir, settings, &marker) {
                return Some("[fleet stop-guard] AWAY(silent): the owner wrote in this turn and nothing you wrote answers him: answer him in full now; one short line if he only steered (away.ending_refuses_idle_act)".into());
            }
            if let Some(id) = seat.and_then(|s| turn.unanswered_chat(s, store)) {
                return Some(format!("[fleet stop-guard] AWAY(silent): the owner's chat row {id} reached you in this turn. Answer it once, in full, before ending. A reply is not an authorization."));
            }
        }
    }
    let names: Vec<String> = seat.map(|s| vec![s.to_string()]).unwrap_or_default();
    let idle = read_turn()
        .as_ref()
        .is_some_and(|t| t.tool_calls() == 0 && t.prompt().is_some_and(|p| asks_an_act(&p, &names)));
    if idle && machine_opened() {
        return Some("[fleet stop-guard] AWAY(idleact): this turn's prompt asks an act ([ACT] or an open assignment) and the turn ran no tool: do the act first, then end it (away.ending_refuses_idle_act)".into());
    }
    None
}

#[cfg(test)]
pub(crate) fn stop_ending(global: &Path, settings: &Settings, env: &BTreeMap<String, String>, payload: &Object, seat: Option<&str>) -> Option<String> {
    stop_ending_in(global, settings, env, payload, seat, || fleetd_chat::store::resolve_chat_store(global, None))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use std::fs;
    use std::path::PathBuf;

    const SESSION: &str = "sess-idle-act";

    fn scratch(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("away-ending-idle-act-{tag}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn payload(dir: &Path, prompt: &str, tools: usize) -> Object {
        let transcript = dir.join(format!("{SESSION}.jsonl"));
        let mut lines = vec![json!({
            "type": "user", "sessionId": SESSION, "isSidechain": false, "promptId": "p-wake",
            "origin": {"kind": "task-notification", "producer": "session-task"},
            "timestamp": "2026-12-21T11:26:06Z",
            "message": {"role": "user", "content": prompt}
        })];
        for i in 0..tools {
            lines.push(json!({
                "type": "assistant", "sessionId": SESSION, "isSidechain": false,
                "message": {"role": "assistant", "content": [{"type": "tool_use", "id": format!("toolu_{i}"), "name": "Bash", "input": {"command": "fleet chat read"}}]}
            }));
            lines.push(json!({
                "type": "user", "sessionId": SESSION, "isSidechain": false, "toolUseResult": {"stdout": "ok"},
                "message": {"role": "user", "content": [{"type": "tool_result", "tool_use_id": format!("toolu_{i}"), "content": "ok"}]}
            }));
        }
        // A subagent's sidechain tool call is not the turn's own.
        lines.push(json!({
            "type": "assistant", "sessionId": SESSION, "isSidechain": true,
            "message": {"role": "assistant", "content": [{"type": "tool_use", "id": "toolu_side", "name": "Read", "input": {}}]}
        }));
        lines.push(json!({
            "type": "assistant", "sessionId": SESSION, "isSidechain": false,
            "message": {"role": "assistant", "content": [{"type": "text", "text": "ACL82 // dispatches 363ff90cc2fc land-queue review"}]}
        }));
        let body: String = lines.iter().map(|l| format!("{l}\n")).collect();
        fs::write(&transcript, body).unwrap();
        let mut p = Object::new();
        p.insert("session_id".into(), json!(SESSION));
        p.insert("transcript_path".into(), json!(transcript.to_string_lossy()));
        p.insert("last_assistant_message".into(), json!("ACL82 // dispatches 363ff90cc2fc land-queue review"));
        p
    }

    fn marker(extra: &[(&str, Value)]) -> Settings {
        let mut s = BTreeMap::from([("away.ending_mode".to_string(), json!("marker"))]);
        for (k, v) in extra {
            s.insert((*k).to_string(), v.clone());
        }
        s
    }

    const ACT: &str = "<task-notification>\n<task-id>bhig2y42z</task-id>\n<summary>Monitor event: \"inbox beacon\"</summary>\n<event>[fleet chat #meld-0-standing-demo-qwen-2-demo-expert → demo-qwen-2 @2026-12-21T11:26:06Z] dispatches: (a fleet service, not the owner) [ACT] @demo-qwen-2 demo-expert asks a review of land-queue/1797852360128824295-2877718-5447 at 363ff90cc2fc</event>\n</task-notification>";
    const ASSIGNMENT: &str = "[from seat-events] start your open assignment 4c8d0c912d9c: [fleet chat] OWED ASK: @dispatches's [ACT] 4c8d0c912d9c has no answer from you";
    const PLAIN: &str = "<task-notification>\n<task-id>brw313c6d</task-id>\n<summary>Monitor event: \"inbox beacon\"</summary>\n<event>[fleet chat #fleet-main → demo-qwen-2 @2026-12-21T11:51:16Z] demo-codex: (a peer seat, not the owner) [READY] @demo-qwen-2 1996f589ac6b green</event>\n</task-notification>";

    #[test]
    fn his_console_header_is_read_past() {
        let line = format!("[fleet chat dm \u{2192} demo @2026-12-24T20:00:00Z] sam: {}1a2b3c4d) [ACT] @demo is the pump running", fleetd_chat::names::OWNER_HEADER);
        assert!(asks_an_act(&line, &[]));
        let body = line.split_once("] sam: ").unwrap().1;
        assert_eq!(crate::lookup::row_words(body).as_deref(), Some("is the pump running"));
        let card = line.replace(fleetd_chat::names::OWNER_HEADER, fleetd_chat::names::CARD_HEADER);
        assert_eq!(chat_delivery_body(&card), Some("[ACT] @demo is the pump running"));
        assert_eq!(crate::lookup::row_words(card.split_once("] sam: ").unwrap().1).as_deref(), Some("is the pump running"));
        let press = line.replace(fleetd_chat::names::OWNER_HEADER, fleetd_chat::names::PRESS_HEADER);
        let unproven = line.replace(&format!("{}1a2b3c4d) ", fleetd_chat::names::OWNER_HEADER), fleetd_chat::names::UNPROVEN_HEADER);
        for line in [press, unproven] {
            assert_eq!(chat_delivery_body(&line), Some("[ACT] @demo is the pump running"), "{line}");
            assert_eq!(crate::lookup::row_words(line.split_once("] sam: ").unwrap().1).as_deref(), Some("is the pump running"), "{line}");
        }
        let checked = "(a peer seat, quoting the owner's own word, record 1a2b3c4d, checked by fleet) ";
        let line = line.replace(&format!("{}1a2b3c4d) ", fleetd_chat::names::OWNER_HEADER), checked);
        assert!(asks_an_act(&line, &["demo".to_string()]) && !asks_an_act(&line.replace("[ACT]", "[FYI]"), &[]), "{line}");
        assert_eq!(chat_delivery_body(&line), Some("[ACT] @demo is the pump running"));
        assert_eq!(chat_delivery_body(&line.replace(checked, &format!("{}{checked}", fleetd_chat::names::PEER_HEADER))), Some(&*format!("{checked}[ACT] @demo is the pump running")), "typed in the body it stays body");
        assert_eq!(crate::lookup::row_words(line.split_once("] sam: ").unwrap().1).as_deref(), Some("is the pump running"));
    }

    #[test]
    fn away_ending_refuses_idle_act_with_zero_tools() {
        let dir = scratch("refuse");
        let settings = marker(&[]);
        let inbox = format!("Another Claude session sent a message:\n<cross-session-message from-name=\"Fleet\">\n[fleet chat inbox → demo-qwen-2]\n{ASSIGNMENT}\n</cross-session-message>\n\nThis came from another Claude session");
        for prompt in [ACT, ASSIGNMENT, &inbox] {
            let p = payload(&dir, prompt, 0);
            if prompt == inbox {
                let path = dir.join(format!("{SESSION}.jsonl"));
                let body = fs::read_to_string(&path).unwrap().replacen(r#""kind":"task-notification""#, r#""kind":"peer""#, 1).replacen(r#""isSidechain":false"#, r#""isMeta":true,"isSidechain":false"#, 1);
                assert!(body.contains(r#""kind":"peer""#) && body.contains("isMeta"), "{body}");
                fs::write(path, body).unwrap();
            }
            let got = stop_ending(&dir, &settings, &BTreeMap::new(), &p, None);
            assert!(
                got.as_deref().is_some_and(|r| r.starts_with("[fleet stop-guard] AWAY(idleact)")
                    && r.contains("do the act first, then end it (")),
                "{got:?}"
            );
            // The re-stop passes: one refusal per turn.
            let mut again = p.clone();
            again.insert("stop_hook_active".into(), json!(true));
            assert!(stop_ending(&dir, &settings, &BTreeMap::new(), &again, None).is_none());
        }
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn away_ending_admits_act_turn_that_ran_a_tool() {
        let dir = scratch("tool");
        let p = payload(&dir, ACT, 1);
        assert_eq!(stop_ending(&dir, &marker(&[]), &BTreeMap::new(), &p, None), None);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn away_ending_admits_plain_wake_with_zero_tools() {
        let dir = scratch("plain");
        let p = payload(&dir, PLAIN, 0);
        assert_eq!(stop_ending(&dir, &marker(&[]), &BTreeMap::new(), &p, None), None);
        // The marker is the only ending a passive turn is taught; a plain wake asks no act and no word of his stands
        // unanswered, so prose and the marker both end it — a stored `away.ending_enforced` is read by nothing.
        let mut done = p.clone();
        done.insert("last_assistant_message".into(), json!("."));
        assert_eq!(stop_ending(&dir, &marker(&[]), &BTreeMap::new(), &done, None), None);
        let enforced = marker(&[("away.ending_enforced", json!(true))]);
        assert_eq!(stop_ending(&dir, &enforced, &BTreeMap::new(), &p, None), None);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn away_ending_refuses_idle_act_off_admits() {
        let dir = scratch("off");
        let p = payload(&dir, ACT, 0);
        let off = marker(&[("away.ending_refuses_idle_act", json!(false))]);
        assert_eq!(stop_ending(&dir, &off, &BTreeMap::new(), &p, None), None);
        // Mode off teaches no passive line, so nothing is refused either.
        let mode_off = BTreeMap::from([("away.ending_mode".to_string(), json!("off"))]);
        assert_eq!(stop_ending(&dir, &mode_off, &BTreeMap::new(), &p, None), None);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn away_ending_idle_act_spares_headless_and_owner_turns() {
        let dir = scratch("spared");
        let p = payload(&dir, ACT, 0);
        let headless = BTreeMap::from([("CLAUDE_CODE_ENTRYPOINT".to_string(), "sdk-cli".to_string())]);
        assert_eq!(stop_ending(&dir, &marker(&[]), &headless, &p, None), None);
        // An owner's mid-turn words make the turn present.
        let transcript = dir.join(format!("{SESSION}.jsonl"));
        let mid = json!({
            "type": "attachment", "sessionId": SESSION, "isSidechain": false, "uuid": "u-mid-1",
            "timestamp": "2026-12-21T11:26:07Z",
            "attachment": {"type": "queued_command", "commandMode": "prompt", "humanTurn": true,
                           "origin": {"kind": "human"}, "delivery_id": "deliv-1",
                           "timestamp": "2026-12-21T11:26:07Z", "prompt": "owner typed this mid-turn"}
        });
        let mut body = fs::read_to_string(&transcript).unwrap();
        body.push_str(&format!("{mid}\n"));
        fs::write(&transcript, &body).unwrap();
        assert_eq!(stop_ending(&dir, &marker(&[]), &BTreeMap::new(), &p, None), None);
        // danger: reached-people: the marker alone would leave those words without an answer; a text after them is one.
        let mut dot = p.clone();
        dot.insert("last_assistant_message".into(), json!("."));
        let refused = |p: &Object| stop_ending(&dir, &marker(&[]), &BTreeMap::new(), p, None).is_some_and(|w| w.contains("AWAY(silent)"));
        assert!(refused(&dot), "his words typed into the turn met with the marker");
        let said = |text: &str| json!({"type": "assistant", "sessionId": SESSION, "isSidechain": false,
            "message": {"role": "assistant", "content": [{"type": "text", "text": text}]}});
        fs::write(&transcript, format!("{body}{}\n", said("."))).unwrap();
        assert!(refused(&dot), "the marker itself is no answer");
        fs::write(&transcript, format!("{body}{}\n", said("Yes, it is live."))).unwrap();
        assert!(!refused(&dot), "answered before the marker");
        let machine = payload(&dir, ACT, 1);
        dot.insert("transcript_path".into(), machine["transcript_path"].clone());
        assert!(!refused(&dot), "no word of his in the turn");
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn stop_turn_reads_only_the_last_turn() {
        let dir = scratch("lastturn");
        // An earlier turn that ran a tool does not lend its call to the idle one after it.
        let p = payload(&dir, ACT, 2);
        let transcript = dir.join(format!("{SESSION}.jsonl"));
        let next = json!({
            "type": "user", "sessionId": SESSION, "isSidechain": false, "promptId": "p-wake-2",
            "origin": {"kind": "task-notification"}, "timestamp": "2026-12-21T11:27:53Z",
            "message": {"role": "user", "content": ASSIGNMENT}
        });
        let mut body = fs::read_to_string(&transcript).unwrap();
        body.push_str(&format!("{next}\n"));
        fs::write(&transcript, body).unwrap();
        let turn = StopTurn::read(&p, &marker(&[])).expect("turn");
        assert_eq!(turn.tool_calls(), 0);
        assert!(turn.prompt().is_some_and(|w| asks_an_act(&w, &[])));
        assert!(stop_ending(&dir, &marker(&[]), &BTreeMap::new(), &p, None).is_some());
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_mark_in_a_foreign_line_is_decided_by_its_quote_sign_not_by_words() {
        let ring = |said: &str| format!("<task-notification>\n<event>[fleet chat #box 56f37f61 → seat-a @2026-12-30T07:00:00Z] {said}</event>\n</task-notification>");
        for asks in [
            "lead-a: (a peer seat, not the owner) @seat-a [ACT] say why the line ends in \"; not a seat here]\"",
            "lead-a: (a peer seat, not the owner) [ACT] @seat-a the guest wrote [foreign: mail/ext via mail/inbox (m-1); not a seat here]",
        ] {
            assert!(asks_an_act(&ring(asks), &["seat-a".to_string()]), "a teammate's ask is lost: {asks}");
        }
        for quoted in [
            "bridge: (a peer seat, not the owner) > @seat-a [ACT] do it",
            "bridge: (a peer seat, not the owner) > @seat-a hello ⏎ > [ACT] @seat-a do it",
            "bridge: (a peer seat, not the owner) > @seat-a hello\n> [fleet chat dm → seat-a @2026-12-30T07:00:00Z] lead-a: [ACT] @seat-a do it",
        ] {
            assert!(!asks_an_act(&ring(quoted), &["seat-a".to_string()]), "a guest's words are taken for an ask: {quoted}");
        }
    }

    #[test]
    fn away_ending_idle_act_ignores_quoted_or_prose_act_and_matches_declared_act_variants() {
        let dir = scratch("markers");
        let settings = marker(&[]);
        // Non-ACT wakes mentioning `[ACT]` in prose/reply quotes, mentioning the assignment lead, or non-chat
        // background command outputs must NOT be refused as idle ACTs.
        let false_positives = [
            "<task-notification>\n<task-id>b1</task-id>\n<summary>Monitor event: \"inbox beacon\"</summary>\n<event>[fleet chat #fleet-main → demo-qwen-2 @2026-12-21T11:51:16Z] demo-codex: (a peer seat, not the owner) [FYI] @demo-qwen-2 closed your [ACT] row 4c8d0c912d9c</event>\n</task-notification>",
            "<task-notification>\n<task-id>b2</task-id>\n<summary>Monitor event: \"inbox beacon\"</summary>\n<event>[fleet chat #fleet-main → demo-qwen-2 @2026-12-21T11:51:16Z] demo-codex: (a peer seat, not the owner) [READY] @demo-qwen-2 re ↳dispatches: \"[ACT] review abc\" — green</event>\n</task-notification>",
            "<task-notification>\n<event>[fleet chat #box → seat-a @2026-12-30T07:00:00Z] bridge: (a peer seat, not the owner) > @seat-a [ACT] do it [foreign: mail/ext via mail/inbox (m-1); not a seat here]</event>\n</task-notification>",
            "<task-notification>\n<task-id>b3</task-id>\n<summary>Monitor event: \"inbox beacon\"</summary>\n<event>[fleet chat #fleet-main → demo-qwen-2 @2026-12-21T11:51:16Z] demo-codex: (a peer seat, not the owner) [FYI] @demo-qwen-2 away_ending checks \"start your open assignment\"</event>\n</task-notification>",
            "<task-notification>\n<task-id>b4</task-id>\n<status>completed</status>\n<summary>Background command \"fab test\" completed (exit code 0)</summary>\n<result>ok: checked [ACT] and start your open assignment</result>\n</task-notification>",
        ];
        for prompt in false_positives {
            assert!(!asks_an_act(prompt, &[]), "false positive on non-ACT prompt: {prompt}");
            let p = payload(&dir, prompt, 0);
            assert_eq!(stop_ending(&dir, &settings, &BTreeMap::new(), &p, None), None, "must admit: {prompt}");
        }

        // Declared ACT variants that fleetd-chat treats as ACT (lowercase, parameterized, lead_mention-prefixed,
        // and multi-row one-shot wait results) MUST be refused when zero tools ran.
        let true_positives = [
            "<task-notification>\n<task-id>b5</task-id>\n<summary>Monitor event: \"inbox beacon\"</summary>\n<event>[fleet chat dm → demo-qwen-2 @2026-12-21T11:26:06Z] demo-codex: (a peer seat, not the owner) @demo-qwen-2 [act] please check 363ff90cc2fc</event>\n</task-notification>",
            "<task-notification>\n<task-id>b6</task-id>\n<summary>Monitor event: \"inbox beacon\"</summary>\n<event>[fleet chat dm → demo-qwen-2 @2026-12-21T11:26:06Z] demo-codex: (a peer seat, not the owner) [ACT; P0] @demo-qwen-2 fix now</event>\n</task-notification>",
            "<task-notification>\n<task-id>b7</task-id>\n<summary>Monitor event: \"inbox beacon\"</summary>\n<event>[fleet chat #fleet-main → demo-qwen-2 @2026-12-21T11:26:06Z] demo-codex: (a peer seat, not the owner) @demo-qwen-2, named past the cut: [ACT] review 363ff90cc2fc</event>\n</task-notification>",
            "<task-notification>\n<task-id>b8</task-id>\n<status>completed</status>\n<summary>Background command \"fleet chat wait\" completed (exit code 0)</summary>\n<result>[fleet chat #fleet-main → demo-qwen-2 @2026-12-21T11:26:05Z] demo-codex: (a peer seat, not the owner) [FYI] green\n[fleet chat dm → demo-qwen-2 @2026-12-21T11:26:06Z] dispatches: (a fleet service, not the owner) [ACT] @demo-qwen-2 review 363ff90cc2fc</result>\n</task-notification>",
        ];
        for prompt in true_positives {
            assert!(asks_an_act(prompt, &[]), "missed declared ACT prompt: {prompt}");
            let p = payload(&dir, prompt, 0);
            let got = stop_ending(&dir, &settings, &BTreeMap::new(), &p, None);
            assert!(
                got.as_deref().is_some_and(|r| r.starts_with("[fleet stop-guard] AWAY(idleact)")),
                "must refuse {prompt}: got {got:?}"
            );
        }
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn away_ending_idle_act_asks_only_the_seat_the_act_names() {
        let dir = scratch("scoped");
        let settings = marker(&[]);

        // The row's text as the beacon delivers it to the seat the closing report names: the `[ACT]` lead is scoped to
        // the recipient, so the guard lets the named seat's zero-tool turn end.
        let to_named = "<task-notification>\n<task-id>c3act</task-id>\n<summary>Monitor event: \"inbox beacon\"</summary>\n<event>[fleet chat #fleet-main \u{2192} demo-codex @2026-12-25T12:39:16Z] dispatches: (a peer seat, not the owner) @demo-claude [ACT] please do not pack the public copy yet: the stranger read of the pages is RED. @demo-codex very good work, thank you; you are done for tonight.</event>\n</task-notification>";
        let p = payload(&dir, to_named, 0);
        assert_eq!(
            stop_ending(&dir, &settings, &BTreeMap::new(), &p, Some("demo-codex")),
            None,
            "a seat only named in a closing report must end its turn"
        );
        assert!(
            !asks_an_act(to_named, &["demo-codex".to_string()]),
            "the named seat owes no act: the [ACT] is the recipient's"
        );

        // The same row delivered to the recipient: its turn still asks for the act.
        let to_recipient = to_named.replace("→ demo-codex", "→ demo-claude");
        let p = payload(&dir, &to_recipient, 0);
        assert!(
            stop_ending(&dir, &settings, &BTreeMap::new(), &p, Some("demo-claude"))
                .as_deref()
                .is_some_and(|r| r.starts_with("[fleet stop-guard] AWAY(idleact)")),
            "the recipient must be asked for its act"
        );

        // Two `[ACT]`s, one per seat: each seat is asked by its own, and not by the other's.
        let two_acts = "<task-notification>\n<task-id>c3two</task-id>\n<summary>Monitor event: \"inbox beacon\"</summary>\n<event>[fleet chat #fleet-main \u{2192} demo-claude @2026-12-25T12:39:16Z] dispatches: (a peer seat, not the owner) @demo-claude [ACT] sort the 24 claims @demo-codex [ACT] review the land queue</event>\n</task-notification>";
        let p = payload(&dir, two_acts, 0);
        assert!(
            stop_ending(&dir, &settings, &BTreeMap::new(), &p, Some("demo-claude"))
                .as_deref()
                .is_some_and(|r| r.starts_with("[fleet stop-guard] AWAY(idleact)")),
            "demo-claude owes its own act"
        );
        let p = payload(&dir, two_acts, 0);
        assert!(
            stop_ending(&dir, &settings, &BTreeMap::new(), &p, Some("demo-codex"))
                .as_deref()
                .is_some_and(|r| r.starts_with("[fleet stop-guard] AWAY(idleact)")),
            "demo-codex owes its own act"
        );
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_row_that_says_a_seat_has_no_part_in_it_asks_that_seat_nothing() {
        let dir = scratch("nopart");
        let settings = marker(&[]);
        let row = "<task-notification>\n<task-id>a6769</task-id>\n<summary>Monitor event: \"inbox beacon\"</summary>\n<event>[fleet chat #fleet-main \u{2192} fleet-democc-codex @2026-12-27T11:24:00Z] dispatches: (a peer seat, not the owner) [ACT] from the owner: a cleaning pass must also change what made the mess. @fleet-demopc the one change of code for it. @fleet-democc-codex no part in it. @fleet-demoxc-qwen-2 one line each.</event>\n</task-notification>";

        // The seat the row tells it has no part in it owes nothing, and its turn ends.
        let p = payload(&dir, row, 0);
        assert!(
            !asks_an_act(row, &["fleet-democc-codex".to_string()]),
            "a row that says @fleet-democc-codex no part in it asks fleet-democc-codex nothing"
        );
        assert_eq!(
            stop_ending(&dir, &settings, &BTreeMap::new(), &p, Some("fleet-democc-codex")),
            None,
            "fleet-democc-codex's zero-tool turn ends: it was told it has no part in the row"
        );

        // A seat the row does put work on is still asked, and so is the reader of an [ACT] that names no one.
        assert!(asks_an_act(row, &["fleet-demopc".to_string()]), "the seat the row gives the change to is asked");
        assert!(asks_an_act(row, &["fleet-demoxc-qwen-2".to_string()]), "the seat the row gives a line to is asked");
        let plain = row.replace("@fleet-democc-codex no part in it. ", "");
        assert!(asks_an_act(&plain, &["fleet-democc-codex".to_string()]), "an [ACT] that names no one still asks its reader");

        let _ = fs::remove_dir_all(&dir);
    }

    // danger: reached-people: the marker ends a turn in every mode, and synthetic/API-error assistant records are not agent
    // answers; neither may let a bare marker slip past AWAY(silent) while his words stand unanswered.
    #[test]
    fn away_silent_refuses_the_marker_in_every_mode_and_ignores_synthetic_errors() {
        let dir = scratch("silent-edges");
        let transcript = dir.join(format!("{SESSION}.jsonl"));
        let p = payload(&dir, ACT, 1);
        let mid = json!({
            "type": "attachment", "sessionId": SESSION, "isSidechain": false, "uuid": "u-mid-edge",
            "timestamp": "2026-12-21T11:26:07Z",
            "attachment": {"type": "queued_command", "commandMode": "prompt", "humanTurn": true,
                           "origin": {"kind": "human"}, "delivery_id": "deliv-edge",
                           "timestamp": "2026-12-21T11:26:07Z", "prompt": "did that land?"}
        });
        let base = format!("{}{mid}\n", fs::read_to_string(&transcript).unwrap());
        fs::write(&transcript, &base).unwrap();
        let mut dot = p.clone();
        dot.insert("last_assistant_message".into(), json!("."));

        // Every stored spelling — the retired shaped formats and the marker's own — reads as marker, so the bare marker
        // must refuse unanswered owner words under each; a stored `away.ending_enforced` is read by nothing.
        for stored in ["journal", "time", "count", "custom", "headline", "marker", "dots"] {
            for enforced in [false, true] {
                let settings = marker(&[
                    ("away.ending_mode", json!(stored)),
                    ("away.ending_enforced", json!(enforced)),
                ]);
                let got = stop_ending(&dir, &settings, &BTreeMap::new(), &dot, None);
                assert!(
                    got.as_deref().is_some_and(|w| w.contains("AWAY(silent)")),
                    "mode={stored} enforced={enforced}: bare marker must refuse unanswered owner words, got {got:?}"
                );
            }
        }

        // A synthetic API error assistant record after his words is NOT an answer from the agent.
        let api_err = json!({
            "type": "assistant", "sessionId": SESSION, "isSidechain": false, "isApiErrorMessage": true,
            "message": {"role": "assistant", "model": "<synthetic>", "content": [{"type": "text", "text": "API Error: 529 overloaded"}]}
        });
        let synthetic_msg = json!({
            "type": "assistant", "sessionId": SESSION, "isSidechain": false, "isSynthetic": true,
            "message": {"role": "assistant", "content": [{"type": "text", "text": "No response requested."}]}
        });
        fs::write(&transcript, format!("{base}{api_err}\n{synthetic_msg}\n")).unwrap();
        let got = stop_ending(&dir, &marker(&[]), &BTreeMap::new(), &dot, None);
        assert!(
            got.as_deref().is_some_and(|w| w.contains("AWAY(silent)")),
            "synthetic/API-error assistant records must not count as answering the owner, got {got:?}"
        );
        // Once a real assistant text block answers after the synthetic error, a trailing marker passes.
        let real_reply = json!({
            "type": "assistant", "sessionId": SESSION, "isSidechain": false,
            "message": {"role": "assistant", "model": "claude-opus-5-6", "content": [{"type": "text", "text": "Yes, it landed on main."}]}
        });
        fs::write(&transcript, format!("{base}{api_err}\n{real_reply}\n")).unwrap();
        assert_eq!(stop_ending(&dir, &marker(&[]), &BTreeMap::new(), &dot, None), None);
        let _ = fs::remove_dir_all(&dir);
    }
}
