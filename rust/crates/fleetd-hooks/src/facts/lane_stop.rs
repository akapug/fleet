//! Lane, stop-guard, door-store, registry, skill, transcript, angles, quote,
//! pkill, and pane fact readers (zero `unsafe`, zero `libc`).

mod chat_stop;
mod door;
mod pane;
mod pkill;
#[cfg(test)]
mod tests;

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, UNIX_EPOCH};

use fleetd_infra::crypto::blake2b_hex;
use fleetd_infra::roomstatus::{stat_key, StatKey};
use serde_json::{json, Map, Value};

use super::{is_py_space, read_json_opt, LiveFactContext, LiveReader};
use chat_stop::{read_chat_beacon, read_chat_inbox, read_stop_context, read_stop_turn_owner};
use door::{
    read_angles_named, read_caller_cwd, read_door_said, read_door_sensor_admit,
    read_door_store_entries, read_door_store_routes, read_env_grep, read_registry_project,
    read_saguide_own_projects, read_skill_automatic, read_stop_reply_data, read_store_gloss,
    read_transcript_inside,
};
use pane::{
    hosts_sends_value, read_pane_agent, read_pane_composer, read_pane_custody, read_pane_present,
    read_pane_tables, read_pane_target,
};
use pkill::{read_pkill_euid, read_pkill_matches_empty, read_pkill_reach};

pub use chat_stop::{read_chat_beacon_with, read_chat_inbox_with, BEACON_LATCH};
pub(crate) use door::{mark_seat_heard, measured_repo, scope_count, scope_spent};
#[cfg(test)]
pub(crate) use door::{build_reply_index_v2, project_for_cwd};
pub use door::{caller_lineage, LINEAGE_MAX};
#[cfg(test)]
pub(crate) use pkill::current_euid;

/// The lane, stop-guard, door-store, registry, skill, transcript, angles, quote, pkill and pane readers, by fact name
/// ([`super::live_reader`]).
pub(crate) static READERS: &[(&str, LiveReader)] = &[
    ("dropwatch.bound", read_dropwatch_bound),
    ("lane.rows", read_lane_rows), ("lane.dirty", read_lane_dirty),
    ("lane.stop_ordered", read_lane_stop_ordered),
    ("stop.context", read_stop_context), ("stop.turn_owner", read_stop_turn_owner), ("chat.inbox", read_chat_inbox), ("chat.beacon", read_chat_beacon),
    ("stop.reply_data", read_stop_reply_data),
    ("door.said", read_door_said),
    ("door.store_routes", read_door_store_routes), ("door.store_entries", read_door_store_entries),
    ("door.unread_routes", |_, _| Ok(Value::Null)), ("door.sensor_admit", read_door_sensor_admit),
    ("store.gloss", read_store_gloss), ("registry.project", read_registry_project),
    ("registry.cwd_project", read_registry_project), ("saguide.own_projects", read_saguide_own_projects),
    ("caller.cwd", read_caller_cwd), ("caller.lineage", |c, _| Ok(caller_lineage(c.caller_pid))),
    ("skill.automatic", read_skill_automatic), ("env.grep", |c, a| read_env_grep(c.caller_pid, a)),
    ("transcript.inside", read_transcript_inside), ("transcript.model", read_transcript_model),
    ("friction.passes", read_friction_passes), ("angles.named", read_angles_named),
    ("quote.key", |_, a| Ok(Value::String(blake2b_hex(a.as_str().unwrap_or("").as_bytes(), 8)))),
    ("pkill.euid", read_pkill_euid), ("pkill.matches_empty", read_pkill_matches_empty),
    ("pkill.reach", read_pkill_reach), ("hosts.sends", |_, _| Ok(hosts_sends_value())),
    ("pane.tables", read_pane_tables), ("pane.target", read_pane_target), ("pane.agent", read_pane_agent),
    ("pane.composer", read_pane_composer), ("pane.present", read_pane_present), ("pane.custody", read_pane_custody),
];


// A path a reader joins is read inside a fn of its own, where checks/statecensus.go sees it.
fn read_dropwatch_bound(c: &LiveFactContext, _: &Value) -> Result<Value, String> {
    Ok(Value::Bool(c.global_dir.join(".state/dropwatch").is_dir()))
}

/// `lane.rows`: the rows the call's `TaskStop` names, never the whole census.
fn read_lane_rows(ctx: &LiveFactContext, _: &Value) -> Result<Value, String> {
    Ok(lane_rows(ctx, call_task(ctx)))
}

