//! The task events named in `meld.auto_open_triggers` (of `claim`, `handoff`, `update`; a handoff is
//! left out by default, as it is not work beginning) carry `meld_pending` in the committed row via
//! [`prepare`]. After the task mutation commits and all ledger/custody locks have been released, [`after_native`] or [`after_legacy`] reconciles the deterministic room:
//! 1. Acquires `<root>/auto-meld-locks/<room>.lock`.
//! 2. Reads existing rows in `<room>`; if `AUTO_TASK <rid>` is absent, prepares the blind
//!    converge invite through `fleetd_chat::meld::invite_converge_blind` and posts each
//!    prepared row as a signed keyed machine row (`from = "auto-meld"`).
//! 3. When no `"PRIOR ASKS"` row is present and `sessions.cv_exe` is available,
//!    runs `cv --frozen search` / `cv --frozen show --kind prompt --json`, bounded by
//!    its per-call timeout and total budget,
//!    and posts the cited block as a keyed machine row (`key = "auto-meld/<rid>/prior-asks-v1"`).
//! 4. Releases the room lock, then links `meld:<room>` onto the task row via CAS and clears
//!    `meld_pending`.
//! 5. Any failure is best-effort: it never rolls back the committed task mutation or writes
//!    a phantom `meld:<room>` ref, and pages `[AUTO-MELD FAILURE]` via keyed DM to the actor
//!    and `meld.auto_open_alert_seat` (when configured).

use crate::clock::now;
use crate::legacy;
use crate::record::{s, Expect, Row};
use crate::settings::Settings;
use crate::verbs::{self, REFS_MAX};
use crate::Tasks;
use fleetd_infra::crypto::sha256_hex;
use fleetd_infra::fs::LockGuard;
use serde_json::{json, Map, Value};
use std::collections::BTreeSet;
use std::path::Path;
use std::process::Command;
use std::time::{Duration, Instant};

/// Machine sender for auto-opened meld rooms (`SenderClass::Verify` in `fleetd-chat`).
pub const SENDER: &str = "auto-meld";
/// Machine sender for failure/duplicate alert DMs (`SenderClass::Status`).
const NOTICE_SENDER: &str = "goal-steps";
/// Durable pending-intent key carried on an eligible committed task row until confirmed.
pub const PENDING: &str = "meld_pending";
/// Per-row ref opting out of auto-opened melds.
pub const OPT_OUT: &str = "meld:off";
/// The history note of a `meld_pending` cleared without a room.
const NO_MELD: &str = "no meld: only one seat to invite";
const PRIOR_KEY: &str = "prior-asks-v1";
const PRIORITIES: [&str; 2] = ["P0", "P1"];
/// The trigger whose acting seat is handing the row away, so its meld does not invite that seat.
const HANDOFF: &str = "handoff";
const CV_MAX_BYTES: usize = 8 * 1024 * 1024;
/// Search hit pool requested from `cv --frozen search --batch --json` (index-only).
/// Larger than [`CV_MAX_SHOW_SESSIONS`] so oversized or sub-agent hits can be skipped while still
/// finding up to [`CV_QUOTES`] matching owner prompts in modest sessions.
const CV_MAX_SESSIONS: usize = 25;
/// Hard ceiling on `cv show` child spawns per `PRIOR ASKS` call.
const CV_MAX_SHOW_SESSIONS: usize = 10;
/// Cumulative byte budget (transcript size + per-spawn overhead) across all `cv show` calls in one
/// `PRIOR ASKS` invocation, keeping total per-call I/O well below 100 MiB.
const CV_SHOW_BYTE_BUDGET: u64 = 32 * 1024 * 1024;
/// Maximum single session transcript size `PRIOR ASKS` will ask `cv show` to stream.
const CV_MAX_SINGLE_SESSION_BYTES: u64 = 16 * 1024 * 1024;
/// Per-spawn I/O overhead charged for each `cv show` child (binary startup + catalog open).
const CV_SHOW_SPAWN_OVERHEAD: u64 = 2 * 1024 * 1024;
/// Assumed transcript size when a search hit provides neither `size_bytes` nor a readable `path`.
const CV_UNKNOWN_SESSION_BYTES: u64 = 8 * 1024 * 1024;
const CV_QUOTES: usize = 3;

const STOP_WORDS: &[&str] = &[
    "this", "that", "with", "from", "into", "when", "then", "than", "have", "has", "been",
    "will", "would", "should", "could", "must", "task", "fleet", "work", "row", "rows", "build",
    "real", "path", "high", "priority", "open", "auto", "meld", "melds", "a", "an", "and",
    "or", "the", "to", "of", "for", "by", "default", "use",
];

pub fn room_name(rid: &str) -> String {
    let hex = sha256_hex(rid.as_bytes());
    let number = u64::from_str_radix(&hex[..15], 16).unwrap_or(0) % 1_000_000_000_000;
    let tail: String = rid.replace('/', "-").chars().take(48).collect();
    format!("meld-{number:012}-{tail}")
}

/// First confirmed `meld:<room>` ref on `row`, ignoring `meld:off` and `meld:pending`.
pub fn existing(row: &Row) -> Option<String> {
    row.get("refs")?
        .as_array()?
        .iter()
        .filter_map(Value::as_str)
        .find(|r| r.starts_with("meld:") && *r != OPT_OUT && *r != "meld:pending")
        .map(|r| r["meld:".len()..].to_owned())
}

fn has_opt_out(row: &Row) -> bool {
    row.get("refs")
        .and_then(Value::as_array)
        .is_some_and(|refs| refs.iter().any(|r| r.as_str() == Some(OPT_OUT)))
}

fn is_fleet_project(project: &str, st: &Settings) -> bool {
    project == crate::update::OWN_PROJECT
        || (project.starts_with("fleet-") && st.ledger_seat_projects.iter().any(|p| p == project))
}

pub fn eligible(row: &Row, st: &Settings) -> bool {
    if !st.auto_meld.enabled || crate::record::closed(row) || existing(row).is_some() || has_opt_out(row)
        // A row somebody stood down waits on purpose: no work begins on it.
        || crate::actuator::stood_down(row, now(), 0.0).is_some()
    {
        return false;
    }
    PRIORITIES.contains(&s(row, "priority"))
        && verbs::tagged_project(row).is_some_and(|p| is_fleet_project(p, st))
}

/// Canonical topic line carrying the unambiguous `AUTO_TASK <id>` replay token.
pub fn topic(row: &Row) -> String {
    let id = s(row, "id");
    let title = match s(row, "title") {
        "" => "(untitled)",
        t => t,
    };
    let next = match s(row, "next") {
        "" => match s(row, "act") {
            "" => "(no next act)",
            a => a,
        },
        n => n,
    };
    format!("{id}: {title} — {next} AUTO_TASK {id}")
}

/// Whether `row`'s latest mutation is a clock-only (`--due` / `--recheck`) update.
fn is_clock_only_update(row: &Row, event: &str) -> bool {
    event == "update" && s(row, "note").starts_with("clock move:")
}

