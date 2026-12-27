
use std::collections::{BTreeMap, BTreeSet};
use std::fs::{self, OpenOptions};
use std::io::{Read as _, Seek as _, SeekFrom, Write as _};
use std::os::unix::fs::{MetadataExt as _, OpenOptionsExt as _};
use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant, SystemTime};

use fleetd_infra::fs::{open_no_follow, replace_unsynced, LockGuard, ReplaceOptions};
use fleetd_infra::pyjson;
use fleetd_infra::time::UtcTimestamp;
use serde_json::{json, Map, Value};

use super::record::Env;
use super::{blocks, read, write, Settlement};
use crate::effects::ValidatedEffect;

pub const WHISPER_AFTER: &str = "whisper_after";
/// The effect a helper/subagent `SessionStart` carries its delivered pinned-rule digest in so settlement stamps
/// `<inject.seen_dir>/<slug>.json` after `sessionstart_boundary` (preventing duplicate delivery on later wakes).
pub const SESSION_PINNED_AFTER: &str = "session_pinned";

pub const HARNESS_WORDS: &[&str] = &[
    "FLEET_AGENT_HARNESS",
    "PI_CODING_AGENT",
    "CLAUDE_CODE_SESSION_ID",
    "CLAUDECODE",
    "CLAUDE_CONFIG_DIR",
    "CODEX_HOME",
    "PI_CODING_AGENT_DIR",
    "FLEET_MODEL_ID",
    "FLEET_MODEL_FAMILY",
];

const LEDGER_MAX_KEY: &str = "inject.ledger_max_bytes";
const INJECT_ENABLED_KEY: &str = "inject.enabled";
const SEEN_TTL: Duration = Duration::from_secs(7 * 86400);
const REPEAT_WINDOW_TURNS: i64 = 8;
const SUBS_KEEP: usize = 16;
const REPLAY_AGE_S: f64 = 3600.0;
/// The moment ledger's rotation point is a setting: `moment.ledger_max_bytes`, shipped default
/// [`MOMENT_LEDGER_DEFAULT_MAX`], rotating to `.1` as the inject ledger does.
const MOMENT_LEDGER_MAX_KEY: &str = "moment.ledger_max_bytes";
const MOMENT_LEDGER_DEFAULT_MAX: u64 = 5 * 1024 * 1024;
const LEDGER_PROTOCOL: i64 = 1;
const LEDGER_WRITER: &str = "fleetd";
const LOCK_WAIT: Duration = Duration::from_secs(5);
const LOCK_STEP: Duration = Duration::from_millis(5);

const NOTICE_OPEN: &str = "<task-notification>";
const NOTICE_CLOSE: &str = "</task-notification>";
const HANDBACK_OPEN: &str = "<agent-message";
const MONITOR_EXPIRED: &str = "monitor-expired";
const FRAME_MARKER: &str = "[Subagent hand-back]";

const TYPED: &str = "typed";
const PEER: &str = "peer-wake";
const AGENT_MSG: &str = "agent-message";
const HANDBACK: &str = "handback";
const BG_RESULT: &str = "bg-result";
const MACHINE: &str = "machine-broadcast";
const EXPIRED: &str = "monitor-expired";
const EMPTY: &str = "empty";
const DUPLICATE: &str = "duplicate";
const REPLAY: &str = "replay";

const HOOK_KNOWN_KEYS: &[&str] = &[
    "session_id",
    "transcript_path",
    "cwd",
    "prompt_id",
    "permission_mode",
    "hook_event_name",
    "prompt",
    "effort",
];

const EPOCH_VOUCHES: &[&str] = &["vouched", "unvouched", "unknown", "precompact", "postcompact"];

const MACHINE_AUTHORS: &[&str] = &[
    "auto-land", "auto-meld", "actuator-review", "queue-refill", "recut", "interrupts", "override", "dispatches",
    "room-relay", "ask-close", "decisions", "autocompact", "agentmint-bridge", "beacons", "capacity-roster", "chat-durability",
    "chat-signing", "ci", "checkout-watch", "costprobe", "tuning", "faucet-watch", "gate-canary", "goal-steps",
    "fab-alarm", "fleet-rearm", "idle-dispatch", "incident-watch", "idle-offer", "meetings", "bones", "land-meter",
    "error-idle", "autofold", "goal-rearm", "maintguard", "morning-report", "notify", "p0-autoroute", "owed-bot",
    "plan-prompt", "precompute", "preread", "pressure-watch", "prompt-stall", "proxy-fork-watch", "proxywatch", "remote-relay",
    "resume-turn", "resume-turn/recovery", "resume-turn/wake", "seat-events", "stale-bot", "status-bot", "watchdog", "land-bot",
    "quota-watch", "rate-watch", "fleetd", "fab", "fleet",
];

fn is_notice(prompt: &str) -> bool {
    prompt.trim_start().starts_with(NOTICE_OPEN)
}

fn is_handback(prompt: &str) -> bool {
    prompt.trim_start().starts_with(HANDBACK_OPEN)
}

fn envelopes(prompt: &str) -> (Vec<&str>, &str) {
    let mut bodies = Vec::new();
    let mut rest = prompt;
    loop {
        let trimmed = rest.trim_start();
        let Some(after_open) = trimmed.strip_prefix(NOTICE_OPEN) else {
            break;
        };
        if let Some(end) = after_open.find(NOTICE_CLOSE) {
            bodies.push(&after_open[..end]);
            rest = &after_open[end + NOTICE_CLOSE.len()..];
        } else {
            bodies.push(after_open);
            rest = "";
        }
    }
    (bodies, rest)
}

/// How many rows the seat's inbox Monitor brought before the timeout this prompt reports; None for any other prompt, and
/// for a watch whose command wrote to stderr (the harness says it may have failed, which is no quiet window).
pub(crate) fn beacon_timeout_rows(prompt: &str) -> Option<usize> {
    let summary = format!("<summary>Monitor event: \"{}\"</summary>", fleetd_seats::wake::waiters::BEACON_DESCRIPTION);
    envelopes(prompt).0.into_iter().filter(|body| body.contains(&summary)).find_map(|body| {
        let said = body.split_once("<event>[Monitor expired after ")?.1.split_once(" with ")?.1;
        let (count, rest) = said.split_once(' ')?;
        if !rest.starts_with("event") || rest.contains("wrote to stderr") {
            return None;
        }
        if count == "no" { Some(0) } else { count.parse().ok() }
    })
}

fn native_handback(prompt: &str) -> bool {
    if !is_notice(prompt) {
        return false;
    }
    for body in envelopes(prompt).0 {
        let Some((header, after_res)) = body.split_once("<result>") else {
            continue;
        };
        let report = after_res.split_once("</result>").map(|(r, _)| r).unwrap_or(after_res);
        if report.trim().is_empty() {
            continue;
        }
        let has_completed = header
            .split_once("<status>")
            .and_then(|(_, r)| r.split_once("</status>"))
            .is_some_and(|(st, _)| st.trim() == "completed");
        if !has_completed {
            continue;
        }
        let has_agent_summary = header
            .split_once("<summary>")
            .and_then(|(_, r)| r.split_once("</summary>"))
            .is_some_and(|(sm, _)| {
                let t = sm.trim();
                t.starts_with("Agent \"")
                    && (t.ends_with("\" finished") || t.ends_with("\" completed"))
                    && !t.contains('\n')
            });
        if has_agent_summary {
            return true;
        }
    }
    false
}

fn is_fixed_event_line(line: &str) -> bool {
    line.starts_with("[fleet chat] ")
        || line.starts_with("[fab chat] ")
        || line.starts_with("[Monitor expired after ")
        || (line.starts_with('[') && line.contains(" suppressed — "))
}

fn is_fixed_result_line(line: &str) -> bool {
    line.starts_with("This agent's report was delivered to you as a message from ")
        || line.starts_with("This agent has not reported yet: ")
}

fn strip_wake_head(line: &str) -> &str {
    if !(line.starts_with("[fleet chat") || line.starts_with("[fab chat")) {
        return line;
    }
    if let Some(close) = line.find(']') {
        if line[..close].contains('→') {
            return line[close + 1..].trim_start();
        }
    }
    line
}

fn strip_wake_tail(mut line: &str) -> &str {
    loop {
        let trimmed = line.trim_end();
        if !trimmed.ends_with(')') {
            return trimmed;
        }
        let Some(open) = trimmed.rfind("(+") else {
            return trimmed;
        };
        let tail = &trimmed[open..];
        if (tail.contains(" waiting — ") || tail.contains(" broadcast row"))
            && (tail.contains("fleet chat read") || tail.contains("fab chat read"))
        {
            line = trimmed[..open].trim_end();
        } else {
            return trimmed;
        }
    }
}

fn extract_tag_bodies(body: &str) -> Vec<(&'static str, &str)> {
    let mut out = Vec::new();
    let mut rest = body;
    while !rest.is_empty() {
        let r_idx = rest.find("<result>");
        let e_idx = rest.find("<event>");
        let (tag, start, open_len, close_tag) = match (r_idx, e_idx) {
            (Some(ri), Some(ei)) if ri <= ei => ("result", ri, 8, "</result>"),
            (Some(_), Some(ei)) => ("event", ei, 7, "</event>"),
            (Some(ri), None) => ("result", ri, 8, "</result>"),
            (None, Some(ei)) => ("event", ei, 7, "</event>"),
            (None, None) => break,
        };
        let after = &rest[start + open_len..];
        if let Some(end) = after.find(close_tag) {
            out.push((tag, &after[..end]));
            rest = &after[end + close_tag.len()..];
        } else {
            out.push((tag, after));
            break;
        }
    }
    out
}

fn notice_kinds(prompt: &str) -> BTreeSet<String> {
    let mut kinds = BTreeSet::new();
    if !is_notice(prompt) {
        return kinds;
    }
    for body in envelopes(prompt).0 {
        for (tag, inner) in extract_tag_bodies(body) {
            if tag == "event"
                && inner
                    .lines()
                    .any(|l| l.starts_with("[Monitor expired after "))
            {
                kinds.insert(MONITOR_EXPIRED.to_string());
            }
        }
    }
    kinds
}

fn prompt_substance(prompt: &str) -> String {
    if is_handback(prompt) {
        let trimmed = prompt.trim_start();
        let Some(gt) = trimmed.find('>') else {
            return prompt.to_string();
        };
        let after = &trimmed[gt + 1..];
        let (mut body, rest) = if let Some(end) = after.find("</agent-message>") {
            (&after[..end], &after[end + "</agent-message>".len()..])
        } else {
            (after, "")
        };
        if let Some(pos) = body.find("The report follows:") {
            let after_hdr = &body[pos..];
            if let Some(nl) = after_hdr.find('\n') {
                body = &after_hdr[nl + 1..];
            } else {
                body = "";
            }
        }
        let rest_clean = rest.trim_start_matches(['\r', '\n']);
        let mut parts = Vec::new();
        if !body.trim().is_empty() {
            parts.push(body.trim());
        }
        if !rest_clean.trim().is_empty() {
            parts.push(rest_clean);
        }
        return parts.join("\n");
    }
    if !is_notice(prompt) {
        return prompt.to_string();
    }
    let (bodies, rest) = envelopes(prompt);
    let mut parts: Vec<String> = Vec::new();
    for body in bodies {
        let mut sub_parts: Vec<String> = Vec::new();
        for (tag, inner) in extract_tag_bodies(body) {
            let text = if tag == "result" {
                let kept: Vec<&str> = inner
                    .split('\n')
                    .filter(|l| !is_fixed_result_line(l))
                    .collect();
                kept.join("\n")
            } else {
                let kept: Vec<&str> = inner
                    .lines()
                    .filter(|l| !is_fixed_event_line(l))
                    .map(|l| strip_wake_tail(strip_wake_head(l)))
                    .filter(|l| !l.trim().is_empty())
                    .collect();
                kept.join("\n")
            };
            if !text.trim().is_empty() {
                sub_parts.push(text.trim().to_string());
            }
        }
        let joined = sub_parts.join("\n");
        if !joined.is_empty() {
            parts.push(joined);
        }
    }
    let rest_clean = rest.trim_start_matches(['\r', '\n']);
    if !rest_clean.trim().is_empty() {
        parts.push(rest_clean.to_string());
    }
    parts.join("\n")
}

fn parse_wake_line(line: &str) -> Option<(Option<String>, String)> {
    if !(line.starts_with("[fleet chat") || line.starts_with("[fab chat")) {
        return None;
    }
    let close = line.find(']')?;
    let head = &line[..close];
    if !head.contains('→') {
        return None;
    }
    let ts = head
        .rsplit_once(" @")
        .map(|(_, t)| t.trim().to_string())
        .filter(|t| !t.is_empty());
    let after = line[close + 1..].trim_start();
    let (author, _) = after.split_once(':')?;
    let author = author.trim();
    if author.is_empty() || author.len() > 80 || author.chars().any(char::is_whitespace) {
        return None;
    }
    Some((ts, author.to_string()))
}

fn has_waiting_tail(prompt: &str) -> bool {
    let mut rest = prompt;
    while let Some(pos) = rest.find("(+") {
        let tail = &rest[pos + 2..];
        let digits_len = tail.bytes().take_while(|b| b.is_ascii_digit()).count();
        if digits_len > 0 {
            let num: u64 = tail[..digits_len].parse().unwrap_or(0);
            if num > 0 && tail[digits_len..].starts_with(" waiting — ") {
                let after = &tail[digits_len + " waiting — ".len()..];
                if after.starts_with("fleet chat read") || after.starts_with("fab chat read") {
                    return true;
                }
            }
        }
        rest = &rest[pos + 2..];
    }
    false
}

fn wake_rows(prompt: &str) -> (Vec<String>, Vec<Option<String>>, usize, bool) {
    let mut authors = Vec::new();
    let mut stamps = Vec::new();
    let mut other = 0usize;
    for (tag, inner) in extract_tag_bodies(prompt) {
        if tag != "event" {
            continue;
        }
        for row in fleetd_chat::wake::ring_rows(inner) {
            let line = row.as_str();
            if line.is_empty() || is_fixed_event_line(line) {
                continue;
            }
            if let Some((ts, author)) = parse_wake_line(line) {
                authors.push(author);
                stamps.push(ts);
            } else {
                other += 1;
            }
        }
    }
    (authors, stamps, other, has_waiting_tail(prompt))
}