fn read_lane_stop_ordered(ctx: &LiveFactContext, _: &Value) -> Result<Value, String> {
    let Some(path_str) = ctx.payload.get("transcript_path").and_then(Value::as_str).filter(|s| !s.is_empty()) else {
        return Ok(Value::Null);
    };
    let path = Path::new(path_str);
    /// Bounded tail scan of the transcript for stop-order provenance (formerly `saiddone.scan_bytes`).
    const SAIDDONE_SCAN_BYTES: u64 = 4 << 20;
    let scan = SAIDDONE_SCAN_BYTES;
    let session = ctx.payload.get("session_id").and_then(Value::as_str).filter(|s| !s.is_empty());
    let has = |line: &[u8], needle: &[u8]| line.windows(needle.len()).any(|w| w == needle);
    let scan_window = |raw: &[u8], truncated: bool| -> Option<Option<String>> {
        let begin = if truncated {
            raw.iter().position(|&b| b == b'\n').map(|nl| nl + 1)?
        } else {
            0
        };
        let end = raw[begin..].iter().rposition(|&b| b == b'\n').map(|p| begin + p)?;
        raw[begin..end].split(|&b| b == b'\n').rev().find_map(|line| {
            let (user, queued) = (has(line, b"\"user\""), has(line, b"\"queued_command\""));
            if !user && !queued {
                return None;
            }
            let Value::Object(obj) = serde_json::from_slice::<Value>(line).ok()? else { return None };
            if queued && obj.get("type").and_then(Value::as_str) == Some("attachment") {
                return typed_midturn(obj, session, ctx);
            }
            is_stop_turn_opener(&obj, session).then(|| stop_owner_prompt(&obj, session, ctx))
        })
    };
    let finish = |found: Option<String>| -> Result<Value, String> {
        let Some(prompt) = found else { return Ok(Value::Null) };
        Ok(if orders_a_stop(&prompt) { Value::String(prompt) } else { Value::Null })
    };
    match scan_transcript_tail(path, scan, &ctx.settings, &[256 << 10, 1 << 20, scan], scan_window) {
        Ok(Some(found)) => finish(found),
        _ => Ok(Value::Null),
    }
}

/// Progressive tail scan: probe any warm suffix first, then expand through `steps` up to `scan_u64`.
fn scan_transcript_tail<T>(
    path: &Path,
    scan_u64: u64,
    settings: &BTreeMap<String, Value>,
    steps: &[u64],
    mut parse: impl FnMut(&[u8], bool) -> Option<T>,
) -> Result<Option<T>, ()> {
    let mut tried = 0u64;
    if let Some(warm) = crate::transcript_tail::read_warm_suffix(path, settings) {
        let full = warm.as_slice();
        let take = full.len().min(scan_u64 as usize);
        let skip = full.len() - take;
        let truncated = warm.file_start.saturating_add(skip as u64) > 0;
        if let Some(hit) = parse(&full[skip..], truncated) {
            return Ok(Some(hit));
        }
        if !truncated || take as u64 >= scan_u64 {
            return Ok(None);
        }
        tried = take as u64;
    }
    for &step in steps {
        let want = step.min(scan_u64);
        if want <= tried { continue; }
        let tail = crate::transcript_tail::read_tail(path, want, settings).map_err(|_| ())?;
        if let Some(hit) = parse(tail.as_slice(), tail.truncated) {
            return Ok(Some(hit));
        }
        if !tail.truncated || want >= scan_u64 {
            return Ok(None);
        }
        tried = want;
    }
    Ok(None)
}

/// The words of a `queued_command` attachment the person typed while the turn ran, by the owner-words record's own reader
/// (`Ledgers::backfill_row`). Outer None: not his (a machine notice, a line fleet typed), which neither orders a stop nor
/// takes his order back, so the read goes on to what came before it. `Some(None)`: whose words they are did not read, so
/// nothing older counts as his newest word.
fn typed_midturn(d: Map<String, Value>, session: Option<&str>, ctx: &LiveFactContext) -> Option<Option<String>> {
    if session.is_some_and(|want| d.get("sessionId").and_then(Value::as_str).is_some_and(|have| have != want)) {
        return None;
    }
    let ledgers = crate::settle::owner_provenance::Ledgers::new(&ctx.global_dir, &ctx.settings);
    match ledgers.backfill_row(&Value::Object(d)) {
        Ok(row) => row?.get("text").and_then(Value::as_str).map(|words| Some(words.to_owned())),
        Err(()) => Some(None),
    }
}