pub fn prepare(row: &mut Row, event: &str, actor: &str, st: &Settings) {
    if !is_trigger(event, st)
        || is_clock_only_update(row, event)
        || existing(row).is_some()
        || !eligible(row, st)
    {
        return;
    }
    // A mark that names one seat only is dropped first, so this event's seat is counted, not the old one's.
    if lone(row, actor, event, st) {
        row.remove(PENDING);
    }
    let id = s(row, "id").to_owned();
    let already = row
        .get(PENDING)
        .and_then(Value::as_object)
        .is_some_and(|p| p.get("row").and_then(Value::as_str) == Some(id.as_str()));
    if !already {
        let t = topic(row);
        row.insert(
            PENDING.into(),
            json!({
                "row": id,
                "topic": t,
                "actor": actor,
                "trigger": event,
            }),
        );
    }
    if lone(row, actor, event, st) {
        row.remove(PENDING);
    }
}

/// Whether `event` is one of `meld.auto_open_triggers`.
fn is_trigger(event: &str, st: &Settings) -> bool {
    st.auto_meld.triggers.iter().any(|t| t.trim() == event)
}

fn chat_store(t: &Tasks, _st: &Settings) -> fleetd_chat::ChatStore {
    t.chat_store()
}

/// The configured peers, then the seat whose event opened the meld, then the row owner. A handoff's acting seat is
/// handing the row away and has nothing to add, so the meld a handoff opens invites the new owner without it; when a
/// handoff's pending meld is reconciled by a later claim or update, that event's seat is invited instead.
fn peers_for(row: &Row, actor: &str, event: &str, st: &Settings) -> Vec<String> {
    let mut peers: Vec<String> = st
        .auto_meld
        .peers
        .iter()
        .map(|p| p.trim().to_owned())
        .filter(|p| !p.is_empty() && p != SENDER)
        .collect();
    let pending = row.get(PENDING);
    let pending_actor = pending
        .and_then(|p| p.get("actor"))
        .and_then(Value::as_str)
        .filter(|a| !a.is_empty())
        .unwrap_or(actor);
    let trigger = pending
        .and_then(|p| p.get("trigger"))
        .and_then(Value::as_str)
        .filter(|t| !t.is_empty())
        .unwrap_or(event);
    let starter = if trigger != HANDOFF {
        Some(pending_actor)
    } else if event != HANDOFF {
        Some(actor)
    } else {
        None
    };
    let owner = s(row, "owner");
    for seat in starter.into_iter().chain([owner]) {
        let seat = seat.trim();
        if !seat.is_empty()
            && seat != SENDER
            && !seat.eq_ignore_ascii_case("unowned")
            && !peers.iter().any(|p| p == seat)
        {
            peers.push(seat.to_owned());
        }
    }
    peers
}

/// Whether fewer than two different seats would be invited: then no meld is opened.
fn lone(row: &Row, actor: &str, event: &str, st: &Settings) -> bool {
    peers_for(row, actor, event, st).iter().collect::<BTreeSet<_>>().len() < 2
}

fn page_seats(store: &fleetd_chat::ChatStore, st: &Settings, rid: &str, actor: &str, kind: &str, text: &str) {
    let mut targets: Vec<String> = Vec::new();
    let actor = actor.trim();
    if !actor.is_empty() && actor != SENDER {
        targets.push(actor.to_owned());
    }
    let alert = fleetd_seats::realms::keeper_of(store.settings_root(), None, &[SENDER, fleetd_seats::here!()])
        .unwrap_or_else(|| st.auto_meld.alert_seat.trim().to_owned());
    if !alert.is_empty() && !targets.contains(&alert) {
        targets.push(alert);
    }
    if targets.is_empty() {
        return;
    }
    let body = format!("[AUTO-MELD {kind}] {text}");
    let key = format!("auto-meld/{rid}/notice");
    let seed = fleetd_chat::agreement::load_machine_seed(store).ok().flatten();
    for seat in targets {
        let raw = fleetd_chat::store::dm_room(&seat);
        let dm = store.resolve_dm_target(&raw).unwrap_or(raw);
        let addressed = fleetd_chat::store::address_dm_text(&seat, &body);
        let _ = fleetd_chat::post::machine_row(store, &dm, NOTICE_SENDER, &addressed, seed.as_ref(), Some(&key));
    }
}

fn row_text(row: &Map<String, Value>) -> &str {
    row.get("text").and_then(Value::as_str).unwrap_or("")
}

fn find_meld_epoch(text: &str) -> Option<&str> {
    let mut rest = text;
    while let Some(pos) = rest.find("[MELD e:") {
        let after = &rest[pos + "[MELD e:".len()..];
        let digits = after.bytes().take_while(|b| b.is_ascii_digit()).count();
        if digits > 0 && after[digits..].starts_with(']') {
            return Some(&after[..digits]);
        }
        rest = after;
    }
    None
}

fn extract_words(title: &str) -> Vec<String> {
    let lower = title.to_lowercase();
    let bytes = lower.as_bytes();
    let mut words = Vec::new();
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i].is_ascii_lowercase() || bytes[i].is_ascii_digit() {
            let start = i;
            i += 1;
            while i < bytes.len()
                && (bytes[i].is_ascii_lowercase() || bytes[i].is_ascii_digit() || bytes[i] == b'-')
            {
                i += 1;
            }
            if i - start >= 2 {
                words.push(lower[start..i].to_owned());
            }
        } else {
            i += 1;
        }
    }
    words
}

fn phrases(row: &Row) -> Vec<String> {
    let words = extract_words(s(row, "title"));
    let pairs: Vec<String> = words
        .windows(2)
        .filter(|w| !STOP_WORDS.contains(&w[0].as_str()) || !STOP_WORDS.contains(&w[1].as_str()))
        .map(|w| format!("{} {}", w[0], w[1]))
        .take(6)
        .collect();
    if !pairs.is_empty() {
        return pairs;
    }
    let significant: Vec<&str> = words
        .iter()
        .map(String::as_str)
        .filter(|w| !STOP_WORDS.contains(w))
        .take(6)
        .collect();
    if significant.is_empty() {
        Vec::new()
    } else {
        vec![significant.join(" ")]
    }
}

fn is_word_byte(b: u8) -> bool {
    b.is_ascii_alphanumeric() || b == b'_'
}