/// The chat rows a monitor's notification delivers, a wrapped one on one line again (`wake::ring_rows`): the sender and the line's body, without the head and
/// the "(+N waiting)" tail. A body the store cut still ends with the command that reads its row.
pub(crate) fn woken_rows(prompt: &str) -> Vec<(String, String)> {
    let mut rows = Vec::new();
    for body in envelopes(prompt).0 {
        for (tag, inner) in extract_tag_bodies(body) {
            if tag != "event" {
                continue;
            }
            for line in &fleetd_chat::wake::ring_rows(inner) {
                let Some((_, author)) = parse_wake_line(line) else { continue };
                let said = strip_wake_tail(strip_wake_head(line));
                if let Some((_, text)) = said.split_once(':') {
                    rows.push((author, text.trim_start().to_owned()));
                }
            }
        }
    }
    rows
}

fn bg_failed(prompt: &str) -> bool {
    if let Some((_, rest)) = prompt.split_once("<status>") {
        if let Some((st, _)) = rest.split_once("</status>") {
            let s = st.trim();
            if s != "completed" && s != "running" {
                return true;
            }
        }
    }
    if let Some((_, rest)) = prompt.split_once("(exit code ") {
        if let Some((code, _)) = rest.split_once(')') {
            if !code.is_empty() && code.bytes().all(|b| b.is_ascii_digit()) && code != "0" {
                return true;
            }
        }
    }
    false
}

fn parse_iso_utc_epoch(raw: &str) -> Option<f64> {
    fleetd_infra::time::strptime_epoch(raw.trim().trim_end_matches('Z').split('.').next()?).map(|s| s as f64)
}

fn is_stale(stamps: &[Option<String>], now: f64) -> bool {
    for s in stamps {
        let Some(raw) = s.as_deref() else {
            return false;
        };
        let Some(t) = parse_iso_utc_epoch(raw) else {
            return false;
        };
        if now - t <= REPLAY_AGE_S {
            return false;
        }
    }
    true
}

fn fingerprint(text: &str) -> Option<String> {
    let trimmed = text.trim();
    if trimmed.is_empty() {
        return None;
    }
    let hex = fleetd_infra::crypto::sha256_hex(trimmed.as_bytes());
    Some(hex[..16].to_string())
}

fn policy_has_contract(kind: &str) -> bool {
    matches!(kind, TYPED | PEER | AGENT_MSG | HANDBACK | BG_RESULT)
}

fn is_fast_path_kind(kind: &str) -> bool {
    matches!(kind, EMPTY | DUPLICATE | REPLAY)
}

struct Arrival {
    kind: &'static str,
    kinds: BTreeSet<String>,
    substance: String,
    fingerprint: Option<String>,
    first_context: bool,
}

fn classify_arrival(prompt: &str, seen: Option<&SeenState>, now: f64) -> Arrival {
    let sub = prompt_substance(prompt);
    let kinds = notice_kinds(prompt);
    let mut stamps: Vec<Option<String>> = Vec::new();
    let mut kind = if is_handback(prompt) {
        let prefix: String = prompt.chars().take(600).collect();
        if prefix.contains(FRAME_MARKER) {
            HANDBACK
        } else {
            AGENT_MSG
        }
    } else if is_notice(prompt) {
        let (authors, st, other, waiting) = wake_rows(prompt);
        stamps = st;
        if native_handback(prompt) {
            HANDBACK
        } else if kinds.contains(MONITOR_EXPIRED) {
            EXPIRED
        } else if !authors.is_empty() {
            let all_machine = authors
                .iter()
                .all(|a| MACHINE_AUTHORS.contains(&a.as_str()));
            if !all_machine {
                PEER
            } else if waiting || other > 0 {
                if waiting { PEER } else { BG_RESULT }
            } else {
                MACHINE
            }
        } else if !sub.trim().is_empty() || bg_failed(prompt) {
            BG_RESULT
        } else {
            EMPTY
        }
    } else {
        TYPED
    };

    let fp = if kind != TYPED {
        fingerprint(&sub)
    } else {
        None
    };

    if matches!(kind, PEER | AGENT_MSG | HANDBACK | BG_RESULT | MACHINE) {
        if let (Some(ref f), Some(s)) = (&fp, seen) {
            if s.subs.iter().any(|x| x == f) {
                kind = DUPLICATE;
            }
        }
    }
    if matches!(kind, PEER | MACHINE) && !stamps.is_empty() && is_stale(&stamps, now) {
        kind = REPLAY;
    }

    let first_context = seen.is_none_or(|s| s.pinned.is_none());
    Arrival {
        kind,
        kinds,
        substance: sub,
        fingerprint: fp,
        first_context,
    }
}

fn detect_moments(arrival: &Arrival) -> Vec<String> {
    let mut out = Vec::new();
    if arrival.first_context && policy_has_contract(arrival.kind) {
        out.push("arrival.first-context".to_string());
    }
    out.push(format!("arrival.{}", arrival.kind));
    for k in &arrival.kinds {
        let rid = format!("arrival.{k}");
        if !out.iter().any(|x| x == &rid) {
            out.push(rid);
        }
    }
    out
}

fn sig_handback(prompt: &str) -> bool {
    let mut rest = prompt.trim_start();
    if rest.starts_with(HANDBACK_OPEN) {
        let prefix: String = prompt.chars().take(600).collect();
        return prefix.contains(FRAME_MARKER);
    }
    while let Some(after_open) = rest.strip_prefix(NOTICE_OPEN) {
        let (body, next_rest) = if let Some(end) = after_open.find(NOTICE_CLOSE) {
            (&after_open[..end], Some(after_open[end + NOTICE_CLOSE.len()..].trim_start()))
        } else {
            (after_open, None)
        };
        if let Some((header, _)) = body.split_once("<result>") {
            if header.contains("<status>completed</status>")
                && header.contains("<summary>Agent \"")
                && (header.contains("\" finished</summary>")
                    || header.contains("\" completed</summary>"))
            {
                return true;
            }
        }
        match next_rest {
            Some(n) => rest = n,
            None => break,
        }
    }
    false
}

fn sig_machine(prompt: &str) -> bool {
    if prompt.contains("[Monitor expired after ") || has_waiting_tail(prompt) {
        return false;
    }
    let mut names = Vec::new();
    for line in prompt.lines() {
        let mut slice = line;
        while let Some(pos) = slice.find("[fleet chat").or_else(|| slice.find("[fab chat")) {
            let sub = &slice[pos..];
            if let Some(close) = sub.find(']') {
                let after = sub[close + 1..].trim_start();
                if let Some((author, _)) = after.split_once(':') {
                    let a = author.trim();
                    if !a.is_empty() && !a.chars().any(char::is_whitespace) {
                        names.push(a);
                    }
                }
                slice = &sub[close + 1..];
            } else {
                break;
            }
        }
    }
    !names.is_empty() && names.iter().all(|n| MACHINE_AUTHORS.contains(n))
}

fn signatures(prompt: &str) -> Vec<String> {
    let mut out = Vec::new();
    if prompt.contains("[Monitor expired after ") {
        out.push("arrival.monitor-expired".to_string());
    }
    if sig_handback(prompt) {
        out.push("arrival.handback".to_string());
    }
    if sig_machine(prompt) {
        out.push("arrival.machine-broadcast".to_string());
    }
    if !prompt.trim_start().starts_with('<') {
        out.push("arrival.typed".to_string());
    }
    out
}



// ---------- the seen state ----------

struct SeenState {
    turn: i64,
    fired: Map<String, Value>,
    fps: Map<String, Value>,
    pinned: Option<String>,
    pinned_turn: Option<i64>,
    pinned_checkpoint: Option<i64>,
    pinned_step: Option<i64>,
    /// Of the turns since `pinned_turn`, how many were machine notices.
    pinned_notices: i64,
    pinned_lines: Vec<String>,
    nudges: Map<String, Value>,
    lines: BTreeMap<String, (i64, i64)>,
    epoch: Option<(String, String)>,
    who: Option<String>,
    subs: Vec<String>,
    posture: Option<Map<String, Value>>,
    /// The standing owner posture notice (`owner-notice`) this context last heard (digest, turn).
    posture_notice: Option<(String, i64)>,
    /// Of the turns since `posture_notice`'s turn, how many were machine notices.
    posture_notice_notices: i64,
    /// The open owner directives this context last heard (their digest) and the turn that said them.
    directives: Option<(String, i64)>,
    state_owes: Option<String>,
    fleet_phase: Option<Value>,
    pace5h: Option<String>,
    pace7dhomed: Option<String>,
    pacecoach: Option<String>,
}

impl SeenState {
    fn fresh() -> Self {
        Self {
            turn: 0,
            fired: Map::new(),
            fps: Map::new(),
            pinned: None,
            pinned_turn: None,
            pinned_checkpoint: None,
            pinned_step: None,
            pinned_notices: 0,
            pinned_lines: Vec::new(),
            nudges: Map::new(),
            lines: BTreeMap::new(),
            epoch: None,
            who: None,
            subs: Vec::new(),
            posture: None,
            posture_notice: None,
            posture_notice_notices: 0,
            directives: None,
            state_owes: None,
            fleet_phase: None,
            pace5h: None,
            pace7dhomed: None,
            pacecoach: None,
        }
    }
}

/// A state document as JSON, read without following a final symlink via the stat-keyed racy-clean
/// `filecache` (0 B when settled and unchanged); None for a missing, unreadable or malformed one.
fn read_doc(path: &Path) -> Option<Value> {
    // fail-open-allow: seen/epoch state doc returns None on missing, non-regular, or unreadable file
    let bytes = fleetd_infra::filecache::read_bounded(path, 4 << 20).ok()?;
    let doc = pyjson::loads(std::str::from_utf8(&bytes).ok()?)?;
    serde_json::from_str(&pyjson::dumps(&doc)).ok()
}

fn str_entries(m: Option<&Value>) -> Map<String, Value> {
    m.and_then(Value::as_object)
        .map(|m| m.iter().filter(|(_, v)| v.is_string()).map(|(k, v)| (k.clone(), v.clone())).collect())
        .unwrap_or_default()
}

fn strings(v: Option<&Value>) -> Vec<String> {
    v.and_then(Value::as_array)
        .map(|a| a.iter().filter_map(Value::as_str).map(str::to_string).collect())
        .unwrap_or_default()
}

fn text(v: Option<&Value>) -> Option<String> {
    v.and_then(Value::as_str).map(str::to_string)
}

/// `<slug>.json.epoch`, beside the seen file (never inside it): the context boundary SessionStart recorded.
fn load_epoch(seen_dir: &Path, slug: &str) -> Option<(String, String)> {
    let doc = read_doc(&seen_dir.join(format!("{slug}.json.epoch")))?;
    let source = doc.get("source")?.as_str()?.to_string();
    let vouch = doc.get("vouch")?.as_str()?;
    EPOCH_VOUCHES.contains(&vouch).then(|| (source, vouch.to_string()))
}

fn lock(path: &Path) -> Option<LockGuard> {
    LockGuard::exclusive_until(path, Instant::now() + LOCK_WAIT, LOCK_STEP).ok()
}

fn seen_load(seen_dir: &Path, session: &str) -> SeenState {
    let slug = fleetd_infra::text::pk_slug(session, 60);
    let path = seen_dir.join(format!("{slug}.json"));
    let fresh = || {
        let mut s = SeenState::fresh();
        s.epoch = load_epoch(seen_dir, &slug);
        s
    };
    if fs::symlink_metadata(&path).is_err() && !crate::sessionstart::reset_pending(&path) {
        return fresh();
    }
    let held = lock(&seen_dir.join(format!("{slug}.json.lock")));
    // Render treats a deferred drop as absent. Finish it only at settlement under the
    // usual writer lock; if still busy, leave the marker for the next turn.
    if crate::sessionstart::reset_pending(&path) {
        if let Some(guard) = &held {
            let _ = crate::sessionstart::drop_locked_seen(&path, guard);
        }
        return fresh();
    }
    let Some(Value::Object(d)) = read_doc(&path) else {
        return SeenState::fresh();
    };
    let Some(turn) = d.get("turn").and_then(Value::as_i64).filter(|t| *t >= 0) else {
        return SeenState::fresh();
    };
    let Some(raw_fired) = d.get("fired").and_then(Value::as_object) else {
        return SeenState::fresh();
    };
    let fired = raw_fired
        .iter()
        .filter(|(_, v)| {
            v.as_array().is_some_and(|a| a.len() == 2 && a[0].is_i64() && (a[1].is_i64() || a[1].is_f64()))
        })
        .map(|(k, v)| (k.clone(), v.clone()))
        .collect();
    let lines = d
        .get("lines")
        .and_then(Value::as_object)
        .map(|m| {
            m.iter()
                .filter_map(|(k, v)| match v.as_array().map(Vec::as_slice) {
                    Some([a, b]) => Some((k.clone(), (a.as_i64()?, b.as_i64()?))),
                    _ => None,
                })
                .collect()
        })
        .unwrap_or_default();
    let posture = d.get("posture").and_then(Value::as_object).and_then(|raw| {
        let out: Map<String, Value> = ["away", "notice", "ending"]
            .into_iter()
            .filter_map(|key| {
                let arr = raw.get(key)?.as_array()?;
                (arr.len() == 2 && arr.iter().all(|x| x.is_null() || x.is_string()))
                    .then(|| (key.to_string(), Value::Array(arr.clone())))
            })
            .collect();
        (!out.is_empty()).then_some(out)
    });
    let fleet_phase = d.get("fleet_phase").and_then(Value::as_array).and_then(|a| {
        (a.len() == 4
            && a[0].is_string()
            && (a[1].is_null() || a[1].is_string())
            && (a[2].is_null() || a[2].is_i64())
            && (a[3].is_null() || a[3].is_string()))
            .then(|| Value::Array(a.clone()))
    });
    SeenState {
        turn,
        fired,
        fps: str_entries(d.get("fps")),
        pinned: text(d.get("pinned")),
        pinned_turn: d.get("pinned_turn").and_then(Value::as_i64).filter(|t| *t > 0),
        pinned_checkpoint: d.get("pinned_checkpoint").and_then(Value::as_i64).filter(|t| *t > 0),
        pinned_step: d.get("pinned_step").and_then(Value::as_i64).filter(|t| *t >= 0),
        pinned_notices: pinned_notices(&d),
        pinned_lines: strings(d.get("pinned_lines")),
        nudges: str_entries(d.get("nudges")),
        lines,
        epoch: None,
        who: text(d.get("who")),
        subs: strings(d.get("subs")),
        posture,
        posture_notice: said_at(d.get("posture_notice")),
        posture_notice_notices: count_field(&d, "posture_notice_notices"),
        directives: said_at(d.get("directives")),
        state_owes: text(d.get("state_owes")),
        fleet_phase,
        pace5h: text(d.get("pace5h")),
        pace7dhomed: text(d.get("pace7dhomed")),
        pacecoach: text(d.get("pacecoach")),
    }
}