fn is_stop_turn_opener(d: &Map<String, Value>, session: Option<&str>) -> bool {
    if d.get("type").and_then(Value::as_str) != Some("user")
        || d.get("isSidechain").is_some_and(super::truthy)
        || d.get("isMeta").is_some_and(super::truthy)
        || d.contains_key("toolUseResult")
    {
        return false;
    }
    if let (Some(want), Some(have)) = (session, d.get("sessionId").and_then(Value::as_str).filter(|s| !s.is_empty())) {
        if have != want {
            return false;
        }
    }
    let Some(content) = d.get("message").and_then(Value::as_object).and_then(|m| m.get("content")) else {
        return false;
    };
    match content {
        Value::String(_) => true,
        Value::Array(blocks) => {
            !blocks.is_empty() && !blocks.iter().any(|b| b.get("type").and_then(Value::as_str) == Some("tool_result"))
        }
        _ => false,
    }
}

/// Returns the turn-opening prompt text when the record carries no machine stamp, frame, poster mark, local-command
/// envelope, fleet upkeep wire, or fleet-typed/relayed send; else None.
fn stop_owner_prompt(d: &Map<String, Value>, session: Option<&str>, ctx: &LiveFactContext) -> Option<String> {
    use crate::settle::owner_provenance::{
        injected_prompt, opens_a_machine_envelope, poster_mark, prompt_words, upkeep_prompt, Ledgers,
        OWNER_PROMPT_SOURCES,
    };
    if injected_prompt(d)
        || ["isCompactSummary", "isSynthetic", "agentId", "agent_id"]
            .iter()
            .any(|k| d.get(*k).is_some_and(super::truthy))
    {
        return None;
    }
    if let Some(origin) = d.get("turnOrigin").filter(|v| !v.is_null()) {
        if origin.as_str() != Some("human") {
            return None;
        }
    }
    if let Some(source) = d.get("promptSource").filter(|v| !v.is_null()) {
        if !source.as_str().is_some_and(|s| OWNER_PROMPT_SOURCES.contains(&s)) {
            return None;
        }
    }
    let msg = d.get("message").and_then(Value::as_object)?;
    if msg.get("role").and_then(Value::as_str).is_some_and(|r| r != "user") {
        return None;
    }
    let prompt = prompt_words(msg.get("content"))?;
    let lead = prompt.trim_start_matches(is_py_space);
    if opens_a_machine_envelope(&prompt)
        || poster_mark(&prompt)
        || lead.starts_with("<command-name>")
        || lead.starts_with("<local-command-")
        || upkeep_prompt(&prompt, &ctx.settings)
    {
        return None;
    }
    let rec_session = d.get("sessionId").and_then(Value::as_str).filter(|s| !s.is_empty()).or(session);
    let ts = d.get("timestamp").and_then(Value::as_str);
    if Ledgers::new(&ctx.global_dir, &ctx.settings).fleet_typed_words(&prompt, ts, rec_session) != Some(false) {
        return None;
    }
    Some(prompt)
}

/// The words a sentence that orders a stop names it by: a demonstrative, `now`, or any helper word a lane's row wears.
const STOP_OBJECTS: [&str; 19] = [
    "it", "that", "them", "this", "him", "her", "both", "now", "everything", "all", "helper", "subagent", "agent", "builder", "worker", "lane",
    "seat", "task", "run",
];

/// Compound-noun modifiers after a stop verb ("Stop hook ...", "Stop guard ...", "Kill switch ...") that are nouns
/// naming a mechanism rather than imperative stop orders.
const NON_IMPERATIVE_NEXT: [&str; 17] = [
    "hook", "hooks", "guard", "guards", "rule", "rules", "rung", "rungs", "check", "checks", "switch", "switches",
    "signal", "signals", "condition", "conditions", "reason",
];