fn is_delegated(text: &str) -> bool {
    let trimmed = text.trim_start();
    let bytes = trimmed.as_bytes();
    let mut pos = if trimmed.starts_with("owner") && (bytes.len() == 5 || !is_word_byte(bytes[5])) {
        5
    } else if bytes.len() >= 2 && bytes[0].is_ascii_uppercase() && bytes[1].is_ascii_lowercase() {
        let mut p = 2;
        while p < bytes.len() && bytes[p].is_ascii_lowercase() {
            p += 1;
        }
        p
    } else {
        return false;
    };

    let after_name = &trimmed[pos..];
    let ws_len = after_name.len() - after_name.trim_start().len();
    if ws_len > 0 && after_name[ws_len..].starts_with("ask") {
        let after_ask = &after_name[ws_len + 3..];
        if let Some(first) = after_ask.chars().next() {
            if first == ',' || first == ':' || first.is_whitespace() {
                pos += ws_len + 3;
            }
        }
    }

    let rest = &trimmed[pos..];
    let Some(sep) = rest.chars().next() else {
        return false;
    };
    if sep != ',' && sep != ':' && !sep.is_whitespace() {
        return false;
    }
    let after_sep = &rest[sep.len_utf8()..];
    let line = after_sep.split('\n').next().unwrap_or(after_sep);
    let chars: Vec<(usize, char)> = line.char_indices().collect();
    let max_start = chars.len().min(31);
    for &(byte_off, _) in &chars[..max_start] {
        let tail = &line[byte_off..];
        if !tail.starts_with("verbatim") {
            continue;
        }
        let prev_ok = byte_off == 0 || !is_word_byte(line.as_bytes()[byte_off - 1]);
        let end_off = byte_off + "verbatim".len();
        let next_ok = end_off == line.len() || !is_word_byte(line.as_bytes()[end_off]);
        if prev_ok && next_ok {
            return true;
        }
    }
    false
}

fn cv_slice(deadline: Instant, per_call: Duration) -> Option<Duration> {
    let left = deadline.checked_duration_since(Instant::now())?;
    if left < Duration::from_millis(250) {
        return None;
    }
    Some(left.min(per_call))
}

/// Bounded `cv` child execution: `input` written to stdin and closed (stdin closed when none), stderr dropped,
/// stdout capped at [`CV_MAX_BYTES`], killed when `timeout` expires.
fn run_cv_cmd(argv: &[String], input: Option<&str>, timeout: Duration) -> Result<(i32, String), String> {
    let Some((prog, rest)) = argv.split_first() else {
        return Err("cv argv is empty".into());
    };
    let result = fleetd_infra::child::capped(
        Command::new(prog).args(rest),
        input.map(str::as_bytes),
        timeout,
        CV_MAX_BYTES + 1,
    )
    .map_err(|e| format!("{prog} execution failed: {e}"))?;
    let status = result.status.ok_or_else(|| format!("cv timed out after {:.1}s", timeout.as_secs_f64()))?;
    if result.out.len() > CV_MAX_BYTES {
        return Err(format!("cv answer unreadable or over {CV_MAX_BYTES} bytes"));
    }
    let text = String::from_utf8(result.out).map_err(|_| "cv answer is not UTF-8".to_owned())?;
    Ok((status.code().unwrap_or(1), text))
}

/// Best known on-disk transcript size for a `cv search --json` hit: takes the larger of the
/// hit's `size_bytes` field and a fresh `stat` of `path` (0 read bytes) so a session that grew
/// after indexing is still caught before `cv show` streams it.
fn hit_transcript_bytes(hit: &Value) -> Option<u64> {
    let json_size = hit.get("size_bytes").and_then(Value::as_u64);
    let disk_size = hit
        .get("path")
        .and_then(Value::as_str)
        .filter(|p| !p.is_empty())
        .and_then(|p| std::fs::metadata(p).ok())
        .map(|m| m.len());
    match (json_size, disk_size) {
        (Some(a), Some(b)) => Some(a.max(b)),
        (Some(a), None) => Some(a),
        (None, Some(b)) => Some(b),
        (None, None) => None,
    }
}

