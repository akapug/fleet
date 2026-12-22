//! Lane, stop-guard, door-store, registry, skill, transcript, angles, quote,
//! pkill, and pane fact readers (zero `unsafe`, zero `libc`).

use std::collections::{BTreeMap, BTreeSet};
use std::fs::{self, OpenOptions};
use std::io::{BufRead, BufReader, ErrorKind, Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::{Arc, LazyLock, Mutex, OnceLock};
use std::time::{Duration, UNIX_EPOCH};

use fleetd_bones::sensors;
use fleetd_infra::crypto::{blake2b_hex, hex_decode_lower, hex_encode, sha256_hex};
use fleetd_infra::fs::{open_no_follow, read_no_follow, read_regular, replace_atomic, ReplaceOptions};
use fleetd_infra::time::{civil_from_days, UtcTimestamp};
use fleetd_store::store_jit::FileSig;
use serde_json::{json, Map, Value};

use super::git::{cached_registry, file_sig};
use super::reply_cache::{
    cached_prompt_census, cached_stop_reply_file, empty_census_value, lru_push, lru_touch,
    project_census_for_entries,
};
use super::seat::resolved_seat;
use super::{is_py_space, read_json_opt, realpath, LiveFactContext, LiveReader};
use crate::door_store::ScopeRead;

/// The lane, stop-guard, door-store, registry, skill, transcript, angles, quote, pkill and pane readers, by fact name
/// ([`super::live_reader`]).
pub(crate) static READERS: &[(&str, LiveReader)] = &[
    ("dropwatch.bound", read_dropwatch_bound),
    ("lane.rows", read_lane_rows), ("lane.dirty", read_lane_dirty), ("lane.land", read_lane_land),
    ("lane.prior_art", read_lane_prior_art),
    ("stop.context", read_stop_context), ("chat.inbox", read_chat_inbox), ("chat.beacon", read_chat_beacon),
    ("stop.held", read_stop_held), ("stop.mood", read_stop_mood), ("stop.away", |c, _| read_stop_check(c, "away")),
    ("stop.reply_data", read_stop_reply_data), ("stop.sensor", |c, _| read_stop_check(c, "sensor")),
    ("stop.paused", |c, _| read_stop_check(c, "paused")), ("door.said", read_door_said),
    ("door.store_routes", read_door_store_routes), ("door.store_entries", read_door_store_entries),
    ("door.unread_routes", |_, _| Ok(json!([]))), ("door.sensor_admit", read_door_sensor_admit),
    ("store.gloss", read_store_gloss), ("registry.project", read_registry_project),
    ("registry.cwd_project", read_registry_project), ("saguide.own_projects", read_saguide_own_projects),
    ("caller.cwd", read_caller_cwd), ("caller.lineage", |c, _| Ok(caller_lineage(c.caller_pid))),
    ("skill.automatic", read_skill_automatic),
    ("transcript.inside", read_transcript_inside), ("transcript.model", read_transcript_model),
    ("friction.passes", read_friction_passes), ("angles.named", read_angles_named),
    ("quote.key", |_, a| Ok(Value::String(blake2b_hex(a.as_str().unwrap_or("").as_bytes(), 8)))),
    ("pkill.euid", read_pkill_euid), ("pkill.matches_empty", read_pkill_matches_empty),
    ("pkill.reach", read_pkill_reach), ("hosts.sends", |_, _| Ok(hosts_sends_value())),
    ("pane.tables", read_pane_tables), ("pane.target", read_pane_target), ("pane.agent", read_pane_agent),
    ("pane.composer", read_pane_composer), ("pane.present", read_pane_present), ("pane.custody", read_pane_custody),
];

/// Builder-brief prose only. The caller supplies crate hints, never a path or verdict.
fn read_lane_prior_art(ctx: &LiveFactContext, args: &Value) -> Result<Value, String> {
    use fleetd_tasks::work::prior_art::{self, Policy};
    let root = ctx.fallback_root.get().map(PathBuf::as_path);
    let crates = args.as_str().unwrap_or_default();
    let policy = Policy::from_values(|key| ctx.settings.get(key));
    Ok(Value::String(prior_art::note(root, ctx.now_epoch as u64, policy, crates, None)))
}

// A path a reader joins is read inside a fn of its own, where checks/statecensus.go sees it.
fn read_dropwatch_bound(c: &LiveFactContext, _: &Value) -> Result<Value, String> {
    Ok(Value::Bool(c.global_dir.join(".state/dropwatch").is_dir()))
}

/// `lane.rows`: the rows the call's `TaskStop` names, never the whole census.
fn read_lane_rows(ctx: &LiveFactContext, _: &Value) -> Result<Value, String> {
    Ok(lane_rows(ctx, call_task(ctx)))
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
    let base = Path::new(tp.strip_suffix(".jsonl").unwrap_or(tp)).join("subagents");
    if !base.is_dir() {
        return None;
    }
    let max_age_s = ctx.settings.get("subagent_cap.live_max_age_s").and_then(Value::as_f64).unwrap_or(14_400.0);
    let tail_bytes = ctx.settings.get("subagent_cap.tail_bytes").and_then(Value::as_u64).unwrap_or(65_536);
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
        for entry in entries.flatten() {
            let name = entry.file_name().to_string_lossy().into_owned();
            let Some(stem) = name.strip_prefix("agent-").and_then(|s| s.strip_suffix(".jsonl")) else { continue };
            let agent = format!("{prefix}{stem}");
            if task.is_some_and(|task| !names_task(&agent, task)) {
                continue;
            }
            let path = entry.path();
            if let Ok(meta) = entry.metadata() {
                if let Ok(mtime) = meta.modified().and_then(|m| m.duration_since(UNIX_EPOCH).map_err(std::io::Error::other)) {
                    if ctx.now_epoch - mtime.as_secs_f64() >= max_age_s { continue; }
                }
            }
            let label = read_json_opt(&path.with_file_name(format!("agent-{stem}.meta.json"))).ok().flatten()
                .and_then(|d| d.get("description").and_then(Value::as_str).map(|s| s.trim().to_string()))
                .filter(|s| !s.is_empty());
            let (last_say_read, last_say, last_say_age_s, last_cwd) = match read_tail_string_with(&path, tail_bytes, &ctx.settings) {
                Ok(text) => {
                    let (said_text, said_at, cwd) = tail_last_said_and_cwd(&text);
                    let said_text = said_text.map(said_head);
                    let age = said_at.as_deref().and_then(fleetd_infra::time::strptime_head_epoch).map(|at| ((ctx.now_epoch as i64) - at).max(0));
                    (true, said_text, age, cwd)
                }
                Err(_) => (false, None, None, None),
            };
            let worktree = own_linked_worktree(last_cwd.as_deref(), ctx);
            rows.push(json!({
                "agent": agent, "label": label, "worktree": worktree,
                "last_say": last_say, "last_say_age_s": last_say_age_s, "last_say_read": last_say_read,
            }));
        }
    }
    Some(rows)
}

/// Non-blank characters a row's `last_say` keeps. Its one reader, stop-quiet, shows it as `laneledger._said_text` does
/// (Python's `str.split()` runs of blanks joined by one space, the first 80 characters, `~` past them).
const SAID_KEPT: usize = 256;

/// Python's `str.isspace()`, the blanks `str.split()` splits on (stop-quiet's `PY_BLANKS`).
fn py_blank(c: char) -> bool {
    matches!(c, '\t'..='\r' | '\u{1c}'..='\u{20}' | '\u{85}' | '\u{a0}' | '\u{1680}' | '\u{2000}'..='\u{200a}'
        | '\u{2028}' | '\u{2029}' | '\u{202f}' | '\u{205f}' | '\u{3000}')
}