/// Whether a turn's words order a stop: some sentence of his own (a paste is not his) opens with a stop verb (`stop`,
/// `kill`, `abort`, `halt`, `interrupt`, `shut ... down`), past a polite opener or "you can", is no question, is not a
/// compound noun ("Stop hook ..."), and names what it stops (`STOP_OBJECTS`). "you can ..." with a condition ("once he has
/// committed") is leave for later, not an order now. "stop the dirty live helper now" and "you can shut him down" order
/// one; "carry on with the slice", "why did the helper stop?", "\"Stop it?\"", "don't stop it", "Stop hook fails on this
/// task." and "stop the land first" do not.
fn orders_a_stop(prompt: &str) -> bool {
    /// Words that may open a sentence before the verb ("please kill that helper", "now stop it").
    const OPENER: [&str; 7] = ["please", "now", "just", "immediately", "ok", "okay", "yes"];
    const CONDITION: [&str; 7] = ["when", "once", "after", "if", "until", "unless", "before"];
    const CLOSING_PUNCT: &str = "\"')]\u{201d}\u{2019}\u{00bb}";
    let mut sentences: Vec<(Vec<String>, bool)> = vec![(Vec::new(), false)];
    for word in crate::settle::owner_provenance::mask_pasted(prompt).split(super::is_py_space).filter(|w| !w.is_empty()) {
        let trimmed_close = word.trim_end_matches(|c| CLOSING_PUNCT.contains(c));
        let end = trimmed_close.chars().last().filter(|c| matches!(c, '.' | '!' | '?'));
        let clean: String = word.chars().filter(|c| c.is_alphanumeric() || *c == '\'').flat_map(char::to_lowercase).collect();
        let sentence = sentences.last_mut().expect("one sentence to start");
        if !clean.is_empty() {
            sentence.0.push(clean);
        }
        if end.is_some() {
            sentence.1 = end == Some('?');
            sentences.push((Vec::new(), false));
        }
    }
    sentences.iter().any(|(words, question)| {
        let Some(open) = words.iter().position(|w| !OPENER.contains(&w.as_str())) else { return false };
        let leave = words[open] == "you" && words.get(open + 1).is_some_and(|w| w == "can");
        let said = &words[if leave { open + 2 } else { open }..];
        let Some((verb, rest)) = said.split_first() else { return false };
        let stops = match verb.as_str() {
            "stop" | "kill" | "abort" | "halt" | "interrupt" => true,
            "shut" => rest.iter().take(4).any(|w| w == "down"),
            _ => false,
        };
        !question
            && stops
            && !(leave && rest.iter().any(|w| CONDITION.contains(&w.as_str())))
            && !rest.first().is_some_and(|next| NON_IMPERATIVE_NEXT.contains(&next.as_str()))
            && rest.iter().any(|w| STOP_OBJECTS.contains(&w.as_str()))
    })
}

/// The agent a `TaskStop` names, as the lane rules' `taskOf` reads it: `task_id` when it is truthy, else `shell_id`;
/// none unless that is a non-empty string.
fn call_task(ctx: &LiveFactContext) -> Option<&str> {
    let tin = ctx.payload.get("tool_input").and_then(Value::as_object)?;
    let truthy = |v: &Value| match v {
        Value::Null => false,
        Value::Bool(b) => *b,
        Value::Number(n) => n.as_f64() != Some(0.0),
        Value::String(s) => !s.is_empty(),
        Value::Array(a) => !a.is_empty(),
        Value::Object(o) => !o.is_empty(),
    };
    let task = match tin.get("task_id") {
        Some(id) if truthy(id) => Some(id),
        _ => tin.get("shell_id"),
    };
    task.and_then(Value::as_str).filter(|s| !s.is_empty())
}

/// Python's `r["agent"] == task or r["agent"].rsplit("/", 1)[-1] == task`, the rules' own `rowOf`.
fn names_task(agent: &str, task: &str) -> bool {
    agent == task || agent.rsplit('/').next() == Some(task)
}

/// The ledger's rows (`.state/lanes/ledger.json`, else the session's subagent transcripts), only those naming `task`
/// when one is given, each `last_say` bounded ([`said_head`]). A ledger row whose agent is not text is kept: the rule
/// reads it as the shape it is.
fn lane_rows(ctx: &LiveFactContext, task: Option<&str>) -> Value {
    let scoped = |rows: Vec<Value>| {
        Value::Array(
            rows.into_iter()
                .filter(|r| task.is_none_or(|task| r.get("agent").and_then(Value::as_str).is_none_or(|a| names_task(a, task))))
                .map(|mut row| {
                    if let Some(Value::String(said)) = row.get_mut("last_say") {
                        *said = said_head(std::mem::take(said));
                    }
                    row
                })
                .collect(),
        )
    };
    match read_json_opt(&ctx.global_dir.join(".state/lanes/ledger.json")) {
        Ok(Some(Value::Array(rows))) => return scoped(rows),
        Ok(Some(Value::Object(mut m))) => {
            return match m.remove("rows") {
                Some(Value::Array(rows)) => scoped(rows),
                Some(other) => other,
                None => json!([]),
            };
        }
        _ => {}
    }
    scan_session_lane_rows(ctx, task).map(Value::Array).unwrap_or(Value::Null)
}