pub fn collect_prior_asks_with<F>(
    row: &Row,
    cv_exe: &str,
    run: &mut F,
    timeout: Duration,
    budget: Duration,
    max_sessions: usize,
    quotes: usize,
) -> Result<String, String>
where
    F: FnMut(&[String], Option<&str>, Duration) -> Result<(i32, String), String>,
{
    let deadline = Instant::now() + budget;
    let phrase_list = phrases(row);
    let query = if !phrase_list.is_empty() {
        phrase_list
            .iter()
            .map(|p| format!("\"{p}\""))
            .collect::<Vec<_>>()
            .join(" OR ")
    } else {
        match s(row, "title") {
            "" => s(row, "id").to_owned(),
            t => t.to_owned(),
        }
    };
    // `--batch` answers from one pinned index snapshot with no discovery: measured on the hub, the same query's 533
    // matches came back in 0.06 s this way and in 15.5 s as a one-shot `--frozen search`, which re-plans every session
    // first (setup 15.3 s of it) and so ran past the 15 s prior-asks timeout.
    let search_argv = vec![
        cv_exe.to_owned(),
        "--frozen".into(),
        "search".into(),
        "--batch".into(),
        "--json".into(),
        "--limit".into(),
        max_sessions.to_string(),
    ];
    let request = format!("{}\n", Value::String(query.clone()));
    let slice = cv_slice(deadline, timeout).ok_or_else(|| "cv budget spent before search".to_owned())?;
    let (rc, out) = run(&search_argv, Some(&request), slice)?;
    let found: Value = if rc == 0 {
        let line: Value = serde_json::from_str(out.lines().next().unwrap_or(""))
            .map_err(|_| "cv search returned no JSON hits".to_owned())?;
        if let Some(error) = line.get("error") {
            return Err(format!("cv search answered an error: {error}"));
        }
        line.get("answer").cloned().unwrap_or(Value::Null)
    } else if rc == 2 {
        // A cv without `search --batch` (the 0.19.3 release) refuses the flag: ask it the one-shot way.
        let once = vec![
            cv_exe.to_owned(),
            "--frozen".into(),
            "search".into(),
            query.clone(),
            "--json".into(),
            "--limit".into(),
            max_sessions.to_string(),
        ];
        let slice = cv_slice(deadline, timeout).ok_or_else(|| "cv budget spent before search".to_owned())?;
        let (rc, out) = run(&once, None, slice)?;
        if rc != 0 {
            return Err(format!("cv search exited {rc}"));
        }
        serde_json::from_str(&out).map_err(|_| "cv search returned no JSON hits".to_owned())?
    } else {
        return Err(format!("cv search exited {rc}"));
    };
    let Some(found_obj) = found.as_object() else {
        return Err("cv search returned no JSON hits".to_owned());
    };
    let hits: &[Value] = match found_obj.get("hits") {
        Some(Value::Array(items)) => items.as_slice(),
        None | Some(Value::Null) => &[],
        _ => return Err("cv search returned no JSON hits".to_owned()),
    };
    let mut asks: Vec<(String, Option<i64>, Option<String>)> = Vec::new();
    let mut seen: BTreeSet<String> = BTreeSet::new();
    let mut bytes_spent: u64 = 0;
    let mut show_calls: usize = 0;
    let mut skipped_over_budget: usize = 0;
    for hit in hits {
        if quotes > 0 && asks.len() >= quotes {
            break;
        }
        if show_calls >= CV_MAX_SHOW_SESSIONS
            || bytes_spent.saturating_add(CV_SHOW_SPAWN_OVERHEAD) > CV_SHOW_BYTE_BUDGET
        {
            break;
        }
        let sid = hit.get("id").and_then(Value::as_str).unwrap_or("");
        let has_parent = hit.get("parent_id").is_some_and(|v| match v {
            Value::Null => false,
            Value::Bool(b) => *b,
            Value::String(s) => !s.is_empty(),
            _ => true,
        });
        if sid.is_empty() || has_parent {
            continue;
        }
        let transcript_bytes = hit_transcript_bytes(hit);
        if transcript_bytes.is_some_and(|n| n > CV_MAX_SINGLE_SESSION_BYTES) {
            skipped_over_budget += 1;
            continue;
        }
        let est_cost = transcript_bytes
            .unwrap_or(CV_UNKNOWN_SESSION_BYTES)
            .saturating_add(CV_SHOW_SPAWN_OVERHEAD);
        if bytes_spent.saturating_add(est_cost) > CV_SHOW_BYTE_BUDGET {
            skipped_over_budget += 1;
            continue;
        }
        let Some(slice) = cv_slice(deadline, timeout) else {
            break;
        };
        bytes_spent = bytes_spent.saturating_add(est_cost);
        show_calls += 1;
        let mut show_argv = vec![cv_exe.to_owned(), "--frozen".into(), "show".into()];
        if let Some(harness) = hit
            .get("harness")
            .and_then(Value::as_str)
            .filter(|h| !h.is_empty())
        {
            show_argv.push("--harness".into());
            show_argv.push(harness.to_owned());
        }
        show_argv.extend([
            sid.to_owned(),
            "--kind".into(),
            "prompt".into(),
            "--json".into(),
        ]);
        let Ok((show_rc, show_out)) = run(&show_argv, None, slice) else {
            continue;
        };
        if show_rc != 0 {
            continue;
        }
        let Ok(Value::Array(prompts)) = serde_json::from_str::<Value>(&show_out) else {
            continue;
        };
        for prompt in prompts {
            let text = prompt.get("text").and_then(Value::as_str).unwrap_or("");
            let low = text.to_lowercase();
            let low_trim = low.trim_start();
            let tagged = low_trim.starts_with("{ember}") || low_trim.starts_with("{e}");
            let generated = low_trim.starts_with("[fleet")
                || low_trim.starts_with("[folded")
                || low_trim.starts_with("[task-notification");
            let delegated = is_delegated(text);
            let phrase_miss = !phrase_list.is_empty() && !phrase_list.iter().any(|p| low.contains(p));
            if tagged || generated || delegated || phrase_miss {
                continue;
            }
            let key = text.split_whitespace().collect::<Vec<_>>().join(" ");
            if key.is_empty() || !seen.insert(key) {
                continue;
            }
            let index = prompt.get("index").and_then(Value::as_i64);
            let stamp = prompt
                .get("timestamp")
                .and_then(Value::as_str)
                .filter(|t| !t.is_empty())
                .map(str::to_owned);
            asks.push((sid.to_owned(), index, stamp));
        }
    }
    let refs: Vec<&str> = row
        .get("refs")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
        .filter(|r| r.starts_with("ask:") || r.starts_with("ask/"))
        .collect();
    let total_str = match found_obj.get("total") {
        Some(Value::Number(n)) => n.to_string(),
        Some(Value::String(s)) => s.clone(),
        _ => hits.len().to_string(),
    };
    let budget_note = if skipped_over_budget > 0 {
        format!("; {skipped_over_budget} over byte budget skipped")
    } else {
        String::new()
    };
    let head = format!(
        "PRIOR ASKS {} distinct matching owner prompt{} in {} searched cv session{} ({} matched; query {}{}{})",
        asks.len(),
        if asks.len() == 1 { "" } else { "s" },
        hits.len(),
        if hits.len() == 1 { "" } else { "s" },
        total_str,
        query,
        budget_note,
        if refs.is_empty() {
            String::new()
        } else {
            format!("; ROW REFS {}", refs.join(" "))
        }
    );
    let mut body = Vec::new();
    for (sid, index, stamp) in asks.iter().take(quotes) {
        let mut where_s = format!("cv show {sid}");
        if let Some(idx) = index {
            where_s.push_str(&format!(" --range {idx}.."));
        }
        body.push(format!(
            "{} — {where_s}",
            fleetd_store::grants::pacific(stamp.as_deref().unwrap_or(""))
        ));
    }
    if body.is_empty() {
        Ok(head)
    } else {
        Ok(format!("{head}\n\n{}", body.join("\n\n---\n\n")))
    }
}

fn reconcile_room(
    t: &Tasks,
    store: &fleetd_chat::ChatStore,
    st: &Settings,
    current: &Row,
    rid: &str,
    event: &str,
    actor: &str,
) -> Result<(), String> {
    let room = room_name(rid);
    let room = room.as_str();
    let locks_dir = t.root().join("auto-meld-locks");
    std::fs::create_dir_all(&locks_dir)
        .map_err(|e| format!("auto-meld-locks mkdir failed: {e}"))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(&locks_dir, std::fs::Permissions::from_mode(0o700));
    }
    let lock_path = locks_dir.join(format!("{room}.lock"));
    let room_lock = LockGuard::exclusive_until(
        &lock_path,
        Instant::now() + st.ledger.lock_wait,
        st.ledger.lock_poll,
    )
    .map_err(|e| fleetd_infra::fs::lock_refusal(&lock_path, &e, "auto-meld reconciliation lock unavailable: another pass holds it"))?;

    let mut rows = fleetd_chat::rows::read_checked_render(store, room).rows.clone();
    let token = format!("AUTO_TASK {rid}");
    let mut epochs: BTreeSet<String> = BTreeSet::new();
    for r in &rows {
        let text = row_text(r);
        if text.contains(&token) {
            if let Some(ep) = find_meld_epoch(text) {
                epochs.insert(ep.to_owned());
            }
        }
    }
    if epochs.len() > 1 {
        page_seats(
            store,
            st,
            rid,
            actor,
            "DUPLICATE",
            &format!("{rid} has {} seed epochs in {room}; refusing another", epochs.len()),
        );
    }

    let seed = fleetd_chat::machinekey::ensure(&store.global_dir)
        .map_err(|e| format!("machine key unavailable for auto-meld: {e}"))?;
    let peers = peers_for(current, actor, event, st);

    if !rows.iter().any(|r| row_text(r).contains(&token)) {
        let topic_str = current
            .get(PENDING)
            .and_then(|p| p.get("topic"))
            .and_then(Value::as_str)
            .filter(|t| !t.is_empty())
            .map(str::to_owned)
            .unwrap_or_else(|| topic(current));
        let chat_settings = fleetd_chat::settings::Settings::new(t.root());
        let fleetd_chat::meld::ConvergeInvite { room: invited_room, epoch, posts } =
            fleetd_chat::meld::invite_converge_blind(
                store,
                &chat_settings,
                &peers.join(","),
                &topic_str,
                SENDER,
                room,
            )?;
        let epoch_str = epoch
            .map(|e| e.to_string())
            .unwrap_or_else(|| "None".to_owned());
        for (i, prepared) in posts.iter().enumerate() {
            let target_room = prepared
                .get("room")
                .and_then(Value::as_str)
                .unwrap_or(&invited_room);
            let Some(rmap) = prepared.get("row").and_then(Value::as_object) else {
                continue;
            };
            let text = rmap.get("text").and_then(Value::as_str).unwrap_or("");
            let meld_marker = rmap.get("meld_marker").and_then(Value::as_str);
            let tagged = rmap.get(fleetd_chat::tags::FIELD).cloned();
            let key = format!("auto-meld/{invited_room}/invite/{epoch_str}/{i}");
            fleetd_chat::post::machine_row_meld(
                store,
                target_room,
                SENDER,
                text,
                Some(&seed),
                Some(&key),
                meld_marker,
                tagged,
            )
            .map_err(|e| format!("auto-meld invite post failed: {e}"))?;
        }
        rows = fleetd_chat::rows::read_checked_render(store, &invited_room).rows.clone();
    }

    if let Some(cv) = prior_asks_cv(st)?.filter(|_| !rows.iter().any(|r| row_text(r).contains("PRIOR ASKS"))) {
        let epoch_str = fleetd_chat::meld::seed_epoch(&rows)
            .map(|e| e.to_string())
            .unwrap_or_else(|| "None".to_owned());
        let mention: String = peers.iter().map(|p| format!("@{p} ")).collect();
        let prior = collect_prior_asks_with(
            current,
            &cv,
            &mut run_cv_cmd,
            Duration::from_secs(st.auto_meld.prior_asks_timeout_s),
            Duration::from_secs(st.auto_meld.prior_asks_budget_s),
            CV_MAX_SESSIONS,
            CV_QUOTES,
        )?;
        let block = format!("{mention}[MELD e:{epoch_str}] {prior}");
        if !block.starts_with("PRIOR ASKS") && !block.contains("[MELD e:") {
            return Err("prior-asks row must carry its PRIOR ASKS marker".into());
        }
        let key = format!("auto-meld/{rid}/{PRIOR_KEY}");
        fleetd_chat::post::machine_row(store, room, SENDER, &block, Some(&seed), Some(&key))
            .map_err(|e| format!("auto-meld prior-asks post failed: {e}"))?;
    }

    drop(room_lock);
    Ok(())
}