// Failure hints share the prompt ledger's nudge map and its context reset. Store only
// fingerprints, not output or test names. The lookup runs only for a named failure.
fn test_hint_key(payload: &Map<String, Value>, note: &str) -> String {
    let agent = payload.get("agent_id").and_then(Value::as_str).unwrap_or_default();
    format!("test:{}", pinned_digest(&format!("{agent}\0{note}")))
}

/// Only evaluations and staged answers own reservations. A deadline, eviction or failed
/// write releases the key without spending the durable nudge. Never hold the mutex over IO.
#[derive(Clone, Debug, Default)]
pub(crate) struct PendingHints(std::sync::Arc<std::sync::Mutex<BTreeSet<String>>>);

#[derive(Debug)]
pub(crate) struct HintReservation {
    pending: PendingHints,
    key: String,
}

impl Drop for HintReservation {
    fn drop(&mut self) {
        self.pending.0.lock().unwrap_or_else(|e| e.into_inner()).remove(&self.key);
    }
}

impl PendingHints {
    pub(crate) fn census(&self) -> fleetd_infra::heap::Reading {
        fleetd_infra::heap::Reading::new("hooks.pending_hints", "settle/prompt.rs:PendingHints::0", "in-flight hint reservations")
            .read(&self.0, |r, s| r.of(s.len(), s))
    }

    pub(crate) fn reserve(&self, dir: &Path, payload: &Map<String, Value>, note: &str) -> Option<HintReservation> {
        let sid = payload.get("session_id")?.as_str().filter(|s| !s.is_empty())?;
        let slug = fleetd_infra::text::pk_slug(sid, 60);
        let nudge = test_hint_key(payload, note);
        let key = format!("{slug}:{nudge}");
        if !self.0.lock().unwrap_or_else(|e| e.into_inner()).insert(key.clone()) {
            return None;
        }
        let hold = HintReservation { pending: self.clone(), key };
        // Reserve before checking disk: a prior delivery may just have written its ledger.
        let path = dir.join(format!("{slug}.json"));
        if read_doc(&path).is_some_and(|doc| doc["nudges"].get(&nudge).is_some()) {
            return None;
        }
        Some(hold)
    }
}

/// Spend only an actually delivered note. Update just its key under the session lock,
/// without a turn increment or the per-prompt stale-sibling sweep.
pub(crate) fn record_test_hint(env: &Env<'_>, s: &Settlement) {
    let Some(note) = delivered_note(&s.action) else { return };
    let Some(sid) = s.payload.get("session_id").and_then(Value::as_str).filter(|s| !s.is_empty()) else { return };
    let dir = super::inject_seen_dir(env.global_dir, env.settings, env.home);
    let slug = fleetd_infra::text::pk_slug(sid, 60);
    if fs::create_dir_all(&dir).is_err() { return; }
    let Some(_held) = lock(&dir.join(format!("{slug}.json.lock"))) else { return };
    let path = dir.join(format!("{slug}.json"));
    let mut doc = match read_doc(&path) {
        Some(Value::Object(doc)) => doc,
        None if !path.exists() => Map::from_iter([("v".into(), json!(1)), ("turn".into(), json!(0)), ("fired".into(), json!({}))]),
        _ => return,
    };
    let Some(nudges) = doc.entry("nudges").or_insert_with(|| json!({})).as_object_mut() else { return };
    nudges.insert(test_hint_key(&s.payload, &note), json!("shown"));
    write(&path, &pyjson::PyJson::from(&Value::Object(doc)));
}

/// The failed-test note an answer carried, whole: a rerun that prints other values is a new note.
fn delivered_note(action: &str) -> Option<String> {
    let doc: Value = serde_json::from_str(action).ok()?;
    crate::pa_hint::test_failure::delivered(doc["hookSpecificOutput"]["additionalContext"].as_str()?)
}

/// A non-negative counter field in the seen file (defaults to 0 when absent).
fn count_field(d: &Map<String, Value>, key: &str) -> i64 {
    d.get(key).and_then(Value::as_i64).unwrap_or(0).max(0)
}

/// The machine notices since the pinned advice was last said; a seen file without the count (written before it) says 0, so
/// each of its turns counts as one and the advice comes no later than it did.
fn pinned_notices(d: &Map<String, Value>) -> i64 {
    count_field(d, "pinned_notices")
}

/// A `[digest, turn]` pair of the seen file.
fn said_at(v: Option<&Value>) -> Option<(String, i64)> {
    let a = v?.as_array().filter(|a| a.len() == 2)?;
    Some((a[0].as_str()?.to_string(), a[1].as_i64().filter(|t| *t > 0)?))
}

fn ending_pair(v: &Value) -> bool {
    v.as_array().is_some_and(|a| a.len() == 2 && a.iter().all(|x| x.is_null() || x.is_string()))
}

/// Canonical 16-hex-char digest of a rendered pinned advice block, shared between `UserPromptSubmit`
/// and `agy:PreInvocation` wakes so both paths share one per-context seen-state key.
pub(crate) fn pinned_digest(text: &str) -> String {
    fleetd_infra::crypto::sha256_hex(text.as_bytes())[..16].to_string()
}

/// Whether `<slug>.json.epoch` currently marks a post-compaction boundary (`source == "compact"`).
pub(crate) fn is_compact_epoch(seen_dir: &Path, session: &str) -> bool {
    if session.is_empty() {
        return false;
    }
    let slug = fleetd_infra::text::pk_slug(session, 60);
    load_epoch(seen_dir, &slug).is_some_and(|(source, _)| source == "compact")
}

/// Whether `<slug>.json.epoch` marks a completed compaction boundary (`source == "compact"` and not
/// `vouch == "precompact"`). Tool-call delivery waits for completion so Devin's pre-compact tool calls
/// never spend rules in the outgoing context.
pub(crate) fn is_post_compact_epoch(seen_dir: &Path, session: &str) -> bool {
    if session.is_empty() {
        return false;
    }
    let slug = fleetd_infra::text::pk_slug(session, 60);
    load_epoch(seen_dir, &slug).is_some_and(|(source, vouch)| source == "compact" && vouch != "precompact")
}

/// Whether `<slug>.json.epoch` already carries a vouched `SessionStart(compact)` marker.
pub(crate) fn is_vouched_compact_epoch(seen_dir: &Path, session: &str) -> bool {
    if session.is_empty() {
        return false;
    }
    let slug = fleetd_infra::text::pk_slug(session, 60);
    load_epoch(seen_dir, &slug).is_some_and(|(source, vouch)| source == "compact" && vouch == "vouched")
}

pub(crate) fn post_compact_tool_claim_path(seen_dir: &Path, session: &str) -> PathBuf {
    seen_dir.join(format!("{}.json.tool-claim", fleetd_infra::text::pk_slug(session, 60)))
}

/// Atomically claim the one post-compaction tool-call delivery slot for this compaction epoch
/// (`O_CREAT | O_EXCL | O_NOFOLLOW`) BEFORE the reply is built, so parallel tool calls carry
/// the rules at most once. Leaves `<slug>.json` (`heard_pinned`) untouched so a lost reply
/// still lets the next prompt bring the rules.
// writes: fleet's own
pub(crate) fn claim_post_compact_tool(seen_dir: &Path, session: &str) -> bool {
    if session.is_empty() || fs::create_dir_all(seen_dir).is_err() {
        return false;
    }
    let path = post_compact_tool_claim_path(seen_dir, session);
    fleetd_infra::fs::open_no_follow(&path, OpenOptions::new().write(true).create_new(true), true).is_ok()
}

// writes: fleet's own
pub(crate) fn release_post_compact_tool_claim(seen_dir: &Path, session: &str) {
    if !session.is_empty() {
        let _ = fs::remove_file(post_compact_tool_claim_path(seen_dir, session));
    }
}

/// Per-helper seen-state key for a Devin subagent (isolated from the parent session and keeping
/// `agent_id` ahead of `pk_slug`'s 60-char truncation bound).
pub(crate) fn devin_helper_seen_key(session: &str, agent_id: &str) -> String {
    format!("devin-helper.{agent_id}.{session}")
}

/// The pinned advice state this session's context last heard, read from `<inject.seen_dir>/<slug>.json`.
pub(crate) struct HeardPinned {
    digest: String,
    turn: i64,
    pinned_turn: Option<i64>,
    pinned_checkpoint: Option<i64>,
    pinned_step: Option<i64>,
    pinned_notices: i64,
}

impl HeardPinned {
    pub(crate) fn digest_matches(&self, digest: &str) -> bool {
        self.digest == digest
    }
}

/// When unchanged pinned advice is said again: after `turns` prompts that are no machine notice
/// (`inject.pinned_redeliver_every_turns`), at the latest after `notices` machine notices
/// (`inject.pinned_redeliver_every_notices`), so a seat that lives on notices alone still hears it.
#[derive(Clone, Copy, Debug)]
pub(crate) struct Cadence {
    pub(crate) turns: usize,
    pub(crate) notices: usize,
}

/// Shared once-per-context cadence check for unchanged advice blocks (pinned rules and owner posture notice):
/// - digest mismatch -> `false` (content changed, deliver immediately)
/// - `cadence.turns == 0` -> `true` (hold for entire context until boundary or change)
/// - else `true` only while both non-notice turns and machine notices since `last_turn` (this turn included)
///   remain under their cadence; missing/invalid `last_turn` fails safe (`false`).
fn cadence_is_fresh(
    heard_digest: &str,
    digest: &str,
    turn: i64,
    last_turn: Option<i64>,
    since_notices: i64,
    cadence: Cadence,
    notice: bool,
) -> bool {
    if heard_digest != digest {
        return false;
    }
    if cadence.turns == 0 {
        return true;
    }
    let Some(last_turn) = last_turn else {
        return false;
    };
    let next_turn = turn.saturating_add(1);
    if last_turn <= 0 || next_turn < last_turn {
        return false;
    }
    let within = |n: i64, every: usize| n < i64::try_from(every).unwrap_or(i64::MAX);
    let notices = since_notices.saturating_add(i64::from(notice));
    within(next_turn.saturating_sub(last_turn).saturating_sub(notices), cadence.turns)
        && within(notices, cadence.notices.max(1))
}

impl HeardPinned {
    /// Whether `digest` is still fresh in this context under `cadence`, on a turn that is a machine `notice` or not:
    /// - digest mismatch -> `false` (store changed, deliver immediately)
    /// - `cadence.turns == 0` -> `true` (hold for entire context until boundary or store change)
    /// - else `true` only while both counts since `pinned_turn`, this turn included, are under their cadence;
    ///   missing or invalid `pinned_turn` fails safe (`false`) so legacy seen files re-deliver and stamp it.
    pub(crate) fn is_fresh(&self, digest: &str, cadence: Cadence, notice: bool) -> bool {
        cadence_is_fresh(&self.digest, digest, self.turn, self.pinned_turn, self.pinned_notices, cadence, notice)
    }

    /// Whether this seen record already reflects a pinned delivery at or after `checkpoint_step`.
    pub(crate) fn pinned_checkpoint_covered(&self, checkpoint_step: i64) -> bool {
        self.pinned_checkpoint.is_some_and(|prev| prev >= checkpoint_step)
    }

    /// Whether an AGY transcript `CHECKPOINT` compaction boundary has occurred since pinned advice
    /// was last delivered in this conversation.
    pub(crate) fn checkpoint_crossed(
        &self,
        obs: Option<crate::adapters::AgyTranscriptCheckpoint>,
    ) -> bool {
        let Some(obs) = obs else {
            return false;
        };
        match obs {
            crate::adapters::AgyTranscriptCheckpoint::Unread => true,
            crate::adapters::AgyTranscriptCheckpoint::Read {
                latest_checkpoint,
                earliest_step,
                truncated,
                ..
            } => match latest_checkpoint {
                Some(cp) => self.pinned_checkpoint.is_none_or(|prev| cp > prev),
                None => {
                    if self.pinned_checkpoint.is_some_and(|prev| prev > 0) {
                        return true;
                    }
                    if truncated {
                        !self
                            .pinned_step
                            .is_some_and(|ps| earliest_step.is_some_and(|es| es <= ps))
                    } else {
                        false
                    }
                }
            },
        }
    }
}

pub(crate) fn heard_pinned(seen_dir: &Path, session: &str) -> Result<Option<HeardPinned>, String> {
    if session.is_empty() {
        return Ok(None);
    }
    let path = seen_dir.join(format!("{}.json", fleetd_infra::text::pk_slug(session, 60)));
    if crate::sessionstart::reset_pending(&path) {
        return Ok(None);
    }
    match fs::symlink_metadata(&path) {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(format!("{}: {e}", path.display())),
        Ok(_) => {}
    }
    let Some(Value::Object(d)) = read_doc(&path) else {
        return Err(format!("{} does not read as a seen document", path.display()));
    };
    let Some(digest) = text(d.get("pinned")) else {
        return Ok(None);
    };
    let Some(turn) = d.get("turn").and_then(Value::as_i64).filter(|t| *t >= 0) else {
        return Err(format!("{} has missing or invalid turn", path.display()));
    };
    let pinned_turn = d.get("pinned_turn").and_then(Value::as_i64).filter(|t| *t > 0);
    let pinned_checkpoint = d.get("pinned_checkpoint").and_then(Value::as_i64).filter(|t| *t > 0);
    let pinned_step = d.get("pinned_step").and_then(Value::as_i64).filter(|t| *t >= 0);
    Ok(Some(HeardPinned {
        digest,
        turn,
        pinned_turn,
        pinned_checkpoint,
        pinned_step,
        pinned_notices: pinned_notices(&d),
    }))
}