fn scan_session_lane_rows(ctx: &LiveFactContext, task: Option<&str>) -> Option<Vec<Value>> {
    let tp = ctx.payload.get("transcript_path").and_then(Value::as_str).filter(|s| !s.is_empty())?;
    let base = Path::new(tp.strip_suffix(".zst").unwrap_or(tp).strip_suffix(".jsonl").unwrap_or(tp)).join("subagents");
    if !base.is_dir() {
        return None;
    }
    let max_age_s = ctx.settings.get("subagent_cap.live_max_age_s").and_then(Value::as_f64).unwrap_or(14_400.0);
    let tail_bytes = fleetd_seats::helperdoor::DEFAULT_TAIL_BYTES;
    let mut folders = vec![(base.clone(), String::new())];
    if let Ok(flows) = fs::read_dir(base.join("workflows")) {
        for entry in flows.flatten() {
            if entry.file_type().is_ok_and(|t| t.is_dir()) {
                let name = entry.file_name().to_string_lossy().into_owned();
                folders.push((entry.path(), format!("{name}/")));
            }
        }
    }
    let mut rows = Vec::new();
    for (folder, prefix) in folders {
        let Ok(entries) = fs::read_dir(&folder) else { continue };
        let mut by_stem: std::collections::BTreeMap<String, (PathBuf, bool)> = std::collections::BTreeMap::new();
        for entry in entries.flatten() {
            let name = entry.file_name().to_string_lossy().into_owned();
            let Some(stem) = fleetd_infra::transcript::stem(&name).and_then(|s| s.strip_prefix("agent-")).map(str::to_owned) else { continue };
            let packed = name.ends_with(".zst");
            match by_stem.get(&stem) {
                Some((_, false)) if packed => continue,
                _ => { by_stem.insert(stem, (entry.path(), packed)); }
            }
        }
        for (stem, (path, _)) in by_stem {
            let agent = format!("{prefix}{stem}");
            if task.is_some_and(|task| !names_task(&agent, task)) {
                continue;
            }
            if let Ok(meta) = fs::metadata(&path) {
                if let Ok(mtime) = meta.modified().and_then(|m| m.duration_since(UNIX_EPOCH).map_err(std::io::Error::other)) {
                    if ctx.now_epoch - mtime.as_secs_f64() >= max_age_s { continue; }
                }
            }
            let label = read_json_opt(&path.with_file_name(format!("agent-{stem}.meta.json"))).ok().flatten()
                .and_then(|d| d.get("description").and_then(Value::as_str).map(|s| s.trim().to_string()))
                .filter(|s| !s.is_empty());
            let (last_say_read, last_say, last_say_age_s, tail) = match read_tail_string_with(&path, tail_bytes, &ctx.settings) {
                Ok(text) => {
                    let mut tail = tail_facts(&text);
                    let said_text = tail.said.take().map(said_head);
                    let age = tail.said_at.as_deref().and_then(fleetd_infra::time::strptime_head_epoch).map(|at| ((ctx.now_epoch as i64) - at).max(0));
                    (true, said_text, age, tail)
                }
                Err(_) => (false, None, None, TailFacts::default()),
            };
            // Most helpers stand in their parent's folder and go to their lane by command: the one other tree they went to is
            // theirs. Of two, one clean says nothing of the other, so neither is named.
            let worktree = own_linked_worktree(tail.cwd.as_deref(), ctx).or_else(|| {
                let here = ctx.scalars.cwd.as_deref().and_then(tree_above);
                let trees: BTreeSet<String> = tail.went_to.iter().filter_map(|dir| tree_above(dir)).filter(|t| here.as_ref() != Some(t)).collect();
                trees.first().filter(|_| trees.len() == 1).and_then(|tree| own_linked_worktree(Some(tree), ctx))
            });
            let folder = worktree.clone().or(tail.cwd);
            rows.push(json!({
                "agent": agent, "label": label, "worktree": worktree,
                "last_say": last_say, "last_say_age_s": last_say_age_s, "last_say_read": last_say_read, "folder": folder,
            }));
        }
    }
    Some(rows)
}