/// A row's last line as stop-quiet reads it, bounded: a line of more than [`SAID_KEPT`] characters keeps each run of blanks as one space and ends after its first [`SAID_KEPT`] non-blank characters, so `_said_text` of it is `_said_text` of the whole line, while the row stays small.
fn said_head(text: String) -> String {
    if text.chars().nth(SAID_KEPT).is_none() {
        return text;
    }
    let (mut out, mut solid, mut blank) = (String::new(), 0usize, false);
    for c in text.chars() {
        if py_blank(c) {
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
    if let Ok(meta) = fs::symlink_metadata(path) {
        if meta.file_type().is_file() && meta.len() > 0 {
            let tail = crate::transcript_tail::read_tail(path, tail_bytes, settings)?;
            let raw = tail.as_slice();
            let slice = if tail.truncated {
                raw.iter().position(|&b| b == b'\n').map_or(raw, |i| &raw[i + 1..])
            } else {
                raw
            };
            return Ok(String::from_utf8_lossy(slice).into_owned());
        }
    }
    read_tail_string_uncached(path, tail_bytes)
}

#[cfg(test)]
pub(crate) fn read_tail_string(path: &Path, tail_bytes: u64) -> std::io::Result<String> {
    if let Ok(meta) = fs::symlink_metadata(path) {
        if meta.file_type().is_file() && meta.len() > 0 {
            let tail = crate::transcript_tail::read_tail_default(path, tail_bytes)?;
            let raw = tail.as_slice();
            let slice = if tail.truncated {
                raw.iter().position(|&b| b == b'\n').map_or(raw, |i| &raw[i + 1..])
            } else {
                raw
            };
            return Ok(String::from_utf8_lossy(slice).into_owned());
        }
    }
    read_tail_string_uncached(path, tail_bytes)
}

fn read_tail_string_uncached(path: &Path, tail_bytes: u64) -> std::io::Result<String> {
    let mut opts = OpenOptions::new();
    opts.read(true);
    let mut f = open_no_follow(path, &mut opts, true)?;
    let meta = f.metadata()?;
    if !meta.is_file() {
        return Err(std::io::Error::new(
            ErrorKind::InvalidInput,
            format!("{} is not a regular file", path.display()),
        ));
    }
    let len = meta.len();
    let seeked = len > tail_bytes;
    if seeked { f.seek(SeekFrom::Start(len - tail_bytes))?; }
    let mut buf = Vec::new();
    f.take(tail_bytes).read_to_end(&mut buf)?;
    let slice = if seeked {
        buf.iter().position(|&b| b == b'\n').map_or(&buf[..], |i| &buf[i + 1..])
    } else { &buf[..] };
    Ok(String::from_utf8_lossy(slice).into_owned())
}

/// Accept a subagent transcript's `cwd` as its `worktree` ONLY when:
/// (a) `<cwd>/.git` is a regular file (a linked worktree of its own, never a primary checkout's `.git/` directory), and
/// (b) `<cwd>` is not the caller's own folder (or an ancestor of it), compared after canonicalizing both paths.
/// Fails closed (`None`) when the caller's own folder is unknown so a helper in its parent's checkout is never called clean.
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

fn tail_last_said_and_cwd(text: &str) -> (Option<String>, Option<String>, Option<String>) {
    let (mut said_text, mut said_at, mut last_cwd) = (None, None, None);
    for line in text.lines() {
        let Ok(Value::Object(rec)) = serde_json::from_str::<Value>(line) else { continue };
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
    (said_text, said_at, last_cwd)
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
    let key = git_stat_key(Path::new(&dir));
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
    key: Option<GitStatKey>,
    at: std::time::Instant,
    value: Value,
}

/// The most worktrees whose snapshot one process keeps; past it the oldest goes.
const DIRTY_SNAPSHOTS_MAX: usize = 512;

/// (dev, inode, size, mtime_ns) of the git dir's `index` and `HEAD` and of the ref HEAD names (or `packed-refs`): an
/// add, a commit or a checkout moves one.
type GitStatKey = [(u64, u64, u64, i128); 3];

fn dirty_snapshots() -> &'static Mutex<BTreeMap<String, DirtySnapshot>> {
    static HELD: OnceLock<Mutex<BTreeMap<String, DirtySnapshot>>> = OnceLock::new();
    HELD.get_or_init(|| Mutex::new(BTreeMap::new()))
}

/// The worktree's git dir: `.git` itself, or the `gitdir:` a linked worktree's `.git` file names.
fn git_dir_of(worktree: &Path) -> Option<PathBuf> {
    let dot = worktree.join(".git");
    if dot.is_dir() {
        return Some(dot);
    }
    let text = String::from_utf8(read_regular(&dot).ok()?).ok()?;
    let named = text.lines().find_map(|l| l.strip_prefix("gitdir:")).map(str::trim).filter(|s| !s.is_empty())?;
    let named = Path::new(named);
    Some(if named.is_absolute() { named.to_path_buf() } else { worktree.join(named) })
}

fn git_stat_key(worktree: &Path) -> Option<GitStatKey> {
    use std::os::unix::fs::MetadataExt;
    let dir = git_dir_of(worktree)?;
    let stamp = |path: &Path| {
        fs::metadata(path).ok().map(|m| (m.dev(), m.ino(), m.size(), i128::from(m.mtime()) * 1_000_000_000 + i128::from(m.mtime_nsec())))
    };
    let head = String::from_utf8(read_regular(&dir.join("HEAD")).ok()?).ok()?;
    // A linked worktree keeps its refs in the common dir its `commondir` file names.
    let common = read_regular(&dir.join("commondir"))
        .ok()
        .and_then(|b| String::from_utf8(b).ok())
        .map(|c| c.trim().to_owned())
        .filter(|c| !c.is_empty())
        .map(|c| if Path::new(&c).is_absolute() { PathBuf::from(c) } else { dir.join(c) })
        .unwrap_or_else(|| dir.clone());
    let named = head.strip_prefix("ref:").map(str::trim).filter(|r| r.starts_with("refs/"));
    let tip = named.and_then(|r| stamp(&common.join(r))).or_else(|| stamp(&common.join("packed-refs"))).unwrap_or_default();
    Some([stamp(&dir.join("index")).unwrap_or_default(), stamp(&dir.join("HEAD"))?, tip])
}

fn read_lane_land(ctx: &LiveFactContext, args: &Value) -> Result<Value, String> {
    let agent = args.as_str().unwrap_or("");
    if agent.is_empty() { return Ok(Value::Null); }
    Ok(read_json_opt(&ctx.global_dir.join(".state/lanes/lands").join(format!("{agent}.json"))).ok().flatten().filter(Value::is_object).unwrap_or(Value::Null))
}

fn session_seat_in_roster(rows: &Map<String, Value>, sid: &str) -> Option<String> {
    let mut current: Option<&str> = None;
    let mut history: Option<&str> = None;
    for (name, val) in rows {
        let Some(row) = val.as_object() else { continue };
        if row.get("session").and_then(Value::as_str) == Some(sid) {
            if current.is_none_or(|best| name.as_str() < best) {
                current = Some(name.as_str());
            }
        } else if current.is_none()
            && row
                .get("sessions")
                .and_then(Value::as_array)
                .is_some_and(|a| a.iter().any(|v| v.as_str() == Some(sid)))
            && history.is_none_or(|best| name.as_str() < best)
        {
            history = Some(name.as_str());
        }
    }
    current.or(history).map(str::to_string)
}

fn read_stop_context(ctx: &LiveFactContext, _: &Value) -> Result<Value, String> {
    let sb = |k: &str, d: bool| ctx.settings.get(k).and_then(Value::as_bool).unwrap_or(d);
    let last = ctx.payload.get("last_assistant_message").and_then(Value::as_str).map(str::to_string);
    let active = ctx.payload.get("stop_hook_active").and_then(Value::as_bool).unwrap_or(false);
    let native_enabled = sb("stop.native_enabled", true);
    let store = stop_store(ctx);
    let mut roster_cache: Option<(Arc<Map<String, Value>>, bool)> = None;
    let seat = if let Some(named) = ctx.scalars.seat.as_deref().filter(|s| !s.is_empty()) {
        Some(named.to_string())
    } else if let Some(sid) = ctx.session_id() {
        let (rows, failed) = roster_cache.get_or_insert_with(|| fleetd_chat::roster::roster_checked_shared(&store));
        if *failed {
            resolved_seat(ctx)
        } else {
            session_seat_in_roster(rows, sid).or_else(|| {
                super::seat::seat_of(None, &ctx.environ, None, &ctx.state_root, &ctx.chat_dir(), &ctx.global_dir, ctx.front_state_root()).or_else(|| {
                    super::seat::session_record_seat(&ctx.state_root, sid).map(|frozen| super::seat::current_name(&ctx.global_dir, ctx.front_state_root(), frozen))
                })
            })
        }
    } else {
        resolved_seat(ctx)
    };
    let seat = match (seat, ctx.session_id()) {
        (Some(s), Some(sid)) if !s.ends_with(fleetd_seats::foldswitch::KEEPER_SUFFIX) => {
            Some(fleetd_seats::foldswitch::as_keeper(&ctx.global_dir, &s, sid))
        }
        (s, _) => s,
    };
    let keeping = seat.as_deref().is_some_and(|s| s.ends_with(fleetd_seats::foldswitch::KEEPER_SUFFIX));
    let room = stop_room(ctx);
    let mut guard = |key: &str| {
        seat.as_deref()
            .is_some_and(|s| guard_enabled_cached(ctx, &store, &mut roster_cache, key, s))
    };
    let (inbox_enabled, beacon_enabled, paused_enabled) = (
        guard("stop_guard.inbox"),
        guard("stop_guard.beacon"),
        guard("stop_guard.paused"),
    );
    let daemon_home = ctx.environ.get("HOME").map(String::as_str);
    let session = ctx.session_id();
    let (unseated_taught, inbox_taught, beacon_taught) = match session {
        Some(sid) if !sid.is_empty() => (
            crate::hooktext::is_taught(&ctx.global_dir, &ctx.settings, daemon_home, sid, "stop-unseated"),
            crate::hooktext::is_taught(&ctx.global_dir, &ctx.settings, daemon_home, sid, "inbox"),
            crate::hooktext::is_taught(&ctx.global_dir, &ctx.settings, daemon_home, sid, "beacon"),
        ),
        _ => (false, false, false),
    };
    let stop_line_chars = crate::hooktext::stop_line_chars(&ctx.settings);
    let helper_nag = match (seat.as_deref(), keeping) {
        (Some(s), false) if !ctx.payload.get("agent_id").is_some_and(crate::facts::truthy) => {
            helper_nag_for_stop(ctx, s, session)
        }
        _ => None,
    };
    if let Some(rec) = ctx.stop_reads.as_deref().filter(|_| !active) {
        rec.word("seat", seat.as_deref());
        if seat.is_some() && native_enabled {
            rec.flag("rest", false);
            rec.word("session", session);
            rec.word("room", Some(room.as_str()));
            rec.flag("stop_guard.inbox", inbox_enabled);
            rec.flag("stop_guard.beacon", beacon_enabled);
            rec.flag("stop_guard.paused", paused_enabled);
            for kind in ["away", "reply", "sensor"] {
                rec.flag(kind, false);
            }
            if paused_enabled {
                rec.flag("paused", false);
            }
        } else if seat.is_none() {
            rec.flag("taught.stop-unseated", unseated_taught);
        }
    }
    Ok(json!({
        "stop_hook_active": active,
        "native_enabled": native_enabled, "store_ok": true, "store_reason": null,
        "seat": seat, "seat_error": null, "session": session,
        "primary_room": room,
        "keeping": keeping, "delivery_held": false, "phase_drain": false,
        "inbox_enabled": inbox_enabled, "beacon_enabled": beacon_enabled,
        "unseated_taught": unseated_taught, "inbox_taught": inbox_taught, "beacon_taught": beacon_taught,
        "stop_line_chars": stop_line_chars,
        "helper_nag": helper_nag,
        "has_last_assistant_message": last.is_some(), "last_assistant_message": last, "last_assistant_message_truncated": false,
        "away_ending_applicable": false, "away_ending_mode": "off", "away_ending_enforced": false,
        "away_turn_marker": "", "away_owner_door": true,
        "sensor_stop_block_enabled": sb("sensors.stop_block", false), "paused_guard_enabled": paused_enabled,
    }))
}

fn read_declared_helpers(ctx: &LiveFactContext, seat: &str) -> Vec<Map<String, Value>> {
    if !fleetd_seats::record::valid_name(seat) {
        return Vec::new();
    }
    let rec = read_json_opt(&ctx.front_state_root().join("seats").join(format!("{seat}.json")))
        .ok()
        .flatten();
    let Some(items) = rec.as_ref().and_then(|d| d.get("helpers")).and_then(Value::as_array) else {
        return Vec::new();
    };
    items
        .iter()
        .filter_map(Value::as_object)
        .filter(|h| {
            h.get("name")
                .and_then(Value::as_str)
                .is_some_and(|n| !n.is_empty() && !n.contains('/') && !n.contains(".."))
        })
        .cloned()
        .collect()
}

fn read_helper_state(global_dir: &Path, seat: &str, name: &str) -> Option<Value> {
    read_json_opt(&global_dir.join(".state").join("helpers").join(format!("{seat}.{name}.json")))
        .ok()
        .flatten()
}

fn read_helper_nag_count(global_dir: &Path, seat: &str, session: Option<&str>) -> i64 {
    let Some(sid) = session.filter(|s| !s.is_empty()) else {
        return 0;
    };
    read_json_opt(&global_dir.join(".state").join("helpers").join(format!("{seat}.nag.json")))
        .ok()
        .flatten()
        .and_then(|d| d.get(sid).and_then(Value::as_i64))
        .unwrap_or(0)
        .max(0)
}

fn helper_nag_for_stop(ctx: &LiveFactContext, seat: &str, session: Option<&str>) -> Option<Value> {
    let declared = read_declared_helpers(ctx, seat);
    if declared.is_empty() {
        return None;
    }
    let stale = ctx
        .settings
        .get("helpers.beat_stale_s")
        .and_then(Value::as_f64)
        .filter(|v| v.is_finite())
        .map(|v| v.clamp(60.0, 86_400.0))
        .unwrap_or(900.0);
    let now = ctx.now_epoch;
    let session_opt = session.filter(|s| !s.is_empty());
    let mut missing = Vec::new();
    for h in declared {
        let Some(hname) = h.get("name").and_then(Value::as_str) else { continue };
        let hdoc = read_helper_state(&ctx.global_dir, seat, hname);
        let owner = hdoc
            .as_ref()
            .and_then(|d| d.get("owner_session"))
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty());
        let beat = hdoc
            .as_ref()
            .and_then(|d| d.get("beat"))
            .and_then(Value::as_f64)
            .filter(|v| v.is_finite())
            .unwrap_or(0.0);
        let alive = owner.is_some_and(|o| {
            (now - beat) < stale && fleetd_seats::foldswitch::keeper_of(&ctx.global_dir, seat, o).is_none()
        });
        if (!alive && owner != session_opt) || (owner == session_opt && (now - beat) >= stale) {
            missing.push(h);
        }
    }
    if missing.is_empty() {
        return None;
    }
    let nag_max = ctx
        .settings
        .get("helpers.start_nag_max")
        .and_then(Value::as_i64)
        .map(|n| n.clamp(0, 20))
        .unwrap_or(2);
    let count = read_helper_nag_count(&ctx.global_dir, seat, session_opt);
    if count >= nag_max {
        return None;
    }
    let model_default = ctx
        .settings
        .get("helpers.model")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .unwrap_or("opus");
    let mut lines = Vec::with_capacity(missing.len() + 2);
    lines.push(format!(
        "[fleet helper] seat {seat} declares {} standing the helper that runs nowhere now; start {} before you end this turn:",
        missing.len(),
        if missing.len() == 1 { "it" } else { "each" }
    ));
    for h in &missing {
        let hname = h.get("name").and_then(Value::as_str).unwrap_or("");
        let hmodel = h
            .get("model")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .unwrap_or(model_default);
        let desc_json = serde_json::to_string(&format!("{hname} for {seat}")).unwrap_or_else(|_| format!("\"{hname} for {seat}\""));
        let model_json = serde_json::to_string(hmodel).unwrap_or_else(|_| format!("\"{hmodel}\""));
        lines.push(format!(
            "  Agent(description={desc_json}, subagent_type=\"general-purpose\", model={model_json}, run_in_background=true, prompt=<the text `fleet seat helper brief {seat} {hname}` prints>)"
        ));
    }
    lines.push(format!(
        "  (said at most {nag_max} times a session; `fleet seat helper status {seat} <name>` shows its owner)"
    ));
    Some(json!({
        "hold": lines.join("\n"),
        "seat": seat,
        "session": session_opt,
        "count": count.saturating_add(1),
    }))
}

/// One Stop check's answer for this Stop, read live.
fn stop_ok() -> Value { json!({ "status": "ok", "hold": null, "reason": null }) }
fn stop_not_moved(reason: &str) -> Value { json!({ "status": "not_moved", "hold": null, "reason": reason }) }
fn sanitize_segment(s: &str) -> String {
    s.chars().map(|c| if c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.') { c } else { '_' }).collect()
}

fn stop_check_answer(ctx: &LiveFactContext, kind: &str) -> Option<Value> {
    match kind {
        "sensor" => Some(stop_sensor_answer(ctx)),
        "away" => Some(stop_not_moved("stop.away_ending")),
        "paused" => Some(stop_not_moved("stop.paused_block")),
        _ => Some(stop_not_moved("stop.unknown")),
    }
}

fn stop_sensor_answer(ctx: &LiveFactContext) -> Value {
    use fleetd_store::{store_jit as sj, store_model as sm, store_resolve as sr};
    let project = ctx.scalars.cwd.as_deref().and_then(|c| project_for_cwd(ctx, c));
    let custom_adopted = ctx.environ.get("FLEET_ADOPTED_DIR").is_some_and(|v| !v.is_empty());
    let routes_sensor = |e: &sm::StoreEntry| {
        let rs = sm::routes(&e.keywords);
        e.injects_into(project.as_deref(), true) && rs.contains("stop.end") && rs.iter().any(|r| r.starts_with("sensor."))
    };
    let (has_unread, bound) = if !custom_adopted {
        let read = sj::lane_read_strict(&ctx.global_dir, project.as_deref(), ctx.now_epoch);
        (!read.unread.is_empty(), read.lane.candidates().iter().any(|e| routes_sensor(e)))
    } else {
        let roots = sm::scoped_roots(&ctx.global_dir, &ctx.environ, project.as_deref());
        let (files, walk_unread) = sm::scoped_walk(&roots);
        let read = sm::rows_of_read_shared(&ctx.global_dir, &roots, &files, sj::racy_s(&ctx.global_dir), ctx.now_epoch);
        let superseded = sr::superseded_row_indices(&read.rows, project.as_deref(), ctx.now_epoch);
        let bound = read.rows.iter().enumerate().any(|(i, e)| {
            !superseded.contains(&i)
                && sr::jit_candidate(e)
                && !sm::expired(e, ctx.now_epoch)
                && routes_sensor(e)
        });
        (!walk_unread.is_empty() || !read.unread.is_empty(), bound)
    };
    if !has_unread && !bound { stop_ok() } else { stop_not_moved("stop.sensor_block") }
}

fn read_stop_check(ctx: &LiveFactContext, kind: &str) -> Result<Value, String> {
    let Some(doc) = resolved_seat(ctx).and_then(|_| stop_check_answer(ctx, kind)) else {
        return Ok(stop_ok());
    };
    let hold = doc.get("hold").cloned().unwrap_or(Value::Null);
    if let Some(rec) = ctx.stop_reads.as_deref().filter(|_| !hold.is_null()) {
        // A check that held: the text checks record that they held (`stopreads.check`); inbox and beacon, that their
        // refusal is taught (the chain taps `taught.<kind>`).
        match kind {
            "away" | "sensor" | "paused" => rec.flag(kind, true),
            _ => rec.holding(kind),
        }
    }
    Ok(json!({
        "status": doc.get("status").and_then(Value::as_str).unwrap_or("ok"),
        "hold": hold,
        "reason": doc.get("reason").cloned().unwrap_or(Value::Null),
    }))
}

fn read_chat_inbox(ctx: &LiveFactContext, _: &Value) -> Result<Value, String> {
    read_chat_inbox_with(ctx, &fleetd_seats::census::RealProc::default())
}

/// [`read_chat_inbox`] over the process table `proc` its live-waiter read walks.
pub fn read_chat_inbox_with(ctx: &LiveFactContext, proc: &dyn fleetd_seats::census::ProcFs) -> Result<Value, String> {
    let Some(seat) = resolved_seat(ctx) else { return Ok(stop_ok()) };
    let rec = ctx.stop_reads.as_deref();
    let store = stop_store(ctx);
    let primary = stop_room(ctx);
    let session = ctx.session_id();
    let read = fleetd_chat::stopread::pending(&store, &seat, session, &primary);
    let rows = read.rows;
    if let Some(rec) = rec {
        rec.rows("pending", &rows);
        if !read.unread.is_empty() {
            rec.raw("unread", json!(read.unread));
        }
    }
    let latch = fleetd_chat::stopread::latch_path(&store, &primary, &seat, session, fleetd_chat::stopread::INBOX_LATCH);
    let told = fleetd_chat::stopread::told(&store, &primary, &seat, session);
    let fault_id = (!read.unread.is_empty()).then(|| format!("unread:{}", &sha256_hex(read.unread.join("\n").as_bytes())[..12]));
    if rows.is_empty() && fault_id.is_none() {
        if told.as_ref().is_some_and(|t| !t.is_empty()) {
            return Ok(json!({ "status": "ok", "hold": null, "reason": null, "latch": inbox_latch_args(&latch, &[], &seat, session, &BTreeMap::new()) }));
        }
        return Ok(stop_ok());
    }
    if let Some(rec) = rec {
        rec.ids("told", told.as_deref());
    }
    let said: BTreeSet<String> = told.iter().flatten().filter_map(Value::as_str).map(str::to_string).collect();
    let rid = |row: &Map<String, Value>| row.get("id").map_or_else(|| "None".to_string(), fleetd_chat::render::py_str);
    let mut ids: Vec<String> = rows.iter().map(|(room, row)| format!("{room}:{}", rid(row))).chain(fault_id.clone()).collect();
    ids.sort();
    if ids.iter().all(|id| said.contains(id)) {
        return Ok(stop_ok());
    }
    let now = ctx.now_epoch;
    let live = read.unread.is_empty() && !rows.is_empty() && {
        let register = fleetd_seats::record::Register::new(ctx.front_state_root().join("seats"), ctx.global_dir.join("seats"))
            .with_global_dir(ctx.global_dir.clone());
        live_waiter(ctx, proc, &seat, &register).ok().flatten().is_some()
    };
    if let Some(rec) = rec {
        rec.raw("now", json!(now));
        rec.flag("waiter", live);
    }
    if live && beacon_covers(ctx, &store, &rows, &seat, now) {
        return Ok(stop_ok());
    }
    if let Some(rec) = rec {
        rec.holding("inbox");
    }
    let setting = |k: &str, d: u64| ctx.settings.get(k).and_then(Value::as_u64).unwrap_or(d).max(1) as usize;
    let (most, width) = (setting("stop_guard.max_rows", 3), setting("stop_guard.row_chars", 160));
    let mut lines = Vec::new();
    let mut whole: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();
    for (room, row) in rows.iter().take(most) {
        let (line, shown) = inbox_row_line(room, row, now, width);
        if shown {
            whole.entry(room.clone()).or_default().insert(rid(row));
        }
        lines.push(format!("   {line}"));
    }
    let short = |row: &Map<String, Value>| rid(row).chars().take(8).collect::<String>();
    let mut hold = String::new();
    if !rows.is_empty() {
        let shown: Vec<String> = rows.iter().take(most).map(|(_, r)| short(r)).collect();
        let rest: Vec<String> = rows.iter().skip(most).map(|(_, r)| short(r)).collect();
        let more = if rest.is_empty() { String::new() } else { format!("; +{} more: `fleet chat read --id {}`", rest.len(), rest.join(",")) };
        hold = format!("Unread for you ({}) -> act on {}, or `fleet chat ack {}`{more}\n{}",
            rows.len(), if rows.len() == 1 { "it" } else { "each" }, shown.join(" "), lines.join("\n"));
    }
    if !read.unread.is_empty() {
        if !hold.is_empty() {
            hold.push('\n');
        }
        hold.push_str(&format!("Unread state UNKNOWN: {} did not read, so rows to you may be waiting there: `fleet chat read --dm --seat {seat}` and `fleet chat read --caught-up`", read.unread.join("; ")));
    }
    Ok(json!({ "status": "ok", "hold": hold, "reason": null, "latch": inbox_latch_args(&latch, &ids, &seat, session, &whole) }))
}

fn beacon_covers(ctx: &LiveFactContext, store: &fleetd_chat::store::ChatStore, rows: &[(String, Map<String, Value>)], seat: &str, now: f64) -> bool {
    let Some(bound) = ctx.settings.get("seats.inbox_note_max_age_s").and_then(Value::as_f64) else { return false };
    let scope = fleetd_chat::deliverable::seat_scope(store, seat, now as i64);
    let chat_settings = fleetd_chat::settings::Settings::new(&ctx.global_dir);
    !rows.is_empty() && rows.iter().all(|(room, row)| {
        let at = row.get("ts").and_then(Value::as_str).and_then(fleetd_chat::readop::parse_ts_epoch);
        at.is_some_and(|at| now - (at as f64) < bound)
            && fleetd_chat::deliverable::deliverable(&chat_settings, row, seat, room, &scope, false, true)
    })
}

fn inbox_row_line(room: &str, row: &Map<String, Value>, now: f64, width: usize) -> (String, bool) {
    let text = row.get("text").or_else(|| row.get("message")).and_then(Value::as_str).unwrap_or("");
    let flat = text.split_whitespace().collect::<Vec<_>>().join(" ");
    let id8: String = row.get("id").and_then(Value::as_str).unwrap_or("UNKNOWN").chars().take(8).collect();
    let whole = flat.chars().count() <= width;
    let snippet = if whole { flat.clone() } else { format!("{} … [cut: fleet chat read --id {id8} --full]", flat.chars().take(width).collect::<String>()) };
    let age = row.get("ts").and_then(Value::as_str).and_then(fleetd_chat::readop::parse_ts_epoch).map(|at| at as f64)
        .filter(|at| *at <= now).map_or_else(String::new, |at| format!(" ({}m)", ((now - at) / 60.0) as i64));
    let room_part = if room == "main" { String::new() } else { format!(" #{room}") };
    let sender = row.get("sender").or_else(|| row.get("from")).and_then(Value::as_str).unwrap_or("unknown");
    (format!("{id8}{age}{room_part} {sender}: \"{snippet}\""), whole)
}

fn inbox_latch_args(latch: &Path, ids: &[String], seat: &str, session: Option<&str>, whole: &BTreeMap<String, BTreeSet<String>>) -> Value {
    json!({ "path": latch.display().to_string(), "ids": ids, "seat": seat, "session": session, "whole": whole })
}

/// The chat store a Stop's guard reads.
fn stop_store(ctx: &LiveFactContext) -> fleetd_chat::store::ChatStore {
    fleetd_chat::store::ChatStore::new(ctx.chat_dir(), ctx.global_dir.clone())
}

fn stop_room(ctx: &LiveFactContext) -> String {
    let env = |k: &str| ctx.environ.get(k).map(String::as_str).filter(|s| !s.is_empty());
    if let Some(room) = env("FLEET_CHAT_ROOM").or_else(|| env("MELD_CHAT_ROOM")) {
        return room.to_string();
    }
    let cwd = ctx.payload.get("cwd").and_then(Value::as_str).filter(|s| !s.is_empty()).or_else(|| env("PWD"));
    cwd.and_then(|c| fleetd_chat::readop::room_of(&ctx.global_dir, c)).unwrap_or_else(|| "main".to_string())
}

fn guard_enabled_cached(
    ctx: &LiveFactContext,
    store: &fleetd_chat::store::ChatStore,
    roster: &mut Option<(Arc<Map<String, Value>>, bool)>,
    key: &str,
    seat: &str,
) -> bool {
    let host = ctx.settings.get(key).and_then(Value::as_bool).unwrap_or(true);
    let Some(canonical) = fleetd_chat::names::canonical(seat) else { return host };
    let list = match key {
        "stop_guard.inbox" => "stop_guard.inbox_seats",
        "stop_guard.beacon" => "stop_guard.beacon_seats",
        "stop_guard.mood" => "stop_guard.mood_seats",
        _ => return host,
    };
    let words: Vec<&str> = ctx.settings.get(list).and_then(Value::as_array).into_iter().flatten().filter_map(Value::as_str).collect();
    if words.is_empty() {
        return host;
    }
    let (rows, failed) = roster.get_or_insert_with(|| fleetd_chat::roster::roster_checked_shared(store));
    let hits = rows.keys().filter(|n| fleetd_chat::names::canonical(n).as_deref() == Some(canonical.as_str())).count();
    if *failed || hits != 1 {
        return host;
    }
    let mut value = None;
    for word in words {
        if let Some((name, cand)) = word.split_once('=') {
            if fleetd_chat::names::recipient_matches(name, &canonical) {
                value = Some(cand);
            }
        }
    }
    match value {
        Some("on") => true,
        Some("off") => false,
        _ => host,
    }
}

pub const BEACON_LATCH: &str = "stopbeacon";

/// The Stop's mood latch kind, beside the beacon's: `<chat>/<room>.stopmood.<seat>[.<sid8>]` holds the ask epoch the
/// one hold this Stop is owed already said, so the re-stop passes and only a fresh ask holds again.
pub const MOOD_LATCH: &str = "stopmood";

fn live_waiter(
    ctx: &LiveFactContext,
    proc: &dyn fleetd_seats::census::ProcFs,
    seat: &str,
    register: &fleetd_seats::record::Register,
) -> std::io::Result<Option<(i32, u64)>> {
    let proc_root = proc.root_hint().unwrap_or(&ctx.state_root);
    let memo_key = (proc_root.to_path_buf(), seat.to_ascii_lowercase());
    let cached = ctx
        .waiter_cache
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .get(&memo_key)
        .cloned();
    if let Some(hit) = cached {
        match hit {
            Ok(Some((pid, start))) => {
                if matches!(proc.stat(pid), Ok(Some(s)) if s.starttime == start) {
                    return Ok(Some((pid, start)));
                }
                ctx.waiter_cache
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .remove(&memo_key);
            }
            Ok(None) => return Ok(None),
            Err((kind, msg)) => return Err(std::io::Error::new(kind, msg)),
        }
    }
    let chat_settings = fleetd_chat::settings::Settings::new(&ctx.global_dir);
    let standing_pids = fleetd_chat::beacons::registered_waits(
        &fleetd_chat::beacons::registry_dir(&ctx.global_dir),
        seat,
        ctx.now_epoch,
        proc_root,
        &chat_settings,
    );
    let hint_pids: Vec<(i32, u64)> = standing_pids
        .iter()
        .filter_map(|&(pid, start)| Some((i32::try_from(pid).ok()?, start?)))
        .collect();
    let res = fleetd_seats::census::seat_waiter_with_hints(proc, proc_root, seat, &hint_pids, std::time::Duration::ZERO, || register.walk_options());
    let stored = match &res {
        Ok(v) => Ok(*v),
        Err(e) => Err((e.kind(), e.to_string())),
    };
    ctx.waiter_cache
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .insert(memo_key, stored);
    res
}

fn read_chat_beacon(ctx: &LiveFactContext, _: &Value) -> Result<Value, String> {
    read_chat_beacon_with(ctx, &fleetd_seats::census::RealProc::default())
}

pub fn read_chat_beacon_with(ctx: &LiveFactContext, proc: &dyn fleetd_seats::census::ProcFs) -> Result<Value, String> {
    let Some(seat) = resolved_seat(ctx) else { return Ok(stop_ok()) };
    let rec = ctx.stop_reads.as_deref();
    let stamped = super::seat::chat_name(&ctx.environ, &ctx.global_dir, ctx.front_state_root());
    if let Some(rec) = rec { rec.word("stamped", stamped.as_deref()); }
    let Some(stamped) = stamped.filter(|s| !s.is_empty() && s.eq_ignore_ascii_case(&seat)) else { return Ok(stop_ok()) };
    let store = stop_store(ctx);
    let (roster, roster_failed) = fleetd_chat::roster::roster_checked_shared(&store);
    if roster_failed { return Ok(stop_not_moved("stop.beacon_roster_unreadable")); }
    let rostered = fleetd_chat::roster::seat_row(&seat, &roster).is_some();
    if let Some(rec) = rec { rec.flag("rostered", rostered); }
    if !rostered { return Ok(stop_ok()); }
    let register = fleetd_seats::record::Register::new(ctx.front_state_root().join("seats"), ctx.global_dir.join("seats")).with_global_dir(ctx.global_dir.clone());
    let own_val = fleetd_seats::record::valid_name(&seat)
        .then(|| super::seat::read_json_cached(&ctx.front_state_root().join("seats").join(format!("{seat}.json"))).ok().flatten())
        .flatten();
    let fallback_map;
    let record = match own_val.as_deref().and_then(Value::as_object) {
        Some(obj) => Some(obj),
        None => {
            fallback_map = register.get_map(&seat).ok().flatten();
            fallback_map.as_ref()
        }
    };
    let pane = record.is_some_and(|r| {
        r.get("harness").and_then(Value::as_str).is_some_and(|h| fleetd_seats::recipe::hookless(h, Some(r)))
    });
    if let Some(rec) = rec { rec.flag("pane", pane); }
    if pane { return Ok(stop_ok()); }
    let latch = fleetd_chat::stopread::latch_path(&store, &stop_room(ctx), &seat, ctx.session_id(), BEACON_LATCH);
    let arm = PathBuf::from(format!("{}.arm", latch.display()));
    let word = |p: &Path| read_regular(p).ok().map(|b| String::from_utf8_lossy(&b).trim().to_string());
    let (last, last_epoch) = (word(&latch), word(&arm));
    let hold_s = store.settings().int("chat.wait_hold_ms").max(0) as f64 / 1000.0;
    if let Some(held) = fleetd_chat::look::rest_holds_waits(&store, &seat, ctx.now_epoch, hold_s) {
        if let Some(rec) = rec { rec.word("beacon.rest", Some(&held)); }
        let epoch = last_epoch.clone().unwrap_or_else(|| "0".into());
        if last.as_deref() == Some("resting") {
            return Ok(stop_ok());
        }
        return Ok(json!({
            "status": "ok", "hold": null, "reason": null,
            "rest": format!("{seat} is {held}: its waiter does not re-arm while it rests, so this Stop owes no beacon; the rest's end owes it again."),
            "latch": { "path": latch.display().to_string(), "state": "resting", "epoch": epoch },
        }));
    }
    let Ok(waiter) = live_waiter(ctx, proc, &stamped, &register) else {
        return Ok(stop_not_moved("stop.beacon_proc_unreadable"));
    };
    let newest = waiter.is_none().then(|| newest_arm(&ctx.global_dir, &seat)).flatten();
    let (state, epoch) = match waiter {
        Some((pid, start)) => ("armed", format!("{pid}:{start}")),
        None => ("missing-idle", newest.as_ref().map(|n| n.epoch.clone()).or(last_epoch.clone()).unwrap_or_else(|| "0".into())),
    };
    if let Some(rec) = rec {
        rec.word("beacon.last", last.as_deref());
        rec.word("beacon.last_epoch", last_epoch.as_deref());
        rec.flag("beacon.waiter", waiter.is_some());
        rec.word("beacon.epoch", Some(&epoch));
    }
    let same = last.as_deref() == Some(state) && last_epoch.as_deref() == Some(epoch.as_str());
    let latch_args = (!same).then(|| json!({ "path": latch.display().to_string(), "state": state, "epoch": epoch }));
    if state == "armed" || same {
        return Ok(match latch_args {
            Some(args) => json!({ "status": "ok", "hold": null, "reason": null, "latch": args }),
            None => stop_ok(),
        });
    }
    if let Some(rec) = rec { rec.holding("beacon"); }
    let ended = newest.filter(|n| n.epoch == epoch).and_then(|n| n.ended.map(|how| (n.pid, how)));
    let gone = ended.map_or_else(String::new, |(pid, how)| {
        let which = pid.map_or_else(|| "no proved pid".to_string(), |p| format!("pid {p}"));
        format!(". The last one ({which}) already exited ({how}): a wait returns at once while a row waits for you, so arm a fresh one after reading")
    });
    // The arm the seat is taught everywhere (fleetd_seats::wake::waiters::beacon_arm over its register record): WARM where
    // its `beacons.arm_recipes` recipe follows (Claude Code's Monitor streams each row, so no re-arm per row), else the
    // one-shot a background task holds.
    let names = record.map(fleetd_seats::recipe::arm_names).unwrap_or_default();
    let names: Vec<&str> = names.iter().map(String::as_str).collect();
    let arm = fleetd_seats::wake::waiters::beacon_arm(&names, &stamped, &|k| ctx.settings.get(k).cloned());
    let hold = if arm.warm {
        format!("No beacon armed: arm it warm, once: {}. Each row reaches you as its event while it runs, so it needs no re-arm per row; arm it again only when the Monitor reports its timeout{gone}", arm.call)
    } else {
        format!("No beacon armed: run in background `{}`. It stays up through your working turns and exits only to wake you idle, so arm it once per wake{gone}", arm.command)
    };
    let mut out = json!({
        "status": "ok",
        "hold": hold,
        "reason": null,
    });
    if let Some(args) = latch_args { out["latch"] = args; }
    Ok(out)
}

/// The seat's newest arm by its `armed` stamp: a registry row (`<global>/.state/beacons/<key>.<pid>.json`) or the
/// seat's unproven record (`<key>.unproven.json`).
struct Arm {
    /// `<pid>:<starttime>` (`unproven:<armed>` for the unproven record), the beacon latch's epoch.
    epoch: String,
    /// The waiting process, None for an unproven arm the front named no pid for.
    pid: Option<u64>,
    /// The row's `ended_how` once its wait has ended (`once`: it rang), else None.
    ended: Option<String>,
}

/// The record's `ended_how` once its wait has ended, else None.
fn ended_how(row: &Value) -> Option<String> {
    row.get("ended").is_some_and(|v| !v.is_null()).then(|| {
        row.get("ended_how").and_then(Value::as_str).filter(|h| !h.is_empty()).unwrap_or("ended").to_string()
    })
}

fn newest_arm(global_dir: &Path, seat: &str) -> Option<Arm> {
    let dir = fleetd_chat::beacons::registry_dir(global_dir);
    let key = fleetd_chat::beacons::registry_key(seat);
    let mut best: Option<(f64, Arm)> = None;
    for entry in fs::read_dir(&dir).ok()?.flatten() {
        let name = entry.file_name().to_string_lossy().into_owned();
        let Some((stem, pid)) = fleetd_chat::beacons::row_name(&name) else { continue };
        if stem != key {
            continue;
        }
        let Some(row) = read_json_opt(&dir.join(&name)).ok().flatten() else { continue };
        let at = row.get("armed").and_then(Value::as_f64).unwrap_or(0.0);
        let start = row.get("starttime").and_then(Value::as_u64).map_or_else(String::new, |s| s.to_string());
        if best.as_ref().is_none_or(|(b, _)| at > *b) {
            best = Some((at, Arm { epoch: format!("{pid}:{start}"), pid: Some(pid), ended: ended_how(&row) }));
        }
    }
    // A wait armed with no proved process is the seat's unproven record, not a row: still an arm, so the latch moves on
    // it (epoch `unproven:<armed>`), and it is never read as a live waiter (that is `seat_waiter`'s /proc scan alone).
    if let Some(row) = read_json_opt(&fleetd_chat::beacons::unproven_path(global_dir, seat)).ok().flatten() {
        let at = row.get("armed").and_then(Value::as_f64).unwrap_or(0.0);
        if best.as_ref().is_none_or(|(b, _)| at > *b) {
            best = Some((at, Arm { epoch: format!("unproven:{at}"), pid: row.get("pid").and_then(Value::as_u64), ended: ended_how(&row) }));
        }
    }
    best.map(|(_, arm)| arm)
}

fn read_stop_mood(ctx: &LiveFactContext, _: &Value) -> Result<Value, String> {
    let Some(seat) = resolved_seat(ctx) else { return Ok(stop_ok()) };
    // The feature switch (alive.mood): off, nothing asks, so nothing holds.
    if !ctx.settings.get("alive.mood").and_then(Value::as_bool).unwrap_or(true) {
        return Ok(stop_ok());
    }
    let store = stop_store(ctx);
    let mut roster = None;
    if !guard_enabled_cached(ctx, &store, &mut roster, "stop_guard.mood", &seat) {
        return Ok(stop_ok());
    }
    let seat_arg = Value::String(seat.clone());
    let asked = super::mood::read_asked(ctx, &seat_arg)?;
    let Some(at) = asked.get("at").filter(|v| v.is_number()).cloned() else { return Ok(stop_ok()) };
    let Some(asked_at) = at.as_f64() else { return Ok(stop_ok()) };
    let interval = ctx.settings.get("mood.ask_every_s").and_then(Value::as_f64).unwrap_or(28800.0);
    if interval <= 0.0 {
        // 0 asks nothing (mood.ask_every_s), so a mark left over from before holds nothing either.
        return Ok(stop_ok());
    }
    if ctx.now_epoch - asked_at < interval {
        // Inside the grace the interval gives the seat to answer: not yet open.
        return Ok(stop_ok());
    }
    let checkin = super::mood::read_checkin(ctx, &seat_arg)?;
    if let Some(why) = checkin.get("not_moved").and_then(Value::as_str) {
        return Ok(stop_not_moved(why));
    }
    let answered = [checkin.get("own"), checkin.get("last")]
        .into_iter()
        .flatten()
        .filter_map(|side| side.get("at").and_then(Value::as_f64))
        .any(|at| at >= asked_at);
    if answered {
        return Ok(stop_ok());
    }
    let latch = fleetd_chat::stopread::latch_path(&store, &stop_room(ctx), &seat, ctx.session_id(), MOOD_LATCH);
    let epoch = at.to_string();
    let said = read_regular(&latch).ok().map(|b| String::from_utf8_lossy(&b).trim().to_string());
    if let Some(rec) = ctx.stop_reads.as_deref() {
        rec.word("mood.asked", Some(&epoch));
        rec.word("mood.latch", said.as_deref());
    }
    if said.as_deref() == Some(epoch.as_str()) {
        return Ok(stop_ok());
    }
    if let Some(rec) = ctx.stop_reads.as_deref() {
        rec.holding("mood");
    }
    let hold = "mood ask open: one line, `fleet seat mood set <word> --rating 1-5 [--why \"...\"] [--blocker \"... pain:<slug>\"]` (5 happy), then carry on; a re-stop passes".to_string();
    Ok(json!({
        "status": "ok",
        "hold": hold,
        "reason": null,
        "latch": { "path": latch.display().to_string(), "epoch": epoch },
    }))
}

fn read_stop_held(ctx: &LiveFactContext, _: &Value) -> Result<Value, String> {
    let answer = json!({ "status": "ok", "hold": null, "reason": null });
    let (Some(rec), Some(seat)) = (ctx.stop_reads.as_deref(), resolved_seat(ctx)) else {
        return Ok(answer);
    };
    let gate = ctx.settings.get("stopguard.held_gate").and_then(Value::as_str).unwrap_or("refuse");
    if gate != "observe" && gate != "refuse" {
        return Ok(answer);
    }
    let keys = held_keys(ctx, &seat);
    let as_values = |v: &BTreeSet<String>| v.iter().cloned().map(Value::String).collect::<Vec<_>>();
    rec.ids("held.keys", Some(&as_values(&keys)));
    if keys.is_empty() {
        return Ok(answer);
    }
    let latch = fleetd_chat::stopread::latch_path(&stop_store(ctx), &stop_room(ctx), &seat, ctx.session_id(), "stopheld");
    let said: BTreeSet<String> = read_json_opt(&latch)
        .ok()
        .flatten()
        .and_then(|d| d.as_array().cloned())
        .into_iter()
        .flatten()
        .filter_map(|v| v.as_str().map(str::to_string))
        .collect();
    rec.ids("held.said", Some(&as_values(&said)));
    if !keys.is_subset(&said) {
        rec.flag("held.sub", false);
    }
    Ok(answer)
}

fn held_keys(ctx: &LiveFactContext, seat: &str) -> BTreeSet<String> {
    let safe = sanitize_segment(seat);
    let name = format!("stopguard-slots-{}.json", if safe.is_empty() { "seat" } else { &safe });
    let Some(doc) = read_json_opt(&ctx.global_dir.join(".state").join(name)).ok().flatten() else { return BTreeSet::new() };
    let num = |k: &str| doc.get(k).and_then(Value::as_f64);
    let fresh_s = ctx.settings.get("stopguard.held_memo_s").and_then(Value::as_f64).unwrap_or(1800.0);
    let family = doc.get("family").and_then(Value::as_str).unwrap_or("");
    let exempt = ctx.settings.get("stopguard.held_exempt_families").and_then(Value::as_array);
    let usable = doc.get("v").and_then(Value::as_i64) == Some(1)
        && doc.get("free").and_then(Value::as_i64).unwrap_or(0) > 0
        && (0.0..fresh_s).contains(&(ctx.now_epoch - num("at").unwrap_or(0.0)))
        && !family.is_empty()
        && !exempt.is_some_and(|e| e.iter().any(|f| f.as_str() == Some(family)));
    if !usable {
        return BTreeSet::new();
    }
    let field = |o: &Value, k: &str| o.get(k).and_then(Value::as_str).unwrap_or("").to_string();
    doc.get("offers")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter(|o| o.get("mine") == Some(&Value::Bool(true)))
        .map(|o| format!("{}|{}", field(o, "id"), field(o, "st")))
        .collect()
}

const REPLY_INDEX_CACHE_CAP: usize = 16;

struct HeldReplyIndex {
    lens: (PathBuf, Option<String>),
    roots: Vec<fleetd_store::store_model::StoreRoot>,
    files: Vec<FileSig>,
    words: Option<FileSig>,
    until: f64,
    data: Arc<(Vec<Value>, Map<String, Value>)>,
}

fn read_stop_reply_data(ctx: &LiveFactContext, _: &Value) -> Result<Value, String> {
    let (entries, df) = match cached_stop_reply_file(&ctx.global_dir, ctx.now_epoch) {
        Some(doc) => (doc.entries.clone(), doc.df.clone()),
        None => {
            let built = build_reply_index_v2(ctx);
            (built.0.clone(), built.1.clone())
        }
    };
    let census = if entries.is_empty() {
        empty_census_value()
    } else {
        let parsed = cached_prompt_census(&ctx.global_dir, ctx.now_epoch);
        project_census_for_entries(&parsed, &entries)
    };
    let digest = sha256_hex(ctx.payload.get("last_assistant_message").and_then(Value::as_str).unwrap_or("").as_bytes());
    let latch_path = ctx.session_id().map(|sid| ctx.state_root.join("stopreply").join(format!("{sid}.latch")).to_string_lossy().into_owned());
    let latched = latch_path.as_deref().and_then(|p| match read_regular(Path::new(p)) {
        Ok(b) => String::from_utf8(b).ok().map(|s| s.trim().to_string()).filter(|s| !s.is_empty()),
        Err(e) if e.kind() == ErrorKind::NotFound => None,
        Err(_) => None,
    });
    Ok(json!({
        "status": "ok", "entries": entries, "df": Value::Object(df), "census": census,
        "max_chars": ctx.settings.get("stop_guard.reply_max_chars").and_then(Value::as_i64).filter(|&n| n > 0).unwrap_or(8000),
        "rank_multi": ctx.settings.get("whisper.rank_multi_over_single").and_then(Value::as_bool).unwrap_or(true),
        "latched_digest": latched, "reply_digest": digest, "latch_path": latch_path,
    }))
}

pub(crate) fn build_reply_index_v2(ctx: &LiveFactContext) -> Arc<(Vec<Value>, Map<String, Value>)> {
    use fleetd_store::{store_model as sm, store_resolve as sr};
    static CACHE: OnceLock<Mutex<Vec<HeldReplyIndex>>> = OnceLock::new();
    let project = ctx.scalars.cwd.as_deref().and_then(|c| project_for_cwd(ctx, c));
    let roots = sm::scoped_roots(&ctx.global_dir, &ctx.environ, project.as_deref());
    let files = sm::scoped_files(&roots);
    let sigs: Vec<FileSig> = files.iter().map(|f| f.sig.clone()).collect();
    let words = file_sig(ctx.global_dir.join("local-names.json"));
    let lens = (ctx.global_dir.clone(), project.clone());
    let cache = CACHE.get_or_init(|| Mutex::new(Vec::new()));
    {
        let mut held = cache.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(pos) = held.iter().position(|h| {
            h.lens == lens && ctx.now_epoch < h.until && h.roots == roots && h.files == sigs && h.words == words
        }) {
            let data = Arc::clone(&held[pos].data);
            lru_touch(&mut held, pos);
            return data;
        }
    }
    let racy = fleetd_store::store_jit::racy_s(&ctx.global_dir);
    // Reuse the store's per-file stat-keyed Arc<StoreEntry> cache (already gate-linked) so a
    // project switch or single-file edit never re-reads the full multi-MB premise/heuristic store.
    let read = sm::rows_of_read_shared(&ctx.global_dir, &roots, &files, racy, ctx.now_epoch);
    let until = read
        .rows
        .iter()
        .filter_map(|e| {
            let v = e.valid_until.trim();
            (!v.is_empty()).then_some(v)
        })
        .filter_map(fleetd_store::time::iso_epoch)
        .filter(|t| *t > ctx.now_epoch)
        .fold(f64::INFINITY, f64::min);
    let mut opted: Vec<_> = read.rows.into_iter().filter(|e| {
        let rs = sm::routes(&e.keywords);
        sr::jit_candidate(e) && !sm::expired(e, ctx.now_epoch) && e.injects_into(project.as_deref(), true)
            && rs.contains("arrival.reply") && !rs.iter().any(|r| r.starts_with("sensor."))
    }).collect();
    fn stamp_of(e: &fleetd_store::store_model::StoreEntry) -> &str { if e.last_updated.is_empty() { &e.stated_ts } else { &e.last_updated } }
    opted.sort_by(|a, b| b.confidence.total_cmp(&a.confidence).then_with(|| sm::recency(stamp_of(b)).total_cmp(&sm::recency(stamp_of(a)))).then_with(|| a.id.cmp(&b.id)));
    let generic = sm::Generic::new(&sm::host_generic_words(&ctx.global_dir));
    let mut df_counts: BTreeMap<String, u64> = BTreeMap::new();
    let entries = opted.iter().map(|e| {
        let probes = sr::Probes::of(e, &generic);
        for p in probes.own.iter().map(|(p, _)| p).collect::<BTreeSet<_>>() { *df_counts.entry(p.clone()).or_insert(0) += 1; }
        let raw = if !e.gloss.trim().is_empty() { e.gloss.as_str() } else { e.statement.as_str() };
        let line = raw.split(is_py_space).filter(|w| !w.is_empty()).collect::<Vec<_>>().join(" ");
        json!({
            "id": e.id, "type": e.entry_type, "line": line, "confidence": e.confidence,
            "recency": sm::recency(stamp_of(e)), "probes": probes.all().map(|(p, g)| json!([p, g])).collect::<Vec<_>>(),
            "answers": sm::answers(&e.keywords),
        })
    }).collect();
    let data = Arc::new((entries, df_counts.into_iter().map(|(k, v)| (k, json!(v))).collect()));
    let wall = UtcTimestamp::now().map(UtcTimestamp::as_unix_f64).unwrap_or(ctx.now_epoch);
    if !read.unverified && sigs.iter().chain(words.iter()).all(|sig| wall - sig.changed_s() >= racy) {
        let mut held = cache.lock().unwrap_or_else(|e| e.into_inner());
        held.retain(|h| h.lens != lens);
        lru_push(&mut held, REPLY_INDEX_CACHE_CAP, HeldReplyIndex { lens, roots, files: sigs, words, until, data: Arc::clone(&data) });
    }
    data
}

fn read_door_said(ctx: &LiveFactContext, args: &Value) -> Result<Value, String> {
    let steer = args.get("steer").and_then(Value::as_str).or_else(|| args.as_str()).unwrap_or("");
    if steer.is_empty() { return Ok(Value::Bool(false)); }
    let sid = ctx.session_id().unwrap_or("anon");
    let hash = sha256_hex(format!("{sid}:{steer}").as_bytes());
    if ctx.state_root.join("door-said").join(hash).exists() { return Ok(Value::Bool(true)); }
    if let Some(session) = ctx.session_id() {
        let seg = sanitize_segment(session);
        let trimmed = seg.trim_matches('.');
        let safe = if trimmed.is_empty() { "default" } else { trimmed };
        let agent = ctx.payload.get("agent_id").and_then(Value::as_str).filter(|s| !s.is_empty());
        let path = ctx.state_root.join(".state/scope-notes").join(format!("{safe}.json"));
        if let Ok(Some(doc)) = super::seat::read_json_cached(&path) {
            if doc.get("entries").and_then(Value::as_array).is_some_and(|entries| {
                entries.iter().any(|e| {
                    e.get("steer").and_then(Value::as_str) == Some(steer)
                        && e.get("agent").and_then(Value::as_str) == agent
                })
            }) {
                return Ok(Value::Bool(true));
            }
        }
    }
    Ok(Value::Bool(false))
}

fn door_scope_dir(ctx: &LiveFactContext, cwd: &str) -> std::path::PathBuf {
    ctx.state_root.join(".state/rulehost/door-index").join(project_for_cwd(ctx, cwd).unwrap_or_else(|| "default".to_string()))
}

fn read_door_store_routes(ctx: &LiveFactContext, args: &Value) -> Result<Value, String> {
    let dir = door_scope_dir(ctx, args.get("cwd").and_then(Value::as_str).unwrap_or(""));
    let Some(ref ds) = ctx.door_store else { return Ok(json!({ "status": "ok", "routes": [], "edit_routes": [] })); };
    if !dir.is_dir() { return Ok(json!({ "status": "ok", "routes": [], "edit_routes": [] })); }
    Ok(match ds.read_scope(&dir, true) {
        ScopeRead::Ok(s) => json!({ "status": "ok", "routes": s.routes, "edit_routes": s.edit_routes }),
        ScopeRead::Cold => json!({ "status": "cold", "routes": [], "edit_routes": [] }),
    })
}

fn read_door_store_entries(ctx: &LiveFactContext, args: &Value) -> Result<Value, String> {
    let dir = door_scope_dir(ctx, args.get("cwd").and_then(Value::as_str).unwrap_or(""));
    let Some(ref ds) = ctx.door_store else { return Ok(json!({ "status": "ok", "entries": {} })); };
    if !dir.is_dir() { return Ok(json!({ "status": "ok", "entries": {} })); }
    let inc = args.get("include_unpinned").and_then(Value::as_bool).unwrap_or(false);
    let routes: Vec<String> = args.get("routes").and_then(Value::as_array).map(|a| a.iter().filter_map(|v| v.as_str().map(str::to_string)).collect()).unwrap_or_default();
    Ok(match ds.read_scope(&dir, true) {
        ScopeRead::Ok(s) => {
            let mut map = Map::new();
            for r in routes {
                let items: Vec<Value> = s.buckets.get(&r).and_then(Value::as_array)
                    .map(|l| l.iter().filter(|e| inc || e.get("pinned").and_then(Value::as_bool).unwrap_or(false)).cloned().collect())
                    .unwrap_or_default();
                map.insert(r, Value::Array(items));
            }
            json!({ "status": "ok", "entries": Value::Object(map) })
        }
        ScopeRead::Cold => json!({ "status": "cold", "entries": {} }),
    })
}

fn door_sensor_ok(reading: Option<&str>) -> Value {
    let mut map = Map::with_capacity(3);
    map.insert("status".into(), Value::String("ok".into()));
    map.insert("reading".into(), reading.map_or(Value::Null, |r| Value::String(r.to_string())));
    map.insert("row".into(), Value::Null);
    Value::Object(map)
}

fn door_sensor_not_moved(reason: &str) -> Value {
    let mut map = Map::with_capacity(2);
    map.insert("status".into(), Value::String("not_moved".into()));
    map.insert("reason".into(), Value::String(reason.to_string()));
    Value::Object(map)
}

/// `door.sensor_admit`: reads the board duty 5's sensor look publishes (`fleetd_bones::sensors::board_path`,
/// `<global>/.state/sensor-board.json`). When `sensors.enabled` is false, returns empty ok; when enabled and the
/// board is missing, unreadable, undated or past `at + max_age_s`, defers (`not_moved`) instead of silently passing.
/// Only trusted readings whose state matches a `sensor.<sid>.<state>` cell (or trusted `<sid>`) fire.
fn read_door_sensor_admit(ctx: &LiveFactContext, args: &Value) -> Result<Value, String> {
    if ctx.settings.get("sensors.enabled").and_then(Value::as_bool) == Some(false) {
        return Ok(door_sensor_ok(None));
    }
    let Ok(Some(Value::Object(doc))) = read_json_opt(&sensors::board_path(&ctx.global_dir)) else {
        return Ok(door_sensor_not_moved("door.sensor_board_missing"));
    };
    let num = |key: &str| doc.get(key).and_then(Value::as_f64);
    let fresh = num("at").zip(num("max_age_s")).is_some_and(|(at, max_age)| (0.0..=max_age).contains(&(ctx.now_epoch - at)));
    if !fresh {
        return Ok(door_sensor_not_moved("door.sensor_board_stale"));
    }
    if let Some(readings) = doc.get("readings").and_then(Value::as_object) {
        if let Some(cells) = args.get("cells").and_then(Value::as_array) {
            for cell in cells.iter().filter_map(Value::as_str) {
                if let Some((sid, want_state)) = cell.strip_prefix("sensor.").and_then(|s| s.rsplit_once('.')) {
                    if let Some(entry) = readings.get(sid) {
                        if entry.get("state").and_then(Value::as_str) == Some(want_state)
                            && entry.get("trust").and_then(Value::as_str) == Some(sensors::TRUSTED)
                        {
                            return Ok(door_sensor_ok(entry.get("reading").and_then(Value::as_str)));
                        }
                    }
                } else if let Some(entry) = readings.get(cell) {
                    if entry.get("trust").and_then(Value::as_str) == Some(sensors::TRUSTED) {
                        return Ok(door_sensor_ok(entry.get("reading").and_then(Value::as_str)));
                    }
                }
            }
        }
    }
    Ok(door_sensor_ok(None))
}

fn read_store_gloss(ctx: &LiveFactContext, args: &Value) -> Result<Value, String> {
    let Ok(Some(Value::Object(map))) = read_json_opt(&ctx.global_dir.join(".state/rulehost/gloss.json")) else { return Ok(Value::Null); };
    let hit = args.as_array().into_iter().flatten().filter_map(Value::as_str)
        .find_map(|r| map.get(r).and_then(Value::as_str).filter(|s| !s.is_empty()));
    Ok(hit.map_or(Value::Null, |g| Value::String(g.to_string())))
}

pub(crate) fn project_for_cwd(ctx: &LiveFactContext, cwd: &str) -> Option<String> {
    if !cwd.starts_with('/') { return None; }
    let real = realpath(cwd).unwrap_or_else(|_| cwd.to_string());
    let reg = cached_registry(ctx);
    reg.roots.iter().filter_map(|(root, k)| {
        let ok = real == *root || (real.starts_with(root.as_str()) && (root == "/" || real.as_bytes().get(root.len()) == Some(&b'/')));
        ok.then_some((root.len(), k.as_str()))
    }).max_by_key(|(len, _)| *len).map(|(_, k)| k.to_string())
}

fn read_registry_project(ctx: &LiveFactContext, args: &Value) -> Result<Value, String> {
    Ok(args.as_str().and_then(|c| project_for_cwd(ctx, c)).map_or(Value::Null, Value::String))
}

/// The checkout fleet measures as its own (`landmeter.measured_repo`): `land.meter.repo`, else `keeper_lag.repo`, else the
/// `home_repo` of the release at `release_root`; None when none names one. One owner for the SubagentStart fence
/// (chains.rs) and `saguide.own_projects`.
pub(crate) fn measured_repo(settings: &BTreeMap<String, Value>, release_root: Option<&Path>) -> Option<String> {
    let named = ["land.meter.repo", "keeper_lag.repo"].into_iter().find_map(|k| settings.get(k).and_then(Value::as_str).filter(|s| !s.is_empty()));
    named.map(str::to_string).or_else(|| {
        let raw = read_regular(&release_root?.join("artifact-manifest.json")).ok()?;
        serde_json::from_slice::<Value>(&raw).ok()?.get("home_repo")?.as_str().filter(|s| !s.is_empty()).map(str::to_string)
    })
}

/// `saguide.own_projects`: the floor (`inject::DEFAULT_OWN_PROJECTS`) plus the registry project of [`measured_repo`] for
/// the release this process runs from, never the caller's project: a seat working in another repo does not make it
/// fleet's own, and fleet's checkout stays its own from any cwd. Nothing measured: the floor alone.
fn read_saguide_own_projects(ctx: &LiveFactContext, _: &Value) -> Result<Value, String> {
    let mut own: BTreeSet<String> = crate::inject::DEFAULT_OWN_PROJECTS.iter().map(|p| (*p).to_string()).collect();
    let release = super::state_claim::running_release_root();
    if let Some(p) = measured_repo(&ctx.settings, release.as_deref()).and_then(|r| project_for_cwd(ctx, &r)) { own.insert(p); }
    Ok(Value::Array(own.into_iter().map(Value::String).collect()))
}

fn read_caller_cwd(ctx: &LiveFactContext, _: &Value) -> Result<Value, String> {
    if let Some(ref c) = ctx.scalars.cwd { return Ok(Value::String(c.clone())); }
    if let Some(p) = ctx.environ.get("PWD").filter(|p| p.starts_with('/')) { return Ok(Value::String(p.clone())); }
    Ok(json!({ "not_moved": "skill-cue.caller_cwd" }))
}

pub const LINEAGE_MAX: usize = 8;

pub fn caller_lineage(pid: Option<i32>) -> Value {
    let mut out = Vec::new();
    let mut pid = pid.unwrap_or(0);
    while pid > 0 && out.len() < LINEAGE_MAX {
        let Ok(pid_u32) = u32::try_from(pid) else { break };
        let Some((comm, parent)) = fleetd_infra::proc::process_comm_and_ppid(pid_u32) else { break };
        out.push(Value::String(format!("{pid} {comm}")));
        match i32::try_from(parent) {
            Ok(parent) if parent > 0 => pid = parent,
            _ => break,
        }
    }
    Value::Array(out)
}

fn read_skill_automatic(ctx: &LiveFactContext, args: &Value) -> Result<Value, String> {
    let Some(skill) = args.as_str().filter(|s| !s.is_empty()) else { return Ok(Value::Bool(false)); };
    let mut homes = Vec::new();
    if let Some(c) = ctx.environ.get("CLAUDE_CONFIG_DIR").filter(|s| !s.is_empty()) { homes.push(Path::new(c).join("skills")); }
    if let Some(h) = ctx.environ.get("HOME").filter(|s| !s.is_empty()) {
        homes.push(Path::new(h).join(".claude/skills"));
        homes.push(Path::new(h).join(".agents/skills"));
    }
    for base in homes {
        let path = base.join(skill).join("SKILL.md");
        match read_regular(&path) {
            Ok(bytes) => {
                let text = String::from_utf8(bytes)
                    .map_err(|e| format!("skill.automatic: {} invalid utf-8: {e}", path.display()))?;
                let off = text.lines().take(30).any(|l| matches!(l.trim(), "disable-model-invocation: true" | "automatic: false"));
                return Ok(Value::Bool(!off));
            }
            Err(e) if e.kind() == ErrorKind::NotFound => continue,
            Err(e) => return Err(format!("skill.automatic: {} unread: {e}", path.display())),
        }
    }
    Ok(Value::Bool(false))
}

fn read_transcript_inside(ctx: &LiveFactContext, args: &Value) -> Result<Value, String> {
    let Some(a) = args.as_array() else { return Ok(Value::Bool(false)); };
    let (text, cwd) = (a.first().and_then(Value::as_str).unwrap_or(""), a.get(1).and_then(Value::as_str));
    if text.is_empty() { return Ok(Value::Bool(false)); }
    let home = ctx.environ.get("HOME").map(String::as_str).unwrap_or("");
    let exp = if let Some(r) = text.strip_prefix("~/") { format!("{home}/{r}") }
        else if text.starts_with('/') { text.to_string() }
        else if let Some(c) = cwd { format!("{c}/{text}") } else { return Ok(Value::Bool(false)); };
    let res = realpath(&exp).unwrap_or(exp);
    let mut roots = Vec::new();
    if !home.is_empty() {
        roots.extend([format!("{home}/.claude/projects"), format!("{home}/.codex/sessions"), format!("{home}/.gemini/antigravity-cli/brain")]);
    }
    if let Some(c) = ctx.environ.get("CLAUDE_CONFIG_DIR").filter(|s| !s.is_empty()) { roots.push(format!("{c}/projects")); }
    Ok(Value::Bool(roots.iter().any(|r| {
        let rr = realpath(r).unwrap_or_else(|_| r.clone());
        res == rr || (res.starts_with(&rr) && res.as_bytes().get(rr.len()) == Some(&b'/'))
    })))
}

fn read_angles_named(_: &LiveFactContext, args: &Value) -> Result<Value, String> {
    const ANGLES: [&str; 6] = ["read", "history", "upstream", "other-family", "cheap-probe", "pa"];
    let lowered = args.as_str().ok_or("angles.named wants one string")?.to_lowercase();
    let (mut cleaned, bytes, mut i) = (String::with_capacity(lowered.len()), lowered.as_bytes(), 0);
    while i < bytes.len() {
        if bytes[i] == b'<' {
            let mut j = i + 1;
            while j < bytes.len() && !matches!(bytes[j], b'<' | b'>' | b'\n') { j += 1; }
            if j < bytes.len() && bytes[j] == b'>' { cleaned.push(' '); i = j + 1; continue; }
        }
        let ch = lowered[i..].chars().next().unwrap();
        cleaned.push(ch); i += ch.len_utf8();
    }
    let mut found = [false; 6];
    for chunk in cleaned.split(['|', ',', ';', '/', '\n']) {
        let rep = chunk.replace('_', "-");
        let words: Vec<&str> = rep.split(is_py_space).filter(|w| !w.is_empty()).collect();
        for n in [3usize, 2, 1] {
            if words.len() >= n {
                let joined = words[..n].join("-");
                let idx = match joined.strip_suffix(':').unwrap_or(&joined) {
                    "read" | "code" | "read-the-code" => Some(0),
                    "history" | "git-log" | "cv" | "cv-search" | "lineage" => Some(1),
                    "upstream" | "web" | "web-search" => Some(2),
                    "other-family" | "another-family" | "cross-family" | "xfam" | "x" => Some(3),
                    "cheap-probe" | "probe" | "cheapest-probe" => Some(4),
                    "pa" => Some(5),
                    pa if pa.starts_with("pa-") => Some(5),
                    _ => None,
                };
                if let Some(k) = idx { found[k] = true; break; }
            }
        }
    }
    Ok(Value::Array(ANGLES.into_iter().enumerate().filter(|&(k, _)| found[k]).map(|(_, n)| Value::String(n.to_string())).collect()))
}

pub(crate) fn current_euid() -> Option<u32> {
    Some(fleetd_infra::peer::effective_uid())
}

fn read_pkill_euid(_: &LiveFactContext, _: &Value) -> Result<Value, String> {
    Ok(Value::String(current_euid().ok_or("cannot read euid")?.to_string()))
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum EreEmpty { Match, NoMatch, Bad, TooBig }

fn is_posix_class(name: &str) -> bool {
    matches!(name, "alnum" | "alpha" | "blank" | "cntrl" | "digit" | "graph" | "lower" | "print" | "punct" | "space" | "upper" | "xdigit")
}

fn parse_ere_bound(pat: &str, open: usize) -> Option<(usize, u64, Option<u64>, bool)> {
    let b = pat.as_bytes();
    let rel = b[open + 1..].iter().position(|&c| c == b'}')?;
    let inner = &pat[open + 1..open + 1 + rel];
    if inner.is_empty()
        || !inner.bytes().all(|c| c.is_ascii_digit() || c == b',')
        || !inner.bytes().any(|c| c.is_ascii_digit())
        || inner.bytes().filter(|&c| c == b',').count() > 1
    {
        return None;
    }
    let (lo_s, hi_s) = inner.split_once(',').map_or((inner, Some(inner)), |(a, c)| (a, (!c.is_empty()).then_some(c)));
    let lo = if lo_s.is_empty() { 0u64 } else { lo_s.parse::<u64>().unwrap_or(u64::MAX) };
    let hi = hi_s.map(|h| h.parse::<u64>().unwrap_or(u64::MAX));
    Some((rel, lo, hi, inner.contains(',')))
}

fn parse_bracket(s: &str, i: &mut usize) -> bool {
    let b = s.as_bytes(); *i += 1;
    if *i < b.len() && b[*i] == b'^' { *i += 1; }
    let (mut first, mut prev) = (true, None::<char>);
    while *i < b.len() {
        if b[*i] == b']' && !first { *i += 1; return true; }
        first = false;
        if b[*i] == b'[' && *i + 1 < b.len() && matches!(b[*i + 1], b':' | b'.' | b'=') {
            let (d, start) = (b[*i + 1], *i + 2);
            let Some(rel) = b[start..].windows(2).position(|w| w == [d, b']']) else { return false; };
            if d == b':' && !is_posix_class(&s[start..start + rel]) { return false; }
            *i = start + rel + 2; prev = None; continue;
        }
        let Some(ch) = s[*i..].chars().next() else { return false; }; *i += ch.len_utf8();
        if let Some(p) = (ch == '-' && *i < b.len() && b[*i] != b']').then_some(prev).flatten() {
            let Some(next) = s[*i..].chars().next() else { return false; }; *i += next.len_utf8();
            if p > next { return false; }
            prev = None; continue;
        }
        prev = Some(ch);
    }
    false
}

fn ere_matches_empty(pat: &str) -> EreEmpty {
    fn alt(s: &str, i: &mut usize) -> EreEmpty {
        let (mut res, b) = (seq(s, i), s.as_bytes());
        while *i < b.len() && b[*i] == b'|' {
            *i += 1;
            res = match (res, seq(s, i)) {
                (EreEmpty::TooBig, _) | (_, EreEmpty::TooBig) => EreEmpty::TooBig,
                (EreEmpty::Bad, _) | (_, EreEmpty::Bad) => EreEmpty::Bad,
                (EreEmpty::Match, _) | (_, EreEmpty::Match) => EreEmpty::Match,
                _ => EreEmpty::NoMatch,
            };
        }
        res
    }
    fn seq(s: &str, i: &mut usize) -> EreEmpty {
        let (b, mut all, mut err) = (s.as_bytes(), true, None);
        while *i < b.len() && b[*i] != b'|' && b[*i] != b')' {
            if matches!(b[*i], b'*' | b'+' | b'?') { return EreEmpty::Bad; }
            let mut nullable = if matches!(b[*i], b'^' | b'$') { *i += 1; true }
                else if b[*i] == b'(' {
                    *i += 1; let inner = alt(s, i);
                    if *i >= b.len() || b[*i] != b')' { return EreEmpty::Bad; }
                    *i += 1;
                    match inner { EreEmpty::Match => true, EreEmpty::NoMatch => false, other => { err = err.or(Some(other)); false } }
                } else if b[*i] == b'[' { if !parse_bracket(s, i) { return EreEmpty::Bad; } false }
                else if b[*i] == b'\\' { *i += 1; let Some(ch) = s[*i..].chars().next() else { return EreEmpty::Bad; }; *i += ch.len_utf8(); false }
                else if let Some(ch) = s[*i..].chars().next() { *i += ch.len_utf8(); false }
                else { break };
            while *i < b.len() {
                if matches!(b[*i], b'*' | b'?') { nullable = true; *i += 1; }
                else if b[*i] == b'+' { *i += 1; }
                else if b[*i] == b'{' {
                    let Some((rel, lo, hi, _)) = parse_ere_bound(s, *i) else { break; };
                    if lo > 32_767 || hi.is_some_and(|h| h > 32_767) { err = Some(EreEmpty::TooBig); }
                    else if hi.is_some_and(|h| h < lo) { return EreEmpty::Bad; }
                    else if lo == 0 { nullable = true; }
                    *i += rel + 2;
                } else { break; }
            }
            all = all && nullable;
        }
        err.unwrap_or(if all { EreEmpty::Match } else { EreEmpty::NoMatch })
    }
    let (s, mut idx) = (&pat[..pat.find('\0').unwrap_or(pat.len())], 0);
    let res = alt(s, &mut idx); if idx != s.len() { EreEmpty::Bad } else { res }
}

fn read_pkill_matches_empty(_: &LiveFactContext, args: &Value) -> Result<Value, String> {
    let pat = args.as_str().ok_or("pkill.matches_empty wants a pattern")?;
    if pat.chars().all(is_py_space) { return Ok(json!({ "empty": true, "why": "the pattern is empty" })); }
    Ok(match ere_matches_empty(pat) {
        EreEmpty::Match => json!({ "empty": true, "why": "the pattern matches the empty string, so it matches every command line" }),
        EreEmpty::NoMatch | EreEmpty::Bad => json!({ "empty": false, "why": null }),
        EreEmpty::TooBig => json!({ "empty": null, "why": "regcomp failed with 15, which is not a bad pattern" }),
    })
}

fn push_class_lit(out: &mut String, ch: char) {
    if matches!(ch, '\\' | '[' | ']' | '&' | '~' | '-') { out.push('\\'); }
    out.push(ch);
}

fn translate_ere_bracket(pat: &str, i: &mut usize, out: &mut String) -> Result<(), String> {
    let (b, open, close) = (pat.as_bytes(), '[', ']');
    out.push(open);
    *i += 1;
    if *i < b.len() && b[*i] == b'^' { out.push('^'); *i += 1; }
    let (mut first, mut prev) = (true, None::<char>);
    while *i < b.len() {
        if b[*i] == b']' && !first { out.push(close); *i += 1; return Ok(()); }
        if b[*i] == b']' && first { out.push_str("\\]"); *i += 1; first = false; prev = Some(']'); continue; }
        first = false;
        if b[*i] == b'[' && *i + 1 < b.len() && matches!(b[*i + 1], b':' | b'.' | b'=') {
            let (d, start) = (b[*i + 1], *i + 2);
            let Some(rel) = b[start..].windows(2).position(|w| w == [d, b']']) else { return Err("unclosed posix bracket class".into()); };
            let inner = &pat[start..start + rel];
            if d == b':' {
                if !is_posix_class(inner) { return Err("unknown posix character class".into()); }
                out.push_str("[:"); out.push_str(inner); out.push_str(":]");
            } else {
                for ch in inner.chars() { push_class_lit(out, ch); }
            }
            *i = start + rel + 2; prev = None; continue;
        }
        let Some(ch) = pat[*i..].chars().next() else { return Err("unclosed bracket".into()); };
        *i += ch.len_utf8();
        if ch == '-' && prev.is_some() && *i < b.len() && b[*i] != b']' {
            let Some(next) = pat[*i..].chars().next() else { return Err("unclosed bracket".into()); };
            *i += next.len_utf8();
            if prev.is_some_and(|p| p > next) { return Err("inverted bracket range".into()); }
            out.push('-'); push_class_lit(out, next); prev = None; continue;
        }
        push_class_lit(out, ch);
        prev = Some(ch);
    }
    Err("unclosed bracket".into())
}

fn compile_ere(pat: &str, icase: bool, exact: bool) -> Result<fleetd_infra::regex::Regex, String> {
    let pat = &pat[..pat.find('\0').unwrap_or(pat.len())];
    let b = pat.as_bytes();
    let mut out = String::with_capacity(pat.len() + 16);
    out.push_str(if icase { "(?si)" } else { "(?s)" });
    if exact { out.push_str("^(?:"); }
    let (mut i, mut at_atom_start, lb, rb) = (0usize, true, '{', '}');
    while i < b.len() {
        let Some(ch) = pat[i..].chars().next() else { break };
        if at_atom_start && matches!(ch, '*' | '+' | '?') { return Err("leading quantifier in ERE".into()); }
        match ch {
            '(' | '|' => { out.push(ch); i += 1; at_atom_start = true; continue; }
            ')' => { out.push(ch); i += 1; }
            '[' => translate_ere_bracket(pat, &mut i, &mut out)?,
            '\\' => {
                i += 1;
                let Some(esc) = pat[i..].chars().next() else { return Err("trailing backslash in ERE".into()); };
                i += esc.len_utf8();
                match esc {
                    'w' | 'W' | 's' | 'S' | 'b' | 'B' => { out.push('\\'); out.push(esc); }
                    '<' | '>' => out.push_str("\\b"),
                    '`' => out.push_str("\\A"),
                    '\'' => out.push_str("\\z"),
                    c if c.is_ascii_punctuation() => { out.push('\\'); out.push(c); }
                    c => out.push(c),
                }
            }
            c if c == lb => {
                if let Some((rel, lo, hi, has_comma)) = (!at_atom_start).then(|| parse_ere_bound(pat, i)).flatten() {
                    if lo > 32_767 || hi.is_some_and(|h| h > 32_767 || h < lo) { return Err("invalid ERE bound".into()); }
                    out.push(lb);
                    out.push_str(&lo.to_string());
                    if has_comma {
                        out.push(',');
                        if let Some(h) = hi { out.push_str(&h.to_string()); }
                    }
                    out.push(rb);
                    i += rel + 2;
                } else {
                    out.push_str("\\{");
                    i += 1;
                }
            }
            c if c == rb => { out.push_str("\\}"); i += 1; }
            _ => { out.push(ch); i += ch.len_utf8(); }
        }
        at_atom_start = false;
    }
    if exact { out.push_str(")$"); }
    fleetd_infra::regex::Regex::new(&out).map_err(|e| e.to_string())
}

struct PkillQuery {
    full: bool,
    icase: bool,
    exact: bool,
    inverse: bool,
    single: bool,
    euid: Option<Vec<u32>>,
    ruid: Option<Vec<u32>>,
    ppid: Option<Vec<u32>>,
    pgid: Option<Vec<u32>>,
    sid: Option<Vec<u32>>,
    pat: Option<String>,
}

fn is_pkill_signal_word(s: &str) -> bool {
    let Some(rest) = s.strip_prefix('-').filter(|r| !r.is_empty()) else { return false };
    if rest.bytes().all(|b| b.is_ascii_digit()) { return true; }
    let name = rest.strip_prefix("SIG").unwrap_or(rest);
    name.len() >= 2
        && name.as_bytes()[0].is_ascii_uppercase()
        && name.bytes().all(|b| b.is_ascii_uppercase() || b.is_ascii_digit() || matches!(b, b'+' | b'-'))
}

fn extend_id_filter(slot: &mut Option<Vec<u32>>, raw: Option<&str>, allow_root: bool) {
    let Some(text) = raw else { *slot = None; return; };
    let mut parsed = Vec::new();
    for tok in text.split(',').filter(|t| !t.is_empty()) {
        if let Ok(id) = tok.parse::<u32>() { parsed.push(id); }
        else if allow_root && tok == "root" { parsed.push(0); }
        else { *slot = None; return; }
    }
    if !parsed.is_empty() { slot.get_or_insert_with(Vec::new).extend(parsed); }
}

fn take_id_arg(slot: &mut Option<Vec<u32>>, inline: Option<&str>, argv: &[String], i: &mut usize, allow_root: bool) {
    let val = inline.or_else(|| { *i += 1; argv.get(*i).map(String::as_str) });
    extend_id_filter(slot, val, allow_root);
}

fn replace_zero_id(slot: &mut Option<Vec<u32>>, own: Option<u32>) {
    if let Some(ref mut v) = slot {
        if let Some(p) = own {
            for x in v.iter_mut() { if *x == 0 { *x = p; } }
        } else {
            *slot = None;
        }
    }
}

#[cfg(target_os = "linux")]
fn read_proc_pgrp_sid_opt(path: &Path) -> (Option<u32>, Option<u32>) {
    let Ok(raw) = read_regular(path) else { return (None, None) };
    let stat = String::from_utf8_lossy(&raw);
    let Some(close) = stat.rfind(')') else { return (None, None) };
    let mut fields = stat[close + 1..].split_whitespace();
    (fields.nth(2).and_then(|v| v.parse().ok()), fields.next().and_then(|v| v.parse().ok()))
}

fn parse_pkill_argv(argv: &[String], default_euid: Option<u32>) -> Option<PkillQuery> {
    let (mut full, mut icase, mut exact, mut inverse, mut single) = (false, false, false, false, false);
    let (mut euid, mut ruid, mut ppid, mut pgid, mut sid) = (None, None, None, None, None);
    let (mut euid_set, mut ruid_set, mut has_selector) = (false, false, false);
    let (mut pat, mut after_dd, mut i) = (None::<String>, false, 0usize);
    while i < argv.len() {
        let s = argv[i].as_str();
        if after_dd {
            if pat.is_some() { return None; }
            pat = Some(s.to_string());
        } else if s == "--" {
            after_dd = true;
        } else if s.starts_with("--") {
            let (opt, eq_val) = s.split_once('=').map_or((s, None), |(k, v)| (k, Some(v)));
            match opt {
                "--full" | "--ful" | "--fu" => {
                    full = true;
                    if let Some(v) = eq_val {
                        if pat.is_some() { return None; }
                        pat = Some(v.to_string());
                    }
                }
                "--ignore-case" => icase = true,
                "--exact" => exact = true,
                "--inverse" => { inverse = true; has_selector = true; }
                "--newest" | "--oldest" => single = true,
                "--euid" => { has_selector = true; euid_set = true; take_id_arg(&mut euid, eq_val, argv, &mut i, true); }
                "--uid" => { has_selector = true; ruid_set = true; take_id_arg(&mut ruid, eq_val, argv, &mut i, true); }
                "--parent" => { has_selector = true; take_id_arg(&mut ppid, eq_val, argv, &mut i, false); }
                "--pgroup" => { has_selector = true; take_id_arg(&mut pgid, eq_val, argv, &mut i, false); }
                "--session" => { has_selector = true; take_id_arg(&mut sid, eq_val, argv, &mut i, false); }
                "--signal" | "--queue" | "--delimiter" => { if eq_val.is_none() { i += 1; } }
                "--group" | "--terminal" | "--pidfile" | "--older" | "--runstates" | "--cgroup" | "--ns" | "--nslist" => {
                    has_selector = true;
                    if eq_val.is_none() { i += 1; }
                }
                _ => {}
            }
        } else if s.starts_with('-') && s.len() > 1 {
            if !is_pkill_signal_word(s) {
                for (off, ch) in s[1..].char_indices() {
                    let rest = &s[1 + off + ch.len_utf8()..];
                    let inline = (!rest.is_empty()).then_some(rest);
                    match ch {
                        'f' => full = true,
                        'i' => icase = true,
                        'x' => exact = true,
                        'v' => { inverse = true; has_selector = true; }
                        'n' | 'o' => single = true,
                        'u' => { has_selector = true; euid_set = true; take_id_arg(&mut euid, inline, argv, &mut i, true); break; }
                        'U' => { has_selector = true; ruid_set = true; take_id_arg(&mut ruid, inline, argv, &mut i, true); break; }
                        'P' => { has_selector = true; take_id_arg(&mut ppid, inline, argv, &mut i, false); break; }
                        'g' => { has_selector = true; take_id_arg(&mut pgid, inline, argv, &mut i, false); break; }
                        's' => { has_selector = true; take_id_arg(&mut sid, inline, argv, &mut i, false); break; }
                        'G' | 't' | 'F' | 'O' | 'r' => { has_selector = true; if rest.is_empty() { i += 1; } break; }
                        'q' | 'd' => { if rest.is_empty() { i += 1; } break; }
                        _ => {}
                    }
                }
            }
        } else {
            if pat.is_some() { return None; }
            pat = Some(s.to_string());
        }
        i += 1;
    }
    if !euid_set && !ruid_set { euid = default_euid.map(|u| vec![u]); }
    if pat.is_none() && !has_selector { return None; }
    if pgid.as_ref().is_some_and(|v| v.contains(&0)) || sid.as_ref().is_some_and(|v| v.contains(&0)) {
        let (own_pgid, own_sid) = fleetd_infra::proc::own_pgid_and_sid();
        replace_zero_id(&mut pgid, own_pgid);
        replace_zero_id(&mut sid, own_sid);
    }
    Some(PkillQuery { full, icase, exact, inverse, single, euid, ruid, ppid, pgid, sid, pat })
}

#[cfg(target_os = "linux")]
fn read_proc_status_ids(path: &Path) -> Option<(u32, u32, u32)> {
    let raw = read_regular(path).ok()?;
    let text = String::from_utf8_lossy(&raw);
    let (mut ruid, mut euid, mut ppid) = (None, None, None);
    for line in text.lines() {
        if let Some(rest) = line.strip_prefix("Uid:") {
            let mut it = rest.split_whitespace();
            ruid = it.next().and_then(|v| v.parse().ok());
            euid = it.next().and_then(|v| v.parse().ok());
        } else if let Some(rest) = line.strip_prefix("PPid:") {
            ppid = rest.trim().parse().ok();
        }
    }
    Some((ruid?, euid?, ppid?))
}

#[cfg(target_os = "linux")]
fn read_proc_pgrp_sid(path: &Path) -> Option<(u32, u32)> {
    let (pgid, sid) = read_proc_pgrp_sid_opt(path);
    Some((pgid?, sid?))
}

#[cfg(target_os = "linux")]
fn count_pkill_matches(q: &PkillQuery, re: Option<&fleetd_infra::regex::Regex>) -> Option<u64> {
    let self_pid = std::process::id();
    let entries = fs::read_dir("/proc").ok()?;
    let need_status = q.euid.is_some() || q.ruid.is_some() || q.ppid.is_some();
    let need_stat = q.pgid.is_some() || q.sid.is_some();
    let mut count = 0u64;
    for entry in entries.flatten() {
        let Ok(pid) = entry.file_name().to_string_lossy().parse::<u32>() else { continue };
        if pid == self_pid { continue; }
        let base = entry.path();
        let mut ppid_ok = true;
        if need_status {
            let Some((ruid, euid, ppid)) = read_proc_status_ids(&base.join("status")) else { continue };
            if q.euid.as_ref().is_some_and(|want| !want.contains(&euid)) { continue; }
            if q.ruid.as_ref().is_some_and(|want| !want.contains(&ruid)) { continue; }
            if q.ppid.as_ref().is_some_and(|want| !want.contains(&ppid)) { ppid_ok = false; }
        }
        let mut pgrp_ok = true;
        if need_stat {
            let Some((pgid, sid)) = read_proc_pgrp_sid(&base.join("stat")) else { continue };
            if q.pgid.as_ref().is_some_and(|want| !want.contains(&pgid)) { pgrp_ok = false; }
            if q.sid.as_ref().is_some_and(|want| !want.contains(&sid)) { pgrp_ok = false; }
        }
        let pat_ok = match re {
            Some(regex) => {
                let hay = if q.full {
                    let Ok(raw) = read_regular(&base.join("cmdline")) else { continue };
                    if raw.is_empty() { continue; }
                    String::from_utf8_lossy(&raw).replace('\0', " ").trim().to_string()
                } else {
                    let Ok(raw) = read_regular(&base.join("comm")) else { continue };
                    String::from_utf8_lossy(&raw).trim().to_string()
                };
                regex.is_match(&hay)
            }
            None => true,
        };
        let sel_match = ppid_ok && pgrp_ok && pat_ok;
        if if q.inverse { !sel_match } else { sel_match } {
            count += 1;
        }
    }
    Some(count)
}

#[cfg(target_os = "macos")]
fn count_pkill_matches(q: &PkillQuery, re: Option<&fleetd_infra::regex::Regex>) -> Option<u64> {
    let self_pid = std::process::id();
    let pids = match q.euid.as_ref() {
        Some(uids) => {
            let mut merged = Vec::new();
            for &uid in uids {
                merged.extend(fleetd_infra::proc::macos_list_pids_for_uid(uid).ok()?);
            }
            merged.sort_unstable();
            merged.dedup();
            merged
        }
        None => fleetd_infra::proc::macos_list_all_pids().ok()?,
    };
    let mut count = 0u64;
    for pid in pids {
        if pid == self_pid { continue; }
        let Ok(Some(info)) = fleetd_infra::proc::macos_bsdinfo(pid) else { continue };
        if q.euid.as_ref().is_some_and(|want| !want.contains(&info.uid)) { continue; }
        if q.ruid.as_ref().is_some_and(|want| !want.contains(&info.ruid)) { continue; }
        let ppid_ok = q.ppid.as_ref().is_none_or(|want| want.contains(&info.ppid));
        let sid_ok = q.sid.as_ref().is_none_or(|want| u32::try_from(info.sid).ok().is_some_and(|s| want.contains(&s)));
        let pgrp_ok = q.pgid.as_ref().is_none_or(|want| want.contains(&info.pgid)) && sid_ok;
        let pat_ok = match re {
            Some(regex) => {
                let hay = if q.full {
                    let Ok(args2) = fleetd_infra::proc::macos_procargs2(pid) else { continue };
                    let raw = args2.cmdline_bytes();
                    if raw.is_empty() { continue; }
                    String::from_utf8_lossy(&raw).replace('\0', " ").trim().to_string()
                } else {
                    info.comm.trim().to_string()
                };
                regex.is_match(&hay)
            }
            None => true,
        };
        let sel_match = ppid_ok && pgrp_ok && pat_ok;
        if if q.inverse { !sel_match } else { sel_match } {
            count += 1;
        }
    }
    Some(count)
}

#[cfg(not(any(target_os = "linux", target_os = "macos")))]
fn count_pkill_matches(_q: &PkillQuery, _re: Option<&fleetd_infra::regex::Regex>) -> Option<u64> {
    None
}

fn read_pkill_reach(_: &LiveFactContext, args: &Value) -> Result<Value, String> {
    let arr = args.as_array().ok_or("pkill.reach wants argv")?;
    let mut argv = Vec::with_capacity(arr.len());
    for v in arr {
        let s = v.as_str().ok_or("pkill.reach argv elements must be strings")?;
        argv.push(s.to_string());
    }
    let Some(q) = parse_pkill_argv(&argv, current_euid()) else {
        return Ok(Value::Null);
    };
    let re = match q.pat.as_deref() {
        Some(p) => match compile_ere(p, q.icase, q.exact) {
            Ok(r) => Some(r),
            Err(_) => return Ok(Value::Null),
        },
        None => None,
    };
    let Some(mut count) = count_pkill_matches(&q, re.as_ref()) else {
        return Ok(Value::Null);
    };
    if q.single {
        count = count.min(1);
    }
    Ok(Value::Number(count.into()))
}

fn hosts_sends_value() -> Value {
    json!({ "tmux": [["send-keys"], ["send"], ["paste-buffer"], ["set-buffer"]], "orca": [["terminal", "send"], ["terminal", "write"]], "herdr": [["pane", "send"], ["pane", "type"], ["send"]] })
}

fn read_pane_tables(_: &LiveFactContext, _: &Value) -> Result<Value, String> {
    Ok(json!({
        "sends": hosts_sends_value(),
        "texts": { "tmux": ["-l"], "orca": ["--text", "-t"], "herdr": ["--text"] },
        "submits": { "tmux": ["Enter", "C-m", "KPEnter"], "orca": ["--submit", "--enter"], "herdr": ["--enter"] },
        "targets": { "tmux": ["-t"], "orca": ["--terminal", "--id", "--pane"], "herdr": ["--pane", "-p"] },
        "grammar": {
            "tmux": { "style": "getopt", "options": "f:L:S:T:", "separator": ";", "aliases": { "send": "send-keys" }, "values": { "send-keys": "t:N:" } },
            "orca": { "style": "long" }, "herdr": { "style": "long" }
        }
    }))
}

fn read_pane_target(_: &LiveFactContext, args: &Value) -> Result<Value, String> {
    let arr = args.as_array().ok_or("pane.target wants [program, words]")?;
    let prog = arr.first().and_then(Value::as_str).unwrap_or("");
    let flags: &[&str] = match prog {
        "tmux" => &["-t"], "orca" => &["--terminal", "--id", "--pane"], "herdr" => &["--pane", "-p"],
        _ => return Ok(json!({ "handle": null, "why": "unknown pane host" })),
    };
    let words: Vec<&str> = arr.get(1).and_then(Value::as_array).map(|a| a.iter().filter_map(Value::as_str).collect()).unwrap_or_default();
    let (mut seen, mut value, mut i) = (false, None, if prog == "tmux" { usize::from(matches!(words.first().copied(), Some("send-keys" | "send" | "paste-buffer" | "set-buffer"))) } else { 0 });
    while i < words.len() {
        let w = words[i];
        if prog == "tmux" {
            if w == "--" || w == "-" || !w.starts_with('-') { break; }
            for (off, ch) in w[1..].char_indices() {
                let rest = &w[1 + off + ch.len_utf8()..];
                if ch == 't' { seen = true; value = if !rest.is_empty() { Some(rest) } else { words.get(i + 1).copied().inspect(|_| i += 1) }; break; }
                if ch == 'N' { if rest.is_empty() { i += 1; } break; }
            }
        } else if flags.contains(&w) { seen = true; value = words.get(i + 1).copied().filter(|nxt| !(w.starts_with("--") && nxt.starts_with("--"))).inspect(|_| i += 1);
        } else if let Some(h) = flags.iter().find_map(|f| w.strip_prefix(&format!("{f}=")).or_else(|| (f.starts_with('-') && !f.starts_with("--")).then(|| w.strip_prefix(f).filter(|r| !r.is_empty())).flatten())) { seen = true; value = Some(h); }
        i += 1;
    }
    Ok(if !seen { json!({ "handle": null, "why": "it names no pane (the host types into its active terminal)" }) }
       else if let Some(h) = value { json!({ "handle": h, "why": null }) }
       else { json!({ "handle": null, "why": "its target flag names no pane (the host refuses the send)" }) })
}

/// How long a row the producer wrote answers before [`read_pane_meta`] asks the host again.
const PANE_STATE_TTL_S: f64 = 2.0;

fn pane_state_ttl(settings: &BTreeMap<String, Value>) -> f64 {
    settings.get("seats.pane_list_ttl_s").and_then(Value::as_f64)
        .filter(|s| s.is_finite() && *s >= 0.0)
        .unwrap_or(PANE_STATE_TTL_S)
}

fn pane_state_now_s() -> f64 {
    std::time::SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_secs_f64()).unwrap_or(0.0)
}

/// Whether a row still answers. Only a row THIS producer wrote carries `pane_state_at`: past its hold
/// the host is asked again, so neither a hit nor a miss stays true forever. A row another writer left
/// (a test's bed, an earlier read) names no timestamp and never expires — the reader's "a row that
/// reads is the answer" property stands for it.
fn pane_row_held(row: &Value, ttl_s: f64) -> bool {
    let Some(at) = row.get("pane_state_at").and_then(Value::as_f64) else { return true };
    let age = pane_state_now_s() - at;
    age >= 0.0 && age <= ttl_s
}

fn pane_handle(args: &Value) -> Option<&str> {
    args.as_array().and_then(|a| a.get(1)).and_then(Value::as_str).filter(|s| !s.is_empty())
}

fn read_pane_meta(ctx: &LiveFactContext, args: &Value) -> Option<Value> {
    let h = pane_handle(args)?;
    let safe = sanitize_segment(h);
    let path = ctx.global_dir.join(".state/panes").join(format!("{safe}.json"));
    match read_json_opt(&path) {
        // A row that reads and is still held is the answer, whatever wrote it: a test's bed, a
        // producer's write, an earlier host read. Nothing changes the reader.
        Ok(Some(row)) if pane_row_held(&row, pane_state_ttl(&ctx.settings)) => Some(row),
        _ => produce_pane_state(ctx, h, &path),
    }
}

/// The shipped catalog's own hold on the presence settle (`seats.presence_settle_s`, default 1.5:
/// "The gap between two reads of a Claude Code pane's box; text that changed between them is a person
/// typing"), the gap [`fleetd_seats::host::attended`] waits between its two box reads. The shipped
/// default when the settings name no number; 0 is the catalog's own "turns this reading off".
fn pane_presence_settle_s(settings: &BTreeMap<String, Value>) -> f64 {
    settings.get("seats.presence_settle_s").and_then(Value::as_f64)
        .filter(|s| s.is_finite() && *s >= 0.0)
        .unwrap_or(1.5)
}

/// Why the host's list names no such pane — the miss row's `composer_why`, which
/// [`read_pane_composer`] answers without spending a draft read on a pane that does not exist.
const PANE_MISS: &str = "the pane host names no such pane";

/// Write `<global>/.state/panes/<handle>.json` from the pane host the settings name, so the row
/// [`read_pane_meta`] reads is the host's own read put on disk.
///
/// `agent` and `shell` describe the host's pane. `present` stays null on disk: the live
/// [`read_pane_present`] verdict is specific to one send, not pane metadata.
///
/// A person's unsent composer text is never written: [`read_pane_composer`] re-reads the host's
/// draft live on every call, as `read_draft` does by design. The miss tombstone keeps
/// `composer: null` and `composer_why` naming the miss so a reader keeps the answer it had.
///
/// Every failure is `None` — the answer [`read_pane_meta`] gave before this existed. A write is best
/// effort: the answer stands on the host read this call made, whether or not the row lands. The row
/// is written owner-only (0o600): even without the draft it names panes and agents.
///
/// A pane the host HELD a list of and names none of is not a failure but a reading, and it is written:
/// the miss answers from the file for a whole hold ([`PANE_STATE_TTL_S`]) rather than spending
/// `host.list` again on every call.
fn produce_pane_state(ctx: &LiveFactContext, handle: &str, path: &Path) -> Option<Value> {
    let Ok(Some(host)) = fleetd_seats::host::shared_for(&ctx.settings) else { return None };
    let Ok(rows) = host.list(None) else { return None };
    let record = match rows.iter().find(|p| p.handle == handle) {
        Some(row) => json!({
            "present": Value::Null,
            "agent": row.agent,
            "shell": row.shell,
            "pane_state_at": pane_state_now_s(),
        }),
        // The host answered and names no such pane. Every field a reader reads is absent or null, so a
        // reader that asks for this handle keeps the answer it had (no agent, no composer, no presence
        // claim) — and the row says why it is empty, never an empty pane a reader could take for a
        // measured one.
        None => json!({
            "present": Value::Null,
            "composer": Value::Null,
            "composer_why": PANE_MISS,
            "pane_state_at": pane_state_now_s(),
        }),
    };
    let parent = path.parent()?;
    let _ = fs::create_dir_all(parent);
    let _ = replace_atomic(path, record.to_string().as_bytes(), ReplaceOptions { mode: 0o600 });
    Some(record)
}

fn read_pane_agent(ctx: &LiveFactContext, args: &Value) -> Result<Value, String> {
    let Some(handle) = pane_handle(args) else { return Ok(Value::Null) };
    let meta = read_pane_meta(ctx, args);
    Ok(pane_agent(ctx, handle, meta.as_ref()).map_or(Value::Null, Value::String))
}

fn pane_agent(ctx: &LiveFactContext, handle: &str, meta: Option<&Value>) -> Option<String> {
    let named = meta.and_then(|m| m.get("agent")).and_then(Value::as_str).filter(|a| !a.trim().is_empty());
    if let Some(agent) = named { return Some(agent.to_owned()); }
    if meta.and_then(|m| m.get("shell")).and_then(Value::as_bool) == Some(true) { return None; }
    recorded_harness(&ctx.front_state_root().join("seats"), handle)
}

/// The one harness every seat record in `dir` that names pane `handle` agrees on, else `None`.
fn recorded_harness(dir: &std::path::Path, handle: &str) -> Option<String> {
    let mut found: Option<String> = None;
    for entry in std::fs::read_dir(dir).ok()?.flatten() {
        let path = entry.path();
        if path.extension().and_then(|e| e.to_str()) != Some("json") { continue; }
        let Ok(Some(record)) = super::seat::read_json_cached(&path) else { continue };
        if record.get("handle").and_then(Value::as_str) != Some(handle) { continue; }
        let harness = record.get("harness").and_then(Value::as_str).map(str::trim).filter(|h| !h.is_empty())?;
        match &found {
            Some(seen) if seen != harness => return None,
            _ => found = Some(harness.to_owned()),
        }
    }
    found
}

fn read_pane_composer(ctx: &LiveFactContext, args: &Value) -> Result<Value, String> {
    use fleetd_seats::host::DraftState;

    let Some(meta) = read_pane_meta(ctx, args) else {
        return Ok(json!({ "text": "", "why": "pane state unavailable" }));
    };
    // A row another writer left — a test's bed, an earlier read — names no `pane_state_at` and
    // supplies its own composer, exactly as the reader always answered it. A producer MISS names no
    // pane to read, so it answers its own word without spending a draft read.
    if meta.get("pane_state_at").and_then(Value::as_f64).is_none() {
        return Ok(json!({ "text": meta.get("composer").and_then(Value::as_str).unwrap_or(""), "why": meta.get("composer_why").cloned().unwrap_or(Value::Null) }));
    }
    if meta.get("composer_why").and_then(Value::as_str) == Some(PANE_MISS) {
        return Ok(json!({ "text": "", "why": PANE_MISS }));
    }
    // Every producer HIT re-reads the host's draft NOW: a person's unsent text is never persisted
    // (the row holds no composer), so even a draft an older producer cached is ignored, and the
    // answer is as fresh as `read_draft`'s own every-time read (fleetd-seats host.rs).
    let draft = fleetd_seats::host::shared_for(&ctx.settings).ok().flatten()
        .and_then(|host| host.draft(pane_handle(args)?));
    let Some(Ok((text, state))) = draft else {
        return Ok(json!({ "text": "", "why": "no draft read" }));
    };
    let why = match state {
        DraftState::String => None,
        DraftState::Missing => Some("missing"),
        DraftState::Null => Some("null"),
        DraftState::NonString => Some("non_string"),
        DraftState::Unknown => Some("unknown"),
    };
    Ok(json!({ "text": text, "why": why }))
}

/// `pane.present`: why a person is in the pane the send targets, or null when the send may go.
///
/// Every failure keeps the presence answer this fact read: the setting off or unread, a caller the host
/// named no pane for, a target mounted, absent or named twice, a host with no strict parked query, or a
/// host that did not build — the host the SETTINGS name (`seats.pane_host`, `seats.orca_exe`, …), never
/// a default host or one this process merely runs under. A precomputed file cannot enforce the
/// parked precondition or stand in for a fresh typing sample on a producer hit.
fn read_pane_present(ctx: &LiveFactContext, args: &Value) -> Result<Value, String> {
    let answer = read_pane_meta(ctx, args)
        .map(|meta| match meta.get("pane_state_at").and_then(Value::as_f64) {
            // Preserve the reader contract for rows supplied by another writer.
            None => meta.get("present").cloned().unwrap_or(Value::Null),
            Some(_) if meta.get("composer_why").and_then(Value::as_str) == Some(PANE_MISS) => Value::Null,
            Some(_) => pane_handle(args).map_or(Value::Null, |handle| sample_pane_presence(ctx, handle, &meta)),
        })
        .unwrap_or(Value::Null);
    let Some(handle) = args.as_array().and_then(|a| a.get(1)).and_then(Value::as_str).map(str::trim).filter(|h| !h.is_empty()) else {
        return Ok(answer);
    };
    let settings = fleetd_seats::host::MapSettings(&ctx.settings);
    // The shape the rule judged from the argv (`ordinary_text`: static text with an explicit Enter). Its
    // text is the argv's own and never comes here; only the SHAPE stands in for conjunct 2.
    let relay = args.as_array().and_then(|a| a.get(2)).and_then(Value::as_bool).filter(|ordinary| *ordinary)
        .map(|_| fleetd_seats::host::Relay::judged());
    let named = ctx.environ.get(fleetd_seats::host::PANE_ENV).map(String::as_str).map(str::trim).filter(|h| !h.is_empty()).unwrap_or_default();
    let Some(caller) = fleetd_seats::host::Caller::new(named) else { return Ok(answer) };
    // Conjuncts 1-3 are host-free and refuse before any host read is spent. Conjunct 4 — the strict
    // parked proof — is the host's own read: a host that proves nothing parked is NOT proof, and the
    // caller keeps the presence answer. The host is the one the SETTINGS name (`host_of` reads its exe,
    // runner and timeouts from that map), never a default host or one this process merely runs under.
    if !fleetd_seats::host::relay_candidate(fleetd_seats::host::parked_relay_enabled(&settings), relay.as_ref(), Some(&caller), handle) {
        return Ok(answer);
    }
    let Ok(Some(host)) = fleetd_seats::host::shared_for(&ctx.settings) else { return Ok(answer) };
    let waives = fleetd_seats::host::parked_relay_waives(true, relay.as_ref(), Some(&caller), handle, host.parked(handle));
    Ok(if waives { Value::Null } else { answer })
}

fn sample_pane_presence(ctx: &LiveFactContext, handle: &str, meta: &Value) -> Value {
    // A non-Claude draft is checked by pane.composer; only Claude's changing box needs the
    // attended sample. Use the same agent resolution as pane.agent.
    if fleetd_seats::host::draft_counts(pane_agent(ctx, handle, Some(meta)).as_deref()) {
        return Value::Null;
    }
    let settle_s = pane_presence_settle_s(&ctx.settings);
    let Ok(settle) = std::time::Duration::try_from_secs_f64(settle_s) else { return Value::Null; };
    if settle.is_zero() { return Value::Null; }
    let Ok(Some(host)) = fleetd_seats::host::shared_for(&ctx.settings) else { return Value::Null; };
    let mut read = || host.draft(handle)
        .unwrap_or_else(|| Err(fleetd_seats::host::HostError::unreadable("no draft slot")));
    json!(fleetd_seats::host::attended(&mut read, settle_s, &mut |_| std::thread::sleep(settle)))
}

fn read_pane_custody(ctx: &LiveFactContext, args: &Value) -> Result<Value, String> {
    let a = args.as_array();
    let (seat, h, draft) = (a.and_then(|x| x.first()).and_then(Value::as_str).unwrap_or(""), a.and_then(|x| x.get(1)).and_then(Value::as_str).unwrap_or(""), a.and_then(|x| x.get(2)).and_then(Value::as_str).unwrap_or(""));
    if seat.is_empty() || h.is_empty() { return Ok(Value::Bool(false)); }
    Ok(Value::Bool(read_json_opt(&ctx.global_dir.join(".state/panes/custody").join(format!("{seat}.json"))).ok().flatten().and_then(|m| m.get(h).and_then(Value::as_str).map(|s| s == draft)).unwrap_or(false)))
}

fn read_transcript_model(ctx: &LiveFactContext, args: &Value) -> Result<Value, String> {
    let path = args.get("path").and_then(Value::as_str).ok_or("transcript.model wants {path, scan_bytes}")?;
    let scan = args.get("scan_bytes").and_then(Value::as_i64).ok_or("transcript.model wants {path, scan_bytes}")?;
    let unread = || Ok(json!({ "model": null, "why": "the transcript did not read" }));
    let Ok(tail) = crate::transcript_tail::read_tail(Path::new(path), scan.max(0) as u64, &ctx.settings) else {
        return unread();
    };
    let buf = tail.as_slice();
    let slice = if tail.truncated { buf.iter().position(|&b| b == b'\n').map_or(&[][..], |p| &buf[p + 1..]) } else { buf };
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
        if let Some(m) = model.filter(|m| !m.is_empty() && !m.starts_with('<')) { return Ok(json!({ "model": m, "why": null })); }
    }
    Ok(json!({ "model": null, "why": "the transcript's tail names no model" }))
}

fn utc_day(epoch: i64) -> String {
    let (y, m, d) = civil_from_days(epoch.div_euclid(86400));
    format!("{y:04}-{m:02}-{d:02}")
}

fn friction_generation_paths(base: &Path, since: f64, now: f64, retain_days: i64) -> Vec<PathBuf> {
    let today_day = (now.floor() as i64).div_euclid(86400);
    let oldest_day = today_day - retain_days;
    let start_day = (since.floor() as i64).div_euclid(86400).max(oldest_day);
    let dated = |day: i64| base.with_file_name(format!("friction.jsonl.{}", utc_day(day * 86400)));
    let mut out = Vec::new();
    let legacy = base.with_file_name("friction.jsonl.1");
    if let Ok(meta) = fs::metadata(&legacy) {
        let legacy_day = meta.modified().ok().and_then(|m| m.duration_since(UNIX_EPOCH).ok()).map(|m| utc_day(m.as_secs() as i64));
        if legacy_day.is_some_and(|day| day >= utc_day(start_day * 86400)) {
            out.push(legacy);
        }
    }
    if !dated(start_day).exists() {
        for back in (oldest_day..start_day).rev() {
            let p = dated(back);
            if p.exists() { out.push(p); break; }
        }
    }
    for day in start_day..=today_day {
        let p = dated(day);
        if p.exists() { out.push(p); }
    }
    out.push(base.to_path_buf());
    out
}

#[derive(Default)]
struct FrictionFileIndex {
    dev: u64,
    ino: u64,
    offset: u64,
    entries: std::collections::HashMap<(String, String), Vec<i64>>,
    /// The last up-to-FRICTION_VERIFY_BYTES bytes ending at `offset`: the resume proof of the generation's checkpoint.
    tail: Vec<u8>,
    /// When it was last counted, in the index's own order.
    used: u64,
}

impl FrictionFileIndex {
    /// What this file's index holds: each (guard, reason) and the room its stamps take.
    fn bytes(&self) -> usize {
        self.tail.len()
            + self.entries.iter().map(|((guard, reason), at)| {
                std::mem::size_of::<((String, String), Vec<i64>)>() + guard.len() + reason.len() + at.capacity() * std::mem::size_of::<i64>()
            }).sum::<usize>()
    }
}

const FRICTION_TAIL_MAX_BYTES: usize = 8 << 20;

/// The resident's index of the friction ledger: each generation's stamps by (guard, reason), read forward as the file grows.
#[derive(Default)]
struct FrictionIndex {
    files: std::collections::HashMap<PathBuf, FrictionFileIndex>,
    counted: u64,
}

static FRICTION_INDEX: LazyLock<Mutex<FrictionIndex>> = LazyLock::new(Mutex::default);

/// Friction ledger bytes this process read from `friction.jsonl*` files (whole folds, append tails and resume
/// proofs): the meter the cross-restart cursor is measured against (the shape of mood.rs's HISTORY_BYTES_READ).
#[cfg(not(test))]
static FRICTION_BYTES_READ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

// The fold is synchronous, so a test thread measures only its own reads.
#[cfg(test)]
thread_local! {
    static FRICTION_BYTES_READ: std::cell::Cell<u64> = const { std::cell::Cell::new(0) };
}

fn note_friction_bytes(n: u64) {
    #[cfg(not(test))]
    FRICTION_BYTES_READ.fetch_add(n, std::sync::atomic::Ordering::Relaxed);
    #[cfg(test)]
    FRICTION_BYTES_READ.set(FRICTION_BYTES_READ.get().wrapping_add(n));
}

const FRICTION_CKPT_SCHEMA: i64 = 1;
const FRICTION_CKPT_KIND: &str = "friction-index-fold";
/// A checkpoint bigger than this is no checkpoint (the fold keeps stamps, never rows; past it the whole read is the answer).
const FRICTION_CKPT_MAX_BYTES: u64 = 16 << 20;
/// Checkpoint writes per generation file, gated as mood.rs's CKPT_WRITE_EVERY_S (300 s).
const FRICTION_CKPT_WRITE_EVERY_S: f64 = 300.0;
/// Tail overlap verified before trusting append-only growth of a generation (mood.rs's MOOD_VERIFY_BYTES).
const FRICTION_VERIFY_BYTES: usize = 4096;

fn friction_ckpt_path(ledger: &Path) -> PathBuf {
    let mut name = ledger.as_os_str().to_owned();
    name.push(".ckpt");
    PathBuf::from(name)
}

fn hexu(v: Option<&Value>) -> Option<u64> {
    u64::from_str_radix(v?.as_str()?, 16).ok()
}

/// Serialize a file's index as its checkpoint doc: the cursor and the state the fold needs to resume (never the
/// rows: `tail` re-proves the prefix, the stamps carry the fold forward).
fn friction_ckpt_doc(entry: &FrictionFileIndex) -> Value {
    let stamps: Vec<Value> = entry
        .entries
        .iter()
        .map(|((guard, reason), ats)| json!([guard, reason, ats]))
        .collect();
    json!({
        "schema": FRICTION_CKPT_SCHEMA,
        "kind": FRICTION_CKPT_KIND,
        "dev": format!("{:x}", entry.dev),
        "ino": format!("{:x}", entry.ino),
        "offset": format!("{:x}", entry.offset),
        "tail": hex_encode(&entry.tail),
        "stamps": stamps,
    })
}

static FRICTION_CKPT_WRITES: OnceLock<Mutex<std::collections::HashMap<PathBuf, (f64, u64)>>> = OnceLock::new();

/// Write the entry's checkpoint beside its generation file, at most one write per FRICTION_CKPT_WRITE_EVERY_S a file
/// (and none when the cursor has not moved since the last): a cold fold writes its first checkpoint ungated.
fn maybe_write_friction_ckpt(path: &Path, entry: &FrictionFileIndex) {
    let now = fleetd_infra::time::unix_now_ns().map_or(0.0, |ns| ns as f64 * 1e-9);
    {
        let Ok(writes) = FRICTION_CKPT_WRITES.get_or_init(Default::default).lock() else { return };
        if let Some((at, offset)) = writes.get(path) {
            if *offset == entry.offset || now - at < FRICTION_CKPT_WRITE_EVERY_S {
                return;
            }
        }
    }
    let Ok(bytes) = fleetd_infra::json::encode(&friction_ckpt_doc(entry)) else { return };
    if bytes.len() as u64 > FRICTION_CKPT_MAX_BYTES {
        return;
    }
    if replace_atomic(&friction_ckpt_path(path), &bytes, ReplaceOptions { mode: 0o644 }).is_ok() {
        if let Ok(mut writes) = FRICTION_CKPT_WRITES.get_or_init(Default::default).lock() {
            writes.insert(path.to_path_buf(), (now, entry.offset));
        }
    }
}

/// Seed a file's index from its generation's checkpoint when the cursor proves against the live file: same device
/// and inode, the file at least as long as the offset, and the bytes ending at the offset exactly the checkpointed
/// tail window. Anything less — no checkpoint, a rotated or replaced file, a truncated or rewritten generation, a
/// corrupted doc — is None, and the caller falls back to the whole read of this one file. The proof re-reads at most
/// FRICTION_VERIFY_BYTES.
fn friction_ckpt_seed(file: &mut fs::File, path: &Path, dev: u64, ino: u64, len: u64) -> Option<FrictionFileIndex> {
    let (bytes, _) = read_no_follow(&friction_ckpt_path(path), FRICTION_CKPT_MAX_BYTES, false).ok()?;
    let doc: Value = fleetd_infra::json::decode(&bytes).ok()?;
    let m = doc.as_object()?;
    if m.get("schema").and_then(Value::as_i64) != Some(FRICTION_CKPT_SCHEMA)
        || m.get("kind").and_then(Value::as_str) != Some(FRICTION_CKPT_KIND)
    {
        return None;
    }
    if hexu(m.get("dev"))? != dev || hexu(m.get("ino"))? != ino {
        return None;
    }
    let offset = hexu(m.get("offset"))?;
    if offset > len {
        return None;
    }
    let tail = hex_decode_lower(m.get("tail")?.as_str()?)?;
    if tail.len() as u64 > offset {
        return None;
    }
    if !tail.is_empty() {
        let mut proof = vec![0u8; tail.len()];
        if file.seek(SeekFrom::Start(offset - tail.len() as u64)).is_err() || file.read_exact(&mut proof).is_err() {
            return None;
        }
        note_friction_bytes(tail.len() as u64);
        if proof != tail {
            return None;
        }
    }
    let mut entries = std::collections::HashMap::new();
    for cell in m.get("stamps")?.as_array()? {
        let cell = cell.as_array()?;
        if cell.len() != 3 {
            return None;
        }
        let guard = cell[0].as_str()?.to_owned();
        let reason = cell[1].as_str()?.to_owned();
        let ats: Vec<i64> = cell[2].as_array()?.iter().map(Value::as_i64).collect::<Option<Vec<i64>>>()?;
        entries.insert((guard, reason), ats);
    }
    Some(FrictionFileIndex { dev, ino, offset, entries, tail, used: 0 })
}

fn parse_friction_into(
    file: &mut fs::File,
    start: u64,
    file_len: u64,
    index: &mut FrictionFileIndex,
    path: &Path,
) -> Result<(), String> {
    if start > 0 {
        file.seek(SeekFrom::Start(start)).map_err(|e| format!("{}: {e}", path.display()))?;
    }
    let mut reader = BufReader::new(&*file);
    let mut line = Vec::new();
    let mut pos = start;
    loop {
        line.clear();
        let n = reader.read_until(b'\n', &mut line).map_err(|e| format!("{}: {e}", path.display()))?;
        if n == 0 {
            break;
        }
        if !line.ends_with(b"\n") {
            break;
        }
        pos += n as u64;
        index.tail.extend_from_slice(&line);
        if index.tail.len() > FRICTION_VERIFY_BYTES {
            let over = index.tail.len() - FRICTION_VERIFY_BYTES;
            index.tail.drain(..over);
        }
        let Ok(text) = std::str::from_utf8(&line) else { continue };
        let Ok(row) = serde_json::from_str::<Value>(text) else { continue };
        let (Some(g), Some(r)) = (
            row.get("guard").and_then(Value::as_str),
            row.get("reason").and_then(Value::as_str),
        ) else {
            continue;
        };
        if let Some(at) = row
            .get("ts")
            .and_then(Value::as_str)
            .and_then(fleetd_infra::time::strict_ts_epoch)
            .map(|e| e as i64)
        {
            index.entries.entry((g.to_owned(), r.to_owned())).or_default().push(at);
        }
    }
    index.offset = pos;
    note_friction_bytes(pos - start);
    if file_len >= fleetd_infra::fs::COLD_FADVISE_BYTES && pos > start {
        if start == 0 {
            fleetd_infra::fs::fadvise_dontneed(file);
        } else {
            fleetd_infra::fs::fadvise_dontneed_range(file, start, pos - start);
        }
    }
    Ok(())
}

impl FrictionIndex {
    fn bytes(&self) -> usize {
        self.files.values().map(FrictionFileIndex::bytes).sum()
    }

    /// The rows of `path` with this guard and reason in `since..=now`. The count is taken before the limit is kept: a file
    /// dropped for it is read again from the ledger, so the limit costs a read and never a count.
    fn count(&mut self, path: &Path, guard: &str, reason: &str, since: f64, now: f64, max_bytes: usize) -> Result<i64, String> {
        use std::os::unix::fs::MetadataExt;
        let mut opts = OpenOptions::new();
        opts.read(true);
        let mut file = match open_no_follow(path, &mut opts, false) {
            Ok(f) => f,
            Err(e) if e.kind() == ErrorKind::NotFound => {
                self.files.remove(path);
                return Ok(0);
            }
            Err(e) => return Err(format!("{}: {e}", path.display())),
        };
        let meta = file.metadata().map_err(|e| format!("{}: {e}", path.display()))?;
        if !meta.is_file() {
            return Err(format!("{}: not a regular file", path.display()));
        }
        let (dev, ino, len) = (meta.dev(), meta.ino(), meta.len());
        self.counted += 1;
        let entry = self.files.entry(path.to_path_buf()).or_default();
        if entry.dev != dev || entry.ino != ino || len < entry.offset {
            *entry = FrictionFileIndex { dev, ino, ..FrictionFileIndex::default() };
        }
        entry.used = self.counted;
        // A cold start (the index is process memory; a front swap drops it) seeds the fold from the generation's
        // checkpoint when the cursor proves against the live file: a file the checkpoint already covers answers with
        // no further read, a grown file folds forward from the cursor through the append path below, and anything
        // else falls to this file's whole read — never another generation's.
        if entry.offset == 0 && entry.entries.is_empty() && len > 0 {
            if let Some(seed) = friction_ckpt_seed(&mut file, path, dev, ino, len) {
                *entry = seed;
                entry.used = self.counted;
            }
        }
        if len > entry.offset {
            let start = entry.offset;
            if let Err(e) = parse_friction_into(&mut file, start, len, entry, path) {
                // What was read before the error is in no offset: kept, it would be counted twice.
                self.files.remove(path);
                return Err(e);
            }
        }
        if entry.offset > 0 {
            maybe_write_friction_ckpt(path, entry);
        }
        let key = (guard.to_owned(), reason.to_owned());
        let count = entry
            .entries
            .get(&key)
            .map(|ts_list| {
                ts_list
                    .iter()
                    .filter(|&&at| {
                        let at = at as f64;
                        since <= at && at <= now
                    })
                    .count() as i64
            })
            .unwrap_or(0);
        while self.bytes() > max_bytes {
            let Some(oldest) = self.files.iter().min_by_key(|(_, held)| held.used).map(|(path, _)| path.clone()) else { break };
            self.files.remove(&oldest);
        }
        Ok(count)
    }
}

/// `friction.tail_max_bytes` as a settings map holds it.
pub(crate) fn friction_tail_max_bytes(held: Option<&Value>) -> usize {
    held.and_then(Value::as_u64).and_then(|n| usize::try_from(n).ok()).unwrap_or(FRICTION_TAIL_MAX_BYTES)
}

pub(crate) fn count_friction_passes(global_dir: &Path, guard: &str, reason: &str, window_s: i64, now: f64, retain_days: i64, max_bytes: usize) -> Result<i64, String> {
    let base = global_dir.join(".state").join("friction.jsonl");
    let since = now - window_s.max(0) as f64;
    let mut index = FRICTION_INDEX.lock().unwrap_or_else(|e| e.into_inner());
    let mut total = 0;
    for path in friction_generation_paths(&base, since, now, retain_days) {
        total += index.count(&path, guard, reason, since, now, max_bytes)?;
    }
    Ok(total)
}

fn read_friction_passes(ctx: &LiveFactContext, args: &Value) -> Result<Value, String> {
    let req = |k: &str| args.get(k).and_then(Value::as_str).ok_or("friction.passes wants {guard, reason, window_s}");
    let (guard, reason) = (req("guard")?, req("reason")?);
    let window = args.get("window_s").and_then(Value::as_i64).ok_or("friction.passes wants {guard, reason, window_s}")?;
    let retain = ctx.settings.get("friction.retain_days").and_then(Value::as_i64).filter(|d| *d > 0).unwrap_or(29);
    match count_friction_passes(&ctx.global_dir, guard, reason, window, ctx.now_epoch, retain, friction_tail_max_bytes(ctx.settings.get("friction.tail_max_bytes"))) {
        Ok(n) => Ok(json!({ "count": n, "why": null })),
        Err(why) => Ok(json!({ "count": null, "why": why })),
    }
}

#[cfg(test)]
mod pkill_reach_security_tests {
    use super::*;
    use crate::facts::{CallFactHost, FactCaps, LiveFactContext, Scalars};
    use crate::host::FactHost;
    use crate::Event;

    fn make_host() -> CallFactHost {
        let dir = std::env::temp_dir();
        let scalars = Scalars::from_payload_with_seat(Event::PreToolUse, &Map::new(), None);
        CallFactHost::with_live_readers(Arc::new(LiveFactContext::new(
            dir.clone(),
            dir,
            scalars,
            Map::new(),
            BTreeMap::new(),
            Arc::new(BTreeMap::new()),
            Arc::new(FactCaps::default()),
            None,
        )))
    }

    /// The front keeps the seat register in its own state root (`<global>/fleetd-front/seats`), while the hook engine's
    /// `state_root` is its claims journal root (`<global>/.state/hooks`). A pane-woken vendor seat still owes no waiter
    /// there: red before the cure, `chat.beacon` read the hook root, found no record, and held the Stop for a waiter.
    #[test]
    fn beacon_pane_woken_reads_the_front_register_not_the_hooks_state_root() {
        let nanos = std::time::SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |d| d.subsec_nanos());
        let tmp = std::env::temp_dir().join(format!("fleetd-hooks-beacon-front-register-{}-{nanos}", std::process::id()));
        let _ = fs::remove_dir_all(&tmp);
        let global = tmp.join("global");
        let hooks_state = global.join(".state/hooks");
        let front = global.join("fleetd-front");
        let chat = global.join("chat");
        let seat = format!("pane-front-{}", std::process::id());
        fs::create_dir_all(&hooks_state).unwrap();
        fs::create_dir_all(front.join("seats")).unwrap();
        fs::create_dir_all(&chat).unwrap();
        fs::write(chat.join(".roster.json"), json!({ seat.clone(): { "session": "sess-pane-front" } }).to_string()).unwrap();
        let front_register = fleetd_seats::record::Register::new(front.join("seats"), global.join("seats")).with_global_dir(global.clone());
        let mut record = Map::new();
        record.insert("harness".to_owned(), json!("vendor-cli"));
        record.insert("cli".to_owned(), json!("devin"));
        record.insert("family".to_owned(), json!("devin"));
        fleetd_seats::record::put_map(&front_register, &seat, &mut record).unwrap();
        let payload = Map::from_iter([
            ("session_id".to_owned(), json!("sess-pane-front")),
            ("hook_event_name".to_owned(), json!("Stop")),
        ]);
        let environ = BTreeMap::from([
            ("FLEET_CHAT_NAME".to_owned(), seat.clone()),
            ("FLEET_CHAT_ROOM".to_owned(), "main".to_owned()),
            ("FLEET_CHAT_DIR".to_owned(), chat.display().to_string()),
        ]);
        let scalars = Scalars::from_payload_with_seat(Event::Stop, &payload, Some(&seat));
        let fallback = Arc::new(OnceLock::new());
        fallback.set(front.clone()).unwrap();
        let ctx = LiveFactContext::new(
            global,
            hooks_state,
            scalars,
            payload,
            environ,
            BTreeMap::new(),
            FactCaps::default(),
            None,
        )
        .with_fallback_root(fallback);
        let answer = read_chat_beacon_with(&ctx, &fleetd_seats::census::RealProc::default()).expect("chat.beacon answers");
        assert_eq!(answer["hold"], Value::Null, "a pane-woken vendor seat owes no waiter: {answer}");
        assert!(answer.get("latch").is_none(), "an exempt seat moves no beacon latch: {answer}");
        let _ = fs::remove_dir_all(&tmp);
    }

    struct PkillProbeChild {
        child: std::process::Child,
    }

    impl PkillProbeChild {
        /// Spawn a deterministic child owned by our euid whose `/proc/<pid>/cmdline` starts with `/`
        /// and contains `token`, with zero grandchildren and guaranteed cleanup on drop.
        fn spawn(token: &str) -> Self {
            let child = Command::new("/bin/sh")
                .args(["-c", "read -r _", token])
                .stdin(std::process::Stdio::piped())
                .stdout(std::process::Stdio::null())
                .stderr(std::process::Stdio::null())
                .spawn()
                .expect("spawn /bin/sh pkill probe child");
            Self { child }
        }
    }

    impl Drop for PkillProbeChild {
        fn drop(&mut self) {
            let _ = self.child.stdin.take();
            let _ = self.child.kill();
            let _ = self.child.wait();
        }
    }

    #[test]
    fn pkill_reach_matches_ere_patterns() {
        let mut host = make_host();
        let tok = "pkillreachprobeere";
        let _probe = PkillProbeChild::spawn(tok);
        let bracket = format!("[{}]{}", &tok[..1], &tok[1..]);
        let alt = format!("(definitely-no-such-alt|{tok})");
        for argv in [
            json!(["-f", ".+"]),
            json!(["-f", ".*"]),
            json!(["-f", "[a-z]+"]),
            json!(["-f", "[[:alpha:]]+"]),
            json!(["-f", "^/"]),
            json!(["-f", bracket]),
            json!(["-f", alt]),
            json!(["-x", ".+"]),
        ] {
            let got = host.read("pkill.reach", &argv).expect("pkill.reach");
            assert!(
                got.as_u64().is_some_and(|n| n >= 1),
                "ERE bypass: pkill.reach({argv}) returned {got}, expected >= 1"
            );
        }
        let none = host
            .read("pkill.reach", &json!(["-f", "definitely-no-such-proc-p1-6-sentinel"]))
            .expect("sentinel");
        assert_eq!(none, json!(0));
        let bad = host.read("pkill.reach", &json!(["-f", "[unclosed"])).expect("bad ere");
        assert_eq!(bad, Value::Null);
    }

    #[test]
    fn pkill_reach_parses_long_and_bundled_flags_and_selectors() {
        let mut host = make_host();
        let euid = current_euid().expect("euid").to_string();
        let tok = "pkillreachprobeflags";
        let _probe = PkillProbeChild::spawn(tok);
        let upper = tok.to_ascii_uppercase();
        for argv in [
            json!(["--full", ".+"]),
            json!(["--fu", ".+"]),
            json!(["--ful", tok]),
            json!(["--ignore-case", "-f", upper]),
            json!(["--exact", ".+"]),
            json!(["-9f", ".+"]),
            json!(["-f9", ".+"]),
            json!(["-if", upper]),
            json!(["-xf", ".+"]),
            json!(["-fu", euid, ".+"]),
            json!(["-e", "-f", ".+"]),
            json!(["--echo", "-f", ".+"]),
            json!(["--signal", "9", "-f", ".+"]),
            json!(["--signal=TERM", "-f", ".+"]),
            json!(["-f", ".+", "--"]),
            json!(["-f", ".+", "--euid", euid]),
            json!(["-f", ".+", "--signal", "9"]),
            json!(["-v", "definitely-no-such-proc-p1-6-sentinel"]),
            json!(["--inverse", "definitely-no-such-proc-p1-6-sentinel"]),
            json!(["-u", euid]),
            json!(["--euid", euid]),
            json!([format!("--euid={euid}")]),
        ] {
            let got = host.read("pkill.reach", &argv).expect("pkill.reach");
            assert!(
                got.as_u64().is_some_and(|n| n >= 1),
                "flag/selector bypass: pkill.reach({argv}) returned {got}, expected >= 1"
            );
        }
        let newest = host.read("pkill.reach", &json!(["--newest", "-f", ".+"])).expect("newest");
        assert_eq!(newest, json!(1));
        let oldest = host.read("pkill.reach", &json!(["--oldest", "-f", ".+"])).expect("oldest");
        assert_eq!(oldest, json!(1));
        let non_str = host.read("pkill.reach", &json!(["-f", 123]));
        assert!(non_str.is_err(), "non-string argv element must fail closed, got {non_str:?}");
    }

    #[test]
    fn hang_timeout_cure_teeth_lane_dirty_bounds_stalling_git() {
        use std::os::unix::fs::PermissionsExt;
        use std::sync::mpsc;
        use std::time::{Duration, Instant};

        struct StubCleanup {
            tmp: PathBuf,
            pid_file: PathBuf,
            dead: bool,
        }
        impl Drop for StubCleanup {
            fn drop(&mut self) {
                if !self.dead {
                    if let Ok(pid) = fs::read_to_string(&self.pid_file) {
                        let trimmed = pid.trim();
                        if !trimmed.is_empty() {
                            let _ = Command::new("kill").args(["-9", trimmed]).status();
                        }
                    }
                }
                let _ = fs::remove_dir_all(&self.tmp);
            }
        }

        let tmp = std::env::temp_dir().join(format!(
            "fleetd-hooks-hang-lane-dirty-sentinel-{}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&tmp);
        let global_dir = tmp.join("global");
        let wt_dir = tmp.join("wt-lane-dirty-sentinel");
        fs::create_dir_all(global_dir.join(".state/lanes")).unwrap();
        fs::create_dir_all(&wt_dir).unwrap();
        fs::write(
            global_dir.join(".state/lanes/ledger.json"),
            json!([{"agent": "test-lane", "worktree": wt_dir.to_string_lossy()}]).to_string(),
        )
        .unwrap();

        let bin_dir = tmp.join("bin");
        fs::create_dir_all(&bin_dir).unwrap();
        let pid_file = tmp.join("git.pid");
        let mut cleanup = StubCleanup { tmp: tmp.clone(), pid_file: pid_file.clone(), dead: false };
        let git_stub = bin_dir.join("git");
        fs::write(
            &git_stub,
            format!(
                "#!/bin/sh\n\
                 echo $$ > '{}'\n\
                 exec sleep 60\n",
                pid_file.display()
            ),
        )
        .unwrap();
        fs::set_permissions(&git_stub, fs::Permissions::from_mode(0o755)).unwrap();

        let payload = Map::new();
        let scalars = crate::facts::Scalars::from_payload_with_seat(crate::Event::Stop, &payload, payload.get("seat").and_then(serde_json::Value::as_str).filter(|s| !s.is_empty()));
        let ctx = LiveFactContext::new(
            global_dir.clone(),
            global_dir,
            scalars,
            payload,
            BTreeMap::new(),
            BTreeMap::new(),
            crate::facts::FactCaps::default(),
            None,
        );

        let (tx, rx) = mpsc::channel();
        std::thread::spawn(move || {
            let _ = tx.send(read_lane_dirty_with_git(&ctx, &json!("test-lane"), &git_stub));
        });
        let res = rx
            .recv_timeout(Duration::from_secs(6))
            .expect("lane.dirty live fact hung >6s on stalling git");
        let deadline = Instant::now() + Duration::from_secs(1);
        let mut pid = None;
        while Instant::now() < deadline {
            if let Ok(t) = fs::read_to_string(&pid_file) {
                if let Ok(p) = t.trim().parse::<i32>() {
                    pid = Some(p);
                    break;
                }
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        let pid = pid.expect("git stub pid recorded");
        let dead_until = Instant::now() + Duration::from_secs(1);
        let mut dead = false;
        while Instant::now() < dead_until {
            let alive = u32::try_from(pid).ok().is_some_and(|u| {
                matches!(
                    fleetd_infra::proc::process_state_and_starttime(u),
                    Ok((ref s, _)) if !matches!(s.as_str(), "Z" | "X")
                )
            });
            if !alive {
                dead = true;
                break;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        cleanup.dead = dead;
        let val = res.expect("lane.dirty must resolve cleanly on timeout");
        assert_eq!(val, json!({"dirty": 0, "dirty_files": null}));
        assert!(dead, "stalled git {pid} must be killed");
    }

    /// Refactor candidates row 1 (cut 8 C8-1, no process per call on a request path): `lane.dirty` is read on a hook call and ran `git status --porcelain` on every read.
    #[test]
    fn lane_dirty_two_reads_of_an_unchanged_worktree_run_git_once() {
        use std::os::unix::fs::PermissionsExt;

        let nanos = std::time::SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |d| d.subsec_nanos());
        let tmp = std::env::temp_dir().join(format!("fleetd-hooks-lane-dirty-snap-{}-{nanos}", std::process::id()));
        let _ = fs::remove_dir_all(&tmp);
        let global_dir = tmp.join("global");
        let repo = tmp.join("repo");
        let fresh = tmp.join("fresh");
        fs::create_dir_all(global_dir.join(".state/lanes")).unwrap();
        fs::create_dir_all(&repo).unwrap();
        fs::create_dir_all(&fresh).unwrap();
        let real_git = |at: &Path, args: &[&str]| {
            let ok = Command::new("git")
                .arg("-C")
                .arg(at)
                .args(args)
                .env("GIT_CONFIG_GLOBAL", "/dev/null")
                .env("GIT_AUTHOR_NAME", "t")
                .env("GIT_AUTHOR_EMAIL", "t@example.com")
                .env("GIT_COMMITTER_NAME", "t")
                .env("GIT_COMMITTER_EMAIL", "t@example.com")
                .status()
                .is_ok_and(|s| s.success());
            assert!(ok, "git {args:?} in {}", at.display());
        };
        real_git(&repo, &["init", "-q"]);
        fs::write(repo.join("a.txt"), "a\n").unwrap();
        real_git(&repo, &["add", "a.txt"]);
        real_git(&repo, &["commit", "-q", "-m", "a"]);
        fs::write(repo.join("dirty.txt"), "d\n").unwrap();
        real_git(&fresh, &["init", "-q"]);
        fs::write(
            global_dir.join(".state/lanes/ledger.json"),
            json!([
                {"agent": "lane-snap", "worktree": repo.to_string_lossy()},
                {"agent": "lane-fresh", "worktree": fresh.to_string_lossy()},
            ])
            .to_string(),
        )
        .unwrap();
        let real = String::from_utf8(Command::new("sh").args(["-c", "command -v git"]).output().unwrap().stdout).unwrap();
        let log = tmp.join("launches.log");
        let stub = tmp.join("git-counting");
        fs::write(&stub, format!("#!/bin/sh\necho \"$*\" >> '{}'\nexec '{}' \"$@\"\n", log.display(), real.trim())).unwrap();
        fs::set_permissions(&stub, fs::Permissions::from_mode(0o755)).unwrap();
        let launches = || fs::read_to_string(&log).unwrap_or_default().lines().count();
        let read = |agent: &str, settings: BTreeMap<String, Value>| {
            let payload = Map::new();
            let ctx = LiveFactContext::new(
                global_dir.clone(),
                global_dir.clone(),
                crate::facts::Scalars::from_payload_with_seat(crate::Event::PreToolUse, &payload, payload.get("seat").and_then(serde_json::Value::as_str).filter(|s| !s.is_empty())),
                payload,
                BTreeMap::new(),
                settings,
                crate::facts::FactCaps::default(),
                None,
            );
            read_lane_dirty_with_git(&ctx, &json!(agent), &stub).expect("lane.dirty answers")
        };

        for _ in 0..2 {
            assert_eq!(read("lane-snap", BTreeMap::new())["dirty"], json!(1), "one untracked file");
        }
        assert_eq!(launches(), 1, "two reads of an unchanged worktree run git once, not once per call");

        // A commit moves HEAD, the index and the ref HEAD names: the next read asks git again and sees it clean.
        real_git(&repo, &["add", "dirty.txt"]);
        real_git(&repo, &["commit", "-q", "-m", "d"]);
        assert_eq!(read("lane-snap", BTreeMap::new())["dirty"], json!(0), "a moved HEAD reads git again");
        assert_eq!(launches(), 2);

        // An age of 0 holds nothing: every read asks git.
        let no_age = BTreeMap::from([("lane_ledger.dirty_max_age_s".to_owned(), json!(0))]);
        read("lane-snap", no_age);
        assert_eq!(launches(), 3, "lane_ledger.dirty_max_age_s bounds how long a snapshot answers");

        // fleetd.request_spawn off runs no git: the last snapshot answers, and a worktree with none reads unknown.
        fs::write(repo.join("later.txt"), "l\n").unwrap();
        real_git(&repo, &["add", "later.txt"]);
        let off = BTreeMap::from([("fleetd.request_spawn".to_owned(), json!(false))]);
        assert_eq!(read("lane-snap", off.clone())["dirty"], json!(0), "the last snapshot answers while the switch is off");
        assert_eq!(read("lane-fresh", off), json!({"dirty": 0, "dirty_files": null}), "no snapshot reads unknown");
        assert_eq!(launches(), 3, "fleetd.request_spawn off starts no git");
        let _ = fs::remove_dir_all(&tmp);
    }

    #[test]
    fn lane_dirty_fresh_clean_never_trusts_cached_clean_but_keeps_cached_dirty() {
        use std::os::unix::fs::PermissionsExt;

        let nanos = std::time::SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |d| d.subsec_nanos());
        let tmp = std::env::temp_dir().join(format!("fleetd-hooks-lane-dirty-fresh-{}-{nanos}", std::process::id()));
        let _ = fs::remove_dir_all(&tmp);
        let global_dir = tmp.join("global");
        let repo = tmp.join("repo");
        fs::create_dir_all(global_dir.join(".state/lanes")).unwrap();
        fs::create_dir_all(&repo).unwrap();
        let real_git = |at: &Path, args: &[&str]| {
            let ok = Command::new("git")
                .arg("-C").arg(at).args(args)
                .env("GIT_CONFIG_GLOBAL", "/dev/null")
                .env("GIT_AUTHOR_NAME", "t").env("GIT_AUTHOR_EMAIL", "t@example.com")
                .env("GIT_COMMITTER_NAME", "t").env("GIT_COMMITTER_EMAIL", "t@example.com")
                .status().is_ok_and(|s| s.success());
            assert!(ok, "git {args:?} in {}", at.display());
        };
        real_git(&repo, &["init", "-q"]);
        fs::write(repo.join("a.txt"), "a\n").unwrap();
        real_git(&repo, &["add", "a.txt"]);
        real_git(&repo, &["commit", "-q", "-m", "a"]);
        fs::write(
            global_dir.join(".state/lanes/ledger.json"),
            json!([{"agent": "lane-fc", "worktree": repo.to_string_lossy()}]).to_string(),
        ).unwrap();
        let real = String::from_utf8(Command::new("sh").args(["-c", "command -v git"]).output().unwrap().stdout).unwrap();
        let log = tmp.join("launches.log");
        let stub = tmp.join("git-counting");
        fs::write(&stub, format!("#!/bin/sh\necho \"$*\" >> '{}'\nexec '{}' \"$@\"\n", log.display(), real.trim())).unwrap();
        fs::set_permissions(&stub, fs::Permissions::from_mode(0o755)).unwrap();
        let launches = || fs::read_to_string(&log).unwrap_or_default().lines().count();
        let read = |args: Value, settings: BTreeMap<String, Value>| {
            let payload = Map::new();
            let ctx = LiveFactContext::new(
                global_dir.clone(), global_dir.clone(),
                crate::facts::Scalars::from_payload_with_seat(crate::Event::PreToolUse, &payload, None),
                payload, BTreeMap::new(), settings, crate::facts::FactCaps::default(), None,
            );
            read_lane_dirty_with_git(&ctx, &args, &stub).expect("lane.dirty answers")
        };

        // 1. Seed a clean snapshot.
        assert_eq!(read(json!({"agent": "lane-fc", "fresh_clean": true}), BTreeMap::new())["dirty"], json!(0));
        assert_eq!(launches(), 1);
        // 2. With request_spawn=false, fresh_clean must NOT trust the cached clean snapshot (returns unknown).
        let off = BTreeMap::from([("fleetd.request_spawn".to_owned(), json!(false))]);
        assert_eq!(read(json!({"agent": "lane-fc", "fresh_clean": true}), off), json!({"dirty": 0, "dirty_files": null}));
        assert_eq!(launches(), 1);
        // 3. Unstaged edit moves neither index nor HEAD; fresh_clean re-asks git and observes dirty=1.
        fs::write(repo.join("wip.rs"), "// wip\n").unwrap();
        assert_eq!(read(json!({"agent": "lane-fc", "fresh_clean": true}), BTreeMap::new())["dirty"], json!(1));
        assert_eq!(launches(), 2);
        // 4. Now that the snapshot is dirty, fresh_clean lets cached dirty stand without another git spawn.
        assert_eq!(read(json!({"agent": "lane-fc", "fresh_clean": true}), BTreeMap::new())["dirty"], json!(1));
        assert_eq!(launches(), 2);
        let _ = fs::remove_dir_all(&tmp);
    }

    #[test]
    fn read_tail_string_refuses_fifo_nonblocking_and_bounds_bytes_read() {
        use std::sync::mpsc;

        let nanos = std::time::SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |d| d.subsec_nanos());
        let tmp = std::env::temp_dir().join(format!("fleetd-hooks-tail-read-{}-{nanos}", std::process::id()));
        let _ = fs::remove_dir_all(&tmp);
        fs::create_dir_all(&tmp).unwrap();
        let fifo = tmp.join("transcript.fifo");
        let ok = Command::new("mkfifo").arg(&fifo).status().is_ok_and(|s| s.success());
        assert!(ok, "mkfifo failed for {}", fifo.display());

        // FIFO with no writer must fail immediately with InvalidInput instead of blocking on open().
        let (tx, rx) = mpsc::channel();
        let fifo_read = fifo.clone();
        let handle = std::thread::spawn(move || {
            let _ = tx.send(read_tail_string(&fifo_read, 64));
        });
        let res = rx.recv_timeout(Duration::from_millis(500));
        if res.is_err() {
            let _ = OpenOptions::new().write(true).open(&fifo);
        }
        let _ = handle.join();
        let err = res
            .expect("read_tail_string hung on FIFO instead of opening nonblocking")
            .expect_err("read_tail_string must refuse FIFO");
        assert_eq!(err.kind(), ErrorKind::InvalidInput, "FIFO refusal must be InvalidInput, got: {err:?}");

        // Non-regular directory is also refused.
        let dir_err = read_tail_string(&tmp, 64).expect_err("read_tail_string must refuse directory");
        assert_eq!(dir_err.kind(), ErrorKind::InvalidInput, "dir refusal must be InvalidInput, got: {dir_err:?}");

        // Bytes read are strictly bounded by tail_bytes even when metadata().len() == 0 (e.g. /proc/self/maps).
        let proc_maps = Path::new("/proc/self/maps");
        if proc_maps.exists() {
            let got = read_tail_string(proc_maps, 64).expect("bounded read of /proc/self/maps");
            assert!(
                got.len() <= 64,
                "read_tail_string exceeded tail_bytes=64 on zero-stat-size file: got {} bytes",
                got.len()
            );
        }

        // Control: normal regular file tail keeps lines after the first newline.
        let reg = tmp.join("regular.jsonl");
        fs::write(&reg, "first-line-dropped\nsecond-line-kept\n").unwrap();
        let tail = read_tail_string(&reg, 24).expect("regular file tail");
        assert_eq!(tail, "second-line-kept\n");
        let _ = fs::remove_dir_all(&tmp);
    }

    #[test]
    fn friction_passes_follows_appends_without_rereading_prefix() {
        let nanos = std::time::SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |d| d.subsec_nanos());
        let tmp = std::env::temp_dir().join(format!("fleetd-hooks-friction-follow-{}-{nanos}", std::process::id()));
        let _ = fs::remove_dir_all(&tmp);
        fs::create_dir_all(tmp.join(".state")).unwrap();
        let live = tmp.join(".state/friction.jsonl");
        let mut body = String::new();
        let pad = "p".repeat(256);
        for i in 0..2000 {
            let row = json!({
                "guard": if i % 100 == 0 { "fable_spawn" } else { "other_guard" },
                "reason": if i % 100 == 0 { "bypass" } else { "noise" },
                "ts": "2026-12-12T12:00:00Z",
                "pad": pad,
            });
            body.push_str(&row.to_string());
            body.push('\n');
        }
        fs::write(&live, &body).unwrap();
        let now = fleetd_infra::time::strict_ts_epoch("2026-12-12T12:05:00Z").unwrap();
        let first = count_friction_passes(&tmp, "fable_spawn", "bypass", 3600, now, 7, FRICTION_TAIL_MAX_BYTES).unwrap();
        assert_eq!(first, 20);

        let rchar = || -> u64 {
            fs::read_to_string("/proc/thread-self/io")
                .ok()
                .and_then(|s| s.lines().find_map(|l| l.strip_prefix("rchar:")?.trim().parse().ok()))
                .unwrap_or(0)
        };
        let b0 = rchar();
        let second = count_friction_passes(&tmp, "fable_spawn", "bypass", 3600, now, 7, FRICTION_TAIL_MAX_BYTES).unwrap();
        let b1 = rchar();
        assert_eq!(second, 20);
        assert!(b1.saturating_sub(b0) < 32 * 1024, "warm friction.passes must not re-read prefix: delta={}", b1.saturating_sub(b0));

        use std::io::Write;
        let mut f = OpenOptions::new().append(true).open(&live).unwrap();
        writeln!(f, "{}", json!({"guard": "fable_spawn", "reason": "bypass", "ts": "2026-12-12T12:01:00Z"})).unwrap();
        drop(f);
        let b2 = rchar();
        let third = count_friction_passes(&tmp, "fable_spawn", "bypass", 3600, now, 7, FRICTION_TAIL_MAX_BYTES).unwrap();
        let b3 = rchar();
        assert_eq!(third, 21);
        assert!(b3.saturating_sub(b2) < 32 * 1024, "append friction.passes must read O(change): delta={}", b3.saturating_sub(b2));
        let _ = fs::remove_dir_all(&tmp);
    }

    #[test]
    fn a_cold_restart_resumes_friction_counts_from_each_generations_checkpoint() {
        use std::io::Write as _;
        let nanos = std::time::SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |d| d.subsec_nanos());
        let tmp = std::env::temp_dir().join(format!("fleetd-hooks-friction-resume-{}-{nanos}", std::process::id()));
        let _ = fs::remove_dir_all(&tmp);
        fs::create_dir_all(tmp.join(".state")).unwrap();
        let (live, dated) = (tmp.join(".state/friction.jsonl"), tmp.join(".state/friction.jsonl.2026-12-11"));
        let pad = "p".repeat(200);
        let rows = |day: &str, n: usize| {
            let mut body = String::new();
            for i in 0..n {
                let hit = i % 100 == 0;
                body.push_str(&json!({
                    "guard": if hit { "fable_spawn" } else { "other_guard" },
                    "reason": if hit { "bypass" } else { "noise" },
                    "ts": format!("{day}T12:00:00Z"),
                    "pad": pad,
                }).to_string());
                body.push('\n');
            }
            body
        };
        // Live generation: 20 hits spread over 2000 rows; yesterday's: 15 over 1500. The 48 h window covers both.
        let live_body = rows("2026-12-12", 2000);
        let dated_body = rows("2026-12-11", 1500);
        fs::write(&live, &live_body).unwrap();
        fs::write(&dated, &dated_body).unwrap();
        let corpus = live_body.len() as u64 + dated_body.len() as u64;
        let now = fleetd_infra::time::strict_ts_epoch("2026-12-12T13:05:00Z").unwrap();
        let window = 2 * 86400;
        // A restart is process memory dropped: the exact paths of this fixture leave the index, nothing else
        // (a parallel test's entries must survive).
        let forget = || {
            let mut index = FRICTION_INDEX.lock().unwrap_or_else(|e| e.into_inner());
            index.files.remove(&live);
            index.files.remove(&dated);
            drop(index);
            FRICTION_BYTES_READ.set(0);
        };

        // The first cold read folds both generations whole and leaves a checkpoint beside each.
        FRICTION_BYTES_READ.set(0);
        let first = count_friction_passes(&tmp, "fable_spawn", "bypass", window, now, 7, FRICTION_TAIL_MAX_BYTES).unwrap();
        assert_eq!(first, 35);
        let whole = FRICTION_BYTES_READ.get();
        assert!(whole >= corpus, "the first cold read folds the corpus whole: {whole} of {corpus} B");
        for path in [&live, &dated] {
            let mut ckpt = path.as_os_str().to_owned();
            ckpt.push(".ckpt");
            assert!(Path::new(&ckpt).is_file(), "a cold fold checkpoints {} for the next start", path.display());
        }

        // A restart resumes every generation at its cursor: same answer, and the bytes read are the tail proofs,
        // never the corpus again.
        forget();
        let second = count_friction_passes(&tmp, "fable_spawn", "bypass", window, now, 7, FRICTION_TAIL_MAX_BYTES).unwrap();
        assert_eq!(second, 35, "the resumed index answers what the whole-read index answered");
        let reread = FRICTION_BYTES_READ.get();
        assert!(reread * 10 < corpus, "a cold restart read {reread} of {corpus} B: the corpus again");

        // Rows appended to one generation fold forward from its cursor; the untouched generation still proofs.
        let mut f = OpenOptions::new().append(true).open(&live).unwrap();
        writeln!(f, "{}", json!({"guard": "fable_spawn", "reason": "bypass", "ts": "2026-12-12T12:30:00Z", "pad": pad})).unwrap();
        drop(f);
        forget();
        let third = count_friction_passes(&tmp, "fable_spawn", "bypass", window, now, 7, FRICTION_TAIL_MAX_BYTES).unwrap();
        assert_eq!(third, 36);
        let tail_read = FRICTION_BYTES_READ.get();
        assert!(tail_read < corpus / 10, "the append folded forward reads proofs and new rows only: {tail_read} B of {corpus}");

        // A truncated generation is no resume — it alone is read whole again; the other generation's cursor proves.
        let cut: String = dated_body.lines().take(500).map(|l| format!("{l}\n")).collect();
        fs::write(&dated, &cut).unwrap();
        forget();
        let fourth = count_friction_passes(&tmp, "fable_spawn", "bypass", window, now, 7, FRICTION_TAIL_MAX_BYTES).unwrap();
        assert_eq!(fourth, 26, "15 hits of 1500 rows, cut to the first 500 rows keeps 5 hits: {fourth}");
        let reread = FRICTION_BYTES_READ.get();
        assert!(reread >= cut.len() as u64, "the truncated generation is read whole: {reread} of {} B", cut.len());
        assert!(reread < cut.len() as u64 + corpus / 10, "only the truncated generation is read whole: {reread} B");
        let _ = fs::remove_dir_all(&tmp);
    }

    #[test]
    fn the_friction_index_stays_under_its_one_limit_while_every_count_stays_whole() {
        use std::io::Write as _;
        let tmp = std::env::temp_dir().join(format!("fleetd-hooks-friction-limit-{}", std::process::id()));
        let _ = fs::remove_dir_all(&tmp);
        fs::create_dir_all(&tmp).unwrap();
        let now = fleetd_infra::time::strict_ts_epoch("2026-12-12T12:05:00Z").unwrap();
        let row = |guard: &str, reason: &str| format!("{}\n", json!({"guard": guard, "reason": reason, "ts": "2026-12-12T12:00:00Z"}));
        let grow = |path: &Path, reasons: usize| {
            let mut f = OpenOptions::new().create(true).append(true).open(path).unwrap();
            for i in 0..reasons {
                f.write_all(row("noise", &format!("reason-{i:05}")).as_bytes()).unwrap();
            }
            f.write_all(row("fable-spawn", "bypass").as_bytes()).unwrap();
        };
        let (live, day) = (tmp.join("friction.jsonl"), tmp.join("friction.jsonl.2026-12-11"));
        let limit = 64 << 10;
        let mut index = FrictionIndex::default();
        let count = |index: &mut FrictionIndex, path: &Path, want: i64| {
            assert_eq!(index.count(path, "fable-spawn", "bypass", now - 3600.0, now, limit).unwrap(), want, "{}", path.display());
            assert!(index.bytes() <= limit, "the index holds {} bytes over its one limit of {limit}", index.bytes());
        };
        // Under the limit both files are kept.
        grow(&day, 100);
        grow(&live, 100);
        count(&mut index, &day, 1);
        count(&mut index, &live, 1);
        assert_eq!(index.files.len(), 2, "an index under its limit keeps every file");
        // The live file grows until the two are over it: the file read longest ago goes, and its next count is read again.
        grow(&live, 500);
        count(&mut index, &live, 2);
        assert_eq!(index.files.keys().collect::<Vec<_>>(), [&live], "the least recently read file is dropped first");
        count(&mut index, &day, 1);
        // One file over the limit by itself is counted whole and not kept.
        grow(&live, 4000);
        count(&mut index, &live, 3);
        count(&mut index, &live, 3);
        let _ = fs::remove_dir_all(&tmp);
    }

    #[test]
    fn g2_read_tail_string_caches_at_rest_and_slides_on_append() {
        use std::io::Write as _;
        let tmp = std::env::temp_dir().join(format!("fleetd-hooks-g2-tailstr-{}", std::process::id()));
        let _ = fs::remove_dir_all(&tmp);
        fs::create_dir_all(&tmp).unwrap();
        let path = tmp.join("agent-sub.jsonl");
        let pad = "s".repeat(250);
        {
            let mut f = fs::File::create(&path).unwrap();
            for i in 0..1000 {
                writeln!(f, "{}", json!({"type": "assistant", "seq": i, "pad": pad})).unwrap();
            }
        }
        let window = 65_536u64;
        let cold = read_tail_string(&path, window).expect("cold tail");
        assert!(cold.contains("\"seq\":999"));

        // 5 repeat at-rest calls must hit transcript_tail cache (bounded tiny verify, not 5 * 64 KiB = 320 KiB).
        let r0 = fleetd_infra::proc::thread_read_bytes().expect("rchar");
        for _ in 0..5 {
            let hit = read_tail_string(&path, window).expect("warm tail");
            assert_eq!(hit, cold);
        }
        let rest_rchar = fleetd_infra::proc::thread_read_bytes().expect("rchar").saturating_sub(r0);
        assert!(
            rest_rchar < 16 << 10,
            "5 repeat read_tail_string calls must read < 16 KiB (not 320 KiB), got {rest_rchar}"
        );

        // 5 small appends must advance incrementally instead of re-reading 5 * 64 KiB = 320 KiB.
        let r1 = fleetd_infra::proc::thread_read_bytes().expect("rchar");
        for i in 1000..1005 {
            let mut f = OpenOptions::new().append(true).open(&path).unwrap();
            writeln!(f, "{}", json!({"type": "assistant", "seq": i, "msg": "next"})).unwrap();
            drop(f);
            let got = read_tail_string(&path, window).expect("append tail");
            assert!(got.contains(&format!("\"seq\":{i}")));
        }
        let append_rchar = fleetd_infra::proc::thread_read_bytes().expect("rchar").saturating_sub(r1);
        assert!(
            append_rchar < 48 << 10,
            "5 small appends in read_tail_string must read < 48 KiB (not 320 KiB), got {append_rchar}"
        );

        // Rotate/replace inode must refresh immediately.
        let rep = tmp.join("agent-sub.tmp");
        fs::write(&rep, "{\"type\":\"assistant\",\"seq\":8888}\n").unwrap();
        fs::rename(&rep, &path).unwrap();
        let rotated = read_tail_string(&path, window).expect("rotated tail");
        assert!(rotated.contains("\"seq\":8888"));
        assert!(!rotated.contains("\"seq\":1004"));

        let _ = fs::remove_dir_all(&tmp);
    }

    #[test]
    fn read_skill_automatic_fails_closed_on_symlink_directory_and_invalid_utf8() {
        use std::os::unix::fs::symlink;
        let nanos = std::time::SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0, |d| d.subsec_nanos());
        let tmp = std::env::temp_dir().join(format!(
            "fleetd-hooks-skill-auto-{}-{nanos}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&tmp);
        let global = tmp.join("global");
        let home = tmp.join("home");
        fs::create_dir_all(&global).unwrap();
        fs::create_dir_all(home.join(".claude/skills/sym-skill")).unwrap();
        fs::create_dir_all(home.join(".claude/skills/dir-skill/SKILL.md")).unwrap();
        fs::create_dir_all(home.join(".claude/skills/bad-utf8")).unwrap();
        fs::create_dir_all(home.join(".claude/skills/ok-auto")).unwrap();
        fs::create_dir_all(home.join(".claude/skills/ok-manual")).unwrap();

        let outside = tmp.join("outside.md");
        fs::write(&outside, "---\nname: sym-skill\n---\nbody\n").unwrap();
        symlink(&outside, home.join(".claude/skills/sym-skill/SKILL.md")).unwrap();
        fs::write(
            home.join(".claude/skills/bad-utf8/SKILL.md"),
            [0xffu8, 0xfe, 0xfd],
        )
        .unwrap();
        fs::write(
            home.join(".claude/skills/ok-auto/SKILL.md"),
            "---\nname: ok-auto\n---\nbody\n",
        )
        .unwrap();
        fs::write(
            home.join(".claude/skills/ok-manual/SKILL.md"),
            "---\nname: ok-manual\nautomatic: false\n---\nbody\n",
        )
        .unwrap();

        let environ = BTreeMap::from([("HOME".to_owned(), home.display().to_string())]);
        let payload = Map::new();
        let scalars = Scalars::from_payload_with_seat(Event::PreToolUse, &payload, None);
        let ctx = LiveFactContext::new(
            global.clone(),
            global,
            scalars,
            payload,
            environ,
            BTreeMap::new(),
            FactCaps::default(),
            None,
        );

        assert!(
            read_skill_automatic(&ctx, &json!("sym-skill")).is_err(),
            "symlink SKILL.md must fail closed"
        );
        assert!(
            read_skill_automatic(&ctx, &json!("dir-skill")).is_err(),
            "directory SKILL.md must fail closed"
        );
        assert!(
            read_skill_automatic(&ctx, &json!("bad-utf8")).is_err(),
            "invalid UTF-8 SKILL.md must fail closed"
        );
        assert_eq!(
            read_skill_automatic(&ctx, &json!("absent-skill")).unwrap(),
            Value::Bool(false)
        );
        assert_eq!(
            read_skill_automatic(&ctx, &json!("ok-auto")).unwrap(),
            Value::Bool(true)
        );
        assert_eq!(
            read_skill_automatic(&ctx, &json!("ok-manual")).unwrap(),
            Value::Bool(false)
        );

        let _ = fs::remove_dir_all(&tmp);
    }

    #[test]
    fn current_euid_matches_infra_effective_uid() {
        let want = fleetd_infra::peer::effective_uid();
        assert_eq!(current_euid(), Some(want));
        let mut host = make_host();
        assert_eq!(
            host.read("pkill.euid", &Value::Null).unwrap(),
            Value::String(want.to_string())
        );
    }

    #[test]
    fn caller_lineage_euid_and_zero_pgrp_sid_use_cross_platform_infra() {
        let self_pid = std::process::id() as i32;
        let lineage = caller_lineage(Some(self_pid));
        let arr = lineage.as_array().expect("caller_lineage returns array");
        assert!(!arr.is_empty(), "caller_lineage for self pid must be non-empty");
        assert!(
            arr[0].as_str().is_some_and(|s| s.starts_with(&format!("{self_pid} "))),
            "first lineage entry must start with self pid {self_pid}: {lineage}"
        );
        assert_eq!(caller_lineage(None), json!([]));
        assert_eq!(current_euid(), Some(fleetd_infra::peer::effective_uid()));

        let (own_pgid, own_sid) = fleetd_infra::proc::own_pgid_and_sid();
        let argv = vec!["-g".to_string(), "0".to_string(), "-s".to_string(), "0".to_string()];
        let q = parse_pkill_argv(&argv, current_euid()).expect("parse_pkill_argv -g 0 -s 0");
        assert_eq!(q.pgid, own_pgid.map(|p| vec![p]));
        assert_eq!(q.sid, own_sid.map(|s| vec![s]));
    }

    #[test]
    fn g2_build_reply_index_v2_reuses_shared_store_cache_across_single_edit() {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |d| d.as_nanos());
        let dir = std::env::temp_dir().join(format!("g5-reply-idx-shared-{}-{nanos}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let prem_dir = dir.join("heuristics");
        fs::create_dir_all(&prem_dir).unwrap();
        let body_pad = "word ".repeat(400);
        let past = std::time::SystemTime::now()
            .checked_sub(std::time::Duration::from_secs(15))
            .unwrap();
        let mut total_bytes = 0u64;
        for i in 0..220 {
            let p = prem_dir.join(format!("reply-{i:04}.md"));
            let content = format!(
                "---\nname: heuristic-reply-{i:04}\nmetadata:\n  type: heuristic\n  id: reply-{i:04}\n  statement: Check reply probe {i}\n  gloss: Check reply probe {i}\n  confidence: 0.90\n  load_class: jit\n  status: live\n  keywords: route:arrival.reply, reply-probe-{i}\n  project: \"*\"\n  stated_ts: 2026-12-01T00:00:00Z\n  last_updated: 2026-12-01T00:00:00Z\n---\n\n{body_pad}\n"
            );
            total_bytes += content.len() as u64;
            fs::write(&p, &content).unwrap();
            let f = fs::File::options().write(true).open(&p).unwrap();
            f.set_modified(past).unwrap();
        }
        assert!(total_bytes > 500_000, "fixture store must exceed 500 KB, got {total_bytes}");

        // Shift test clock past the 2s settle window so per-file parsed entries enter the shared store cache
        // even though ctime was just set.
        let _clk = fleetd_infra::time::advance_test_clock(std::time::Duration::from_secs(10));
        let make_ctx = |cwd: Option<&str>| {
            let mut payload = Map::new();
            if let Some(c) = cwd {
                payload.insert("cwd".into(), Value::String(c.to_string()));
            }
            let scalars = Scalars::from_payload_with_seat(crate::Event::Stop, &payload, None);
            LiveFactContext::new(
                dir.clone(),
                dir.clone(),
                scalars,
                payload,
                BTreeMap::new(),
                BTreeMap::new(),
                FactCaps::default(),
                None,
            )
        };

        // Cold load populates shared per-file store cache.
        let idx1 = build_reply_index_v2(&make_ctx(None));
        assert_eq!(idx1.0.len(), 220);

        // Edit 1 file: HeldReplyIndex misses, but rows_of_read_shared re-reads ONLY the 1 edited file (>10x drop)!
        let edited = prem_dir.join("reply-0000.md");
        fs::write(
            &edited,
            format!(
                "---\nname: heuristic-reply-0000\nmetadata:\n  type: heuristic\n  id: reply-0000\n  statement: Updated single heuristic\n  gloss: Updated single heuristic\n  confidence: 0.95\n  load_class: jit\n  status: live\n  keywords: route:arrival.reply, updated-probe\n  project: \"*\"\n  stated_ts: 2026-12-01T00:00:00Z\n  last_updated: 2026-12-02T00:00:00Z\n---\n\n{body_pad}\n"
            ),
        )
        .unwrap();
        let r0 = fleetd_infra::proc::thread_read_bytes().unwrap_or(0);
        let idx2 = build_reply_index_v2(&make_ctx(None));
        let edit_bytes = fleetd_infra::proc::thread_read_bytes().unwrap_or(0).saturating_sub(r0);
        assert_eq!(idx2.0.len(), 220);
        assert!(
            idx2.0.iter().any(|e| e.get("line").and_then(Value::as_str).is_some_and(|l| l.contains("Updated single heuristic"))),
            "edited heuristic must appear in rebuilt reply index"
        );
        assert!(
            edit_bytes * 10 < total_bytes,
            "1-file edit rebuild must read <1/10 of store ({total_bytes} B), read {edit_bytes} B"
        );

        let _ = fs::remove_dir_all(&dir);
    }
}