/// The posture memo's `ending` pair this session's context last heard, for the prompt chain's posture lane: one small
/// file under `inject.seen_dir`, read without its lock and without any ledger, so a call costs one open and one parse.
/// Ok(None): no seen file (a fresh context; the SessionStart boundary drops it) or no pair in it yet. Err: a seen file
/// that is there but does not read, which the lane answers by saying its line (never by staying silent).
pub(crate) fn heard_ending(seen_dir: &Path, session: &str) -> Result<Option<Value>, String> {
    let path = seen_dir.join(format!("{}.json", fleetd_infra::text::pk_slug(session, 60)));
    if crate::sessionstart::reset_pending(&path) {
        return Ok(None);
    }
    match fs::symlink_metadata(&path) {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(format!("{}: {e}", path.display())),
        Ok(_) => {}
    }
    let Some(Value::Object(d)) = read_doc(&path) else {
        return Err(format!("{} does not read as a seen document", path.display()));
    };
    Ok(d.get("posture").and_then(|p| p.get("ending")).filter(|v| ending_pair(v)).cloned())
}

/// Drop the `ending` pair, so the next passive prompt says the ending whole again.
pub(crate) fn forget_ending(seen_dir: &Path, session: &str) {
    let mut seen = seen_load(seen_dir, session);
    if seen.posture.as_mut().and_then(|p| p.remove("ending")).is_some() {
        seen_save(seen_dir, session, &seen, &now_iso());
    }
}

pub(crate) fn heard_state_owes(seen_dir: &Path, session: &str) -> Option<String> {
    if session.is_empty() {
        return None;
    }
    let path = seen_dir.join(format!("{}.json", fleetd_infra::text::pk_slug(session, 60)));
    if crate::sessionstart::reset_pending(&path) {
        return None;
    }
    let Some(Value::Object(d)) = read_doc(&path) else {
        return None;
    };
    text(d.get("state_owes")).filter(|d| !d.is_empty())
}

pub(crate) fn heard_posture_notice(
    seen_dir: &Path,
    session: &str,
    digest: &str,
    cadence: Cadence,
    notice: bool,
) -> bool {
    if session.is_empty() {
        return false;
    }
    let path = seen_dir.join(format!("{}.json", fleetd_infra::text::pk_slug(session, 60)));
    if crate::sessionstart::reset_pending(&path) {
        return false;
    }
    let Some(Value::Object(d)) = read_doc(&path) else { return false };
    let (Some((heard_digest, at)), Some(turn)) = (
        said_at(d.get("posture_notice")),
        d.get("turn").and_then(Value::as_i64).filter(|t| *t >= 0),
    ) else {
        return false;
    };
    let since_notices = count_field(&d, "posture_notice_notices");
    cadence_is_fresh(&heard_digest, digest, turn, Some(at), since_notices, cadence, notice)
}

/// Whether this context heard `said` (the open directives, crate::facts::ownerwords::directives_in) fewer than `every`
/// prompt events ago. No seen file, one that does not read, or a changed list answers false: the lines are said.
pub(crate) fn heard_directives(seen_dir: &Path, session: &str, said: &str, every: usize) -> bool {
    let path = seen_dir.join(format!("{}.json", fleetd_infra::text::pk_slug(session, 60)));
    if session.is_empty() || crate::sessionstart::reset_pending(&path) {
        return false;
    }
    let Some(Value::Object(d)) = read_doc(&path) else { return false };
    let (Some((digest, at)), Some(turn)) = (said_at(d.get("directives")), d.get("turn").and_then(Value::as_i64)) else { return false };
    let since = turn.saturating_add(1).saturating_sub(at);
    digest == pinned_digest(said) && since > 0 && since < i64::try_from(every).unwrap_or(i64::MAX)
}

/// Previously fired JIT entries in this context: `typed_id -> (last_score, content_fp)`.
/// Unreadable or absent seen file returns an empty map (fail-open: render whole).
pub(crate) fn seen_jit(seen_dir: &Path, session: &str) -> BTreeMap<String, (f64, Option<String>)> {
    if session.is_empty() {
        return BTreeMap::new();
    }
    let path = seen_dir.join(format!("{}.json", fleetd_infra::text::pk_slug(session, 60)));
    if crate::sessionstart::reset_pending(&path) {
        return BTreeMap::new();
    }
    let Some(Value::Object(d)) = read_doc(&path) else {
        return BTreeMap::new();
    };
    let fps = d.get("fps").and_then(Value::as_object);
    let mut out = BTreeMap::new();
    if let Some(fired) = d.get("fired").and_then(Value::as_object) {
        for (id, v) in fired {
            if let Some(arr) = v.as_array() {
                if arr.len() == 2 {
                    if let Some(score) = arr[1].as_f64().or_else(|| arr[1].as_i64().map(|i| i as f64)) {
                        let fp = fps
                            .and_then(|m| m.get(id))
                            .and_then(Value::as_str)
                            .map(str::to_string);
                        out.insert(id.clone(), (score, fp));
                    }
                }
            }
        }
    }
    out
}

fn seen_save(seen_dir: &Path, session: &str, seen: &SeenState, ts: &str) {
    seen_save_with_reset(seen_dir, session, seen, ts, false);
}

// writes: fleet's own
fn seen_save_with_reset(seen_dir: &Path, session: &str, seen: &SeenState, ts: &str, clear_reset: bool) {
    let lines: Map<String, Value> = seen
        .lines
        .iter()
        .filter(|(_, (_, b))| seen.turn.saturating_sub(*b) < REPEAT_WINDOW_TURNS)
        .map(|(fp, (a, b))| (fp.clone(), json!([a, b])))
        .collect();
    let subs: Vec<&String> = seen.subs.iter().skip(seen.subs.len().saturating_sub(SUBS_KEEP)).collect();
    let mut out = json!({
        "v": 1,
        "ts": ts,
        "turn": seen.turn,
        "pinned": seen.pinned,
        "pinned_lines": seen.pinned_lines,
        "nudges": seen.nudges,
        "fired": seen.fired,
        "fps": seen.fps,
        "lines": lines,
        "who": seen.who,
        "subs": subs,
        "posture": seen.posture,
        "directives": seen.directives,
        "fleet_phase": seen.fleet_phase,
    });
    if let Some(ref pn) = seen.posture_notice {
        out["posture_notice"] = json!(pn);
    }
    if let Some(ref d) = seen.state_owes {
        out["state_owes"] = json!(d);
    }
    if seen.posture_notice_notices > 0 {
        out["posture_notice_notices"] = json!(seen.posture_notice_notices);
    }
    if let Some(t) = seen.pinned_turn {
        out["pinned_turn"] = json!(t);
    }
    if seen.pinned_notices > 0 {
        out["pinned_notices"] = json!(seen.pinned_notices);
    }
    if let Some(cp) = seen.pinned_checkpoint {
        out["pinned_checkpoint"] = json!(cp);
    }
    if let Some(step) = seen.pinned_step {
        out["pinned_step"] = json!(step);
    }
    for (key, value) in [("pace5h", &seen.pace5h), ("pace7dhomed", &seen.pace7dhomed), ("pacecoach", &seen.pacecoach)] {
        if let Some(v) = value {
            out[key] = Value::String(v.clone());
        }
    }
    let Some(doc) = pyjson::loads(&out.to_string()) else {
        return;
    };
    let slug = fleetd_infra::text::pk_slug(session, 60);
    let target = seen_dir.join(format!("{slug}.json"));
    if target.is_dir() || fs::create_dir_all(seen_dir).is_err() {
        return;
    }
    {
        let Some(held) = lock(&seen_dir.join(format!("{slug}.json.lock"))) else {
            return;
        };
        // Only a caller that intentionally skipped `seen_load` after resetting context
        // (`record_agy_wake(..., reset_seen = true)`) clears a pending `.json.reset` here.
        // Ordinary saves keep `.json.reset` intact so a slow pre-compact writer cannot
        // wipe out a deferred compaction reset.
        if clear_reset
            && crate::sessionstart::reset_pending(&target)
            && !crate::sessionstart::drop_locked_seen(&target, &held)
        {
            return;
        }
        write(&target, &doc);
    }
    // The stale-sibling sweep: a seen file untouched past its TTL goes, unless its own writer holds it.
    let now = SystemTime::now();
    let Ok(dir) = fs::read_dir(seen_dir) else {
        return;
    };
    for entry in dir.flatten() {
        let p = entry.path();
        if p == target || p.extension().and_then(|s| s.to_str()) != Some("json") {
            continue;
        }
        let Ok(_held) = LockGuard::try_exclusive(&PathBuf::from(format!("{}.lock", p.display()))) else {
            continue;
        };
        let stale = fs::symlink_metadata(&p)
            .and_then(|m| m.modified())
            .is_ok_and(|m| now.duration_since(m).unwrap_or_default() > SEEN_TTL);
        if stale {
            let _ = fs::remove_file(&p);
        }
    }
}

// ---------- the row's context ----------

fn realpath_lossy(raw: &str, home: Option<&str>) -> String {
    let expanded = match (raw.strip_prefix("~/"), home.filter(|h| !h.is_empty())) {
        (Some(rest), Some(h)) => format!("{}/{rest}", h.trim_end_matches('/')),
        _ => raw.to_string(),
    };
    fs::canonicalize(&expanded).map(|p| p.to_string_lossy().into_owned()).unwrap_or(expanded)
}

fn sample_context(
    session: &str,
    cwd: Option<&str>,
    home: Option<&str>,
    words: &BTreeMap<String, String>,
) -> (i64, Map<String, Value>, Map<String, Value>, Option<&'static str>) {
    let word = |k: &str| words.get(k).map(|s| s.trim()).unwrap_or("");
    let explicit = word("FLEET_AGENT_HARNESS").to_ascii_lowercase();
    let (harness, source) = if !explicit.is_empty() {
        let ok = explicit.len() <= 64 && explicit.bytes().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-'));
        if ok {
            (Some(explicit), Some("FLEET_AGENT_HARNESS"))
        } else {
            (None, None)
        }
    } else if words.get("PI_CODING_AGENT").is_some_and(|s| s.eq_ignore_ascii_case("true")) {
        (Some("pi".to_string()), Some("PI_CODING_AGENT"))
    } else if !word("CLAUDE_CODE_SESSION_ID").is_empty() || !word("CLAUDECODE").is_empty() {
        (Some("claude".to_string()), Some("claude-runtime"))
    } else {
        (None, None)
    };
    if source == Some("claude-runtime") {
        return (3, Map::new(), Map::new(), Some("agent-runtime-unavailable"));
    }
    let mut context = Map::new();
    let mut sources = Map::new();
    if !session.is_empty() {
        context.insert("session".into(), json!(session));
        sources.insert("session".into(), json!("hook-json"));
    }
    if let Some(c) = cwd.filter(|c| Path::new(c).is_absolute()) {
        context.insert("cwd".into(), json!(realpath_lossy(c, home)));
        sources.insert("cwd".into(), json!("hook-json"));
    }
    if let (Some(h), Some(src)) = (harness, source) {
        let home_key = match h.as_str() {
            "codex" => Some("CODEX_HOME"),
            "pi" => Some("PI_CODING_AGENT_DIR"),
            _ => None,
        };
        context.insert("harness".into(), json!(h));
        sources.insert("harness".into(), json!(src));
        if let Some(key) = home_key.filter(|k| !word(k).is_empty()) {
            context.insert("config_home".into(), json!(realpath_lossy(word(key), home)));
            sources.insert("config_home".into(), json!(key));
        }
    }
    (2, context, sources, None)
}

fn hook_probe(payload: &Map<String, Value>) -> Option<Map<String, Value>> {
    let mut out = Map::new();
    if let Some(v) = payload.get("source") {
        let s = match v {
            Value::String(s) => s.clone(),
            Value::Null => "None".to_string(),
            other => other.to_string(),
        };
        out.insert("source".into(), json!(s.chars().take(32).collect::<String>()));
    }
    let mut extra: Vec<&String> =
        payload.keys().filter(|k| k.as_str() != "source" && !HOOK_KNOWN_KEYS.contains(&k.as_str())).collect();
    extra.sort();
    extra.truncate(12);
    if !extra.is_empty() {
        out.insert("extra".into(), json!(extra));
    }
    (!out.is_empty()).then_some(out)
}

pub(crate) fn bg_result(prompt: &str) -> bool {
    let t = prompt.trim_start();
    if !t.starts_with(NOTICE_OPEN) || t.contains("[Monitor expired after ") {
        return false;
    }
    if t.contains("<status>completed</status>")
        && t.contains("<summary>Agent \"")
        && (t.contains("\" finished</summary>") || t.contains("\" completed</summary>"))
        && t.contains("<result>")
    {
        return false;
    }
    if let Some(start) = t.find("<event>") {
        let rest = &t[start + 7..];
        let body = rest.find("</event>").map_or(rest, |end| &rest[..end]);
        if body.lines().map(str::trim).any(|l| (l.starts_with("[fleet chat") || l.starts_with("[fab chat")) && l.contains('→')) {
            return false;
        }
    }
    true
}

fn whisper_enabled(prompt: &str, inject_enabled: bool) -> bool {
    inject_enabled && !bg_result(prompt)
}

/// True when a machine-envelope prompt is a fresh peer chat wake or subagent handback (`moments.py` `PEER`/`HANDBACK`/`AGENT_MSG`).
pub(crate) fn is_peer_wake_or_handback(prompt: &str, now: f64) -> bool {
    matches!(classify_arrival(prompt, None, now).kind, PEER | HANDBACK | AGENT_MSG)
}

// ---------- the rendered sample ----------