/// Non-blank characters a row's `last_say` keeps. Its one reader, stop-quiet, shows it as `laneledger._said_text` does
/// (Python's `str.split()` runs of blanks joined by one space, the first 80 characters, `~` past them).
const SAID_KEPT: usize = 256;



/// A row's last line as stop-quiet reads it, bounded: a line of more than [`SAID_KEPT`] characters keeps each run of blanks as one space and ends after its first [`SAID_KEPT`] non-blank characters, so `_said_text` of it is `_said_text` of the whole line, while the row stays small.
fn said_head(text: String) -> String {
    if text.chars().nth(SAID_KEPT).is_none() {
        return text;
    }
    let (mut out, mut solid, mut blank) = (String::new(), 0usize, false);
    for c in text.chars() {
        if is_py_space(c) {
            if !blank {
                out.push(' ');
                blank = true;
            }
            continue;
        }
        if solid == SAID_KEPT {
            break;
        }
        out.push(c);
        solid += 1;
        blank = false;
    }
    out
}


fn read_tail_string_with(path: &Path, tail_bytes: u64, settings: &BTreeMap<String, Value>) -> std::io::Result<String> {
    let tail = crate::transcript_tail::read_tail(path, tail_bytes, settings)?;
    let raw = tail.as_slice();
    let slice = if tail.truncated {
        raw.iter().position(|&b| b == b'\n').map_or(raw, |i| &raw[i + 1..])
    } else {
        raw
    };
    Ok(String::from_utf8_lossy(slice).into_owned())
}

#[cfg(test)]
pub(crate) fn read_tail_string(path: &Path, tail_bytes: u64) -> std::io::Result<String> {
    read_tail_string_with(path, tail_bytes, &BTreeMap::new())
}

fn own_linked_worktree(cwd: Option<&str>, ctx: &LiveFactContext) -> Option<String> {
    let dir = Path::new(cwd?);
    if !dir.is_dir() {
        return None;
    }
    if !fs::symlink_metadata(dir.join(".git")).is_ok_and(|m| m.file_type().is_file()) {
        return None;
    }
    let caller = ctx.scalars.cwd.as_deref().filter(|s| !s.is_empty())?;
    let wt_canon = fs::canonicalize(dir).ok()?;
    let caller_canon = fs::canonicalize(caller).ok()?;
    if wt_canon == caller_canon || caller_canon.starts_with(&wt_canon) {
        return None;
    }
    Some(wt_canon.to_string_lossy().into_owned())
}

/// What the tail of a helper's transcript says of it.
#[derive(Default)]
struct TailFacts {
    said: Option<String>,
    said_at: Option<String>,
    cwd: Option<String>,
    /// The folders its commands went to (`cd DIR`, `git -C DIR`).
    went_to: BTreeSet<String>,
}

/// The absolute folders a tool call's input goes to by `cd ` or `-C `.
fn folders_gone_to(input: &str) -> Vec<String> {
    ["cd ", "-C "].iter().flat_map(|mark| input.match_indices(mark).map(move |(at, _)| (at, at + mark.len())))
        .filter(|(at, _)| !input[..*at].ends_with(|c: char| c.is_alphanumeric() || c == '-'))
        .map(|(_, from)| input[from..].trim_start_matches(['"', '\'', '\\', ' ']))
        .filter(|rest| rest.starts_with('/'))
        .map(|rest| rest.split(|c: char| c.is_whitespace() || matches!(c, '"' | '\'' | '\\' | ';' | '&' | '|' | ')' | '`')).next().unwrap_or(rest).to_owned())
        .collect()
}

/// The checkout `dir` lies in, by its real path: the nearest folder at or above it that holds a `.git`.
fn tree_above(dir: &str) -> Option<String> {
    let tree = Path::new(dir).ancestors().find(|d| d.join(".git").exists())?;
    Some(fs::canonicalize(tree).ok()?.to_string_lossy().into_owned())
}