/// The cv that `PRIOR ASKS` asks, or None: the recall is switched off, or there is no cv here and the meld opens without
/// it, said once. A set path that does not run fails the reconcile, loud.
fn prior_asks_cv(st: &Settings) -> Result<Option<String>, String> {
    static SAID: std::sync::Once = std::sync::Once::new();
    if !st.auto_meld.prior_asks {
        return Ok(None);
    }
    match fleetd_infra::cv::cv_here(&st.auto_meld.cv_exe) {
        Ok(read) => read.map(Some),
        Err(_) => {
            SAID.call_once(|| eprintln!("auto-meld: {}, melds open without PRIOR ASKS", fleetd_infra::cv::NO_CV_HERE));
            Ok(None)
        }
    }
}

fn confirm_native(t: &Tasks, rid: &str, room: &str, comment: &str) -> Result<(), String> {
    t.with_record(|record| {
        record.locked(|r| {
            let Some(latest) = r.full(rid)? else {
                return Err(format!("{rid} disappeared before its meld link was written"));
            };
            if existing(&latest).is_some() {
                return Ok(());
            }
            let mut refs = latest
                .get("refs")
                .and_then(Value::as_array)
                .cloned()
                .unwrap_or_default();
            if refs.len() >= REFS_MAX {
                return Err(format!("{rid} has no ref slot for its confirmed meld"));
            }
            let ts = now();
            let mut new = latest.clone();
            refs.push(Value::from(format!("meld:{room}")));
            new.insert("refs".into(), Value::Array(refs));
            let mut comments = new
                .get("comments")
                .and_then(Value::as_array)
                .cloned()
                .unwrap_or_default();
            comments.push(json!({"by": SENDER, "text": comment, "at": ts}));
            new.insert("comments".into(), Value::Array(comments));
            new.remove(PENDING);
            let rev = latest.get("rev").and_then(Value::as_u64).unwrap_or(0);
            new.insert("rev".into(), Value::from(rev + 1));
            verbs::stamp(&mut new, "automeld", SENDER, Value::from(comment), ts);
            r.publish(new, Expect::Row(&latest))?;
            Ok(())
        })
    })
}

fn confirm_legacy(
    t: &Tasks,
    st: &Settings,
    ledger: &Path,
    held: &str,
    rid: &str,
    room: &str,
    comment: &str,
) -> Result<(), String> {
    t.legacy_amend(st, ledger, held, |prev| {
        if existing(prev).is_some() {
            return Ok(None);
        }
        let mut refs = prev
            .get("refs")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default();
        if refs.len() >= REFS_MAX {
            return Err(format!("{rid} has no ref slot for its confirmed meld"));
        }
        let ts = now();
        let mut new = legacy::derived(prev, ts);
        refs.push(Value::from(format!("meld:{room}")));
        new.insert("refs".into(), Value::Array(refs));
        let mut comments = new
            .get("comments")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default();
        comments.push(json!({"by": SENDER, "text": comment, "ts": ts}));
        new.insert("comments".into(), Value::Array(comments));
        new.remove(PENDING);
        Ok(Some(new))
    })?;
    Ok(())
}

/// Drop a `meld_pending` that no room will answer, unless the row's mark or owner moved since `seen`.
fn unmark_native(t: &Tasks, rid: &str, seen: &Row) -> Result<(), String> {
    t.with_record(|record| {
        record.locked(|r| {
            let Some(latest) = r.get(rid).cloned() else {
                return Ok(());
            };
            if latest.get(PENDING) != seen.get(PENDING) || latest.get("owner") != seen.get("owner") {
                return Ok(());
            }
            let mut new = latest.clone();
            new.remove(PENDING);
            let rev = latest.get("rev").and_then(Value::as_u64).unwrap_or(0);
            new.insert("rev".into(), Value::from(rev + 1));
            verbs::stamp(&mut new, "automeld", SENDER, Value::from(NO_MELD), now());
            r.publish(new, Expect::Row(&latest))?;
            Ok(())
        })
    })
}

fn unmark_legacy(t: &Tasks, st: &Settings, target: &LegacyTarget<'_>, seen: &Row) -> Result<(), String> {
    t.legacy_amend(st, target.ledger, target.held, |prev| {
        if prev.get(PENDING) != seen.get(PENDING) || prev.get("owner") != seen.get("owner") {
            return Ok(None);
        }
        let mut new = legacy::derived(prev, now());
        new.remove(PENDING);
        Ok(Some(new))
    })?;
    Ok(())
}

fn should_reconcile(current: &Row, event: &str, st: &Settings) -> bool {
    if crate::record::closed(current) || is_clock_only_update(current, event) {
        return false;
    }
    let pending = current.get(PENDING).is_some_and(Value::is_object);
    let trigger = is_trigger(event, st);
    let elig = eligible(current, st);
    // An update opens one only when [`prepare`] marked it: a change of a label or of the project's name marks nothing.
    if (!trigger && !pending) || (!elig && !pending) || (event == "update" && !pending) {
        return false;
    }
    st.auto_meld.enabled && !has_opt_out(current)
}