#[derive(Debug, Clone, Default, PartialEq)]
pub struct Rendered {
    pub whisper: usize,
    /// The aftlog reading the whisper lane carried, marked delivered once the answer has left.
    pub aftlog: Option<String>,
    pub pinned: usize,
    pub reflex: usize,
    pub posture: usize,
    pub state: usize,
    pub jit: usize,
    pub pinned_block: Option<String>,
    pub pinned_checkpoint: Option<i64>,
    pub pinned_step: Option<i64>,
    pub words: BTreeMap<String, String>,
    pub project: Option<String>,
    pub has_project: bool,
    pub seat: Option<String>,
    pub fired: Vec<String>,
    /// Delivered IDs split by lane for the inject ledger's `fired` block (`pinned`, `jit`, `reflex`).
    pub fired_pinned: Vec<String>,
    pub fired_jit: Vec<String>,
    pub fired_reflex: Vec<String>,
    /// Final delivered contextual notes `(candidate_id, normalized_note)` offered to the relevance observer.
    pub score_candidates: Vec<(String, String)>,
    pub withheld_budget: Vec<String>,
    pub withheld_cap: Vec<String>,
    pub withheld_cooled: Vec<String>,
    pub withheld_static: Vec<String>,
    pub in_context: usize,
    pub posture_ending: Option<Value>,
    /// The passive ending as this answer says it, for the background budget to leave alone (never settled).
    pub(crate) ending: Option<String>,
    /// A quiet seat's ending in short, said when this answer carries the owner's notice and no `ending` (never settled).
    pub(crate) ending_short: Option<String>,
    /// The digest of the owner posture notice (`owner-notice`) this answer says, settled once the answer has left.
    pub(crate) posture_notice: Option<String>,
    /// The digest of the open owner directives this answer says, written into the seen file once the answer has left.
    pub(crate) directives: Option<String>,
    pub(crate) state_owes: Option<String>,
    /// Characters the passive-ending posture line ran past `hooktext.posture_line_chars`, if any (never truncates).
    pub posture_over_budget: Option<usize>,
    /// Delivered JIT entries `(typed_id, score, content_fp)` recorded into `seen.fired` / `seen.fps` after the answer leaves.
    pub(crate) jit_delivered: Vec<(String, f64, String)>,
    /// Staged ghost-tip pilot log/trace/follow-up payload settled once the answer has left (`ghosttip::settle_after`).
    pub(crate) ghost_tip: Option<Value>,
    /// The digest of the first-turn message after a compaction (crate::powercompact::practices) this answer carried,
    /// removed once the answer has left with it.
    pub(crate) first_turn: Option<String>,
    /// The guard this answer named to its seat (crate::refusaltell), latched once the answer has left with it.
    pub(crate) refusal_tell: Option<String>,
    /// How this prompt's `inject.seat_lookup` run ended (crate::lookup), counted per seat in the inject ledger.
    pub(crate) lookup: Option<String>,
}

impl Rendered {
    /// The `whisper_after` effect this sample travels in, from the answer to its settlement.
    pub fn effect(&self) -> Option<ValidatedEffect> {
        let jit_delivered: Vec<Value> = self
            .jit_delivered
            .iter()
            .map(|(id, score, fp)| json!([id, score, fp]))
            .collect();
        ValidatedEffect::from_value(&json!({
            "op": WHISPER_AFTER,
            "args": {
                "rendered": {
                    "whisper": self.whisper,
                    "aftlog": self.aftlog,
                    "pinned": self.pinned,
                    "reflex": self.reflex,
                    "posture": self.posture,
                    "state": self.state,
                    "jit": self.jit,
                    "pinned_block": self.pinned_block,
                    "pinned_checkpoint": self.pinned_checkpoint,
                    "pinned_step": self.pinned_step,
                    "words": self.words,
                    "project": self.project,
                    "seat": self.seat,
                    "fired": self.fired,
                    "fired_pinned": self.fired_pinned,
                    "fired_jit": self.fired_jit,
                    "fired_reflex": self.fired_reflex,
                    "score_candidates": self
                        .score_candidates
                        .iter()
                        .map(|(id, note)| json!([id, note]))
                        .collect::<Vec<_>>(),
                    "withheld_budget": self.withheld_budget,
                    "withheld_cap": self.withheld_cap,
                    "withheld_cooled": self.withheld_cooled,
                    "withheld_static": self.withheld_static,
                    "in_context": self.in_context,
                    "posture_ending": self.posture_ending,
                    "posture_notice": self.posture_notice,
                    "directives": self.directives,
                    "state_owes": self.state_owes,
                    "jit_delivered": jit_delivered,
                    "ghost_tip": self.ghost_tip,
                    "first_turn": self.first_turn,
                    "refusal_tell": self.refusal_tell,
                    "lookup": self.lookup,
                },
            },
        }))
        .ok()
    }

    fn of(effect: &ValidatedEffect) -> Option<Self> {
        let r = effect.args.get("rendered")?;
        let n = |k: &str| r.get(k).and_then(Value::as_u64).unwrap_or(0) as usize;
        let jit_delivered = r
            .get("jit_delivered")
            .and_then(Value::as_array)
            .map(|arr| {
                arr.iter()
                    .filter_map(|item| {
                        let a = item.as_array()?;
                        if a.len() == 3 {
                            let id = a[0].as_str()?.to_string();
                            let score = a[1].as_f64().or_else(|| a[1].as_i64().map(|i| i as f64))?;
                            let fp = a[2].as_str()?.to_string();
                            Some((id, score, fp))
                        } else {
                            None
                        }
                    })
                    .collect()
            })
            .unwrap_or_default();
        Some(Self {
            whisper: n("whisper"),
            aftlog: text(r.get("aftlog")),
            pinned: n("pinned"),
            reflex: n("reflex"),
            posture: n("posture"),
            state: n("state"),
            jit: n("jit"),
            pinned_block: text(r.get("pinned_block")),
            pinned_checkpoint: r.get("pinned_checkpoint").and_then(Value::as_i64).filter(|t| *t > 0),
            pinned_step: r.get("pinned_step").and_then(Value::as_i64).filter(|t| *t >= 0),
            words: r
                .get("words")
                .and_then(Value::as_object)
                .map(|m| m.iter().filter_map(|(k, v)| Some((k.clone(), v.as_str()?.to_string()))).collect())
                .unwrap_or_default(),
            project: text(r.get("project")),
            has_project: r.get("project").is_some(),
            seat: text(r.get("seat")),
            fired: strings(r.get("fired")),
            fired_pinned: strings(r.get("fired_pinned")),
            fired_jit: strings(r.get("fired_jit")),
            fired_reflex: strings(r.get("fired_reflex")),
            score_candidates: r
                .get("score_candidates")
                .and_then(Value::as_array)
                .map(|arr| {
                    arr.iter()
                        .filter_map(|item| {
                            let pair = item.as_array()?;
                            if pair.len() == 2 {
                                Some((pair[0].as_str()?.to_string(), pair[1].as_str()?.to_string()))
                            } else {
                                None
                            }
                        })
                        .collect()
                })
                .unwrap_or_default(),
            withheld_budget: strings(r.get("withheld_budget")),
            withheld_cap: strings(r.get("withheld_cap")),
            withheld_cooled: strings(r.get("withheld_cooled")),
            withheld_static: strings(r.get("withheld_static")),
            in_context: n("in_context"),
            posture_ending: r.get("posture_ending").filter(|v| ending_pair(v)).cloned(),
            posture_over_budget: None,
            ending: None,
            ending_short: None,
            posture_notice: text(r.get("posture_notice")),
            directives: text(r.get("directives")),
            state_owes: text(r.get("state_owes")),
            jit_delivered,
            ghost_tip: r.get("ghost_tip").filter(|v| v.is_object()).cloned(),
            first_turn: text(r.get("first_turn")),
            refusal_tell: text(r.get("refusal_tell")),
            lookup: text(r.get("lookup")),
        })
    }
}

/// The context the answer delivered, in UTF-8 bytes: its `additionalContext` (Claude/Devin),
/// `injectSteps[0].systemMessage.systemMessage` (agy), or `additional_context` (Cursor) when JSON,
/// else its plain text.
fn delivered_bytes(action: &str) -> usize {
    let t = action.trim();
    if t.starts_with('{') {
        if let Ok(Value::Object(doc)) = fleetd_infra::json::decode::<Value>(t.as_bytes()) {
            let text = doc
                .get("hookSpecificOutput")
                .and_then(|h| h.get("additionalContext"))
                .and_then(Value::as_str)
                .or_else(|| {
                    doc.get("injectSteps")
                        .and_then(Value::as_array)
                        .and_then(|steps| steps.first())
                        .and_then(|step| step.get("systemMessage"))
                        .and_then(|sm| sm.get("systemMessage"))
                        .and_then(Value::as_str)
                })
                .or_else(|| doc.get("additional_context").and_then(Value::as_str));
            return text.map_or(0, |c| c.trim_end_matches('\n').len());
        }
    }
    t.trim_end_matches('\n').len()
}

// ---------- the appends ----------

/// One line appended under the ledger's writer lock, rotating to `.1` first when it would pass `max`.
// writes: fleet's own
fn append_rotating(path: &Path, data: &[u8], max: u64, lock_path: Option<&Path>) {
    let Some(parent) = path.parent() else {
        return;
    };
    if fs::create_dir_all(parent).is_err() {
        return;
    }
    let _held = match lock_path {
        Some(lp) => match lock(lp) {
            Some(held) => Some(held),
            None => return,
        },
        None => None,
    };
    if fs::symlink_metadata(path).is_ok_and(|m| m.is_file() && m.len().saturating_add(data.len() as u64) > max) {
        let _ = fs::rename(path, format!("{}.1", path.display()));
    }
    let mut options = OpenOptions::new();
    options.append(true).create(true).mode(0o600);
    let Ok(mut f) = open_no_follow(path, &mut options, true) else {
        return;
    };
    if f.metadata().is_ok_and(|m| m.is_file()) {
        let _ = f.write_all(data);
    }
}

// ---------- the prompt census ----------

fn census_forms(text: &str) -> BTreeSet<String> {
    let low = text.to_lowercase();
    let bytes = low.as_bytes();
    let mut forms = BTreeSet::new();
    let mut i = 0;
    while i < bytes.len() {
        if !bytes[i].is_ascii_alphanumeric() {
            i += 1;
            continue;
        }
        let start = i;
        loop {
            let part = i;
            while i < bytes.len() && bytes[i].is_ascii_alphanumeric() {
                i += 1;
            }
            let word = &low[part..i];
            forms.insert(word.to_owned());
            if word.bytes().all(|b| b.is_ascii_alphabetic()) {
                for suffix in ["ing", "es", "ed", "s"] {
                    if let Some(stem) = word.strip_suffix(suffix).filter(|s| s.len() >= 4) {
                        forms.insert(stem.to_owned());
                    }
                }
            }
            if i + 1 >= bytes.len() || !matches!(bytes[i], b'-' | b'\'') || !bytes[i + 1].is_ascii_alphanumeric() {
                break;
            }
            i += 1;
        }
        forms.insert(low[start..i].to_owned());
    }
    forms
}

fn census_read(path: &Path) -> (i64, BTreeMap<String, i64>) {
    let Some(pyjson::PyJson::Object(doc)) = read(path) else {
        return (0, BTreeMap::new());
    };
    let Some(turns) = doc.iter().find(|(k, _)| k == "turns").and_then(|(_, v)| match v {
        pyjson::PyJson::Int(d) => d.parse::<i64>().ok().filter(|n| *n >= 0),
        _ => None,
    }) else {
        return (0, BTreeMap::new());
    };
    let Some(pyjson::PyJson::Object(raw_df)) = doc.iter().find(|(k, _)| k == "df").map(|(_, v)| v) else {
        return (0, BTreeMap::new());
    };
    let mut df = BTreeMap::new();
    for (k, v) in raw_df {
        let pyjson::PyJson::Int(d) = v else {
            return (0, BTreeMap::new());
        };
        let Ok(c) = d.parse::<i64>() else {
            return (0, BTreeMap::new());
        };
        df.insert(k.clone(), c);
    }
    (turns, df)
}

const PROMPT_CENSUS_CACHE_CAP: usize = 16;
const PROMPT_CENSUS_PROBE: usize = 64;
/// Nanoseconds per second for comparing POSIX `(sec, nsec)` timestamps in `i128` against
/// `unix_now_ns()` without truncation or overflow.
const NANOS_PER_SEC: i128 = 1_000_000_000;
type PromptCensusStamp = (u64, u64, u64, i128, i128);

struct PromptCensusEntry {
    stamp: PromptCensusStamp,
    head_probe: [u8; PROMPT_CENSUS_PROBE],
    head_len: u8,
    tail_probe: [u8; PROMPT_CENSUS_PROBE],
    tail_len: u8,
    turns: i64,
    df: BTreeMap<String, i64>,
    approx_bytes: usize,
}

static PROMPT_CENSUS_CACHE: OnceLock<Mutex<Vec<(PathBuf, PromptCensusEntry)>>> = OnceLock::new();

fn prompt_census_cache() -> &'static Mutex<Vec<(PathBuf, PromptCensusEntry)>> {
    PROMPT_CENSUS_CACHE.get_or_init(Default::default)
}

fn prompt_census_stamp(meta: &fs::Metadata) -> Option<PromptCensusStamp> {
    if !meta.file_type().is_file() {
        return None;
    }
    let mtime_ns = i128::from(meta.mtime())
        .checked_mul(NANOS_PER_SEC)?
        .checked_add(i128::from(meta.mtime_nsec()))?;
    let ctime_ns = i128::from(meta.ctime())
        .checked_mul(NANOS_PER_SEC)?
        .checked_add(i128::from(meta.ctime_nsec()))?;
    Some((meta.dev(), meta.ino(), meta.size(), mtime_ns, ctime_ns))
}

fn prompt_census_probes(bytes: &[u8]) -> ([u8; PROMPT_CENSUS_PROBE], u8, [u8; PROMPT_CENSUS_PROBE], u8) {
    let mut head = [0u8; PROMPT_CENSUS_PROBE];
    let head_len = bytes.len().min(PROMPT_CENSUS_PROBE);
    head[..head_len].copy_from_slice(&bytes[..head_len]);
    let mut tail = [0u8; PROMPT_CENSUS_PROBE];
    let tail_len = bytes.len().min(PROMPT_CENSUS_PROBE);
    tail[..tail_len].copy_from_slice(&bytes[bytes.len() - tail_len..]);
    (head, head_len as u8, tail, tail_len as u8)
}

fn verify_prompt_census_probes(
    path: &Path,
    expected_stamp: PromptCensusStamp,
    head: &[u8],
    tail: &[u8],
) -> std::io::Result<bool> {
    let mut f = open_no_follow(path, OpenOptions::new().read(true), true)?;
    let meta = f.metadata()?;
    if prompt_census_stamp(&meta) != Some(expected_stamp) {
        return Ok(false);
    }
    let size = meta.len();
    if (head.len() as u64) > size || (tail.len() as u64) > size {
        return Ok(false);
    }
    let mut got_head = [0u8; PROMPT_CENSUS_PROBE];
    if !head.is_empty() {
        f.read_exact(&mut got_head[..head.len()])?;
        if &got_head[..head.len()] != head {
            return Ok(false);
        }
    }
    if !tail.is_empty() {
        let start = size - tail.len() as u64;
        f.seek(SeekFrom::Start(start))?;
        let mut got_tail = [0u8; PROMPT_CENSUS_PROBE];
        f.read_exact(&mut got_tail[..tail.len()])?;
        if &got_tail[..tail.len()] != tail {
            return Ok(false);
        }
    }
    Ok(true)
}