fn tail_facts(text: &str) -> TailFacts {
    let (mut said_text, mut said_at, mut last_cwd) = (None, None, None);
    let mut went_to = BTreeSet::new();
    for line in text.lines() {
        let Ok(Value::Object(rec)) = serde_json::from_str::<Value>(line) else { continue };
        let blocks = rec.get("message").and_then(|m| m["content"].as_array());
        for call in blocks.into_iter().flatten().filter(|b| b["type"] == "tool_use") {
            went_to.extend(folders_gone_to(&call["input"].to_string()));
        }
        if let Some(cwd) = rec.get("cwd").and_then(Value::as_str).map(str::trim).filter(|s| s.starts_with('/')) {
            last_cwd = Some(cwd.to_string());
        }
        if rec.get("type").and_then(Value::as_str) != Some("assistant") { continue; }
        if let Some(ts) = rec.get("timestamp").and_then(Value::as_str) { said_at = Some(ts.to_string()); }
        let content = rec.get("message").and_then(|m| m.get("content"));
        let body = match content {
            Some(Value::String(s)) => (!s.trim().is_empty()).then(|| s.trim().to_string()),
            Some(Value::Array(items)) => {
                let parts: Vec<&str> = items.iter()
                    .filter(|b| b.get("type").and_then(Value::as_str) == Some("text"))
                    .filter_map(|b| b.get("text").and_then(Value::as_str).map(str::trim).filter(|t| !t.is_empty()))
                    .collect();
                (!parts.is_empty()).then(|| parts.join("\n"))
            }
            _ => None,
        };
        if body.is_some() { said_text = body; }
    }
    TailFacts { said: said_text, said_at, cwd: last_cwd, went_to }
}

fn read_lane_dirty(ctx: &LiveFactContext, args: &Value) -> Result<Value, String> {
    // Honor the context's git_bin seam (state_claim does the same): an in-process caller that pins a test shim
    // never depends on the process PATH.
    read_lane_dirty_with_git(ctx, args, ctx.git_bin.as_deref().unwrap_or_else(|| Path::new("git")))
}

fn read_lane_dirty_with_git(ctx: &LiveFactContext, args: &Value, git_bin: &Path) -> Result<Value, String> {
    const LANE_DIRTY_TIMEOUT: Duration = Duration::from_secs(2);
    const LANE_DIRTY_MAX_BYTES: usize = 4 << 20;
    let (agent, fresh_clean) = match args {
        Value::String(s) => (s.as_str(), false),
        Value::Object(m) => (
            m.get("agent").and_then(Value::as_str).unwrap_or(""),
            m.get("fresh_clean").and_then(Value::as_bool).unwrap_or(false),
        ),
        _ => ("", false),
    };
    let wt = lane_rows(ctx, Some(agent)).as_array().and_then(|rows| {
        rows.iter().find(|r| r.get("agent").and_then(Value::as_str) == Some(agent))
            .and_then(|r| r.get("worktree").and_then(Value::as_str)).map(str::to_string)
    });
    let unknown = json!({ "dirty": 0, "dirty_files": null });
    let Some(dir) = wt.filter(|d| Path::new(d).is_dir()) else { return Ok(unknown); };
    let max_age_s = ctx.settings.get("lane_ledger.dirty_max_age_s").and_then(Value::as_f64).filter(|s| s.is_finite()).unwrap_or(60.0).max(0.0);
    let spawn = ctx.settings.get("fleetd.request_spawn").and_then(Value::as_bool).unwrap_or(true);
    let key = stat_key(Path::new(&dir));
    if let Some(held) = dirty_snapshots().lock().unwrap_or_else(std::sync::PoisonError::into_inner).get(&dir) {
        let fresh = key.is_some() && held.key == key && held.at.elapsed().as_secs_f64() < max_age_s;
        let held_clean = held.value.get("dirty").and_then(Value::as_u64) == Some(0);
        if fresh_clean && held_clean {
            if !spawn {
                return Ok(unknown);
            }
        } else if fresh || !spawn {
            return Ok(held.value.clone());
        }
    }
    if !spawn {
        return Ok(unknown);
    }
    let mut cmd = Command::new(git_bin);
    cmd.args(fleetd_infra::child::QUIET_GIT)
        .args(["-C", &dir, "status", "--porcelain"])
        .env("GIT_CONFIG_GLOBAL", "/dev/null");
    match fleetd_infra::child::capped(&mut cmd, None, LANE_DIRTY_TIMEOUT, LANE_DIRTY_MAX_BYTES) {
        Ok(o) if o.ok() => {
            let lines: Vec<String> = o.out_text().lines().filter(|l| !l.trim().is_empty()).map(str::to_string).collect();
            let value = json!({ "dirty": lines.len(), "dirty_files": lines });
            let mut held = dirty_snapshots().lock().unwrap_or_else(std::sync::PoisonError::into_inner);
            if held.len() >= DIRTY_SNAPSHOTS_MAX && !held.contains_key(&dir) {
                if let Some(oldest) = held.iter().min_by_key(|(_, s)| s.at).map(|(d, _)| d.clone()) {
                    held.remove(&oldest);
                }
            }
            held.insert(dir, DirtySnapshot { key, at: std::time::Instant::now(), value: value.clone() });
            Ok(value)
        }
        _ => Ok(unknown),
    }
}