/// Best-effort auto-meld reconciliation for a committed native task mutation.
/// Must be called AFTER both the native ledger lock and custody transaction have been released.
pub fn after_native(t: &Tasks, st: &Settings, rid: &str, event: &str, actor: &str) -> Option<String> {
    let current = t
        .with_record(|r| {
            r.refresh()?;
            r.full(rid)
        })
        .ok()??;
    if let Some(room) = existing(&current) {
        return Some(format!("{rid} already has converge meld {room}"));
    }
    if !should_reconcile(&current, event, st) {
        return None;
    }
    if lone(&current, actor, event, st) {
        if current.contains_key(PENDING) {
            // A mark that stays is retried by the row's next event.
            let _ = unmark_native(t, rid, &current);
        }
        return None;
    }
    let room = room_name(rid);
    let store = chat_store(t, st);
    let comment = format!("Converge meld: {room} (owner-grounded blind round; AUTO_TASK {rid})");
    match reconcile_room(t, &store, st, &current, rid, event, actor)
        .and_then(|()| confirm_native(t, rid, &room, &comment))
    {
        Ok(()) => Some(format!("{rid} opened converge meld {room}")),
        Err(exc) => {
            let why = format!("{rid}: auto-meld did not complete: {exc}");
            page_seats(&store, st, rid, actor, "FAILURE", &why);
            Some(why)
        }
    }
}

/// Legacy ledger target for [`after_legacy`].
pub struct LegacyTarget<'a> {
    pub ledger: &'a Path,
    pub held: &'a str,
    pub rid: &'a str,
}