fn evict_prompt_census_cache(path: &Path) {
    if let Some(cache) = PROMPT_CENSUS_CACHE.get() {
        cache.lock().unwrap_or_else(|e| e.into_inner()).retain(|(p, _)| p != path);
    }
}

fn put_prompt_census_cache(
    path: PathBuf,
    stamp: PromptCensusStamp,
    bytes: &[u8],
    turns: i64,
    df: BTreeMap<String, i64>,
) {
    let (head_probe, head_len, tail_probe, tail_len) = prompt_census_probes(bytes);
    let df_bytes: usize = df
        .keys()
        .map(|k| k.capacity().saturating_add(std::mem::size_of::<(String, i64)>()))
        .sum();
    let approx_bytes = path
        .as_os_str()
        .len()
        .saturating_add(df_bytes)
        .saturating_add(std::mem::size_of::<PromptCensusEntry>());
    let mut held = prompt_census_cache().lock().unwrap_or_else(|e| e.into_inner());
    fleetd_infra::filecache::hold_newest(&mut held, PROMPT_CENSUS_CACHE_CAP, (
        path,
        PromptCensusEntry {
            stamp,
            head_probe,
            head_len,
            tail_probe,
            tail_len,
            turns,
            df,
            approx_bytes,
        },
    ), |a, b| a.0 == b.0);
}

/// Process-wide heap census reading for the bounded stat-keyed `prompt-census.json` cache.
pub(crate) fn census() -> Vec<fleetd_infra::heap::Reading> {
    use fleetd_infra::heap::Reading;
    let base = Reading::new(
        "hooks.settle.prompt_census",
        "settle/prompt.rs:PROMPT_CENSUS_CACHE",
        "PROMPT_CENSUS_CACHE_CAP (16) stat+probe-keyed prompt-census.json cache",
    )
    .bound(PROMPT_CENSUS_CACHE_CAP);
    match PROMPT_CENSUS_CACHE.get() {
        Some(m) => vec![base.read(m, |r, held| {
            let bytes: usize = held
                .capacity()
                .saturating_mul(std::mem::size_of::<(PathBuf, PromptCensusEntry)>())
                .saturating_add(held.iter().map(|(_, e)| e.approx_bytes).sum::<usize>());
            r.entries(held.len()).bytes(bytes as u64)
        })],
        None => vec![base.entries(0).bytes(0)],
    }
}

/// Read `(turns, df)` for `prompt-census.json` using the bounded stat+probe cache when valid
/// under `prompt-census.json.lock`, falling back to full [`census_read`] on any miss or mismatch.
///
/// Every hit re-checks the head/tail probes: an entry is only ever cached right after this process
/// wrote the file, inside git's racy-clean window, so its stamp alone never proves the bytes (a second
/// write in the same timestamp tick keeps it). The window passing later does not make that stamp any
/// truer (`fleetd_infra::filecache`, `Census::load_cached` and `reply_cache` trust only a stamp that
/// was already settled when they read it).
fn census_read_cached(path: &Path) -> (i64, BTreeMap<String, i64>) {
    let Some(stamp) = fs::symlink_metadata(path).ok().and_then(|m| prompt_census_stamp(&m)) else {
        evict_prompt_census_cache(path);
        return census_read(path);
    };
    let candidate = {
        let mut held = prompt_census_cache().lock().unwrap_or_else(|e| e.into_inner());
        if let Some(pos) = held.iter().position(|(p, _)| p == path) {
            if held[pos].1.stamp == stamp {
                let entry = held.remove(pos);
                let out = (
                    entry.1.head_probe,
                    entry.1.head_len,
                    entry.1.tail_probe,
                    entry.1.tail_len,
                    entry.1.turns,
                    entry.1.df.clone(),
                );
                held.push(entry);
                Some(out)
            } else {
                held.remove(pos);
                None
            }
        } else {
            None
        }
    };
    if let Some((head, head_len, tail, tail_len, turns, df)) = candidate {
        if matches!(
            verify_prompt_census_probes(path, stamp, &head[..head_len as usize], &tail[..tail_len as usize]),
            Ok(true)
        ) {
            return (turns, df);
        }
        evict_prompt_census_cache(path);
    }
    census_read(path)
}

fn record_census(state_dir: &Path, substance: &str) {
    const WINDOW: i64 = 4000;
    const CAP: usize = 6000;

    let forms = census_forms(substance);
    if forms.is_empty() || fs::create_dir_all(state_dir).is_err() {
        return;
    }
    let Some(_held) = lock(&state_dir.join("prompt-census.json.lock")) else {
        return;
    };
    let path = state_dir.join("prompt-census.json");
    let (mut turns, mut df) = census_read_cached(&path);
    turns = turns.saturating_add(1);
    for form in forms {
        let count = df.entry(form).or_default();
        *count = count.saturating_add(1);
    }
    if turns >= WINDOW {
        turns /= 2;
        df.retain(|_, count| {
            *count = count.div_euclid(2);
            *count != 0
        });
    }
    if df.len() > CAP {
        let mut ranked: Vec<_> = df.into_iter().collect();
        ranked.sort_unstable_by(|(left, a), (right, b)| b.cmp(a).then_with(|| left.cmp(right)));
        ranked.truncate(CAP * 3 / 4);
        df = ranked.into_iter().collect();
    }
    let out = json!({"v": 1, "turns": turns, "df": df});
    let text = format!("{}\n", pyjson::dumps_indented(&pyjson::PyJson::from(&out), 2));
    if replace_unsynced(&path, text.as_bytes(), ReplaceOptions { mode: 0o644 }).is_ok() {
        match fs::symlink_metadata(&path).ok().and_then(|m| prompt_census_stamp(&m)) {
            Some(stamp) if stamp.2 == text.len() as u64 => {
                put_prompt_census_cache(path, stamp, text.as_bytes(), turns, df);
            }
            _ => evict_prompt_census_cache(&path),
        }
    } else {
        evict_prompt_census_cache(&path);
    }
}

fn attempt_hex() -> String {
    if let Ok(buf) = fleetd_infra::crypto::random_bytes::<16>() {
        fleetd_infra::crypto::hex_encode(&buf)
    } else {
        let seed = format!("{}:{:?}", std::process::id(), SystemTime::now());
        fleetd_infra::crypto::sha256_hex(seed.as_bytes())[..32].to_string()
    }
}

pub(crate) fn now_iso() -> String {
    UtcTimestamp::now().map(UtcTimestamp::format_utc_seconds).unwrap_or_default()
}

// ---------- the settlement ----------

pub fn record(env: &Env<'_>, s: &Settlement) {
    let _ = record_observed(env, env.settings, s, None);
}

/// Like [`record`], also preparing an optional slow-lane relevance observation ticket when contextual
/// notes (`jit` or `reflex`) were delivered.
pub(crate) fn record_observed(
    env: &Env<'_>,
    live_settings: &BTreeMap<String, Value>,
    s: &Settlement,
    observer: Option<&std::sync::Arc<crate::fireobserve::FireObserver>>,
) -> Option<crate::fireobserve::Ticket> {
    if s.event != crate::Event::UserPromptSubmit || blocks(&s.action, s.exit) {
        return None;
    }
    let began = Instant::now();
    let field = |k: &str| s.payload.get(k).and_then(Value::as_str).unwrap_or("");
    let session = field("session_id");
    let prompt = field("prompt");
    let cwd = Some(field("cwd")).filter(|c| !c.is_empty());
    let rendered = s.after.iter().find(|e| e.op == WHISPER_AFTER).and_then(Rendered::of).unwrap_or_default();
    let words = &rendered.words;
    let setting = |k: &str| env.settings.get(k);

    let seen_dir = super::inject_seen_dir(env.global_dir, env.settings, env.home);
    let (version, context, sources, unavailable) = sample_context(session, cwd, env.home, words);
    let mut seen = (!session.is_empty()).then(|| seen_load(&seen_dir, session));
    let turn = seen.as_ref().map_or(0, |s| s.turn.saturating_add(1));
    let now = UtcTimestamp::now().map_or(0.0, UtcTimestamp::as_unix_f64);
    let arrival = classify_arrival(prompt, seen.as_ref(), now);
    let moments = detect_moments(&arrival);
    if let (Some(seen), Some(fp)) = (seen.as_mut(), arrival.fingerprint.as_ref()) {
        if arrival.kind != TYPED && arrival.kind != DUPLICATE {
            seen.subs.retain(|x| x != fp);
            seen.subs.push(fp.clone());
            let over = seen.subs.len().saturating_sub(SUBS_KEEP);
            seen.subs.drain(..over);
        }
    }
    let inject_enabled = setting(INJECT_ENABLED_KEY).and_then(Value::as_bool).unwrap_or(false);
    let fast_path = is_fast_path_kind(arrival.kind) || !whisper_enabled(prompt, inject_enabled);
    let ts = now_iso();
    let bytes = delivered_bytes(&s.action);
    let cap = if fast_path {
        0
    } else {
        let flat = arrival_cap(arrival.kind, &setting);
        if matches!(arrival.kind, TYPED | PEER | AGENT_MSG | HANDBACK) && flat > 0 {
            crate::inject_format::seat_prose_budget(env.global_dir, env.settings, words, rendered.seat.as_deref())
                .map_or(flat, |n| i64::try_from(n).unwrap_or(i64::MAX))
        } else {
            flat
        }
    };

    let project = if rendered.has_project {
        rendered.project
    } else {
        rendered.project.or_else(|| cwd.and_then(|c| fleetd_store::ProjectLens::new(env.global_dir).project_for_cwd(c)))
    };

    let mut row = Map::new();
    row.insert("v".into(), json!(version));
    row.insert("ts".into(), json!(ts));
    row.insert("project".into(), json!(project));
    row.insert("elapsed_ms".into(), json!((began.elapsed().as_secs_f64() * 10_000.0).round() / 10.0));
    row.insert(
        "sample".into(),
        json!({
            "encoding": "utf-8",
            "rendered_bytes": bytes,
            "lane_bytes": {
                "whisper": rendered.whisper,
                "pinned": rendered.pinned,
                "reflex": rendered.reflex,
                "posture": rendered.posture,
                "state": rendered.state,
                "jit": rendered.jit,
            },
        }),
    );
    row.insert("context".into(), Value::Object(context));
    row.insert("context_sources".into(), Value::Object(sources));
    row.insert("arrival".into(), json!(arrival.kind));
    row.insert("moments".into(), json!(moments));
    row.insert("sig".into(), json!(signatures(prompt)));
    row.insert("timed_out".into(), json!(false));
    row.insert("fast_path".into(), json!(fast_path));
    let wall_ms = crate::duty::process_age_s().map(|s| (s * 10_000.0).round() / 10.0);
    row.insert("wall_ms".into(), json!(wall_ms));
    if let Some(why) = unavailable {
        row.insert("context_unavailable".into(), json!(why));
    }
    if let Some(probe) = hook_probe(&s.payload) {
        row.insert("hook".into(), Value::Object(probe));
    }
    if bytes == 0 {
        row.insert("silent".into(), json!(true));
    }
    row.insert("cap".into(), json!(cap));
    if let Some(outcome) = rendered.lookup.as_deref() {
        row.insert("lookup".into(), json!({"seat": rendered.seat, "outcome": outcome}));
    }
    if is_notice(prompt) {
        row.insert("notice".into(), json!(true));
    }
    if !session.is_empty() {
        row.insert("session".into(), json!(session));
        row.insert("turn".into(), json!(turn));
        if let Some((source, vouch)) = seen.as_ref().and_then(|s| s.epoch.as_ref()) {
            row.insert("epoch".into(), json!({"source": source, "vouch": vouch}));
        }
    }
    let attempt = attempt_hex();
    row.insert(
        "fired".into(),
        json!({
            "pinned": rendered.fired_pinned,
            "jit": rendered.fired_jit,
            "reflex": rendered.fired_reflex,
        }),
    );
    let has_contextual = !rendered.fired_jit.is_empty() || !rendered.fired_reflex.is_empty();
    let observe_ticket = if has_contextual {
        observer.and_then(|obs| {
            let candidates = rendered
                .score_candidates
                .iter()
                .map(|(id, note)| crate::fireobserve::ScoreCandidate {
                    id: id.clone(),
                    note: note.clone(),
                })
                .collect();
            let (cr, ticket) = obs.prepare(
                crate::fireobserve::observe_enabled(live_settings),
                &attempt,
                prompt,
                candidates,
            );
            row.insert("contextual_relevance".into(), cr);
            ticket
        })
    } else {
        None
    };
    row.insert("writer".into(), json!(LEDGER_WRITER));
    row.insert("_fleet_inject_ledger".into(), json!({"protocol": LEDGER_PROTOCOL, "attempt": attempt}));

    let state_dir = env.global_dir.join(".state");
    let ledger = state_dir.join("inject-ledger.jsonl");
    let max = setting(LEDGER_MAX_KEY).and_then(Value::as_u64).filter(|n| *n > 0).unwrap_or(u64::MAX);
    let line = format!("{}\n", Value::Object(row));
    append_rotating(&ledger, line.as_bytes(), max, Some(&state_dir.join("inject-ledger.jsonl.lock")));

    // 2. The seen file, with the pinned lane's identity and delivered JIT entries this turn delivered.
    if let Some(mut seen) = seen {
        seen.turn = turn;
        if rendered.pinned_block.is_some() {
            seen.pinned = rendered.pinned_block.clone();
            seen.pinned_turn = Some(turn);
            seen.pinned_notices = 0;
            if let Some(cp) = rendered.pinned_checkpoint {
                seen.pinned_checkpoint = Some(cp);
            }
            if let Some(step) = rendered.pinned_step {
                seen.pinned_step = Some(step);
            }
        } else if super::owner_provenance::opens_a_machine_envelope(prompt) {
            seen.pinned_notices = seen.pinned_notices.saturating_add(1);
        }
        for (id, score, fp) in &rendered.jit_delivered {
            seen.fired.insert(id.clone(), json!([turn, score]));
            if !fp.is_empty() {
                seen.fps.insert(id.clone(), Value::String(fp.clone()));
            }
        }
        if let Some(pair) = rendered.posture_ending.clone() {
            seen.posture.get_or_insert_with(Map::new).insert("ending".into(), pair);
        }
        if let Some(digest) = rendered.posture_notice.clone() {
            seen.posture_notice = Some((digest, turn));
            seen.posture_notice_notices = 0;
        } else if seen.posture_notice.is_some() && super::owner_provenance::opens_a_machine_envelope(prompt) {
            seen.posture_notice_notices = seen.posture_notice_notices.saturating_add(1);
        }
        if let Some(digest) = rendered.directives.clone() {
            seen.directives = Some((digest, turn));
        }
        if let Some(digest) = rendered.state_owes.clone() {
            seen.state_owes = (!digest.is_empty()).then_some(digest);
        }
        seen_save(&seen_dir, session, &seen, &ts);
    }
    // 2a. Ghost-tip pilot follow-up, predictions, tip and trace (written only after answer left).
    if let Some(gt) = rendered.ghost_tip.as_ref() {
        crate::ghosttip::settle_after(env.global_dir, env.settings, gt);
    }

    // 2a. The first-turn message after a compaction is said once: removed only when the answer left with it.
    if let Some(digest) = rendered.first_turn.as_deref().filter(|_| !s.denied && bytes > 0 && !session.is_empty()) {
        crate::powercompact::first_turn_delivered(env.state_root, session, digest);
    }

    // 2a. The aftlog line this answer carried is said once: marked delivered only when the answer left with it.
    if let Some(id) = rendered.aftlog.as_deref().filter(|_| !s.denied && bytes > 0 && !session.is_empty()) {
        crate::aftlog::delivered(env.global_dir, session, id, &ts);
    }

    if let (Some(guard), Some(seat)) = (rendered.refusal_tell.as_deref().filter(|_| !s.denied && bytes > 0), rendered.seat.as_deref()) {
        crate::refusaltell::delivered(env.global_dir, seat, guard, &ts);
    }

    if !s.denied {
        record_census(&state_dir, &arrival.substance);
    }

    // 3. The moment ledger: one row per moment the arrival names.
    let mut data = String::new();
    for route in &moments {
        let mut m = json!({
            "v": 1, "ts": ts, "hook": "UserPromptSubmit", "arrival": arrival.kind, "timed_out": false,
            "fast_path": fast_path, "route": route, "outcome": "silent", "ids": [],
        });
        if !session.is_empty() {
            m["session"] = json!(session);
            m["turn"] = json!(turn);
        }
        if let Some(p) = &project {
            m["project"] = json!(p);
        }
        data.push_str(&m.to_string());
        data.push('\n');
    }
    if !data.is_empty() {
        let max = env
            .settings
            .get(MOMENT_LEDGER_MAX_KEY)
            .or_else(|| crate::facts::catalog_default(MOMENT_LEDGER_MAX_KEY))
            .and_then(Value::as_u64)
            .filter(|n| *n > 0)
            .unwrap_or(MOMENT_LEDGER_DEFAULT_MAX);
        append_rotating(&env.global_dir.join(".state").join("moment-ledger.jsonl"), data.as_bytes(), max, None);
    }

    if !fast_path {
        super::firelog::record(
            env,
            super::firelog::Turn {
                seat: rendered.seat.as_deref(),
                session: (!session.is_empty()).then_some(session),
                turn: (!session.is_empty()).then_some(turn),
                arrival: arrival.kind,
                attempt: Some(&attempt),
                now,
                fired: &rendered.fired,
                budget: &rendered.withheld_budget,
                cap: &rendered.withheld_cap,
                cooled: &rendered.withheld_cooled,
                static_quieted: &rendered.withheld_static,
                in_context: rendered.in_context,
                bytes,
            },
        );
    }
    observe_ticket
}