struct DirtySnapshot {
    key: Option<StatKey>,
    at: std::time::Instant,
    value: Value,
}

/// The most worktrees whose snapshot one process keeps; past it the oldest goes.
const DIRTY_SNAPSHOTS_MAX: usize = 512;

fn dirty_snapshots() -> &'static Mutex<BTreeMap<String, DirtySnapshot>> {
    static HELD: OnceLock<Mutex<BTreeMap<String, DirtySnapshot>>> = OnceLock::new();
    HELD.get_or_init(|| Mutex::new(BTreeMap::new()))
}

fn read_transcript_model(ctx: &LiveFactContext, args: &Value) -> Result<Value, String> {
    let path_str = args.get("path").and_then(Value::as_str).ok_or("transcript.model wants {path, scan_bytes}")?;
    let scan = args.get("scan_bytes").and_then(Value::as_i64).ok_or("transcript.model wants {path, scan_bytes}")?;
    let path = Path::new(path_str);
    let unread = || Ok(json!({ "model": null, "why": "the transcript did not read" }));
    let missing = || Ok(json!({ "model": null, "why": "the transcript's tail names no model" }));
    let scan_u64 = scan.max(0) as u64;
    if scan_u64 == 0 {
        return match crate::transcript_tail::read_tail(path, 0, &ctx.settings) {
            Ok(_) => missing(),
            Err(_) => unread(),
        };
    }
    let find_model = |buf: &[u8], truncated: bool| -> Option<String> {
        let slice = if truncated { buf.iter().position(|&b| b == b'\n').map_or(&[][..], |p| &buf[p + 1..]) } else { buf };
        for raw in slice.split(|&b| b == b'\n').rev().filter(|r| !r.is_empty()) {
            let text = String::from_utf8_lossy(raw);
            if !text.contains("\"model\"") && !text.contains("\"modelId\"") { continue; }
            let Ok(row @ Value::Object(_)) = serde_json::from_str::<Value>(&text) else { continue };
            if row.get("isSidechain").is_some_and(super::truthy) { continue; }
            let model = match row.get("type").and_then(Value::as_str) {
                Some("assistant") => row.get("message").and_then(|m| m.get("model")).and_then(Value::as_str),
                Some("attachment") => row.get("attachment").filter(|a| a.get("type").and_then(Value::as_str) == Some("model"))
                    .and_then(|a| a.get("identity")).and_then(|i| i.get("modelId")).and_then(Value::as_str),
                _ => None,
            };
            if let Some(m) = model.filter(|m| !m.is_empty() && !m.starts_with('<')) {
                return Some(m.to_owned());
            }
        }
        None
    };
    match scan_transcript_tail(path, scan_u64, &ctx.settings, &[64 << 10, 256 << 10, 1 << 20, scan_u64], find_model) {
        Ok(Some(m)) => Ok(json!({ "model": m, "why": null })),
        Ok(None) => missing(),
        Err(()) => unread(),
    }
}

fn read_friction_passes(ctx: &LiveFactContext, args: &Value) -> Result<Value, String> {
    let req = |k: &str| args.get(k).and_then(Value::as_str).ok_or("friction.passes wants {guard, reason, window_s}");
    let (guard, reason) = (req("guard")?, req("reason")?);
    let window = args.get("window_s").and_then(Value::as_i64).ok_or("friction.passes wants {guard, reason, window_s}")?;
    let retain = ctx.settings.get("friction.retain_days").and_then(Value::as_i64).filter(|d| *d > 0).unwrap_or(29);
    let max_bytes = crate::friction::FRICTION_TAIL_MAX_BYTES;
    match crate::friction::count_friction_passes(&ctx.global_dir, guard, reason, window, ctx.now_epoch, retain, max_bytes) {
        Ok(n) => Ok(json!({ "count": n, "why": null })),
        Err(why) => Ok(json!({ "count": null, "why": why })),
    }
}