/// Best-effort auto-meld reconciliation for a committed legacy ledger task mutation.
/// Must be called AFTER the legacy ledger lock has been released.
pub fn after_legacy(
    t: &Tasks,
    st: &Settings,
    target: &LegacyTarget<'_>,
    committed: &Row,
    event: &str,
    actor: &str,
) -> Option<String> {
    let rid = target.rid;
    if let Some(room) = existing(committed) {
        return Some(format!("{rid} already has converge meld {room}"));
    }
    if !should_reconcile(committed, event, st) {
        return None;
    }
    if lone(committed, actor, event, st) {
        if committed.contains_key(PENDING) {
            let _ = unmark_legacy(t, st, target, committed);
        }
        return None;
    }
    let room = room_name(rid);
    let store = chat_store(t, st);
    let comment = format!("Converge meld: {room} (owner-grounded blind round; AUTO_TASK {rid})");
    match reconcile_room(t, &store, st, committed, rid, event, actor)
        .and_then(|()| confirm_legacy(t, st, target.ledger, target.held, rid, &room, &comment))
    {
        Ok(()) => Some(format!("{rid} opened converge meld {room}")),
        Err(exc) => {
            let why = format!("{rid}: auto-meld did not complete: {exc}");
            page_seats(&store, st, rid, actor, "FAILURE", &why);
            Some(why)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn row_of(val: Value) -> Row {
        val.as_object().cloned().unwrap()
    }

    #[test]
    fn room_name_matches_sha256_formula() {
        let r = room_name("task/72881");
        assert!(r.starts_with("meld-"));
        assert!(r.ends_with("-task-72881"));
        assert_eq!(r.len(), "meld-".len() + 12 + "-task-72881".len());
        assert_eq!(r, room_name("task/72881"));
    }

    #[test]
    fn scope_opt_out_and_prepare_match_contract() {
        let mut st_on = Settings::from_values(&Map::new()).unwrap();
        st_on.ledger_seat_projects.push("fleet-ops".to_owned());
        let mut st_off = st_on.clone();
        st_off.auto_meld.enabled = false;

        let mut ok = row_of(json!({
            "id": "task/72881", "title": "Auto-meld work", "next": "Ship it",
            "priority": "P1", "about": "fleet", "owner": "old-seat", "refs": []
        }));
        prepare(&mut ok, "claim", "seat-a", &st_on);
        assert_eq!(ok[PENDING]["actor"], "seat-a");
        assert_eq!(ok[PENDING]["trigger"], "claim");

        let mut ok_sub = row_of(json!({
            "id": "task/72882", "title": "Fleet subproject", "next": "Ship it",
            "priority": "P0", "about": "fleet-ops", "owner": "old-seat", "refs": []
        }));
        prepare(&mut ok_sub, "claim", "seat-a", &st_on);
        assert_eq!(ok_sub[PENDING]["actor"], "seat-a");

        for bad in [
            json!({"id": "task/1", "priority": "P2", "about": "fleet", "refs": []}),
            json!({"id": "task/2", "priority": "P1", "about": "other", "refs": []}),
            json!({"id": "task/3", "priority": "P1", "about": "fleet", "refs": ["meld:off"]}),
            json!({"id": "task/4", "priority": "P1", "about": "fleet", "refs": ["meld:meld-1-x"]}),
        ] {
            let mut r = row_of(bad);
            prepare(&mut r, "claim", "seat-a", &st_on);
            assert!(!r.contains_key(PENDING), "{r:?}");
        }

        let mut off_row = row_of(json!({
            "id": "task/5", "priority": "P0", "about": "fleet-ops", "refs": []
        }));
        prepare(&mut off_row, "update", "seat-a", &st_off);
        assert!(!off_row.contains_key(PENDING));

        let mut comment_row = row_of(json!({
            "id": "task/6", "priority": "P0", "about": "fleet", "refs": []
        }));
        prepare(&mut comment_row, "comment", "seat-a", &st_on);
        assert!(!comment_row.contains_key(PENDING));
    }

    #[test]
    fn triggers_setting_names_the_events_that_prepare_a_meld() {
        let mut st = Settings::from_values(&Map::new()).unwrap();
        assert_eq!(st.auto_meld.triggers, ["claim", "update"]);
        assert_eq!((st.auto_meld.prior_asks_timeout_s, st.auto_meld.prior_asks_budget_s), (15, 20));
        let fresh = || {
            row_of(json!({
                "id": "task/7", "title": "Handed work", "priority": "P1", "about": "fleet",
                "owner": "seat-b", "refs": []
            }))
        };
        st.auto_meld.peers = vec!["peer-x".into()];
        let mut handed = fresh();
        prepare(&mut handed, "handoff", "seat-a", &st);
        assert!(!handed.contains_key(PENDING), "a handoff is not a shipped trigger: {handed:?}");
        let mut claimed = fresh();
        prepare(&mut claimed, "claim", "seat-c", &st);
        assert_eq!(claimed[PENDING]["trigger"], "claim");

        st.auto_meld.triggers.push("handoff".into());
        prepare(&mut handed, "handoff", "seat-a", &st);
        assert_eq!(handed[PENDING]["trigger"], "handoff");
        assert_eq!(peers_for(&handed, "seat-a", "handoff", &st), ["peer-x", "seat-b"]);
        // A handoff's pending meld reconciled by a later claim invites the claimant, not the handing seat.
        assert_eq!(peers_for(&handed, "seat-c", "claim", &st), ["peer-x", "seat-c", "seat-b"]);
        assert_eq!(peers_for(&claimed, "seat-c", "claim", &st), ["peer-x", "seat-c", "seat-b"]);
        // A row with no pending intent reads the event itself.
        assert_eq!(peers_for(&fresh(), "seat-a", "handoff", &st), ["peer-x", "seat-b"]);
        assert_eq!(peers_for(&fresh(), "seat-a", "update", &st), ["peer-x", "seat-a", "seat-b"]);

        let read = Settings::from_values(&Map::new()).unwrap();
        assert_eq!(read.auto_meld.triggers, ["claim", "update"]);
        assert_eq!((read.auto_meld.prior_asks_timeout_s, read.auto_meld.prior_asks_budget_s), (15, 20));
    }

    #[test]
    fn delegated_filter_matches_python_regex() {
        assert!(is_delegated("Owner, verbatim: use a converge meld"));
        assert!(is_delegated("  owner ask: please quote verbatim here"));
        assert!(is_delegated("Alice: verbatim instructions"));
        assert!(!is_delegated("use a converge meld by default for this"));
        assert!(!is_delegated("Owner, please do not use verbatims"));
    }

    #[test]
    fn collect_prior_asks_dedupes_filters_and_cites() {
        let row = row_of(json!({
            "id": "task/72881",
            "title": "Use a converge meld by default",
            "refs": ["ask:f7aa99b609dd"]
        }));
        let mut runner = |argv: &[String], input: Option<&str>, _timeout: Duration| -> Result<(i32, String), String> {
            if argv.iter().any(|a| a == "search") {
                assert!(argv.iter().any(|a| a == "--batch"), "{argv:?}");
                let line = input.expect("a batch search reads its query from stdin");
                let query: Value = serde_json::from_str(line.trim_end()).expect("one JSON string per line");
                assert!(line.ends_with('\n') && query.as_str().is_some_and(|q| q.contains("converge meld")), "{line:?}");
                return Ok((
                    0,
                    r#"{"answer":{"total":2,"hits":[{"id":"one"},{"id":"copy"},{"id":"child","parent_id":"one"}]}}"#
                        .to_owned(),
                ));
            }
            if argv.iter().any(|a| a == "one") {
                return Ok((
                    0,
                    r#"[
                        {"index":4,"text":"use a converge meld by default for this","timestamp":"2026-11-23T09:31Z"},
                        {"index":5,"text":"{ember} use a converge meld by default for this"},
                        {"index":6,"text":"[fleet fold] use a converge meld by default for this"},
                        {"index":7,"text":"Owner, verbatim: use a converge meld by default for this"}
                    ]"#
                    .to_owned(),
                ));
            }
            let long = (0..200)
                .map(|i| format!("quagmire{i} zephyr{i} bramble{i}"))
                .collect::<Vec<_>>()
                .join(" ");
            Ok((
                0,
                serde_json::to_string(&json!([{
                    "index": 9,
                    "text": format!("use a converge meld by default for this. {long}"),
                }]))
                .unwrap(),
            ))
        };
        let out = collect_prior_asks_with(
            &row,
            "cv",
            &mut runner,
            Duration::from_secs(2),
            Duration::from_secs(20),
            50,
            3,
        )
        .unwrap();
        assert!(
            out.starts_with("PRIOR ASKS 2 distinct matching owner prompts in 3 searched cv sessions"),
            "{out}"
        );
        assert!(!out.contains("quagmire") && !out.contains("zephyr") && !out.contains("bramble"), "{out}");
        for line in out.lines().skip(1).filter(|l| !l.is_empty() && *l != "---") {
            let (_, place) = line.split_once(" — ").unwrap_or_else(|| panic!("PRIOR ASKS carries text: {line}"));
            assert!(place.starts_with("cv show "), "PRIOR ASKS carries text: {line}");
        }
        assert!(out.contains("2026-11-23 1:31am PT — cv show one --range 4.."), "{out}");
        assert!(out.contains("ROW REFS ask:f7aa99b609dd"), "{out}");
        assert!(!out.contains("{ember}"), "{out}");
        assert!(!out.contains("Owner, verbatim"), "{out}");
    }

    #[test]
    fn cv_deadline_includes_blocked_batch_stdin() {
        let argv = ["sleep".into(), "3".into()];
        let input = "x".repeat(2 * 1024 * 1024);
        // A blocking write sees a broken pipe when sleep exits instead of the deadline.
        let err = run_cv_cmd(&argv, Some(&input), Duration::from_millis(100)).unwrap_err();
        assert_eq!(err, "cv timed out after 0.1s");
    }

    #[test]
    fn cv_busy_does_not_retry_one_shot() {
        let row = row_of(json!({"id": "task/72881", "title": "Use a converge meld by default"}));
        let mut calls = 0;
        let mut runner = |_: &[String], _: Option<&str>, _: Duration| {
            calls += 1;
            Ok((75, String::new()))
        };
        let err = collect_prior_asks_with(&row, "cv", &mut runner, Duration::from_secs(2), Duration::from_secs(20), 50, 3)
            .unwrap_err();
        assert_eq!(err, "cv search exited 75");
        assert_eq!(calls, 1);
    }

    #[test]
    fn collect_prior_asks_falls_back_to_a_one_shot_search_on_a_cv_without_batch() {
        let row = row_of(json!({"id": "task/72881", "title": "Use a converge meld by default"}));
        let mut calls: Vec<Vec<String>> = Vec::new();
        let mut runner = |argv: &[String], _input: Option<&str>, _timeout: Duration| -> Result<(i32, String), String> {
            calls.push(argv.to_vec());
            if argv.iter().any(|a| a == "--batch") {
                return Ok((2, String::new()));
            }
            if argv.iter().any(|a| a == "search") {
                return Ok((0, r#"{"total":1,"hits":[{"id":"one"}]}"#.to_owned()));
            }
            Ok((0, r#"[{"index":4,"text":"use a converge meld by default for this"}]"#.to_owned()))
        };
        let out = collect_prior_asks_with(&row, "cv", &mut runner, Duration::from_secs(2), Duration::from_secs(20), 50, 3)
            .unwrap();
        assert!(out.starts_with("PRIOR ASKS 1 distinct matching owner prompt in 1 searched cv session"), "{out}");
        assert_eq!(calls.iter().filter(|c| c.iter().any(|a| a == "search")).count(), 2, "{calls:?}");
    }

    #[test]
    fn collect_prior_asks_bounds_total_rchar_below_100mb_when_no_prompts_match() {
        use std::io::Write;
        use std::os::unix::fs::PermissionsExt;

        let dir = std::env::temp_dir().join(format!(
            "automeld-rchar-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&dir).unwrap();

        // 40 modest sessions of 4 MiB each (= 160 MiB total), all under any single-session cap,
        // returning zero matching owner prompts so early-stop on quote count cannot hide a leak.
        let file_bytes: usize = 4 * 1024 * 1024;
        let chunk = vec![b'b'; 64 * 1024];
        let mut hits = Vec::new();
        for i in 0..40 {
            let id = format!("sess-{i:02}");
            let path = dir.join(format!("{id}.jsonl"));
            let mut f = std::fs::File::create(&path).unwrap();
            let mut left = file_bytes;
            while left > 0 {
                let take = left.min(chunk.len());
                f.write_all(&chunk[..take]).unwrap();
                left -= take;
            }
            hits.push(json!({
                "id": id,
                "harness": "claude",
                "path": path.to_str().unwrap(),
                "size_bytes": file_bytes,
            }));
        }
        let search_json = dir.join("search.json");
        let mut search_bytes = fleetd_infra::json::encode(&json!({"answer": {"total": 40, "hits": hits}})).unwrap();
        search_bytes.push(b'\n');
        std::fs::write(&search_json, &search_bytes).unwrap();
        let cv_bin = dir.join("cv-io");
        // Minimal fake cv: `search` answers the prebuilt JSON; `show` streams the named session file.
        let script = format!(
            "#!/bin/sh\n\
             case \" $* \" in\n\
               *\" search \"*) read -r _q || exit 3; cat '{}'; exit 0 ;;\n\
             esac\n\
             sid=\"\"\n\
             while [ $# -gt 0 ]; do\n\
               case \"$1\" in\n\
                 --harness|--kind) shift ;;\n\
                 --*|show) ;;\n\
                 *) sid=\"$1\" ;;\n\
               esac\n\
               shift\n\
             done\n\
             [ -f \"{}/$sid.jsonl\" ] && dd if=\"{}/$sid.jsonl\" of=/dev/null bs=65536 2>/dev/null\n\
             printf '[]\\n'\n",
            search_json.display(),
            dir.display(),
            dir.display(),
        );
        std::fs::write(&cv_bin, script).unwrap();
        std::fs::set_permissions(&cv_bin, std::fs::Permissions::from_mode(0o755)).unwrap();

        let read_rchar = || -> u64 {
            std::fs::read_to_string("/proc/self/io")
                .ok()
                .and_then(|s| {
                    s.lines()
                        .find_map(|l| l.strip_prefix("rchar:"))
                        .and_then(|v| v.trim().parse::<u64>().ok())
                })
                .unwrap_or(0)
        };
        let before = read_rchar();
        let row = row_of(json!({"id": "task/999", "title": "Use a converge meld by default"}));
        let out = collect_prior_asks_with(
            &row,
            cv_bin.to_str().unwrap(),
            &mut run_cv_cmd,
            Duration::from_secs(10),
            Duration::from_secs(20),
            CV_MAX_SESSIONS,
            CV_QUOTES,
        )
        .unwrap();
        let delta = read_rchar().saturating_sub(before);
        let _ = std::fs::remove_dir_all(&dir);
        assert!(out.starts_with("PRIOR ASKS 0 distinct matching owner prompts"), "{out}");
        let limit: u64 = 100 * 1024 * 1024;
        assert!(
            delta < limit,
            "PRIOR ASKS kernel /proc/self/io rchar delta exceeded 100 MiB: {delta} bytes ({:.1} MiB)",
            delta as f64 / 1_048_576.0
        );
        eprintln!(
            "MEASURED collect_prior_asks rchar delta = {delta} bytes ({:.2} MiB) across 40x4MiB candidate hits",
            delta as f64 / 1_048_576.0
        );
    }

    #[test]
    fn clock_only_update_is_not_prepared_or_reconciled() {
        let st = Settings::from_values(&Map::new()).unwrap();
        let mut clock_row = row_of(json!({
            "id": "task/900",
            "title": "Clock-only reschedule",
            "priority": "P1",
            "about": "fleet",
            "owner": "seat-b",
            "refs": [],
            "note": "clock move: rescheduled due date",
        }));
        prepare(&mut clock_row, "update", "seat-a", &st);
        assert!(!clock_row.contains_key(PENDING), "{clock_row:?}");
        assert!(!should_reconcile(&clock_row, "update", &st));

        // Same row after a substantive priority update prepares and reconciles normally.
        clock_row.insert("note".into(), Value::from("priority P0"));
        prepare(&mut clock_row, "update", "seat-a", &st);
        assert!(clock_row.contains_key(PENDING), "{clock_row:?}");
        assert!(should_reconcile(&clock_row, "update", &st));
    }

    #[test]
    fn collect_prior_asks_caps_unknown_size_sessions_forwards_harness_and_checks_disk_size() {
        use std::io::Write;

        let dir = std::env::temp_dir().join(format!(
            "automeld-stale-size-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        // A session whose indexed size_bytes looks tiny (1 KiB), but whose on-disk file grew past
        // CV_MAX_SINGLE_SESSION_BYTES (17 MiB): must be skipped via stat(path).
        let grown_path = dir.join("grown.jsonl");
        {
            let mut f = std::fs::File::create(&grown_path).unwrap();
            let chunk = vec![b'z'; 64 * 1024];
            for _ in 0..(17 * 16) {
                f.write_all(&chunk).unwrap();
            }
        }
        let mut hits = vec![json!({
            "id": "grown",
            "harness": "claude",
            "path": grown_path.to_str().unwrap(),
            "size_bytes": 1024,
        })];
        for i in 0..10 {
            hits.push(json!({"id": format!("unk-{i}"), "harness": "codex"}));
        }
        let search_resp = String::from_utf8(
            fleetd_infra::json::encode(&json!({"answer": {"total": 11, "hits": hits}})).unwrap(),
        )
        .unwrap();

        let mut show_calls: Vec<Vec<String>> = Vec::new();
        let mut runner = |argv: &[String], _input: Option<&str>, _timeout: Duration| -> Result<(i32, String), String> {
            if argv.iter().any(|a| a == "search") {
                return Ok((0, format!("{search_resp}\n")));
            }
            show_calls.push(argv.to_vec());
            Ok((0, "[]".to_owned()))
        };
        let row = row_of(json!({"id": "task/901", "title": "Use a converge meld by default"}));
        let out = collect_prior_asks_with(
            &row,
            "cv",
            &mut runner,
            Duration::from_secs(2),
            Duration::from_secs(20),
            CV_MAX_SESSIONS,
            CV_QUOTES,
        )
        .unwrap();
        let _ = std::fs::remove_dir_all(&dir);

        assert!(
            show_calls.iter().all(|c| !c.iter().any(|a| a == "grown")),
            "grown session must be skipped via disk stat: {show_calls:?}"
        );
        // Unknown-size hits cost CV_UNKNOWN_SESSION_BYTES + CV_SHOW_SPAWN_OVERHEAD = 10 MiB each -> max 3 under 32 MiB.
        assert_eq!(show_calls.len(), 3, "unknown-size sessions must be capped: {show_calls:?}");
        for call in &show_calls {
            assert!(
                call.windows(2).any(|w| w[0] == "--harness" && w[1] == "codex"),
                "expected --harness codex in show argv: {call:?}"
            );
        }
        assert!(out.contains("over byte budget skipped"), "{out}");
    }
}