pub(crate) fn record_prompt_census(state_dir: &Path, text: &str) {
    record_census(state_dir, text);
}

fn arrival_cap<'a>(kind: &str, setting: &dyn Fn(&str) -> Option<&'a Value>) -> i64 {
    let dial = |key: &str| setting(key).and_then(Value::as_i64).unwrap_or(5500);
    match kind {
        TYPED => dial("inject.arrival_cap"),
        PEER | AGENT_MSG | HANDBACK => dial("inject.arrival_cap_peer"),
        BG_RESULT | EXPIRED => 200,
        MACHINE => 150,
        _ => 0,
    }
}

/// Parameters shared by delivered and suppressed `agy:PreInvocation` wake audit/seen records.
pub(crate) struct AgyWakeRecord<'a> {
    pub(crate) global_dir: &'a Path,
    pub(crate) settings: &'a BTreeMap<String, Value>,
    pub(crate) home: Option<&'a str>,
    pub(crate) session: &'a str,
    pub(crate) wake: &'a crate::chains::WakePinned,
    pub(crate) began: Instant,
}

/// Effect carrying the pinned-rule digest delivered during a helper/subagent `SessionStart`.
pub(crate) fn session_pinned_effect(session: &str, digest: &str) -> Option<ValidatedEffect> {
    if session.is_empty() || digest.is_empty() {
        return None;
    }
    ValidatedEffect::from_value(&json!({
        "op": SESSION_PINNED_AFTER,
        "args": { "session": session, "digest": digest },
    }))
    .ok()
}

/// Persist the pinned-rule digest delivered at a helper/subagent `SessionStart` into `<inject.seen_dir>/<slug>.json`
/// after `sessionstart_boundary` has already cleared any pre-start state, so subsequent `agy:PreInvocation` wakes or
/// routed prompts in the same context do not repeat the unchanged rules.
pub(crate) fn record_session_pinned(env: &Env<'_>, effect: &ValidatedEffect) {
    let Some(session) = effect.args.get("session").and_then(Value::as_str).filter(|s| !s.is_empty()) else {
        return;
    };
    let Some(digest) = effect.args.get("digest").and_then(Value::as_str).filter(|s| !s.is_empty()) else {
        return;
    };
    let seen_dir = super::inject_seen_dir(env.global_dir, env.settings, env.home);
    let mut seen = seen_load(&seen_dir, session);
    seen.turn = seen.turn.max(1);
    seen.pinned = Some(digest.to_string());
    seen.pinned_turn = Some(seen.turn);
    seen.pinned_notices = 0;
    seen.pinned_step = seen.pinned_step.or(Some(0));
    seen_save_with_reset(&seen_dir, session, &seen, &now_iso(), false);
}

pub(crate) fn record_agy_wake(
    rec: &AgyWakeRecord<'_>,
    digest: &str,
    checkpoint: Option<crate::adapters::AgyTranscriptCheckpoint>,
    reset_seen: bool,
) {
    let (text, admitted, candidates, project) = rec.wake;
    let text_bytes = text.len();
    let ts = now_iso();
    let deliv: Vec<Value> = admitted.lines.iter().zip(&admitted.ids).map(|(l, id)| json!([id, l.len()])).collect();
    let row = json!({
        "v": 2, "ts": ts, "project": project.as_deref(), "session": rec.session,
        "elapsed_ms": (rec.began.elapsed().as_secs_f64() * 10_000.0).round() / 10.0,
        "sample": { "encoding": "utf-8", "rendered_bytes": text_bytes, "lane_bytes": {"whisper": 0, "pinned": text_bytes, "jit": 0, "reflex": 0} },
        "arrival": "agy-wake", "moments": [], "timed_out": false, "fast_path": false,
        "fired": {"pinned": admitted.ids, "jit": [], "reflex": []}, "delivered": {"pinned": deliv, "jit": [], "reflex": []},
        "pinned_over_budget": admitted.dropped_ids, "pinned_over_why": "budget", "candidates": candidates,
        "writer": LEDGER_WRITER, "_fleet_inject_ledger": {"protocol": LEDGER_PROTOCOL, "attempt": attempt_hex()},
    });
    let ledger = rec.global_dir.join(".state/inject-ledger.jsonl");
    let max = rec.settings.get(LEDGER_MAX_KEY).and_then(Value::as_u64).filter(|n| *n > 0).unwrap_or(u64::MAX);
    append_rotating(&ledger, format!("{row}\n").as_bytes(), max, Some(&PathBuf::from(format!("{}.lock", ledger.display()))));
    if !rec.session.is_empty() && !digest.is_empty() {
        let seen_dir = super::inject_seen_dir(rec.global_dir, rec.settings, rec.home);
        let mut seen = if reset_seen {
            SeenState::fresh()
        } else {
            seen_load(&seen_dir, rec.session)
        };
        seen.turn = seen.turn.saturating_add(1);
        seen.pinned = Some(digest.to_string());
        seen.pinned_turn = Some(seen.turn);
        seen.pinned_notices = 0;
        if let Some(crate::adapters::AgyTranscriptCheckpoint::Read {
            latest_checkpoint,
            latest_step,
            ..
        }) = checkpoint
        {
            if let Some(cp) = latest_checkpoint.filter(|t| *t > 0) {
                seen.pinned_checkpoint = Some(cp);
            }
            if let Some(step) = latest_step.filter(|t| *t >= 0) {
                seen.pinned_step = Some(step);
            }
        }
        seen_save_with_reset(&seen_dir, rec.session, &seen, &ts, reset_seen);
    }
}

/// Record an opening `agy:PreInvocation` wake whose pinned notes all already stand in this seat's
/// loaded static guide file before compaction: append a zero-byte `arrival: "agy-wake"` audit row
/// with `in_context` and `withheld_static` to `<global>/.state/inject-ledger.jsonl`.
pub(crate) fn record_agy_wake_static_quieted(
    rec: &AgyWakeRecord<'_>,
    static_quieted: &[String],
) {
    let (_, admitted, candidates, project) = rec.wake;
    let ts = now_iso();
    let row = json!({
        "v": 2, "ts": ts, "project": project.as_deref(), "session": rec.session,
        "elapsed_ms": (rec.began.elapsed().as_secs_f64() * 10_000.0).round() / 10.0,
        "sample": { "encoding": "utf-8", "rendered_bytes": 0, "lane_bytes": {"whisper": 0, "pinned": 0, "jit": 0, "reflex": 0} },
        "arrival": "agy-wake", "moments": [], "timed_out": false, "fast_path": false,
        "in_context": static_quieted.len(),
        "withheld_static": static_quieted,
        "fired": {"pinned": [], "jit": [], "reflex": []}, "delivered": {"pinned": [], "jit": [], "reflex": []},
        "pinned_over_budget": admitted.dropped_ids, "pinned_over_why": "budget", "candidates": candidates,
        "writer": LEDGER_WRITER, "_fleet_inject_ledger": {"protocol": LEDGER_PROTOCOL, "attempt": attempt_hex()},
    });
    let ledger = rec.global_dir.join(".state/inject-ledger.jsonl");
    let max = rec.settings.get(LEDGER_MAX_KEY).and_then(Value::as_u64).filter(|n| *n > 0).unwrap_or(u64::MAX);
    append_rotating(&ledger, format!("{row}\n").as_bytes(), max, Some(&PathBuf::from(format!("{}.lock", ledger.display()))));
}

/// Record a suppressed opening `agy:PreInvocation` wake: append a zero-byte `arrival: "agy-wake"` audit
/// row with `in_context` to `<global>/.state/inject-ledger.jsonl`, and advance the per-context turn counter
/// when `advance_turn` is true (`inject.pinned_redeliver_every_turns > 0`).
pub(crate) fn record_agy_wake_suppressed(rec: &AgyWakeRecord<'_>, advance_turn: bool) {
    let (_, admitted, candidates, project) = rec.wake;
    let ts = now_iso();
    let row = json!({
        "v": 2, "ts": ts, "project": project.as_deref(), "session": rec.session,
        "elapsed_ms": (rec.began.elapsed().as_secs_f64() * 10_000.0).round() / 10.0,
        "sample": { "encoding": "utf-8", "rendered_bytes": 0, "lane_bytes": {"whisper": 0, "pinned": 0, "jit": 0, "reflex": 0} },
        "arrival": "agy-wake", "moments": [], "timed_out": false, "fast_path": false,
        "in_context": admitted.ids.len(),
        "fired": {"pinned": [], "jit": [], "reflex": []}, "delivered": {"pinned": [], "jit": [], "reflex": []},
        "pinned_over_budget": admitted.dropped_ids, "pinned_over_why": "budget", "candidates": candidates,
        "writer": LEDGER_WRITER, "_fleet_inject_ledger": {"protocol": LEDGER_PROTOCOL, "attempt": attempt_hex()},
    });
    let ledger = rec.global_dir.join(".state/inject-ledger.jsonl");
    let max = rec.settings.get(LEDGER_MAX_KEY).and_then(Value::as_u64).filter(|n| *n > 0).unwrap_or(u64::MAX);
    append_rotating(&ledger, format!("{row}\n").as_bytes(), max, Some(&PathBuf::from(format!("{}.lock", ledger.display()))));
    if advance_turn && !rec.session.is_empty() {
        let seen_dir = super::inject_seen_dir(rec.global_dir, rec.settings, rec.home);
        let mut seen = seen_load(&seen_dir, rec.session);
        seen.turn = seen.turn.saturating_add(1);
        seen_save(&seen_dir, rec.session, &seen, &ts);
    }
}

pub(crate) fn precompact_reset(env: &Env<'_>, s: &Settlement) {
    if s.event != crate::Event::PreCompact || blocks(&s.action, s.exit) || s.payload.get("agent_id").is_some_and(super::truthy) { return; }
    let session = s.payload.get("session_id").and_then(Value::as_str).unwrap_or("");
    let family = s.payload.get("family").or_else(|| s.payload.get("harness")).or_else(|| s.payload.get("_fleet_harness")).and_then(Value::as_str).map(str::trim).unwrap_or("");
    if session.is_empty() || family.is_empty() { return; }
    let listed = env.settings.get("inject.precompact_boundary_harnesses")
        .or_else(|| crate::facts::catalog_default("inject.precompact_boundary_harnesses"))
        .and_then(Value::as_array)
        .is_some_and(|arr| arr.iter().any(|h| h.as_str().is_some_and(|h| h.trim().eq_ignore_ascii_case(family))));
    if listed { crate::sessionstart::precompact_boundary(env.global_dir, env.settings, env.home, None, session); }
}

pub(crate) fn postcompact_reset(env: &Env<'_>, s: &Settlement) {
    if s.event != crate::Event::PostCompact || blocks(&s.action, s.exit) {
        return;
    }
    let session = s.payload.get("session_id").and_then(Value::as_str).unwrap_or("");
    if session.is_empty() {
        return;
    }
    if let Some(agent) = s.payload.get("agent_id").and_then(Value::as_str).filter(|a| !a.trim().is_empty()) {
        let harness = s.payload.get("family").or_else(|| s.payload.get("harness")).or_else(|| s.payload.get("_fleet_harness")).and_then(Value::as_str).map(str::trim).unwrap_or("");
        if harness.eq_ignore_ascii_case("devin") {
            let key = devin_helper_seen_key(session, agent);
            let _ = crate::sessionstart::forget_seen_only(env.global_dir, env.settings, env.home, &key);
        }
        return;
    }
    let _ = crate::sessionstart::forget_seen_only(env.global_dir, env.settings, env.home, session);
    crate::sessionstart::promote_postcompact_epoch(env.global_dir, env.settings, env.home, session);
}

#[cfg(test)]
mod hardening_w4_tests {
    use super::*;

    #[test]
    fn prompt_census_cache_never_trusts_a_stamp_it_cached_inside_the_racy_window() {
        let dir = std::env::temp_dir().join(format!("g5-prompt-census-racy-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let path = dir.join("prompt-census.json");
        let old = "{\"v\": 1, \"turns\": 7, \"df\": {\"oldword\": 3}}\n";
        let new = "{\"v\": 1, \"turns\": 8, \"df\": {\"newword\": 4}}\n";
        assert_eq!(old.len(), new.len());
        fs::write(&path, new).unwrap();
        let stamp = prompt_census_stamp(&fs::symlink_metadata(&path).unwrap()).unwrap();
        put_prompt_census_cache(path.clone(), stamp, old.as_bytes(), 7, BTreeMap::from([("oldword".to_owned(), 3)]));
        let _clk = fleetd_infra::time::advance_test_clock(Duration::from_secs(5));
        let (turns, df) = census_read_cached(&path);
        assert_eq!(turns, 8, "a stamp cached inside the racy window answered held counts: {df:?}");
        assert_eq!(df.get("newword"), Some(&4));
        assert!(!df.contains_key("oldword"));
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn parse_iso_utc_epoch_and_classify_arrival_do_not_panic_on_extreme_years() {
        assert!(parse_iso_utc_epoch("2026-12-10T00:00:00Z").is_some());
        assert!(parse_iso_utc_epoch("999999999999999-01-01T00:00:00Z").is_none());
        assert!(parse_iso_utc_epoch("-9223372036854775808-01-01T00:00:00Z").is_none());
        let prompt = "<task-notification><event>[fleet chat main\u{2192}seat @999999999999999-01-01T00:00:00Z] peer: hi</event></task-notification>";
        let arrival = classify_arrival(prompt, None, 1_800_000_000.0);
        assert_eq!(arrival.kind, PEER);
    }

    #[test]
    fn a_wrapped_ring_reads_as_its_rows() {
        let ring = "[fleet chat \u{2192} seat @2026-12-25T09:00:00Z] peer: (a peer seat, not the owner) @seat please\n\
                    | [fleet chat \u{2192} seat @2026-12-25T09:00:00Z] owner: read this\n\
                    [fleet chat \u{2192} seat @2026-12-25T09:01:00Z] other: hi\n\
                    (+2 waiting \u{2014} fleet chat read --id 0a,0b)";
        let prompt = format!("<task-notification><event>{ring}</event></task-notification>");
        let (authors, _, _, waiting) = wake_rows(&prompt);
        assert_eq!((authors.as_slice(), waiting), (["peer".to_string(), "other".into()].as_slice(), true));
        let rows = woken_rows(&prompt);
        assert_eq!(rows.len(), 2, "{rows:?}");
        assert!(rows[0].1.ends_with("@seat please [fleet chat \u{2192} seat @2026-12-25T09:00:00Z] owner: read this"), "{rows:?}");
        let quiet = format!("<task-notification><event>{}</event></task-notification>", ring.lines().take(2).collect::<Vec<_>>().join("\n"));
        assert_eq!(wake_rows(&quiet).2, 0, "a further line is not another monitor's line");
    }

    #[test]
    fn seen_save_and_record_saturate_extreme_turn_and_line_bounds() {
        let dir = std::env::temp_dir().join(format!("g5-prompt-w4-turn-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let seen_dir = dir.join("seen");
        fs::create_dir_all(&seen_dir).unwrap();

        let mut st = SeenState::fresh();
        st.turn = i64::MAX;
        st.lines.insert("fp1".to_string(), (0, i64::MIN));
        seen_save(&seen_dir, "overflow-lines", &st, "2026-12-10T00:00:00Z");

        let max_path = seen_dir.join(format!("{}.json", fleetd_infra::text::pk_slug("max-turn-sess", 60)));
        let doc = json!({ "v": 1, "turn": i64::MAX, "fired": {} });
        fs::write(&max_path, doc.to_string()).unwrap();

        let mut settings = BTreeMap::new();
        settings.insert("inject.seen_dir".into(), json!(seen_dir.to_string_lossy()));
        let env = Env { global_dir: &dir, state_root: &dir, settings: &settings, home: None };
        let mut payload = Map::new();
        payload.insert("session_id".into(), json!("max-turn-sess"));
        payload.insert("prompt".into(), json!("hello world"));
        let settlement = Settlement {
            call_id: "c1".into(),
            event: crate::Event::UserPromptSubmit,
            payload: payload.into(),
            action: String::new(),
            stderr: String::new(),
            exit: 0,
            denied: false,
            at: 1_800_000_000.0,
            after: Vec::new(),
            friction: super::super::friction::Tally::default(),
            reads: None,
            chat_name: None,
            chat_dir: None,
            canonical: None,
            held_notes: Vec::new(),
        };
        record(&env, &settlement);
        assert_eq!(seen_load(&seen_dir, "max-turn-sess").turn, i64::MAX);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn append_rotating_refuses_fifo_with_open_reader() {
        let dir = std::env::temp_dir().join(format!("g5-prompt-w4-fifo-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let fifo = dir.join("ledger.jsonl");
        assert!(std::process::Command::new("mkfifo").arg(&fifo).status().unwrap().success());
        let mut rw = OpenOptions::new().read(true).write(true).open(&fifo).unwrap();
        append_rotating(&fifo, b"LEAKED\n", 1024, None);
        rw.write_all(b"END").unwrap();
        let mut buf = [0u8; 32];
        let n = rw.read(&mut buf).unwrap();
        let _ = fs::remove_dir_all(&dir);
        assert_eq!(&buf[..n], b"END", "append_rotating must not write ledger bytes into a FIFO");
    }

    #[test]
    fn a_delivered_note_is_read_back_whole_from_its_answer() {
        let note = "red: module::same at a.rs:1:2\n  left: 1\n  right: 2";
        let action = |context: &str| json!({"hookSpecificOutput": {"additionalContext": context, "hookEventName": "PostToolUse"}}).to_string();
        for context in [note.to_string(), format!("[fleet] another note\n{note}\n[fleet] and one after it")] {
            assert_eq!(delivered_note(&action(&context)).as_deref(), Some(note));
        }
        assert_eq!(delivered_note(&action("[fleet] no failure, though red: is said here")), None);
        assert_eq!(delivered_note("red: not an answer"), None);
    }

    #[test]
    fn record_agy_wake_clears_pending_reset_only_when_reset_seen_is_true_and_preserves_slow_writer_guard() {
        let dir = std::env::temp_dir().join(format!("g5-prompt-agy-reset-orphan-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let seen_dir = dir.join("seen");
        fs::create_dir_all(&seen_dir).unwrap();

        let mut settings = BTreeMap::new();
        settings.insert("inject.seen_dir".into(), json!(seen_dir.to_string_lossy()));
        let sid = "agy-reset-unit";
        let slug = fleetd_infra::text::pk_slug(sid, 60);
        let seen_path = seen_dir.join(format!("{slug}.json"));
        let reset_path = seen_path.with_extension("json.reset");

        let wake: crate::chains::WakePinned = (
            "PREMISE rule-01: verify ground truth".to_string(),
            crate::pinned::PinnedAdmission {
                plan: Vec::new(),
                lines: vec!["PREMISE rule-01: verify ground truth".to_string()],
                ids: vec!["rule-01".to_string()],
                dropped: Vec::new(),
                dropped_ids: Vec::new(),
                used: 36,
                budget: 8192,
                footer: None,
                who: Vec::new(),
                who_bytes: 0,
                who_fits: true,
                who_cap: 0,
                by_prompt: false,
                extra: BTreeMap::new(),
            },
            1,
            None,
        );
        let rec = AgyWakeRecord {
            global_dir: &dir,
            settings: &settings,
            home: None,
            session: sid,
            wake: &wake,
            began: Instant::now(),
        };

        // 1. reset_seen == true: clears pre-existing .json.reset under the seen lock and restores suppression.
        let mut old = SeenState::fresh();
        old.turn = 5;
        old.pinned = Some("olddigest0000000".to_string());
        old.pinned_turn = Some(5);
        old.pinned_checkpoint = Some(10);
        seen_save(&seen_dir, sid, &old, "2026-12-21T00:00:00Z");
        fs::write(&reset_path, b"").unwrap();
        assert!(crate::sessionstart::reset_pending(&seen_path));

        let cp20 = Some(crate::adapters::AgyTranscriptCheckpoint::Read {
            latest_checkpoint: Some(20),
            latest_step: Some(25),
            earliest_step: Some(1),
            truncated: false,
        });
        record_agy_wake(&rec, "newdigest1234567", cp20, true);
        assert!(
            !crate::sessionstart::reset_pending(&seen_path),
            "record_agy_wake(..., reset_seen=true) must remove pending .json.reset under lock"
        );
        let heard = heard_pinned(&seen_dir, sid)
            .expect("heard_pinned must read freshly saved seen file")
            .expect("heard_pinned must not be suppressed by an orphaned .json.reset");
        assert!(heard.is_fresh("newdigest1234567", Cadence { turns: 0, notices: 24 }, false));
        assert!(heard.pinned_checkpoint_covered(20));

        // 2. Slow-writer race guard (reset_seen == false / seen_save): a pending .json.reset dropped after
        //    seen_load must NOT be cleared by seen_save so the next post-compact wake still re-delivers.
        fs::write(&reset_path, b"").unwrap();
        let mut stale = SeenState::fresh();
        stale.turn = 6;
        stale.pinned = Some("staledigest00000".to_string());
        stale.pinned_turn = Some(6);
        seen_save(&seen_dir, sid, &stale, "2026-12-21T00:00:30Z");
        assert!(
            crate::sessionstart::reset_pending(&seen_path),
            "seen_save (reset_seen=false write path) must preserve pending .json.reset for slow-writer race guard"
        );
        assert!(
            heard_pinned(&seen_dir, sid).expect("heard_pinned ok").is_none(),
            "pending .json.reset must keep heard_pinned fresh/absent after slow pre-compact write"
        );

        // 3. Symlink safety: a symlink at .json.reset is never treated as a regular pending reset or followed.
        fs::remove_file(&reset_path).unwrap();
        let sentinel = dir.join("outside-sentinel.txt");
        fs::write(&sentinel, b"do-not-touch").unwrap();
        std::os::unix::fs::symlink(&sentinel, &reset_path).unwrap();
        let cp21 = Some(crate::adapters::AgyTranscriptCheckpoint::Read {
            latest_checkpoint: Some(21),
            latest_step: Some(26),
            earliest_step: Some(1),
            truncated: false,
        });
        record_agy_wake(&rec, "newdigest1234567", cp21, true);
        assert_eq!(fs::read(&sentinel).unwrap(), b"do-not-touch");
        let heard2 = heard_pinned(&seen_dir, sid)
            .expect("heard_pinned ok")
            .expect("seen file updated");
        assert!(heard2.pinned_checkpoint_covered(21));

        let _ = fs::remove_dir_all(&dir);
    }

    /// danger: stuck: PostToolUse deliver_post_compact_rules_on_tool calls is_post_compact_epoch and heard_pinned uncached on every tool call
    #[test]
    fn post_compact_epoch_and_heard_pinned_read_zero_bytes_when_settled() {
        let dir = std::env::temp_dir().join(format!(
            "g5-prompt-seen-cache-{}-{}",
            std::process::id(),
            fleetd_infra::time::unix_now_ns().unwrap_or(0)
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let sid = "sess-settled-seen";
        let slug = fleetd_infra::text::pk_slug(sid, 60);
        let epoch_path = dir.join(format!("{slug}.json.epoch"));
        let seen_path = dir.join(format!("{slug}.json"));
        fs::write(&epoch_path, json!({"source": "compact", "vouch": "vouched"}).to_string()).unwrap();
        let mut fired = Map::new();
        for i in 0..300 {
            fired.insert(format!("rule:{i:03}"), json!(["fp".repeat(16), i]));
        }
        fs::write(
            &seen_path,
            json!({
                "v": 1,
                "turn": 12,
                "pinned": "abcdef0123456789",
                "pinned_turn": 10,
                "fired": fired,
            })
            .to_string(),
        )
        .unwrap();
        assert!(fs::metadata(&seen_path).unwrap().len() > 12 * 1024);

        let _clock = fleetd_infra::time::advance_test_clock(std::time::Duration::from_secs(5));
        assert!(is_post_compact_epoch(&dir, sid));
        assert!(heard_pinned(&dir, sid).unwrap().is_some());

        let r0 = fleetd_infra::proc::thread_read_bytes().expect("rchar");
        for _ in 0..10 {
            assert!(is_post_compact_epoch(&dir, sid));
            assert!(heard_pinned(&dir, sid).unwrap().is_some());
        }
        let delta = fleetd_infra::proc::thread_read_bytes().expect("rchar").saturating_sub(r0);
        let _ = fs::remove_dir_all(&dir);
        assert!(
            delta < 2048,
            "10 settled is_post_compact_epoch + heard_pinned calls must read < 2 KiB, read {delta} B"
        );
    }
}
