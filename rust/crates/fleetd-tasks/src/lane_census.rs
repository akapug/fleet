
use crate::record::normalize_id;
use crate::settings::{number, text};
use fleetd_infra::fs::{self, open_no_follow};
use serde_json::{json, Map, Value};
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::fs::OpenOptions;
use std::io::{self, Read, Seek, SeekFrom};
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock};

const BOUND_CLAUDE_CENSUS_MAX: usize = 32;

static CLAUDE_CENSUS: OnceLock<Mutex<HashMap<PathBuf, fleetd_seats::helperdoor::SubagentCensus>>> =
    OnceLock::new();

fn bound_claude_censuses() -> &'static Mutex<HashMap<PathBuf, fleetd_seats::helperdoor::SubagentCensus>> {
    CLAUDE_CENSUS.get_or_init(|| {
        fleetd_infra::heap::register(|| {
            use fleetd_infra::heap::Reading;
            let r = Reading::new(
                "tasks.lane_census.claude_census",
                "lane_census.rs:CLAUDE_CENSUS",
                "resident-bound incremental Claude subagent census per global root",
            )
            .bound(BOUND_CLAUDE_CENSUS_MAX);
            let Some(held) = CLAUDE_CENSUS.get() else {
                return Some(vec![r.entries(0)]);
            };
            Some(vec![r.read(held, |r, c| r.entries(c.len()))])
        });
        Mutex::new(HashMap::new())
    })
}

pub fn bind_claude_census(global: &Path, census: fleetd_seats::helperdoor::SubagentCensus) {
    let mut guard = bound_claude_censuses().lock().unwrap_or_else(|e| e.into_inner());
    let key = global.to_path_buf();
    if !guard.contains_key(&key) && guard.len() >= BOUND_CLAUDE_CENSUS_MAX {
        guard.clear();
    }
    guard.insert(key, census);
}

pub(crate) fn bound_claude_census(global: &Path) -> Option<fleetd_seats::helperdoor::SubagentCensus> {
    let guard = bound_claude_censuses().lock().unwrap_or_else(|e| e.into_inner());
    guard.get(global).cloned()
}
const NAMED_UNREAD: &str =
    "the named worktree did not read and no owned branch places this lane: UNKNOWN";
const TREE_UNREAD: &str =
    "the previously observed worktree did not read: its land outcome is UNKNOWN";
const TAIL_UNREAD: &str = "the census could not read this lane's tail: its state is UNKNOWN";
const LIGHT_UNPLACED: &str = "the lane finished but no fresh main placement proves its land outcome: UNKNOWN (a light read never reads main)";
const WORKING: &str = "working";
const LATE: &str = "no commit past the deadline";
pub const LANDED: &str = "landed";
pub const ENDED: &str = "ended without landing";
const UNKNOWN: &str = "UNKNOWN";

#[derive(Clone, Debug)]
pub struct Knobs {
    pub live_max_age_s: f64,
    pub tail_bytes: u64,
    pub head_bytes: u64,
    pub show_s: f64,
    pub first_commit_s: f64,
    pub lane_types: Vec<String>,
    pub worktree_pattern: String,
    /// Bound on one branch ancestry read (`merge-base --is-ancestor`, `rev-list`).
    pub git_timeout_s: f64,
    /// `lane_ledger.read_cache_bytes`: the most the kept reads of unchanged transcripts may weigh (`Kept`). 0 keeps none.
    pub read_cache_bytes: u64,
    /// `<status>` words on a `<task-notification>` that prove a subagent stopped.
    pub stop_statuses: Vec<String>,
    /// `<note>` substring meaning the agent paused for its own background work (empty = off).
    pub waiting_marker: String,
    /// `subagent_cap.interrupt_marker`: leading text of an interrupted child's last `user` record (empty = off).
    pub interrupt_marker: String,
    /// Max trailing bytes of the parent transcript searched for stop envelopes.
    pub notify_window_bytes: u64,
    /// `subagent_cap.count_budget_s`: deadline budget in seconds for parent stop scans (default 0.7 s, spawn door).
    pub count_budget_s: f64,
}

const HEAD_BYTES: u64 = 262_144;
const ENDED_SHOW_MIN: f64 = 120.0;
const FIRST_COMMIT_MIN: f64 = 20.0;
const LANE_AGENT_TYPES: [&str; 2] = ["builder", "fixer"];
const GIT_TIMEOUT_S: f64 = 5.0;

impl Knobs {
    /// From the state root's flat settings. A value outside its shipped range refuses the read.
    pub fn of(v: &Map<String, Value>) -> Result<Knobs, String> {
        let bytes = |key, default, min, max| -> Result<u64, String> {
            Ok(number(v, key, default, min, max)?.max(0.0) as u64)
        };
        Ok(Knobs {
            live_max_age_s: number(v, "subagent_cap.live_max_age_s", 14400.0, 60.0, 604_800.0)?,
            tail_bytes: fleetd_seats::helperdoor::DEFAULT_TAIL_BYTES,
            head_bytes: HEAD_BYTES,
            show_s: ENDED_SHOW_MIN * 60.0,
            first_commit_s: FIRST_COMMIT_MIN * 60.0,
            lane_types: LANE_AGENT_TYPES.iter().map(|s| (*s).to_owned()).collect(),
            worktree_pattern: text(v, "lane_ledger.worktree_pattern", "-wt[/-]")?,
            git_timeout_s: GIT_TIMEOUT_S,
            read_cache_bytes: bytes("lane_ledger.read_cache_bytes", READ_CACHE_BYTES as f64, 0.0, 1_073_741_824.0)?,
            stop_statuses: fleetd_seats::helperdoor::DEFAULT_STOP_STATUSES.iter().map(|s| (*s).to_owned()).collect(),
            waiting_marker: fleetd_seats::helperdoor::DEFAULT_WAITING_MARKER.to_owned(),
            interrupt_marker: text(v, "subagent_cap.interrupt_marker", fleetd_seats::helperdoor::INTERRUPTED)?,
            notify_window_bytes: fleetd_seats::helperdoor::DEFAULT_NOTIFY_WINDOW_BYTES,
            count_budget_s: number(
                v,
                "subagent_cap.count_budget_s",
                fleetd_seats::helperdoor::DEFAULT_STOP_BUDGET_S,
                0.0,
                300.0,
            )?,
        })
    }

    pub fn stop_settings(&self) -> fleetd_seats::helperdoor::StopSettings {
        fleetd_seats::helperdoor::StopSettings {
            stop_statuses: self.stop_statuses.clone(),
            waiting_marker: self.waiting_marker.clone(),
            interrupt_marker: self.interrupt_marker.clone(),
            notify_window_bytes: self.notify_window_bytes,
            tail_bytes: self.tail_bytes,
            count_budget_s: self.count_budget_s,
            live_max_age_s: self.live_max_age_s,
        }
    }
}

/// Outcome of reading one seat's `stopguard-slots-<seat>.json` memo at `now`.
enum MemoState {
    /// Valid v1 memo for `seat` inside `0..memo_s`; carries its `subagents` object if present.
    Fresh(Option<Value>),
    /// Valid v1 memo for `seat`, but `at` is missing or outside `0..memo_s`.
    Stale(Option<f64>),
    /// Memo file does not exist.
    Absent,
    /// Memo file exists and parsed, but does not match v1 or `seat`.
    Mismatch,
}

fn memo_state(
    path: &Path,
    seat: &str,
    now: f64,
    memo_s: f64,
    max_bytes: u64,
) -> Result<MemoState, String> {
    let eval = |seat_lower: Option<&str>, v_ok: bool, at: Option<f64>, subagents: Option<&Value>| {
        if seat_lower != Some(seat.to_lowercase().as_str()) || !v_ok {
            return Ok(MemoState::Mismatch);
        }
        match at {
            Some(at) if (0.0..memo_s).contains(&(now - at)) => Ok(MemoState::Fresh(subagents.cloned())),
            other => Ok(MemoState::Stale(other)),
        }
    };
    let before = match std::fs::symlink_metadata(path) {
        Err(e) if e.kind() == io::ErrorKind::NotFound => {
            evict_memo(path);
            return Ok(MemoState::Absent);
        }
        Ok(m) if m.is_file() => Some((Ident::of(&m), m.mode(), meta_settled(&m))),
        _ => {
            evict_memo(path);
            None
        }
    };
    if let Some((ident, mode, true)) = before {
        if let Some(hit) = kept_memo_hit(path, ident, mode, max_bytes) {
            return eval(hit.seat_lower.as_deref(), hit.v_ok, hit.at, hit.subagents.as_ref());
        }
    }
    let (bytes, _) = match fs::read_no_follow(path, max_bytes, false) {
        Ok(got) => got,
        Err(e) if e.kind() == io::ErrorKind::NotFound => {
            evict_memo(path);
            return Ok(MemoState::Absent);
        }
        Err(e) => {
            evict_memo(path);
            return Err(format!("{} did not read ({e})", path.display()));
        }
    };
    let doc: Value = fleetd_infra::json::decode(&bytes)
        .map_err(|e| format!("{} does not read ({e})", path.display()))?;
    let seat_lower = doc["seat"].as_str().map(str::to_lowercase);
    let v_ok = fleetd_infra::json::py_eq_int(doc.get("v"), 1);
    let at = doc["at"].as_f64();
    let mut subagents = doc.get("subagents").filter(|s| s.is_object()).cloned();
    if let (Some(Value::Object(map)), Some(since)) = (subagents.as_mut(), doc.get("since").and_then(Value::as_f64)) {
        if !map.contains_key("since")
            && map.get("session_id").and_then(Value::as_str).is_some_and(|s| s.starts_with("devin:"))
        {
            map.insert("since".to_owned(), Value::from(since));
        }
    }
    if let Some((ident, mode, true)) = before {
        let still_same = std::fs::symlink_metadata(path)
            .is_ok_and(|m| m.is_file() && Ident::of(&m) == ident && m.mode() == mode && meta_settled(&m));
        if still_same {
            kept_memo_put(
                path,
                MemoCached {
                    ident,
                    mode,
                    max_bytes,
                    seat_lower: seat_lower.clone(),
                    v_ok,
                    at,
                    subagents: subagents.clone(),
                    weight: 0,
                    used: 0,
                },
            );
        } else {
            evict_memo(path);
        }
    } else {
        evict_memo(path);
    }
    eval(seat_lower.as_deref(), v_ok, at, subagents.as_ref())
}

/// Settled (racy-clean >= 2s old) regular memo files are stat-cached in `KEPT` by `(dev, ino, len, mode, mtime, ctime, max_bytes)`
/// so unchanged ticks read 0 bytes while fresh writes, deletions, symlinks, oversize files, and corrupt JSON always
/// invalidate or fail closed immediately. Staleness (`now - at < memo_s`) is evaluated dynamically on every call.
pub fn session_from_memo(
    path: &Path,
    seat: &str,
    now: f64,
    memo_s: f64,
    max_bytes: u64,
) -> Result<Option<Value>, String> {
    match memo_state(path, seat, now, memo_s, max_bytes)? {
        MemoState::Fresh(subagents) => Ok(subagents),
        MemoState::Stale(_) | MemoState::Absent | MemoState::Mismatch => Ok(None),
    }
}

/// Trailer injected by fleet hooks beneath a subagent's brief listing unrelated historical commits.
const FLEET_TRAILER: &str = "[fleet wrote the lines below, not your caller]";

pub fn slots_memo_path(global: &Path, vals: &Map<String, Value>, seat: &str) -> PathBuf {
    let dir = vals
        .get("planner.slots_dir")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(|p| {
            let path = PathBuf::from(p);
            if path.is_absolute() { path } else { global.join(path) }
        })
        .unwrap_or_else(|| global.join(".state"));
    slots_memo_file(&dir, seat)
}

pub fn slots_memo_file(dir: &Path, seat: &str) -> PathBuf {
    let safe: String = seat
        .to_lowercase()
        .chars()
        .filter(|c| c.is_alphanumeric() || matches!(c, '-' | '_'))
        .collect();
    dir.join(format!("stopguard-slots-{}.json", if safe.is_empty() { "seat" } else { &safe }))
}

/// Resolve `(records_dir, seats_root)` for reading a seat's register record under `global`.
fn seat_records_dir(global: &Path, state_root: Option<&Path>, vals: &Map<String, Value>) -> (PathBuf, PathBuf) {
    let seats_rel = vals
        .get("planner.seats_dir")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or("seats");
    let seats_dir = global.join(seats_rel);
    if let Some(front) = vals.get("planner.front_seats_dir").and_then(Value::as_str).map(str::trim).filter(|s| !s.is_empty()) {
        return (fleetd_bones::panehost::register_dir(global, front, seats_rel), seats_dir);
    }
    if let Some(sr) = state_root.map(|s| s.join("seats")).filter(|d| d.is_dir()) {
        return (sr, seats_dir);
    }
    if let Some(sr) = vals
        .get("seats.state_root")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(|s| global.join(s).join("seats"))
        .filter(|d| d.is_dir())
    {
        return (sr, seats_dir);
    }
    (fleetd_bones::panehost::register_dir(global, "fleetd-front/seats", seats_rel), seats_dir)
}

/// Whether a seat's harness writes `stopguard-slots-<seat>.json` memos (Claude seats and hook-bearing vendor CLIs whose hook events bind a session the lane census counts).
fn seat_writes_slots_memo(rec: &Map<String, Value>) -> bool {
    fleetd_seats::duty::claude_harness(rec)
        || fleetd_seats::recipe::program_row(rec).is_some_and(|f| f.hooks.is_some() && f.hooks != Some("opencode-plugin"))
}

fn seat_process_holds_memo(
    global: &Path,
    state_root: Option<&Path>,
    vals: &Map<String, Value>,
    seat: &str,
    stat: &dyn fleetd_seats::lifecycle::StatSource,
    require_hooks: bool,
) -> Result<Option<String>, String> {
    let (records_dir, seats_dir) = seat_records_dir(global, state_root, vals);
    let rec = fleetd_seats::record::Register::new(records_dir, seats_dir)
        .with_global_dir(global)
        .peek_map(seat)
        .map_err(|e| format!("seat record for {seat} did not read ({e})"))?;
    let Some(rec) = rec else {
        return Ok(None);
    };
    if require_hooks && !seat_writes_slots_memo(&rec) {
        return Ok(None);
    }
    if fleetd_seats::census::remote_node(&Value::Object(rec.clone())).is_some() {
        return Ok(None);
    }
    let Some(pid) = rec
        .get("session_pid")
        .filter(|v| !v.is_boolean())
        .and_then(Value::as_i64)
        .filter(|p| *p > 0)
    else {
        return Ok(None);
    };
    let identity = rec.get("session_pid_identity").and_then(Value::as_str);
    match fleetd_seats::lifecycle::alive(stat, pid, identity) {
        Some(true) => Ok(Some(format!("pid {pid} alive"))),
        Some(false) => Ok(None),
        None => Ok(Some(format!("pid {pid} liveness unread"))),
    }
}

pub fn living_in_app_helper_rows(
    global: &Path,
    seat: &str,
    now: f64,
    claude_census: Option<&fleetd_seats::helperdoor::SubagentCensus>,
) -> Result<BTreeSet<String>, String> {
    living_in_app_helper_rows_in(
        global,
        None,
        seat,
        now,
        claude_census,
        &fleetd_seats::lifecycle::RealStat::at(Path::new("/proc")),
    )
}

pub(crate) fn living_in_app_helper_rows_in(
    global: &Path,
    state_root: Option<&Path>,
    seat: &str,
    now: f64,
    claude_census: Option<&fleetd_seats::helperdoor::SubagentCensus>,
    stat: &dyn fleetd_seats::lifecycle::StatSource,
) -> Result<BTreeSet<String>, String> {
    fleetd_bones::clock::note_spent("in_app_helpers", || {
        living_in_app_helper_rows_read(global, state_root, seat, now, claude_census, stat)
    })
}

fn living_in_app_helper_rows_read(
    global: &Path,
    state_root: Option<&Path>,
    seat: &str,
    now: f64,
    claude_census: Option<&fleetd_seats::helperdoor::SubagentCensus>,
    stat: &dyn fleetd_seats::lifecycle::StatSource,
) -> Result<BTreeSet<String>, String> {
    let vals = crate::resident::values_arc(global);
    let memo_s = vals.get("stopguard.slots_memo_s").and_then(Value::as_f64).unwrap_or(300.0);
    let max_bytes = vals.get("planner.slots_memo_max_bytes").and_then(Value::as_u64).unwrap_or(65536).max(1);
    let memo = slots_memo_path(global, &vals, seat);
    let session = match memo_state(&memo, seat, now, memo_s, max_bytes)? {
        MemoState::Fresh(Some(session)) => session,
        MemoState::Fresh(None) => return Ok(BTreeSet::new()),
        MemoState::Stale(at) => {
            if let Some(why) = seat_process_holds_memo(global, state_root, &vals, seat, stat, false)? {
                let age = at.map(|t| format!(" ({:.0}s old, limit {memo_s:.0}s)", now - t)).unwrap_or_default();
                return Err(format!("slots memo {} is stale{age} while {seat}'s process is live ({why})", memo.display()));
            }
            return Ok(BTreeSet::new());
        }
        MemoState::Absent => {
            if let Some(why) = seat_process_holds_memo(global, state_root, &vals, seat, stat, true)? {
                return Err(format!("slots memo {} is absent while {seat}'s process is live ({why})", memo.display()));
            }
            return Ok(BTreeSet::new());
        }
        MemoState::Mismatch => {
            if let Some(why) = seat_process_holds_memo(global, state_root, &vals, seat, stat, false)? {
                return Err(format!("slots memo {} does not match v1/{seat} while {seat}'s process is live ({why})", memo.display()));
            }
            return Ok(BTreeSet::new());
        }
    };
    if let Some(rows) = devin_helper_rows(&session, seat, Some(&global.join(".state")))? {
        return Ok(rows.into_keys().collect());
    }
    let tpath = session.get("transcript_path").and_then(Value::as_str).unwrap_or("");
    if tpath.is_empty() {
        return Ok(BTreeSet::new());
    }
    let mut out = BTreeSet::new();
    if is_agy(tpath) {
        let k = Knobs::of(&vals)?;
        let (rows, why) = agy(tpath, now, &k);
        if let Some(why) = why {
            return Err(why);
        }
        let parent_path = agy_transcript_of(tpath)
            .map(PathBuf::from)
            .unwrap_or_else(|| PathBuf::from(tpath));
        let parent_dir = parent_path
            .parent()
            .and_then(Path::parent)
            .and_then(Path::parent);
        let head_cap = k.head_bytes.clamp(65_536, 131_072);
        for row in rows {
            match row.get("running").and_then(Value::as_bool) {
                Some(false) => continue,
                None | Some(true) => {
                    let cid = row.get("id").and_then(Value::as_str);
                    if let Some(cpath) = row.get("path").and_then(Value::as_str) {
                        out.extend(agy_child_rows(parent_dir, Path::new(cpath), cid, head_cap));
                    }
                }
            }
        }
        return Ok(out);
    }
    let Some(sess) = session_dir(&session) else {
        return Ok(out);
    };
    let sub_dir = sess.join("subagents");
    let stop = Knobs::of(&vals).map(|k| k.stop_settings()).unwrap_or_default();
    let bound_census = match claude_census {
        Some(_) => None,
        None => bound_claude_census(global),
    };
    let effective_census = claude_census.or(bound_census.as_ref());
    let reading = fleetd_seats::helperdoor::living_brief_with(&[sub_dir], 0.0, effective_census, &stop);
    if let Some(why) = reading.unknown() {
        return Err(why);
    }
    for h in reading.helpers {
        let caller_brief = h.brief.split(FLEET_TRAILER).next().unwrap_or(h.brief.as_str());
        for id in crate::custody::brief_task_ids(&h.what, caller_brief) {
            out.insert(id);
        }
        if let Some(lane) = h.lane.as_deref() {
            for id in crate::custody::lane_task_ids(lane) {
                out.insert(id);
            }
        }
        if let Some(base) = h.folder.as_deref().and_then(|f| Path::new(f).file_name()).and_then(|n| n.to_str()) {
            for id in crate::custody::lane_task_ids(base) {
                out.insert(id);
            }
        }
    }
    Ok(out)
}

pub type Running<'a> = dyn Fn(&Value, f64) -> Result<BTreeMap<String, Option<bool>>, String> + 'a;

/// Read the first `max` bytes of a regular file without following symlinks (unlike [`read_capped`], succeeds even
/// when the file is longer than `max`, so a long-lived child's initial brief at byte 0 is always read).
fn read_head_prefix(path: &Path, max: u64) -> io::Result<Option<Vec<u8>>> {
    let mut opts = OpenOptions::new();
    opts.read(true);
    let file = match open_no_follow(path, &mut opts, true) {
        Ok(f) => f,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(e),
    };
    if !file.metadata()?.is_file() {
        return Err(io::Error::new(io::ErrorKind::InvalidInput, "not a regular file"));
    }
    let mut out = Vec::new();
    file.take(max).read_to_end(&mut out)?;
    Ok(Some(out))
}

const AGY_CHILD_HEAD_CACHE_MAX: usize = 512;
const AGY_CHILD_PROOF_BYTES: usize = 128;

#[derive(Clone)]
struct AgyDescCached {
    stamp: fleetd_infra::filecache::FileStamp,
    desc: String,
    prompt: String,
    workspace_rows: Vec<String>,
    tick: u64,
}

#[derive(Clone)]
struct AgyTxHeadCached {
    dev: u64,
    ino: u64,
    proof: Vec<u8>,
    stamp: fleetd_infra::filecache::FileStamp,
    max_bytes: u64,
    prompt: String,
    tick: u64,
}

#[derive(Default)]
struct AgyChildCache {
    tick: u64,
    descs: HashMap<PathBuf, AgyDescCached>,
    heads: HashMap<PathBuf, AgyTxHeadCached>,
}

fn agy_child_cache() -> &'static Mutex<AgyChildCache> {
    static CACHE: std::sync::OnceLock<Mutex<AgyChildCache>> = std::sync::OnceLock::new();
    CACHE.get_or_init(|| {
        fleetd_infra::heap::register(|| {
            let r = fleetd_infra::heap::Reading::new(
                "tasks.lane_census.agy_child_head",
                "lane_census.rs:AGY_CHILD_HEAD_CACHE",
                "proof-verified AGY child descriptor and byte-0 brief cache",
            )
            .bound(AGY_CHILD_HEAD_CACHE_MAX * 2);
            Some(vec![r.read(agy_child_cache(), |r, c| r.entries(c.descs.len() + c.heads.len()))])
        });
        Mutex::new(AgyChildCache::default())
    })
}

fn read_agy_desc_cached(desc_path: &Path) -> Option<(String, String, Vec<String>)> {
    let pre = fleetd_infra::filecache::FileStamp::of_file(desc_path)?;
    if pre.settled() {
        if let Ok(mut guard) = agy_child_cache().lock() {
            if guard.descs.get(desc_path).is_some_and(|e| e.stamp == pre) {
                guard.tick = guard.tick.wrapping_add(1);
                let tick = guard.tick;
                if let Some(entry) = guard.descs.get_mut(desc_path) {
                    entry.tick = tick;
                    return Some((entry.desc.clone(), entry.prompt.clone(), entry.workspace_rows.clone()));
                }
            }
        }
    }
    let bytes = read_head_prefix(desc_path, 16 * 1024).ok()??;
    let doc = fleetd_infra::json::decode::<Value>(&bytes).ok()?;
    let mut desc = String::new();
    let mut prompt = String::new();
    let mut workspace_rows = Vec::new();
    if let Some(s) = doc.pointer("/subagentDescriptor/role").and_then(Value::as_str).map(str::trim).filter(|s| !s.is_empty()) {
        desc = s.to_owned();
    } else if let Some(obj) = doc.as_object() {
        for key in ["role", "Role", "description", "title"] {
            if let Some(s) = obj.get(key).and_then(Value::as_str).map(str::trim).filter(|s| !s.is_empty()) {
                desc = s.to_owned();
                break;
            }
        }
    }
    if let Some(obj) = doc.as_object() {
        for key in ["prompt", "Prompt"] {
            if let Some(s) = obj.get(key).and_then(Value::as_str).map(str::trim).filter(|s| !s.is_empty()) {
                prompt = s.split(FLEET_TRAILER).next().unwrap_or(s).to_owned();
                break;
            }
        }
    }
    if let Some(uris) = doc.get("workspaceUris").and_then(Value::as_array) {
        for uri in uris.iter().filter_map(Value::as_str) {
            let trimmed = uri.trim_end_matches('/');
            if let Some(base) = trimmed.rsplit('/').next().filter(|s| !s.is_empty()) {
                for id in crate::custody::lane_task_ids(base) {
                    if !workspace_rows.contains(&id) {
                        workspace_rows.push(id);
                    }
                }
            }
        }
    }
    if pre.settled() && fleetd_infra::filecache::FileStamp::of_file(desc_path) == Some(pre) {
        if let Ok(mut guard) = agy_child_cache().lock() {
            if !guard.descs.contains_key(desc_path) && guard.descs.len() >= AGY_CHILD_HEAD_CACHE_MAX {
                if let Some(oldest) = guard.descs.iter().min_by_key(|(_, e)| e.tick).map(|(k, _)| k.clone()) {
                    guard.descs.remove(&oldest);
                }
            }
            guard.tick = guard.tick.wrapping_add(1);
            let tick = guard.tick;
            guard.descs.insert(
                desc_path.to_path_buf(),
                AgyDescCached { stamp: pre, desc: desc.clone(), prompt: prompt.clone(), workspace_rows: workspace_rows.clone(), tick },
            );
        }
    }
    Some((desc, prompt, workspace_rows))
}

fn read_tx_head_cached(
    path: &Path,
    max_bytes: u64,
    parse: impl FnOnce(&[u8]) -> String,
) -> io::Result<Option<String>> {
    let mut opts = OpenOptions::new();
    opts.read(true);
    let mut file = match open_no_follow(path, &mut opts, true) {
        Ok(f) => f,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(e),
    };
    let meta = file.metadata()?;
    if !meta.is_file() {
        return Err(io::Error::new(io::ErrorKind::InvalidInput, "not a regular file"));
    }
    let stamp = fleetd_infra::filecache::FileStamp::from_meta(&meta);
    let (dev, ino, len) = (meta.dev(), meta.ino(), meta.len());

    // Fast path: verify only the first <= 128 bytes against the cached byte-0 prefix.
    // Once a non-empty brief is parsed from byte 0 of an append-only JSONL transcript, later appends
    // never alter byte 0; a truncation or rewrite changes the inode/len/prefix and invalidates immediately.
    let cached = agy_child_cache().lock().ok().and_then(|g| g.heads.get(path).cloned());
    if let Some(entry) = cached {
        let same_file = entry.dev == dev && entry.ino == ino && entry.max_bytes == max_bytes;
        let reusable = if !entry.prompt.is_empty() {
            same_file && !entry.proof.is_empty() && len >= entry.proof.len() as u64
        } else {
            same_file && stamp.settled() && entry.stamp == stamp
        };
        if reusable {
            let mut prefix = vec![0u8; entry.proof.len()];
            if file.read_exact(&mut prefix).is_ok() && prefix == entry.proof {
                if let Ok(mut guard) = agy_child_cache().lock() {
                    guard.tick = guard.tick.wrapping_add(1);
                    let tick = guard.tick;
                    if let Some(e) = guard.heads.get_mut(path) {
                        e.tick = tick;
                    }
                }
                return Ok(Some(entry.prompt));
            }
            file.seek(SeekFrom::Start(0))?;
        }
    }

    let mut bytes = Vec::new();
    file.take(max_bytes).read_to_end(&mut bytes)?;
    let proof_len = bytes.len().min(AGY_CHILD_PROOF_BYTES);
    let proof = bytes[..proof_len].to_vec();
    let prompt = parse(&bytes);
    let should_cache = !prompt.is_empty() || stamp.settled();
    if should_cache {
        if let Ok(mut guard) = agy_child_cache().lock() {
            if !guard.heads.contains_key(path) && guard.heads.len() >= AGY_CHILD_HEAD_CACHE_MAX {
                if let Some(oldest) = guard.heads.iter().min_by_key(|(_, e)| e.tick).map(|(k, _)| k.clone()) {
                    guard.heads.remove(&oldest);
                }
            }
            guard.tick = guard.tick.wrapping_add(1);
            let tick = guard.tick;
            guard.heads.insert(
                path.to_path_buf(),
                AgyTxHeadCached { dev, ino, proof, stamp, max_bytes, prompt: prompt.clone(), tick },
            );
        }
    }
    Ok(Some(prompt))
}

fn read_agy_tx_brief_cached(child_tx: &Path, max_bytes: u64) -> String {
    read_tx_head_cached(child_tx, max_bytes, |bytes| {
        let truncated = bytes.len() as u64 == max_bytes && !bytes.ends_with(b"\n");
        let head_slice = if truncated {
            bytes.iter().rposition(|&b| b == b'\n').map_or(&[][..], |nl| &bytes[..=nl])
        } else {
            bytes
        };
        for raw_line in head_slice.split(|&b| b == b'\n').take(32) {
            let trimmed = raw_line.trim_ascii();
            if trimmed.is_empty() {
                continue;
            }
            let Ok(Value::Object(obj)) = fleetd_infra::json::decode::<Value>(trimmed) else { continue };
            let kind = obj.get("type").and_then(Value::as_str).unwrap_or("");
            let source = obj.get("source").and_then(Value::as_str).unwrap_or("");
            let is_brief = kind == "USER_INPUT" || (kind == "SYSTEM_MESSAGE" && source != "SYSTEM_SDK");
            if is_brief {
                if let Some(c) = obj.get("content").and_then(Value::as_str).map(str::trim).filter(|s| !s.is_empty()) {
                    let body = c
                        .strip_prefix("[Message]")
                        .and_then(|rest| rest.split_once("content=").map(|(_, b)| b))
                        .unwrap_or(c);
                    return body.split(FLEET_TRAILER).next().unwrap_or(body).to_owned();
                }
            }
        }
        String::new()
    })
    .ok()
    .flatten()
    .unwrap_or_default()
}

fn read_claude_meta_desc_cached(meta_path: &Path) -> io::Result<String> {
    if let Some(pre) = fleetd_infra::filecache::FileStamp::of_file(meta_path).filter(fleetd_infra::filecache::FileStamp::settled) {
        if let Ok(mut guard) = agy_child_cache().lock() {
            if guard.descs.get(meta_path).is_some_and(|e| e.stamp == pre) {
                guard.tick = guard.tick.wrapping_add(1);
                let tick = guard.tick;
                if let Some(entry) = guard.descs.get_mut(meta_path) {
                    entry.tick = tick;
                    return Ok(entry.desc.clone());
                }
            }
        }
    }
    let pre = fleetd_infra::filecache::FileStamp::of_file(meta_path);
    let mut desc = String::new();
    if let Some(bytes) = read_head_prefix(meta_path, 16 * 1024)? {
        if let Ok(Value::Object(doc)) = fleetd_infra::json::decode::<Value>(&bytes) {
            if let Some(d) = doc.get("description").and_then(Value::as_str).map(str::trim) {
                desc = d.to_owned();
            }
        }
        if let Some(stamp) = pre.filter(fleetd_infra::filecache::FileStamp::settled) {
            if fleetd_infra::filecache::FileStamp::of_file(meta_path) == Some(stamp) {
                if let Ok(mut guard) = agy_child_cache().lock() {
                    if !guard.descs.contains_key(meta_path) && guard.descs.len() >= AGY_CHILD_HEAD_CACHE_MAX {
                        if let Some(oldest) = guard.descs.iter().min_by_key(|(_, e)| e.tick).map(|(k, _)| k.clone()) {
                            guard.descs.remove(&oldest);
                        }
                    }
                    guard.tick = guard.tick.wrapping_add(1);
                    let tick = guard.tick;
                    guard.descs.insert(
                        meta_path.to_path_buf(),
                        AgyDescCached { stamp, desc: desc.clone(), prompt: String::new(), workspace_rows: Vec::new(), tick },
                    );
                }
            }
        }
    }
    Ok(desc)
}

fn read_claude_subagent_brief_cached(path: &Path) -> io::Result<String> {
    Ok(read_tx_head_cached(path, 32 * 1024, |bytes| {
        let text = String::from_utf8_lossy(bytes);
        let first = text.lines().next().unwrap_or("");
        fleetd_infra::json::decode::<Value>(first.as_bytes())
            .ok()
            .filter(Value::is_object)
            .map(|rec| brief_of(&rec))
            .unwrap_or_else(|| first.to_owned())
    })?
    .unwrap_or_default())
}

/// Extract target task row IDs (`task/N`) for one Antigravity child conversation from its descriptor
/// (`<parent>/.system_generated/subagents/<cid>.json`: nested `/subagentDescriptor/role` + `workspaceUris`) and
/// its first brief line in the transcript head (`USER_INPUT` or non-`SYSTEM_SDK` `SYSTEM_MESSAGE`, stripping
/// `FLEET_TRAILER`). Uses [`crate::custody::brief_task_ids`] so descriptor roles scope the target row without
/// leaking unrelated context rows from the prompt; an unreadable, oversize, or symlinked child transcript isolates
/// its own row via the descriptor instead of failing the seat.
fn agy_child_rows(parent_dir: Option<&Path>, child_tx: &Path, cid: Option<&str>, max_bytes: u64) -> Vec<String> {
    let (mut desc, mut prompt, mut workspace_rows) = (String::new(), String::new(), Vec::new());
    if let (Some(pdir), Some(cid)) = (parent_dir, cid) {
        let desc_path = pdir.join(".system_generated/subagents").join(format!("{cid}.json"));
        if let Some((d, p, w)) = read_agy_desc_cached(&desc_path) {
            desc = d;
            prompt = p;
            workspace_rows = w;
        }
    }
    if prompt.is_empty() {
        prompt = read_agy_tx_brief_cached(child_tx, max_bytes);
    }
    let mut rows = crate::custody::brief_task_ids(&desc, &prompt);
    for id in workspace_rows {
        if !rows.contains(&id) {
            rows.push(id);
        }
    }
    let part = if prompt.is_empty() { Some(fleetd_infra::helperplaces::UNREAD_PART.to_owned()) } else { fleetd_infra::helperplaces::stated_part(&prompt) };
    rows.into_iter()
        .map(|row| fleetd_infra::helperplaces::row_take_key(&row, part.as_deref()))
        .collect()
}

/// [`running_helper_rows`] for a Devin seat, whose memo names its session and store instead of a transcript
/// (`{session_id: "devin:<name>", store, since}`). None: the session is not Devin's. A half brief read fails closed
/// (`Err`) naming the unread helpers so callers never mistake an incomplete scan for a complete set.
fn devin_helper_rows(session: &Value, seat: &str, state_dir: Option<&Path>) -> Result<Option<BTreeMap<String, String>>, String> {
    let (Some(id), Some(store)) = (
        session.get("session_id").and_then(Value::as_str).and_then(|s| s.strip_prefix("devin:")),
        session.get("store").and_then(Value::as_str),
    ) else {
        return Ok(None);
    };
    let since = session.get("since").and_then(Value::as_f64);
    let got = fleetd_seats::devinlive::briefs_of(Path::new(store), id, since, state_dir)?;
    if !got.is_complete() {
        return Err(format!(
            "devin store {store} session {id} brief read incomplete ({} read, unread: {})",
            got.briefs.len(),
            got.unread.join(", "),
        ));
    }
    let mut owners = BTreeMap::new();
    for h in got.briefs {
        let task = h.task.split(FLEET_TRAILER).next().unwrap_or(&h.task);
        let part = fleetd_infra::helperplaces::stated_part(task);
        for row in crate::custody::brief_task_ids(&h.title, task) {
            let key = fleetd_infra::helperplaces::row_take_key(&row, part.as_deref());
            owners.entry(key).or_insert_with(|| format!("in-agent helper {} of {seat}", h.agent));
        }
    }
    Ok(Some(owners))
}

pub fn running_helper_rows(
    session: Option<&Value>,
    seat: &str,
    now: f64,
    k: &Knobs,
    running: Option<&Running<'_>>,
) -> Result<BTreeMap<String, String>, String> {
    let Some(session) = session else { return Ok(BTreeMap::new()) };
    if let Some(rows) = devin_helper_rows(session, seat, None)? {
        return Ok(rows);
    }
    let path = session.get("transcript_path").and_then(Value::as_str).unwrap_or("");
    if path.is_empty() {
        return Ok(BTreeMap::new());
    }
    let mut owners = BTreeMap::new();
    if is_agy(path) {
        let normalized = agy_transcript_of(path);
        let root_path = normalized.as_deref().unwrap_or(path);
        let parent = Path::new(root_path);
        let Some(parent_dir) = parent.parent().and_then(|p| p.parent()).and_then(|p| p.parent()) else {
            return Ok(owners);
        };
        let Some(brain) = parent_dir.parent() else {
            return Ok(owners);
        };
        let verdicts = match running {
            Some(read) => Some(read(session, now)?),
            None => None,
        };
        let started = std::cell::LazyCell::new(|| agy_process(root_path).map(|(_, at, _)| at));
        let mut seen = std::collections::BTreeSet::new();
        let mut stack = vec![(parent.to_path_buf(), parent_dir.to_path_buf(), 0usize)];
        while let Some((cur_tx, cur_dir, depth)) = stack.pop() {
            let ids = agy_ids_kept(&cur_tx, k)
                .map_err(|why| format!("the agy subagent transcripts did not read ({why})"))?;
            for cid in ids {
                if !seen.insert(cid.clone()) {
                    continue;
                }
                let child = brain.join(&cid).join(".system_generated/logs/transcript.jsonl");
                let st = match std::fs::symlink_metadata(&child) {
                    Err(e) if e.kind() == io::ErrorKind::NotFound => continue,
                    Err(e) => return Err(format!("the agy subagent transcripts did not read ({e})")),
                    Ok(st) => st,
                };
                if now - mtime_of(&st) >= k.live_max_age_s {
                    continue;
                }
                if depth < 4 && brain.join(&cid).join(".system_generated/subagents").is_dir() {
                    stack.push((child.clone(), brain.join(&cid), depth + 1));
                }
                let alive = match &verdicts {
                    Some(map) => map.get(&cid).is_some_and(|v| *v != Some(false)),
                    None => agy_verdict(&cur_dir, &cid, &child, &st, *started, k) != Some(false),
                };
                if !alive {
                    continue;
                }
                let head_cap = k.head_bytes.clamp(65_536, 131_072);
                for row in agy_child_rows(Some(&cur_dir), &child, Some(&cid), head_cap) {
                    owners.entry(row).or_insert_with(|| format!("in-agent helper {cid} of {seat}"));
                }
            }
        }
        return Ok(owners);
    }
    let Some(sess) = session_dir(session) else {
        return Ok(owners);
    };
    let found = transcripts(&sess, now, k)?;
    if found.is_empty() {
        return Ok(owners);
    }
    let verdicts = match running {
        Some(read) => Some(read(session, now)?),
        None => None,
    };
    let sub_dir = sess.join("subagents");
    let stop = k.stop_settings();
    let deadline = fleetd_seats::helperdoor::budget_deadline(std::time::Instant::now(), stop.count_budget_s);
    for f in found {
        let alive = match &verdicts {
            // Named with no verdict (its tail did not read) holds the row; not named is the census's "gone".
            Some(map) => map.get(&f.id).is_some_and(|v| *v != Some(false)),
            None => {
                fleetd_seats::helperdoor::claude_helper_running_with(&sub_dir, &f.id, &f.path, &stop, Some(deadline))
                    != Some(false)
            }
        };
        if !alive {
            continue;
        }
        let meta_path = f.path.with_extension("meta.json");
        let desc = read_claude_meta_desc_cached(&meta_path).unwrap_or_default();
        let prompt = read_claude_subagent_brief_cached(&f.path).unwrap_or_default();
        let caller_prompt = prompt.split(FLEET_TRAILER).next().unwrap_or(&prompt);
        let part = if prompt.is_empty() { Some(fleetd_infra::helperplaces::UNREAD_PART.to_owned()) } else { fleetd_infra::helperplaces::stated_part(caller_prompt) };
        for row in crate::custody::brief_task_ids(&desc, caller_prompt) {
            let key = fleetd_infra::helperplaces::row_take_key(&row, part.as_deref());
            owners.entry(key).or_insert_with(|| format!("in-agent helper {} of {seat}", f.id));
        }
    }
    Ok(owners)
}

/// `(rows, why)` for one seat's session. `why` set means nothing could be read. Rows are newest spawn first.
///
/// `running` is duty 10's ONE census (`fleetd_planner::census::Census::running`, bound by the front's composition): each
/// subagent's running verdict, read from that census's cursors, so a read on every change takes only what the session
/// appended. It is asked only for a session this read walks. Its UNKNOWN is this seat's, and a lane it does not name, or
/// whose tail did not read here, is running UNKNOWN, never a guess.
pub fn seat_rows(
    session: Option<&Value>,
    seat: &str,
    now: f64,
    k: &Knobs,
    full: bool,
    running: &Running<'_>,
) -> (Vec<Value>, Option<String>) {
    let Some(session) = session else {
        return (Vec::new(), Some(no_session(seat)));
    };
    let path = session
        .get("transcript_path")
        .and_then(Value::as_str)
        .unwrap_or("");
    if is_agy(path) {
        return agy_with_running(path, now, k, Some((running, session)));
    }
    let Some(sess) = session_dir(session) else {
        return (
            Vec::new(),
            Some("no session transcript for this seat".to_owned()),
        );
    };
    let pattern = match compile_pattern(&k.worktree_pattern) {
        Ok(p) => p,
        Err(why) => return (Vec::new(), Some(why)),
    };
    let found = match transcripts(&sess, now, k) {
        Ok(found) => found,
        Err(why) => return (Vec::new(), Some(why)),
    };
    let verdicts = match running(session, now) {
        Ok(verdicts) => verdicts,
        Err(why) => return (Vec::new(), Some(why)),
    };
    if k.read_cache_bytes == 0 {
        forget_kept_under(&sess);
    }
    let mut pairs: Vec<(Arc<Agent>, Value)> = Vec::new();
    for found in found {
        let ident = Ident::of(&found.meta);
        let mtime = mtime_of(&found.meta);
        // The tail and the verdict first: a stopped lane past `k.show_s` is left out on those alone, so its
        // head and meta are never read; and a transcript unchanged since its last read is not read again (`Kept`).
        let facts = kept_facts(&found.path, ident, k);
        let running = facts.as_ref().and(verdicts.get(&found.id).copied().flatten());
        if running == Some(false) && now - mtime >= k.show_s {
            continue;
        }
        let agent = kept_agent(&found.id, &found.path, ident, k);
        let (tree, named) = resolve(&agent.paths, pattern.as_ref());
        let lane = !(tree.is_none()
            && named.is_none()
            && !k
                .lane_types
                .iter()
                .any(|t| Some(t.as_str()) == agent.kind.as_deref()));
        if !lane && running == Some(false) {
            continue;
        }
        let row = build_row(&RowIn {
            agent: &agent,
            path: &found.path,
            lane,
            tree: tree.as_deref(),
            named: named.as_deref(),
            running,
            mtime,
            now,
            facts: facts.as_deref(),
        });
        pairs.push((agent, row));
    }
    let mut rows: Vec<Value> = pairs.iter().map(|(_, row)| row.clone()).collect();
    fold_respawns(&mut rows);
    // `fold_respawns` may drop or mark rows; re-pair each surviving row with its agent by id, then judge and (on a full
    // read) grade. A row whose agent is not found keeps no placement, exactly as the light read leaves it.
    let agents: HashMap<String, &Agent> = pairs.iter().map(|(a, _)| (a.id.clone(), &**a)).collect();
    for row in &mut rows {
        judge(row, now, k);
    }
    if full {
        for row in &mut rows {
            if let Some(agent) = row.get("agent").and_then(Value::as_str).and_then(|id| agents.get(id)) {
                grade_land(row, agent, k);
            }
        }
        fill_dirty(&mut rows, k);
    }
    rows.sort_by(|a, b| {
        let sa = a.get("spawned_at").and_then(Value::as_f64).unwrap_or(0.0);
        let sb = b.get("spawned_at").and_then(Value::as_f64).unwrap_or(0.0);
        sb.partial_cmp(&sa)
            .unwrap_or(std::cmp::Ordering::Equal)
            .then_with(|| {
                let la = a.get("label").and_then(Value::as_str).unwrap_or("");
                let lb = b.get("label").and_then(Value::as_str).unwrap_or("");
                la.cmp(lb)
            })
    });
    (rows, None)
}

fn no_session(seat: &str) -> String {
    format!("no live session of {seat} is known to this resident (it has fired no hook since the resident started)")
}

fn compile_pattern(pattern: &str) -> Result<Option<fleetd_infra::regex::Regex>, String> {
    if pattern.is_empty() {
        return Ok(None);
    }
    fleetd_infra::regex::python(pattern)
        .map(Some)
        .map_err(|e| format!("lane_ledger.worktree_pattern did not compile ({e})"))
}

fn session_dir(payload: &Value) -> Option<PathBuf> {
    let path = payload
        .get("transcript_path")
        .and_then(Value::as_str)
        .filter(|p| !p.is_empty())?;
    let here = Path::new(path).parent().unwrap_or(Path::new(""));
    if here.file_name().is_some_and(|n| n == "subagents") {
        return here.parent().map(Path::to_path_buf);
    }
    if let Some(sid) = payload
        .get("session_id")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty() && *s != "." && *s != ".." && !s.contains(['/', '\\', '\0']))
    {
        return Some(here.join(sid));
    }
    path.strip_suffix(".zst").unwrap_or(path).strip_suffix(".jsonl").map(PathBuf::from)
}

/// The transcript agy writes of the conversation `path` belongs to
/// (`<brain>/<id>/.system_generated/logs/transcript.jsonl`), or None when `path` is no file of an agy
/// conversation's logs. Any `.jsonl` under that `logs` folder names it: agy's hook has named it `<id>.jsonl`
/// (1.5.30, never written), `transcript_full.jsonl` (1.6.2) and rotated `chunks/` files, and each name this did not
/// know read as a Claude session with no helpers. Lexical `.` and `..` are resolved first, so traversal cannot
/// smuggle `..` as `<id>` or shift the parent.
pub fn agy_transcript_of(path: &str) -> Option<String> {
    if path.is_empty() || path.ends_with('/') {
        return None;
    }
    let is_abs = path.starts_with('/');
    let mut parts: Vec<&str> = Vec::new();
    for seg in path.split('/') {
        match seg {
            "" | "." => {}
            ".." => {
                if parts.last().is_some_and(|p| *p != "..") {
                    parts.pop();
                } else if !is_abs {
                    parts.push("..");
                }
            }
            other => parts.push(other),
        }
    }
    let named = |word: &str| !matches!(word, "" | "." | "..") && !word.contains(['\\', '\0']);
    let at = parts.windows(2).rposition(|w| w == [".system_generated", "logs"])?;
    let id = at.checked_sub(1).map(|i| parts[i])?;
    let file = parts[at + 2..].last()?.strip_suffix(".jsonl")?;
    if !named(id) || !named(file) {
        return None;
    }
    parts.truncate(at + 2);
    parts.push("transcript.jsonl");
    let joined = parts.join("/");
    Some(if is_abs { format!("/{joined}") } else { joined })
}

/// Rewrite any other spelling of an agy conversation's transcript to
/// the written file (`.../<id>/.system_generated/logs/transcript.jsonl`); leave `transcript.jsonl`
/// and non-agy paths unchanged.
pub fn normalize_agy_transcript_path(path: &str) -> std::borrow::Cow<'_, str> {
    match agy_transcript_of(path) {
        Some(norm) if norm != path => std::borrow::Cow::Owned(norm),
        _ => std::borrow::Cow::Borrowed(path),
    }
}

fn is_agy(path: &str) -> bool {
    agy_transcript_of(path).is_some()
}

/// The process agy conversation `transcript` is open in, as (pid, epoch it started, its start ticks): the one that holds the
/// flock on `<agy home>/presence/<id>.lock`. Its helpers live inside it and end with it, and agy writes no record of that:
/// one that last wrote before this start runs nowhere. None when no process is proved to hold it.
pub fn agy_process(transcript: &str) -> Option<(i64, f64, String)> {
    use fleetd_seats::census::{started_at, ProcFs, RealProc};
    let own = agy_transcript_of(transcript)?;
    let folder = Path::new(&own).ancestors().nth(3)?;
    let lock = folder.parent()?.parent()?.join("presence").join(format!("{}.lock", folder.file_name()?.to_str()?));
    let pid = i32::try_from(fs::flock_holder(&lock)?).ok()?;
    let proc = RealProc::default();
    let ticks = proc.stat(pid).ok()??.starttime;
    Some((i64::from(pid), started_at(&proc.root, ticks)?, ticks.to_string()))
}

/// An agy helper's running verdict where no census gave one: killed, ended with the process before `started`, or its tail's.
fn agy_verdict(parent_dir: &Path, cid: &str, child: &Path, st: &std::fs::Metadata, started: Option<f64>, k: &Knobs) -> Option<bool> {
    if agy_killed(parent_dir, cid, k) || started.is_some_and(|at| mtime_of(st) < at) {
        return Some(false);
    }
    agy_is_running_kept(child, st, k)
}

const AGY_MAX_BYTES: u64 = 16 << 20;
const AGY_PROOF_BYTES: u64 = 64;
const AGY_KILL_MAX_BYTES: u64 = 16_384;

fn agy_killed_read(meta: &Path) -> Option<bool> {
    let (bytes, _) = fs::read_no_follow(meta, AGY_KILL_MAX_BYTES, false).ok()?;
    let doc: Value = fleetd_infra::json::decode(&bytes).ok()?;
    Some(doc.get("state").and_then(Value::as_str) == Some("SUBAGENT_STATE_KILLED"))
}

fn agy_killed(parent_dir: &Path, cid: &str, k: &Knobs) -> bool {
    let meta = parent_dir
        .join(".system_generated")
        .join("subagents")
        .join(format!("{cid}.json"));
    let Ok(st) = std::fs::symlink_metadata(&meta) else {
        return false;
    };
    if !st.is_file() {
        return false;
    }
    let cap = k.read_cache_bytes;
    if cap == 0 {
        return agy_killed_read(&meta).unwrap_or(false);
    }
    let ident = Ident::of(&st);
    if let Some(killed) = kept(cap, |c| c.hit_agy_flag(&meta, ident, AGY_KILL_MAX_BYTES)) {
        return killed;
    }
    let Some(killed) = agy_killed_read(&meta) else {
        return false;
    };
    kept(cap, |c| c.keep_agy_flag(&meta, ident, AGY_KILL_MAX_BYTES, killed, cap));
    killed
}

/// Cached wrapper over `agy_is_running`, keyed in `KEPT` by `(path, Ident, tail_bytes)`.
/// Non-regular files (e.g. symlinks) and unread tails fail closed (`None`) and are never cached;
/// `lane_ledger.read_cache_bytes == 0` bypasses the cache.
fn agy_is_running_kept(child_path: &Path, st: &std::fs::Metadata, k: &Knobs) -> Option<bool> {
    let cap = k.read_cache_bytes;
    if cap == 0 || !st.is_file() {
        return agy_is_running(child_path, k);
    }
    let ident = Ident::of(st);
    if let Some(running) = kept(cap, |c| c.hit_agy_flag(child_path, ident, k.tail_bytes)) {
        return Some(running);
    }
    let running = agy_is_running(child_path, k)?;
    kept(cap, |c| c.keep_agy_flag(child_path, ident, k.tail_bytes, running, cap));
    Some(running)
}

/// Progressive tail probe sizes for [`agy_is_running`] when caching is enabled (`read_cache_bytes > 0`):
/// most AGY transcript records sit well inside 4 KiB, so probing 4 KiB -> 16 KiB -> `k.tail_bytes` cuts
/// active append reads by up to 16x while returning the mathematically identical last complete JSON object.
const AGY_TAIL_STEPS: [u64; 2] = [4 * 1024, 16 * 1024];

fn agy_is_running(child_path: &Path, k: &Knobs) -> Option<bool> {
    let mut steps = [0u64; 3];
    let mut n_steps = 0usize;
    if k.read_cache_bytes > 0 {
        for &s in &AGY_TAIL_STEPS {
            if s < k.tail_bytes {
                steps[n_steps] = s;
                n_steps += 1;
            }
        }
    }
    steps[n_steps] = k.tail_bytes;
    n_steps += 1;

    let mut last: Option<Map<String, Value>> = None;
    for &step in &steps[..n_steps] {
        let (bytes, cut) = fs::read_no_follow(child_path, step, true).ok()?;
        let text = String::from_utf8_lossy(&bytes);
        let mut lines: Vec<&str> = text.split('\n').collect();
        if cut && !lines.is_empty() {
            lines.remove(0);
        }
        for line in lines.iter().rev() {
            if line.trim().is_empty() {
                continue;
            }
            if let Ok(Value::Object(obj)) = fleetd_infra::json::decode::<Value>(line.as_bytes()) {
                last = Some(obj);
                break;
            }
        }
        if last.is_some() || !cut {
            break;
        }
    }
    let Some(last) = last else {
        return Some(true);
    };
    let done = last.get("type").and_then(Value::as_str) == Some("PLANNER_RESPONSE")
        && last.get("status").and_then(Value::as_str) == Some("DONE")
        && !crate::owner::truthy(last.get("tool_calls"));
    Some(!done)
}

/// A lane row's state and its reason for an agy helper's running verdict.
fn agy_state(running: Option<bool>) -> (&'static str, Option<&'static str>) {
    match running {
        Some(true) => (WORKING, None),
        Some(false) => (ENDED, None),
        None => (UNKNOWN, Some(TAIL_UNREAD)),
    }
}

fn agy(path: &str, now: f64, k: &Knobs) -> (Vec<Value>, Option<String>) {
    agy_with_running(path, now, k, None)
}

/// Shared AGY row builder: when `running` (`duty 10`'s incremental census) is provided, its verdict map is
/// consulted first so children already judged by `running` skip redundant `agy_killed` and 64 KiB tail reads;
/// any child absent from `verdicts` falls back to `agy_killed` / `agy_is_running_kept`.
fn agy_with_running(
    path: &str,
    now: f64,
    k: &Knobs,
    running: Option<(&Running<'_>, &Value)>,
) -> (Vec<Value>, Option<String>) {
    let normalized = agy_transcript_of(path);
    let path = normalized.as_deref().unwrap_or(path);
    let parent = Path::new(path);
    let parent_dir = parent
        .parent()
        .and_then(|p| p.parent())
        .and_then(|p| p.parent());
    let brain = parent_dir.and_then(|p| p.parent());
    if k.read_cache_bytes == 0 {
        forget_kept_under(brain.unwrap_or(parent));
    }
    let ids = match agy_ids_kept(parent, k) {
        Ok(ids) => ids,
        Err(why) => {
            return (
                Vec::new(),
                Some(format!("the agy subagent transcripts did not read ({why})")),
            )
        }
    };
    let mut recent = Vec::new();
    for id in ids {
        let (Some(parent_dir), Some(brain)) = (parent_dir, brain) else { continue };
        let child = brain
            .join(&id)
            .join(".system_generated")
            .join("logs")
            .join("transcript.jsonl");
        let st = match std::fs::symlink_metadata(&child) {
            Err(e) if e.kind() == io::ErrorKind::NotFound => continue,
            Err(e) => return (Vec::new(), Some(format!("the agy subagent transcripts did not read ({e})"))),
            Ok(st) => st,
        };
        let mtime = mtime_of(&st);
        if now - mtime >= k.live_max_age_s {
            continue;
        }
        recent.push((id, parent_dir, child, st, mtime));
    }
    // The verdicts the board, the spawn door and lane-fill count by: a helper waiting on its own task still runs.
    let verdicts = match running {
        Some((read_running, session)) => match read_running(session, now) {
            Ok(v) => Some(v),
            Err(why) => return (Vec::new(), Some(why)),
        },
        None => None,
    };
    let started = std::cell::LazyCell::new(|| agy_process(path).map(|(_, at, _)| at));
    let mut out = Vec::with_capacity(recent.len());
    for (id, parent_dir, child, st, mtime) in recent {
        let verdict = verdicts
            .as_ref()
            .and_then(|map| map.get(&id).copied())
            .unwrap_or_else(|| agy_verdict(parent_dir, &id, &child, &st, *started, k));
        let spawned_at = st.ctime() as f64 + st.ctime_nsec() as f64 / 1e9;
        let age_s = (now - mtime).max(0.0) as i64;
        let (state, state_why) = agy_state(verdict);
        out.push(json!({
            "id": id,
            "agent": id,
            "label": id,
            "path": child.to_string_lossy(),
            "running": verdict,
            "spawned_at": spawned_at,
            "mtime": mtime,
            "ended_at": (verdict == Some(false)).then_some(mtime),
            "age_s": age_s,
            "age_min": mins(now - spawned_at),
            "lane": true,
            "state": state,
            "state_why": state_why,
        }));
    }
    (out, None)
}

/// The text of an agy record that IS a spawn, or None for one that only quotes an envelope: agy answers
/// `invoke_subagent` with a `GENERIC` record that opens on the envelope, below its own time stamps and its note of
/// a hook's change. A command's output or a file view that shows a transcript carries the same words further in.
pub fn agy_spawn_text(rec: &Value) -> Option<&str> {
    let content = rec.get("content").and_then(Value::as_str).filter(|_| rec.get("type").and_then(Value::as_str) == Some("GENERIC"))?;
    let own = ["Created At:", "Completed At:", "A pre-tool hook changed the arguments of this tool call"];
    let first = content.lines().find(|l| !l.trim().is_empty() && !own.iter().any(|p| l.starts_with(p)))?;
    first.starts_with("Created the following subagent:").then_some(content)
}

const AGY_SPAWN_NEEDLE: &[u8] = b"Created the following subagent:";
/// Upper bound on a single cold streaming pass of an AGY parent transcript: beyond this size,
/// seek to the trailing `AGY_MAX_BYTES` window so pathological multi-GiB files stay bounded.
const AGY_STREAM_MAX_BYTES: u64 = 512 << 20;

fn scan_agy_line(line: &[u8], ids: &mut Vec<String>) {
    if !line.windows(AGY_SPAWN_NEEDLE.len()).any(|w| w == AGY_SPAWN_NEEDLE) {
        return;
    }
    let Ok(rec) = fleetd_infra::json::decode::<Value>(line) else {
        return;
    };
    let Some(content) = agy_spawn_text(&rec) else {
        return;
    };
    for cid in conversation_ids(content) {
        if !ids.contains(&cid) {
            ids.push(cid);
        }
    }
}

/// Stream complete JSONL lines from `file` starting at `start_off`, returning the byte offset past the last
/// newline scanned (so an incomplete trailing line is re-read once finished).
fn stream_agy_ids(file: &mut std::fs::File, start_off: u64, skip_first_partial: bool, ids: &mut Vec<String>) -> io::Result<u64> {
    use io::BufRead;
    file.seek(SeekFrom::Start(start_off))?;
    let mut rdr = io::BufReader::with_capacity(64 * 1024, file);
    let mut buf = Vec::new();
    let mut pos = start_off;
    let mut cursor = start_off;
    let mut first = skip_first_partial;
    loop {
        buf.clear();
        let n = rdr.read_until(b'\n', &mut buf)?;
        if n == 0 {
            break;
        }
        let ended_nl = buf.ends_with(b"\n");
        if first {
            first = false;
            pos = pos.saturating_add(n as u64);
            if ended_nl {
                cursor = pos;
            }
            continue;
        }
        scan_agy_line(&buf, ids);
        pos = pos.saturating_add(n as u64);
        if ended_nl {
            cursor = pos;
        }
    }
    Ok(cursor)
}

fn read_proof(file: &mut std::fs::File, end: u64) -> io::Result<Vec<u8>> {
    let start = end.saturating_sub(AGY_PROOF_BYTES);
    let len = (end - start) as usize;
    let mut buf = vec![0u8; len];
    if len > 0 {
        file.seek(SeekFrom::Start(start))?;
        file.read_exact(&mut buf)?;
    }
    Ok(buf)
}

/// Read an AGY parent transcript's spawned child conversation IDs incrementally through `KEPT` (bounded by
/// `lane_ledger.read_cache_bytes`). An unchanged transcript reads 0 bytes; an appended transcript reads only the
/// bytes gained since the last whole line. Streams line-by-line so long-lived AGY transcripts (>16 MiB) are
/// scanned accurately without holding the whole file in memory or silently returning empty.
fn agy_ids_kept(path: &Path, k: &Knobs) -> io::Result<Vec<String>> {
    let mut opts = OpenOptions::new();
    opts.read(true);
    let mut file = match open_no_follow(path, &mut opts, true) {
        Ok(f) => f,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(e) => return Err(e),
    };
    let meta = file.metadata()?;
    if !meta.is_file() {
        return Err(io::Error::new(io::ErrorKind::InvalidInput, "not a regular file"));
    }
    let len = meta.len();
    let cap = k.read_cache_bytes;
    if cap == 0 {
        let mut ids = Vec::new();
        let (start, skip_first) = if len > AGY_STREAM_MAX_BYTES {
            (len.saturating_sub(AGY_MAX_BYTES), true)
        } else {
            (0, false)
        };
        let _ = stream_agy_ids(&mut file, start, skip_first, &mut ids)?;
        return Ok(ids);
    }
    let ident = Ident::of(&meta);
    let prior = kept(cap, |c| c.hit_agy(path, ident));
    if let Some(AgyHit::Exact(ids)) = prior {
        return Ok(ids);
    }
    let (start_off, skip_first, mut ids) = match prior {
        Some(AgyHit::Append { cursor, proof, ids })
            if cursor <= len
                && read_proof(&mut file, cursor).ok().as_deref() == Some(proof.as_slice()) =>
        {
            (cursor, false, ids)
        }
        _ if len > AGY_STREAM_MAX_BYTES => (len.saturating_sub(AGY_MAX_BYTES), true, Vec::new()),
        _ => (0u64, false, Vec::new()),
    };
    let cursor = stream_agy_ids(&mut file, start_off, skip_first, &mut ids)?;
    let proof = read_proof(&mut file, cursor).unwrap_or_default();
    let out = ids.clone();
    kept(cap, |c| c.keep_agy(path, ident, cursor, proof, ids, cap));
    Ok(out)
}

fn conversation_ids(content: &str) -> Vec<String> {
    let mut out = Vec::new();
    let key = "\"conversationId\"";
    let mut rest = content;
    while let Some(at) = rest.find(key) {
        rest = &rest[at + key.len()..];
        let after = rest.trim_start().trim_start_matches(':').trim_start();
        let Some(after) = after.strip_prefix('"') else {
            continue;
        };
        let end = after.find('"').unwrap_or(0);
        let id = &after[..end];
        if !id.is_empty()
            && id
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-')
        {
            out.push(id.to_owned());
        }
    }
    out
}

struct Found {
    id: String,
    path: PathBuf,
    meta: std::fs::Metadata,
}

fn transcripts(sess: &Path, now: f64, k: &Knobs) -> Result<Vec<Found>, String> {
    let base = sess.join("subagents");
    let mut flows = Vec::new();
    match std::fs::read_dir(base.join("workflows")) {
        Ok(rd) => {
            for e in rd {
                let e = e.map_err(|err| {
                    format!("the session's subagent folder did not read (workflows): {err}")
                })?;
                if e.file_type().map(|t| t.is_dir()).unwrap_or(false) {
                    flows.push(e);
                }
            }
        }
        Err(e) if e.kind() == io::ErrorKind::NotFound => {}
        Err(e) => {
            return Err(format!(
                "the session's subagent folder did not read (workflows): {e}"
            ))
        }
    }
    let mut folders = vec![(base, String::new())];
    for e in flows {
        let name = e.file_name().to_string_lossy().into_owned();
        folders.push((e.path(), format!("{name}/")));
    }
    let mut seen = BTreeMap::new();
    let mut out = Vec::new();
    for (folder, prefix) in folders {
        let rd = match std::fs::read_dir(&folder) {
            Ok(rd) => rd,
            Err(e) if e.kind() == io::ErrorKind::NotFound => continue,
            Err(e) => {
                return Err(format!(
                    "the session's subagent folder did not read ({}): {e}",
                    folder.display()
                ))
            }
        };
        let mut by_id: BTreeMap<String, (PathBuf, std::fs::Metadata, bool)> = BTreeMap::new();
        for e in rd {
            let e = e.map_err(|err| {
                format!(
                    "the session's subagent folder did not read ({}): {err}",
                    folder.display()
                )
            })?;
            let name = e.file_name().to_string_lossy().into_owned();
            let Some(stem) = fleetd_infra::transcript::stem(&name).and_then(|s| s.strip_prefix("agent-")) else {
                continue;
            };
            let packed = name.ends_with(".zst");
            let meta = match e.metadata() {
                Ok(meta) => meta,
                Err(err) if err.kind() == io::ErrorKind::NotFound => continue,
                Err(err) => {
                    return Err(format!(
                        "the session's subagent folder did not read ({}): {err}",
                        e.path().display()
                    ))
                }
            };
            if now - mtime_of(&meta) >= k.live_max_age_s {
                continue;
            }
            let id = format!("{prefix}{stem}");
            match by_id.get(&id) {
                Some((_, _, false)) if packed => continue,
                _ => {
                    by_id.insert(id, (e.path(), meta, packed));
                }
            }
        }
        for (id, (path, meta, _)) in by_id {
            let ident = if meta.ino() == 0 {
                path.to_string_lossy().into_owned()
            } else {
                format!("{}:{}", meta.dev(), meta.ino())
            };
            if seen.contains_key(&ident) {
                continue;
            }
            seen.insert(ident, ());
            out.push(Found { id, path, meta });
        }
    }
    Ok(out)
}

struct Agent {
    id: String,
    label: String,
    kind: Option<String>,
    spawned_at: Option<f64>,
    /// The paths the brief names (`candidates`), in its order: what `resolve` places the lane's worktree from. The brief
    /// itself is not kept.
    paths: Vec<String>,
    class: Option<String>,
    branch: Option<String>,
    row: Option<String>,
    cwd: Option<String>,
}

struct HeadProof {
    over_cap: bool,
    prefix_len: u64,
    proof_head: Vec<u8>,
    proof_end: Vec<u8>,
    append_stable: bool,
}

fn load(id: &str, path: &Path, head_bytes: u64) -> (Agent, bool, HeadProof) {
    let meta_path = fleetd_infra::transcript::plain_name(path).with_extension("meta.json"); // agent-x.jsonl[.zst] -> agent-x.meta.json
    let mut whole = true;
    let doc = match read_capped(&meta_path, 65536) {
        Ok(Some(b)) => fleetd_infra::json::decode::<Value>(&b).unwrap_or_else(|_| {
            whole = false;
            Value::Null
        }),
        Ok(None) => Value::Null,
        Err(e) if e.kind() == io::ErrorKind::NotFound => Value::Null,
        Err(_) => {
            whole = false;
            Value::Null
        }
    };
    let mut label = doc
        .get("description")
        .and_then(Value::as_str)
        .unwrap_or("")
        .trim()
        .to_owned();
    let kind = doc
        .get("agentType")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .map(str::to_owned);
    let packed = fleetd_infra::transcript::is_packed(path);
    let mut over_cap = false;
    let head = if packed {
        match fleetd_infra::transcript::head(path, head_bytes) {
            Ok(b) => b,
            Err(_) => {
                whole = false;
                Vec::new()
            }
        }
    } else {
        match read_capped(path, head_bytes) {
            Ok(Some(b)) => b,
            Ok(None) => {
                over_cap = true;
                Vec::new()
            }
            Err(_) => {
                whole = false;
                Vec::new()
            }
        }
    };
    let first_nl = head.iter().position(|&b| b == b'\n');
    let text = String::from_utf8_lossy(&head);
    let first = text.split('\n').next().unwrap_or("");
    let rec = fleetd_infra::json::decode::<Value>(first.as_bytes()).unwrap_or_else(|_| {
        whole &= head.is_empty();
        Value::Null
    });
    let mut spawned = rec.get("timestamp").and_then(Value::as_str).and_then(epoch);
    let first_line_ts = spawned.is_some();
    if spawned.is_none() {
        spawned = text
            .split("\"timestamp\":\"")
            .nth(1)
            .and_then(|s| s.split('"').next())
            .and_then(epoch);
    }
    let brief = if rec.is_object() {
        brief_of(&rec)
    } else {
        first.to_owned()
    };
    if label.is_empty() {
        label = brief.split_whitespace().collect::<Vec<_>>().join(" ");
        if let Some((cut, _)) = label.char_indices().nth(60) {
            label.truncate(cut);
        }
        if label.is_empty() {
            label = id.to_owned();
        }
    }
    let prefix_len = if over_cap {
        0
    } else if first_line_ts {
        first_nl.map_or(head.len(), |nl| nl + 1) as u64
    } else {
        head.len() as u64
    };
    let append_stable = !packed && whole && (over_cap || (first_nl.is_some() && first_line_ts));
    let prefix_usize = (prefix_len as usize).min(head.len());
    let head_take = prefix_usize.min(HEAD_PROOF_HEAD_BYTES);
    let proof_head = head[..head_take].to_vec();
    let proof_end = if prefix_usize > HEAD_PROOF_HEAD_BYTES {
        let start = prefix_usize.saturating_sub(HEAD_PROOF_END_BYTES);
        head[start..prefix_usize].to_vec()
    } else {
        Vec::new()
    };
    let agent = Agent {
        id: id.to_owned(),
        label,
        kind,
        spawned_at: spawned,
        class: class_of(&brief),
        branch: find_branch(&brief),
        row: find_row(&brief),
        paths: candidates(&brief),
        cwd: rec.get("cwd").and_then(Value::as_str).filter(|s| !s.is_empty()).map(str::to_owned),
    };
    (
        agent,
        whole,
        HeadProof {
            over_cap,
            prefix_len,
            proof_head,
            proof_end,
            append_stable,
        },
    )
}

impl Agent {
    /// What this agent holds, as `Kept` weighs it.
    fn weight(&self) -> usize {
        let opt = |s: &Option<String>| s.as_ref().map_or(0, String::len);
        self.id.len() + self.label.len() + opt(&self.kind) + opt(&self.class) + opt(&self.branch) + opt(&self.row)
            + opt(&self.cwd) + self.paths.iter().map(|p| p.len() + 24).sum::<usize>()
    }
}

fn resolve(
    paths: &[String],
    pattern: Option<&fleetd_infra::regex::Regex>,
) -> (Option<PathBuf>, Option<String>) {
    for path in paths {
        if let Some(root) = worktree_root(Path::new(path)) {
            return (Some(root), None);
        }
    }
    let named = paths
        .iter()
        .find(|p| pattern.is_some_and(|re| re.is_match(p)))
        .cloned();
    (None, named)
}

fn worktree_root(path: &Path) -> Option<PathBuf> {
    let mut here = path.to_path_buf();
    for _ in 0..7 {
        let dot = here.join(".git");
        match file_kind(&dot) {
            Kind::File => return Some(here),
            Kind::Dir => return None,
            Kind::None => {}
        }
        let up = here.parent().map(Path::to_path_buf);
        if up.as_ref().is_none_or(|u| u == &here) {
            return None;
        }
        here = up.unwrap();
    }
    None
}

enum Kind {
    File,
    Dir,
    None,
}

fn file_kind(path: &Path) -> Kind {
    match std::fs::symlink_metadata(path) {
        Ok(m) if m.is_file() => Kind::File,
        Ok(m) if m.is_dir() => Kind::Dir,
        _ => Kind::None,
    }
}

/// What a lane's transcript tail says: its last assistant words and when they were said. Whether the lane is running is
/// duty 10's census verdict (`seat_rows`'s `running`), never a second read of the tail here.
struct Said {
    text: Option<String>,
    at: Option<String>,
}

/// `lane_ledger.read_cache_bytes`' shipped default: room for the reads of a few thousand live lanes.
pub const READ_CACHE_BYTES: u64 = 16 << 20;
/// What one kept transcript costs beyond the strings it holds: its path key, the map slot, the Arcs.
const ENTRY_OVERHEAD: usize = 256;
const TAIL_PROOF_BYTES: usize = 64;
const HEAD_PROOF_HEAD_BYTES: usize = 128;
const HEAD_PROOF_END_BYTES: usize = 64;
const MEMO_RACY_S: f64 = 2.0;
const MEMO_CACHE_CAP: usize = 512;

fn meta_settled(m: &std::fs::Metadata) -> bool {
    let now = fleetd_infra::time::unix_now_ns().map_or(0.0, |ns| ns as f64 * 1e-9);
    let changed = (m.mtime() as f64 + m.mtime_nsec() as f64 * 1e-9)
        .max(m.ctime() as f64 + m.ctime_nsec() as f64 * 1e-9);
    now - changed >= MEMO_RACY_S
}

/// A file's identity as the census keeps a read against it: (dev, ino, len, mtime_ns, ctime_ns). A file whose identity
/// has not moved is taken to hold the bytes it held, as the task record's `proved_id` takes its ledger.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
struct Ident([i64; 5]);

impl Ident {
    fn of(m: &std::fs::Metadata) -> Ident {
        Ident::of_stamp(&fleetd_infra::filecache::FileStamp::from_meta(m))
    }

    /// The same identity read off a [`fleetd_infra::filecache::FileStamp`]: a shared tail window's stamp is the
    /// file's own, so a cached tail keeps the identity a fresh stat would give.
    fn of_stamp(s: &fleetd_infra::filecache::FileStamp) -> Ident {
        let ns = |secs: i64, n: i64| secs.saturating_mul(1_000_000_000).saturating_add(n);
        Ident([s.dev as i64, s.ino as i64, s.len as i64, ns(s.mtime, s.mtime_nsec), ns(s.ctime, s.ctime_nsec)])
    }
}

/// Tail facts kept for one transcript, with an incremental cursor + 64-byte proof and exact byte offsets of the
/// lines that produced `facts.text` and `facts.at` so appends read only the newly appended bytes while preserving
/// exact `tail_bytes` window-eviction parity.
struct Entry {
    ident: Ident,
    tail_bytes: u64,
    facts: Arc<Said>,
    cursor: u64,
    proof: Vec<u8>,
    text_off: Option<u64>,
    at_off: Option<u64>,
    weight: usize,
    used: u64,
}

impl Entry {
    fn reweigh(&mut self, path: &Path) -> usize {
        let facts = self.facts.text.as_ref().map_or(0, String::len)
            + self.facts.at.as_ref().map_or(0, String::len);
        self.weight = ENTRY_OVERHEAD + path.as_os_str().len() + facts + self.proof.len();
        self.weight
    }
}

/// Head + `meta.json` agent entry kept separately from tail facts so appending to a live subagent transcript does
/// not wipe the agent head or force re-reading `meta.json` and up to `head_bytes` on every tick.
struct AgentEntry {
    ident: Ident,
    meta: Option<Ident>,
    head_bytes: u64,
    over_cap: bool,
    prefix_len: u64,
    proof_head: Vec<u8>,
    proof_end: Vec<u8>,
    append_stable: bool,
    agent: Arc<Agent>,
    weight: usize,
    used: u64,
}

impl AgentEntry {
    fn reweigh(&mut self, path: &Path) -> usize {
        self.weight = ENTRY_OVERHEAD
            + path.as_os_str().len()
            + self.proof_head.len()
            + self.proof_end.len()
            + self.agent.weight();
        self.weight
    }
}

struct MemoCached {
    ident: Ident,
    mode: u32,
    max_bytes: u64,
    seat_lower: Option<String>,
    v_ok: bool,
    at: Option<f64>,
    subagents: Option<Value>,
    weight: usize,
    used: u64,
}

impl MemoCached {
    fn reweigh(&mut self, path: &Path) -> usize {
        let sub_len = self.subagents.as_ref().map_or(0, |v| v.to_string().len());
        self.weight = ENTRY_OVERHEAD
            + path.as_os_str().len()
            + self.seat_lower.as_ref().map_or(0, String::len)
            + sub_len;
        self.weight
    }
}

struct AgyEntry {
    ident: Ident,
    cursor: u64,
    proof: Vec<u8>,
    ids: Vec<String>,
    weight: usize,
    used: u64,
}

impl AgyEntry {
    fn reweigh(&mut self, path: &Path) -> usize {
        self.weight = ENTRY_OVERHEAD
            + path.as_os_str().len()
            + self.proof.len()
            + self.ids.iter().map(|s| s.len() + 24).sum::<usize>();
        self.weight
    }
}

enum AgyHit {
    Exact(Vec<String>),
    Append { cursor: u64, proof: Vec<u8>, ids: Vec<String> },
}

struct AgyFlagEntry {
    ident: Ident,
    bound: u64,
    flag: bool,
    weight: usize,
    used: u64,
}

impl AgyFlagEntry {
    fn reweigh(&mut self, path: &Path) -> usize {
        self.weight = ENTRY_OVERHEAD + path.as_os_str().len();
        self.weight
    }
}

#[derive(Clone, Copy)]
enum EvictKind {
    Entry,
    Agent,
    Memo,
    Agy,
    AgyFlag,
}

#[derive(Default)]
struct Kept {
    entries: HashMap<PathBuf, Entry>,
    agents: HashMap<PathBuf, AgentEntry>,
    memos: HashMap<PathBuf, MemoCached>,
    agy: HashMap<PathBuf, AgyEntry>,
    agy_flags: HashMap<PathBuf, AgyFlagEntry>,
    bytes: usize,
    clock: u64,
}

static KEPT: Mutex<Option<Kept>> = Mutex::new(None);

/// Heap census reading for the bounded lane-census transcript cache (`lane_ledger.read_cache_bytes`).
pub(crate) fn census() -> Vec<fleetd_infra::heap::Reading> {
    use fleetd_infra::heap::{peek, Reading};
    let base = Reading::new(
        "tasks.lane_census.kept",
        "lane_census.rs:KEPT",
        "lane_ledger.read_cache_bytes",
    )
    .bound_bytes(READ_CACHE_BYTES);
    match peek(&KEPT) {
        Ok(held) => match held.as_ref() {
            Some(c) => vec![base
                .entries(
                    c.entries.len()
                        + c.agents.len()
                        + c.memos.len()
                        + c.agy.len()
                        + c.agy_flags.len(),
                )
                .bytes(c.bytes as u64)],
            None => vec![base.entries(0).bytes(0)],
        },
        Err(why) => vec![base.skipped(why)],
    }
}

/// `f` over the kept reads, trimmed to `cap` bytes first, so a lowered `lane_ledger.read_cache_bytes` holds at the next
/// read, never only at the next keep. A cap of 0 never comes here: it reads around the cache (`forget_kept`).
fn kept<T>(cap: u64, f: impl FnOnce(&mut Kept) -> T) -> T {
    let mut held = KEPT.lock().unwrap_or_else(|e| e.into_inner());
    let c = held.get_or_insert_with(Kept::default);
    c.trim(cap);
    f(c)
}

fn evict_memo(path: &Path) {
    let mut held = KEPT.lock().unwrap_or_else(|e| e.into_inner());
    let Some(c) = held.as_mut() else { return };
    if let Some(old) = c.memos.remove(path) {
        c.bytes = c.bytes.saturating_sub(old.weight);
    }
}

struct MemoHit {
    seat_lower: Option<String>,
    v_ok: bool,
    at: Option<f64>,
    subagents: Option<Value>,
}

fn kept_memo_hit(path: &Path, ident: Ident, mode: u32, max_bytes: u64) -> Option<MemoHit> {
    let mut held = KEPT.lock().unwrap_or_else(|e| e.into_inner());
    let c = held.as_mut()?;
    c.clock += 1;
    let clock = c.clock;
    let e = c
        .memos
        .get_mut(path)
        .filter(|e| e.ident == ident && e.mode == mode && e.max_bytes == max_bytes)?;
    e.used = clock;
    Some(MemoHit {
        seat_lower: e.seat_lower.clone(),
        v_ok: e.v_ok,
        at: e.at,
        subagents: e.subagents.clone(),
    })
}

fn kept_memo_put(path: &Path, mut entry: MemoCached) {
    let mut held = KEPT.lock().unwrap_or_else(|e| e.into_inner());
    let c = held.get_or_insert_with(Kept::default);
    c.clock += 1;
    entry.used = c.clock;
    let after = entry.reweigh(path);
    let before = c.memos.insert(path.to_path_buf(), entry).map_or(0, |old| old.weight);
    c.bytes = c.bytes.saturating_sub(before).saturating_add(after);
    while c.memos.len() > MEMO_CACHE_CAP {
        let Some(oldest) = c.memos.iter().min_by_key(|(_, e)| e.used).map(|(p, _)| p.clone()) else {
            break;
        };
        if let Some(old) = c.memos.remove(&oldest) {
            c.bytes = c.bytes.saturating_sub(old.weight);
        }
    }
    c.trim(READ_CACHE_BYTES);
}

/// `lane_ledger.read_cache_bytes` 0, the rollback: drop any cached reads under `scope` so nothing
/// kept for this session answers again, without wiping unrelated sessions' kept reads.
fn forget_kept_under(scope: &Path) {
    let mut held = KEPT.lock().unwrap_or_else(|e| e.into_inner());
    let Some(c) = held.as_mut() else { return };
    c.entries.retain(|p, _| !p.starts_with(scope));
    c.agents.retain(|p, _| !p.starts_with(scope));
    c.memos.retain(|p, _| !p.starts_with(scope));
    c.agy.retain(|p, _| !p.starts_with(scope));
    c.agy_flags.retain(|p, _| !p.starts_with(scope));
    c.bytes = c.entries.values().map(|e| e.weight).sum::<usize>()
        + c.agents.values().map(|e| e.weight).sum::<usize>()
        + c.memos.values().map(|e| e.weight).sum::<usize>()
        + c.agy.values().map(|e| e.weight).sum::<usize>()
        + c.agy_flags.values().map(|e| e.weight).sum::<usize>();
}

struct TailAppend {
    facts: Arc<Said>,
    cursor: u64,
    proof: Vec<u8>,
    text_off: Option<u64>,
    at_off: Option<u64>,
}

enum FactsLookup {
    Exact(Arc<Said>),
    Append(TailAppend),
}

enum AgentLookup {
    Exact(Arc<Agent>),
    OverCap(Arc<Agent>),
    VerifyHead {
        prefix_len: u64,
        proof_head: Vec<u8>,
        proof_end: Vec<u8>,
        agent: Arc<Agent>,
    },
}

impl Kept {
    /// Drop the least recently used reads until what is kept weighs at most `cap` bytes.
    fn trim(&mut self, cap: u64) {
        while self.bytes as u64 > cap {
            let oldest = [
                self.entries.iter().min_by_key(|(_, e)| e.used).map(|(p, e)| (e.used, EvictKind::Entry, p.clone())),
                self.agents.iter().min_by_key(|(_, e)| e.used).map(|(p, e)| (e.used, EvictKind::Agent, p.clone())),
                self.memos.iter().min_by_key(|(_, e)| e.used).map(|(p, e)| (e.used, EvictKind::Memo, p.clone())),
                self.agy.iter().min_by_key(|(_, e)| e.used).map(|(p, e)| (e.used, EvictKind::Agy, p.clone())),
                self.agy_flags.iter().min_by_key(|(_, e)| e.used).map(|(p, e)| (e.used, EvictKind::AgyFlag, p.clone())),
            ]
            .into_iter()
            .flatten()
            .min_by_key(|(used, _, _)| *used);
            let Some((_, kind, path)) = oldest else {
                break;
            };
            let gone = match kind {
                EvictKind::Entry => self.entries.remove(&path).map(|e| e.weight),
                EvictKind::Agent => self.agents.remove(&path).map(|e| e.weight),
                EvictKind::Memo => self.memos.remove(&path).map(|e| e.weight),
                EvictKind::Agy => self.agy.remove(&path).map(|e| e.weight),
                EvictKind::AgyFlag => self.agy_flags.remove(&path).map(|e| e.weight),
            };
            if let Some(w) = gone {
                self.bytes = self.bytes.saturating_sub(w);
            }
        }
    }

    fn hit_agy_flag(&mut self, path: &Path, ident: Ident, bound: u64) -> Option<bool> {
        self.clock += 1;
        let clock = self.clock;
        let e = self.agy_flags.get_mut(path).filter(|e| e.ident == ident && e.bound == bound)?;
        e.used = clock;
        Some(e.flag)
    }

    fn keep_agy_flag(&mut self, path: &Path, ident: Ident, bound: u64, flag: bool, cap: u64) {
        self.clock += 1;
        let clock = self.clock;
        let e = self.agy_flags.entry(path.to_path_buf()).or_insert_with(|| AgyFlagEntry {
            ident,
            bound,
            flag,
            weight: 0,
            used: 0,
        });
        let before = e.weight;
        e.ident = ident;
        e.bound = bound;
        e.flag = flag;
        e.used = clock;
        let after = e.reweigh(path);
        self.bytes = self.bytes.saturating_sub(before).saturating_add(after);
        self.trim(cap);
    }

    fn hit_agy(&mut self, path: &Path, ident: Ident) -> Option<AgyHit> {
        self.clock += 1;
        let clock = self.clock;
        let e = self.agy.get_mut(path)?;
        e.used = clock;
        if e.ident == ident {
            Some(AgyHit::Exact(e.ids.clone()))
        } else if e.ident.0[0] == ident.0[0] && e.ident.0[1] == ident.0[1] {
            Some(AgyHit::Append { cursor: e.cursor, proof: e.proof.clone(), ids: e.ids.clone() })
        } else {
            None
        }
    }

    fn keep_agy(&mut self, path: &Path, ident: Ident, cursor: u64, proof: Vec<u8>, ids: Vec<String>, cap: u64) {
        self.clock += 1;
        let clock = self.clock;
        let e = self.agy.entry(path.to_path_buf()).or_insert_with(|| AgyEntry {
            ident,
            cursor: 0,
            proof: Vec::new(),
            ids: Vec::new(),
            weight: 0,
            used: 0,
        });
        let before = e.weight;
        e.ident = ident;
        e.cursor = cursor;
        e.proof = proof;
        e.ids = ids;
        e.used = clock;
        let after = e.reweigh(path);
        self.bytes = self.bytes.saturating_sub(before).saturating_add(after);
        self.trim(cap);
    }

    fn hit_facts(&mut self, path: &Path, ident: Ident, tail_bytes: u64) -> Option<FactsLookup> {
        self.clock += 1;
        let clock = self.clock;
        let e = self.entries.get_mut(path)?;
        if e.tail_bytes != tail_bytes {
            return None;
        }
        e.used = clock;
        if e.ident == ident {
            return Some(FactsLookup::Exact(Arc::clone(&e.facts)));
        }
        let new_len = ident.0[2].max(0) as u64;
        if e.cursor > 0
            && e.ident.0[0] == ident.0[0]
            && e.ident.0[1] == ident.0[1]
            && new_len > e.cursor
            && new_len.saturating_sub(e.cursor) < tail_bytes
        {
            return Some(FactsLookup::Append(TailAppend {
                facts: Arc::clone(&e.facts),
                cursor: e.cursor,
                proof: e.proof.clone(),
                text_off: e.text_off,
                at_off: e.at_off,
            }));
        }
        None
    }

    fn keep_facts(&mut self, path: &Path, tail_bytes: u64, got: TailRead, cap: u64) {
        self.clock += 1;
        let clock = self.clock;
        let mut entry = Entry {
            ident: got.ident,
            tail_bytes,
            facts: got.facts,
            cursor: got.cursor,
            proof: got.proof,
            text_off: got.text_off,
            at_off: got.at_off,
            weight: 0,
            used: clock,
        };
        let after = entry.reweigh(path);
        let before = self.entries.insert(path.to_path_buf(), entry).map_or(0, |old| old.weight);
        self.bytes = self.bytes.saturating_sub(before).saturating_add(after);
        self.trim(cap);
    }

    fn evict_facts(&mut self, path: &Path) {
        if let Some(old) = self.entries.remove(path) {
            self.bytes = self.bytes.saturating_sub(old.weight);
        }
    }

    fn hit_agent(&mut self, path: &Path, ident: Ident, meta: Option<Ident>, head_bytes: u64) -> Option<AgentLookup> {
        self.clock += 1;
        let clock = self.clock;
        let e = self.agents.get_mut(path)?;
        if e.meta != meta || e.head_bytes != head_bytes {
            return None;
        }
        e.used = clock;
        if e.ident == ident {
            return Some(AgentLookup::Exact(Arc::clone(&e.agent)));
        }
        if e.ident.0[0] != ident.0[0] || e.ident.0[1] != ident.0[1] {
            return None;
        }
        let new_len = ident.0[2].max(0) as u64;
        if e.over_cap && new_len > head_bytes {
            return Some(AgentLookup::OverCap(Arc::clone(&e.agent)));
        }
        if !e.over_cap && e.append_stable && new_len <= head_bytes && new_len >= e.prefix_len && e.prefix_len > 0 {
            return Some(AgentLookup::VerifyHead {
                prefix_len: e.prefix_len,
                proof_head: e.proof_head.clone(),
                proof_end: e.proof_end.clone(),
                agent: Arc::clone(&e.agent),
            });
        }
        None
    }

    fn refresh_agent_ident(&mut self, path: &Path, ident: Ident) {
        self.clock += 1;
        let clock = self.clock;
        if let Some(e) = self.agents.get_mut(path) {
            e.ident = ident;
            e.used = clock;
        }
    }

    fn keep_agent(&mut self, path: &Path, mut entry: AgentEntry, cap: u64) {
        self.clock += 1;
        entry.used = self.clock;
        let after = entry.reweigh(path);
        let before = self.agents.insert(path.to_path_buf(), entry).map_or(0, |old| old.weight);
        self.bytes = self.bytes.saturating_sub(before).saturating_add(after);
        self.trim(cap);
    }
}

struct TailRead {
    facts: Arc<Said>,
    ident: Ident,
    cursor: u64,
    proof: Vec<u8>,
    text_off: Option<u64>,
    at_off: Option<u64>,
}

fn verify_head_proof(path: &Path, ident: Ident, head_bytes: u64, prefix_len: u64, proof_head: &[u8], proof_end: &[u8]) -> bool {
    let mut opts = OpenOptions::new();
    opts.read(true);
    // fail-open-allow: proof verification returns false on open error, forcing a full verified re-read from byte 0
    let Ok(mut file) = open_no_follow(path, &mut opts, true) else {
        return false;
    };
    let Ok(fmeta) = file.metadata() else {
        return false;
    };
    if !fmeta.is_file() {
        return false;
    }
    let fident = Ident::of(&fmeta);
    let flen = fmeta.len();
    if fident.0[0] != ident.0[0] || fident.0[1] != ident.0[1] || flen < prefix_len || flen > head_bytes {
        return false;
    }
    let mut buf_head = vec![0u8; proof_head.len()];
    if !buf_head.is_empty() && (file.seek(SeekFrom::Start(0)).is_err() || file.read_exact(&mut buf_head).is_err()) {
        return false;
    }
    if buf_head.as_slice() != proof_head {
        return false;
    }
    if !proof_end.is_empty() {
        let end_start = prefix_len.saturating_sub(proof_end.len() as u64);
        let mut buf_end = vec![0u8; proof_end.len()];
        if file.seek(SeekFrom::Start(end_start)).is_err() || file.read_exact(&mut buf_end).is_err() {
            return false;
        }
        if buf_end.as_slice() != proof_end {
            return false;
        }
    }
    true
}

/// Incremental tail update when an active transcript grew on the same `(dev, ino)` by `< tail_bytes`:
/// verifies the 64-byte proof at `cursor` and reads only `[cursor..EOF]`. Returns `None` to signal
/// fallback to a full `tail_bytes` read (e.g. proof mismatch or prior assistant line fell out of the tail window),
/// or `Some(None)` on a hard unreadable/symlink error (fail closed).
fn tail_facts_append(path: &Path, ident: Ident, k: &Knobs, prev: &TailAppend) -> Option<Option<TailRead>> {
    let mut opts = OpenOptions::new();
    opts.read(true);
    let mut file = match open_no_follow(path, &mut opts, true) {
        Ok(f) => f,
        Err(_) => return Some(None),
    };
    let Ok(fmeta) = file.metadata() else {
        return Some(None);
    };
    if !fmeta.is_file() {
        return Some(None);
    }
    let fident = Ident::of(&fmeta);
    let fend = fmeta.len();
    if fident.0[0] != ident.0[0]
        || fident.0[1] != ident.0[1]
        || fend < prev.cursor
        || fend.saturating_sub(prev.cursor) >= k.tail_bytes
    {
        return None;
    }
    let probe_len = prev.proof.len();
    let read_start = prev.cursor.checked_sub(probe_len as u64)?;
    file.seek(SeekFrom::Start(read_start)).ok()?;
    let mut patch = Vec::new();
    let cap_read = (probe_len as u64).saturating_add(k.tail_bytes);
    if file.take(cap_read).read_to_end(&mut patch).is_err() {
        return None;
    }
    if patch.len() < probe_len || &patch[..probe_len] != prev.proof.as_slice() {
        return None;
    }
    let appended = &patch[probe_len..];
    let actual_end = prev.cursor.saturating_add(appended.len() as u64);
    if actual_end.saturating_sub(prev.cursor) >= k.tail_bytes {
        return None;
    }
    let (new_said, new_text_off, new_at_off) = tail_walk_offsets(appended, prev.cursor, false);
    let in_window = |off: u64| actual_end <= k.tail_bytes || off > actual_end.saturating_sub(k.tail_bytes);
    let (final_text, final_text_off) = if new_said.text.is_some() {
        (new_said.text, new_text_off)
    } else if prev.facts.text.is_some() {
        if prev.text_off.is_some_and(in_window) {
            (prev.facts.text.clone(), prev.text_off)
        } else {
            return None;
        }
    } else {
        (None, None)
    };
    let (final_at, final_at_off) = if new_said.at.is_some() {
        (new_said.at, new_at_off)
    } else if prev.facts.at.is_some() {
        if prev.at_off.is_some_and(in_window) {
            (prev.facts.at.clone(), prev.at_off)
        } else {
            return None;
        }
    } else {
        (None, None)
    };
    let (cursor, proof) = if appended.ends_with(b"\n") && actual_end == fend {
        let pstart = patch.len().saturating_sub(TAIL_PROOF_BYTES);
        (actual_end, patch[pstart..].to_vec())
    } else {
        (0, Vec::new())
    };
    Some(Some(TailRead {
        facts: Arc::new(Said { text: final_text, at: final_at }),
        ident: fident,
        cursor,
        proof,
        text_off: final_text_off,
        at_off: final_at_off,
    }))
}

/// The transcript's tail facts: kept when its identity has not moved, read incrementally when appended on the same
/// inode within `tail_bytes`, else full tail read (and kept when the read answered).
/// With `lane_ledger.read_cache_bytes` 0 it is read every time and nothing is kept.
fn kept_facts(path: &Path, ident: Ident, k: &Knobs) -> Option<Arc<Said>> {
    let cap = k.read_cache_bytes;
    if cap == 0 {
        return tail_facts_full(path, k).map(|r| r.facts);
    }
    match kept(cap, |c| c.hit_facts(path, ident, k.tail_bytes)) {
        Some(FactsLookup::Exact(facts)) => {
            // Guard against a symlink swapped in pointing to the same inode.
            if std::fs::symlink_metadata(path).is_ok_and(|m| m.is_file() && Ident::of(&m) == ident) {
                return Some(facts);
            }
            kept(cap, |c| c.evict_facts(path));
        }
        Some(FactsLookup::Append(prev)) => {
            if let Some(res) = tail_facts_append(path, ident, k, &prev) {
                let Some(got) = res else {
                    kept(cap, |c| c.evict_facts(path));
                    return None;
                };
                let arc = Arc::clone(&got.facts);
                kept(cap, |c| c.keep_facts(path, k.tail_bytes, got, cap));
                return Some(arc);
            }
        }
        None => {}
    }
    let Some(got) = tail_facts_full(path, k) else {
        kept(cap, |c| c.evict_facts(path));
        return None;
    };
    let arc = Arc::clone(&got.facts);
    kept(cap, |c| c.keep_facts(path, k.tail_bytes, got, cap));
    Some(arc)
}

/// The transcript's agent: kept when neither its head nor its meta.json moved (including across appends on the same
/// inode once the head is settled or above `head_bytes`), else read (and kept when every read answered).
/// With `lane_ledger.read_cache_bytes` 0 it is read every time and nothing is kept.
fn kept_agent(id: &str, path: &Path, ident: Ident, k: &Knobs) -> Arc<Agent> {
    let cap = k.read_cache_bytes;
    if cap == 0 {
        return Arc::new(load(id, path, k.head_bytes).0);
    }
    let meta = match std::fs::symlink_metadata(fleetd_infra::transcript::plain_name(path).with_extension("meta.json")) {
        Ok(m) => Some(Some(Ident::of(&m))),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Some(None),
        Err(_) => None,
    };
    if let Some(meta) = meta {
        match kept(cap, |c| c.hit_agent(path, ident, meta, k.head_bytes)) {
            Some(AgentLookup::Exact(agent)) => return agent,
            Some(AgentLookup::OverCap(agent)) => {
                if std::fs::symlink_metadata(path).is_ok_and(|m| m.is_file() && Ident::of(&m) == ident) {
                    kept(cap, |c| c.refresh_agent_ident(path, ident));
                    return agent;
                }
            }
            Some(AgentLookup::VerifyHead { prefix_len, proof_head, proof_end, agent })
                if verify_head_proof(path, ident, k.head_bytes, prefix_len, &proof_head, &proof_end) => {
                    kept(cap, |c| c.refresh_agent_ident(path, ident));
                    return agent;
                }
            _ => {}
        }
    }
    let (agent, whole, proof) = load(id, path, k.head_bytes);
    let agent = Arc::new(agent);
    if let (Some(meta), true) = (meta, whole) {
        let entry = AgentEntry {
            ident,
            meta,
            head_bytes: k.head_bytes,
            over_cap: proof.over_cap,
            prefix_len: proof.prefix_len,
            proof_head: proof.proof_head,
            proof_end: proof.proof_end,
            append_stable: proof.append_stable,
            agent: Arc::clone(&agent),
            weight: 0,
            used: 0,
        };
        kept(cap, |c| c.keep_agent(path, entry, cap));
    }
    agent
}

fn tail_facts_full(path: &Path, k: &Knobs) -> Option<TailRead> {
    if fleetd_infra::transcript::is_packed(path) {
        let meta = std::fs::symlink_metadata(path).ok()?;
        if !meta.file_type().is_file() {
            return None;
        }
        let (bytes, cut) = fleetd_infra::transcript::tail(path, k.tail_bytes).ok()?;
        let (facts, text_off, at_off) = tail_walk_offsets(&bytes, 0, cut);
        return Some(TailRead {
            facts: Arc::new(facts),
            ident: Ident::of(&meta),
            cursor: 0,
            proof: Vec::new(),
            text_off,
            at_off,
        });
    }
    // `read_cache_bytes` 0 is the census's read-everything escape hatch: it bypasses even the shared tail window, so a
    // call really does read each transcript again. Otherwise the plain tail window is shared process-wide
    // (`transcript::tail_window`): the planner census's `tail` or any `transcript::tail` reader may already hold these
    // bytes under this stamp, so a cold pass reads each file once.
    let (bytes, fend, cut, ident) = if k.read_cache_bytes == 0 {
        let (bytes, cut, meta) = fs::read_no_follow_meta(path, k.tail_bytes, true).ok()?;
        (bytes, meta.len(), cut, Ident::of(&meta))
    } else {
        let (bytes, stamp) = fleetd_infra::transcript::tail_window(path, k.tail_bytes).ok()??;
        let fend = stamp.len;
        (bytes, fend, fend > k.tail_bytes, Ident::of_stamp(&stamp))
    };
    let read_start = fend.saturating_sub(bytes.len() as u64);
    let actual_end = read_start.saturating_add(bytes.len() as u64);
    let (facts, text_off, at_off) = tail_walk_offsets(&bytes, read_start, cut);
    let (cursor, proof) = if bytes.ends_with(b"\n") && actual_end == fend {
        let pstart = bytes.len().saturating_sub(TAIL_PROOF_BYTES);
        (actual_end, bytes[pstart..].to_vec())
    } else {
        (0, Vec::new())
    };
    Some(TailRead {
        facts: Arc::new(facts),
        ident,
        cursor,
        proof,
        text_off,
        at_off,
    })
}

fn tail_walk_offsets(bytes: &[u8], base_offset: u64, cut: bool) -> (Said, Option<u64>, Option<u64>) {
    let mut said_text = None;
    let mut said_at = None;
    let mut text_off = None;
    let mut at_off = None;
    let mut pos = 0usize;
    if cut {
        match bytes.iter().position(|&b| b == b'\n') {
            Some(nl) => pos = nl + 1,
            None => return (Said { text: None, at: None }, None, None),
        }
    }
    while pos < bytes.len() {
        let start = pos;
        let end = match bytes[pos..].iter().position(|&b| b == b'\n') {
            Some(rel) => {
                pos = start + rel + 1;
                start + rel
            }
            None => {
                pos = bytes.len();
                bytes.len()
            }
        };
        let line_bytes = &bytes[start..end];
        let Ok(rec) = fleetd_infra::json::decode::<Value>(line_bytes) else {
            continue;
        };
        if rec.get("type").and_then(Value::as_str) != Some("assistant") {
            continue;
        }
        let line_off = base_offset.saturating_add(start as u64);
        if let Some(ts) = rec.get("timestamp").and_then(Value::as_str) {
            said_at = Some(ts.to_owned());
            at_off = Some(line_off);
        }
        if let Some(body) = assistant_text(&rec) {
            said_text = Some(body);
            text_off = Some(line_off);
        }
    }
    (Said { text: said_text, at: said_at }, text_off, at_off)
}

fn assistant_text(rec: &Value) -> Option<String> {
    let body = rec.get("message").and_then(|m| m.get("content"))?;
    match body {
        Value::String(s) => {
            let s = s.trim();
            (!s.is_empty()).then(|| s.to_owned())
        }
        Value::Array(items) => {
            let joined = items
                .iter()
                .filter(|b| b.get("type").and_then(Value::as_str) == Some("text"))
                .filter_map(|b| b.get("text").and_then(Value::as_str))
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .collect::<Vec<_>>()
                .join("\n");
            (!joined.is_empty()).then_some(joined)
        }
        _ => None,
    }
}

fn brief_of(rec: &Value) -> String {
    let body = rec.get("message").and_then(|m| m.get("content"));
    match body {
        Some(Value::Array(items)) => items
            .iter()
            .filter_map(|b| b.get("text").and_then(Value::as_str))
            .collect::<Vec<_>>()
            .join("\n"),
        Some(Value::String(s)) => s.clone(),
        _ => String::new(),
    }
}

/// One transcript's inputs to a light row. One value, so the builder stays under the argument ceiling.
#[derive(Copy, Clone)]
struct RowIn<'a> {
    agent: &'a Agent,
    path: &'a Path,
    lane: bool,
    tree: Option<&'a Path>,
    named: Option<&'a str>,
    running: Option<bool>,
    mtime: f64,
    now: f64,
    facts: Option<&'a Said>,
}

fn build_row(inn: &RowIn<'_>) -> Value {
    let RowIn {
        agent,
        path,
        lane,
        tree,
        named,
        running,
        mtime,
        now,
        facts,
    } = *inn;
    let mut row = Map::new();
    row.insert("agent".into(), json!(agent.id));
    row.insert(
        "row".into(),
        json!(agent.row.as_deref().and_then(normalize_id)),
    );
    row.insert("label".into(), json!(agent.label));
    row.insert("kind".into(), json!(agent.kind));
    row.insert("class".into(), json!(agent.class));
    row.insert(
        "worktree".into(),
        json!(tree
            .map(|p| p.to_string_lossy().into_owned())
            .or_else(|| named.map(str::to_owned))),
    );
    row.insert("exists".into(), json!(tree.is_some()));
    row.insert("branch".into(), Value::Null);
    row.insert("spawned_at".into(), json!(agent.spawned_at));
    row.insert(
        "age_min".into(),
        json!(agent.spawned_at.map(|at| mins(now - at))),
    );
    row.insert("running".into(), json!(running));
    row.insert(
        "ended_at".into(),
        json!(if running == Some(false) {
            Some(mtime)
        } else {
            None
        }),
    );
    row.insert("commits".into(), Value::Null);
    row.insert("made".into(), json!([]));
    row.insert("kept".into(), json!([]));
    row.insert("tip".into(), Value::Null);
    row.insert("state".into(), Value::Null);
    row.insert("state_why".into(), Value::Null);
    row.insert("placed".into(), json!(false));
    row.insert("common".into(), Value::Null);
    row.insert("git_unknown".into(), Value::Null);
    row.insert("branch_tip".into(), Value::Null);
    row.insert("branch_tip_name".into(), Value::Null);
    row.insert("landed_tip".into(), Value::Null);
    row.insert("landed_why".into(), Value::Null);
    row.insert("landed_on".into(), Value::Null);
    row.insert("ahead".into(), Value::Null);
    row.insert("clone_unbound".into(), Value::Null);
    row.insert("superseded_by".into(), Value::Null);
    row.insert("last_say".into(), Value::Null);
    row.insert("last_say_age_s".into(), Value::Null);
    row.insert("last_say_read".into(), json!(false));
    row.insert("lane".into(), json!(lane));
    row.insert("path".into(), json!(path.to_string_lossy()));
    if named.is_some() && tree.is_none() {
        row.insert("commits".into(), json!(0));
        row.insert("branch".into(), json!(agent.branch));
        if row.get("branch_tip").and_then(Value::as_str).is_none() {
            row.insert("common".into(), Value::Null);
            row.insert("git_unknown".into(), json!(true));
            row.insert("state_why".into(), json!(NAMED_UNREAD));
        }
    } else if tree.is_none() {
        row.insert("branch".into(), json!(agent.branch));
    } else if let Some(tree) = tree {
        fill_tree(&mut row, tree, agent);
    }
    if let Some(facts) = facts {
        row.insert("last_say_read".into(), json!(true));
        row.insert("last_say".into(), json!(facts.text));
        if let Some(stamp) = facts.at.as_deref().and_then(epoch) {
            row.insert("last_say_age_s".into(), json!(mins_exact(now - stamp)));
        }
    }
    Value::Object(row)
}

fn fill_tree(row: &mut Map<String, Value>, tree: &Path, agent: &Agent) {
    let Some(gitdir) = gitdir_of(tree) else {
        row.insert("exists".into(), json!(false));
        row.insert("git_unknown".into(), json!(true));
        row.insert("state_why".into(), json!(TREE_UNREAD));
        return;
    };
    let common = commondir_of(&gitdir);
    let head_log = gitdir.join("logs").join("HEAD");
    let head_log_bytes = read_capped(&head_log, 1 << 20).ok().flatten();
    if head_log_bytes.is_none() && file_meta(&head_log).is_ok_and(|m| m.len() > 1 << 20) {
        row.insert("git_unknown".into(), json!(true));
        row.insert("state_why".into(), json!(TREE_UNREAD));
        return;
    }
    let events = head_log_bytes
        .as_deref()
        .map(|b| reflog_text(&String::from_utf8_lossy(b)))
        .unwrap_or_default();
    let since = agent.spawned_at.unwrap_or(0.0);
    let (made, kept, _, _) = own_commits(&events, since);
    let head = read_text(&gitdir.join("HEAD"), 512).unwrap_or_default();
    let head = head.trim();
    let mut head_ref_tip: Option<(String, Option<String>)> = None;
    if let Some(rest) = head.strip_prefix("ref:") {
        let r = rest.trim();
        let branch = r.strip_prefix("refs/heads/").unwrap_or(r);
        let tip = ref_sha(&common, r);
        row.insert("branch".into(), json!(branch));
        row.insert("tip".into(), json!(tip));
        head_ref_tip = Some((r.to_owned(), tip));
    } else if !head.is_empty() {
        row.insert("tip".into(), json!(head));
    }
    row.insert("commits".into(), json!(made.len()));
    row.insert("made".into(), json!(made));
    row.insert("kept".into(), json!(kept));
    row.insert("common".into(), json!(common.to_string_lossy()));
    if let Some(branch) = row.get("branch").and_then(Value::as_str).map(str::to_owned) {
        let full_ref = format!("refs/heads/{branch}");
        if crate::gitfiles::refname_ok(full_ref.as_bytes()) {
            let kept_branch = own_commits(
                &reflog(&common.join("logs").join("refs").join("heads").join(&branch)),
                0.0,
            )
            .1;
            if !kept_branch.is_empty() {
                let tip = match &head_ref_tip {
                    Some((r, t)) if r == &full_ref => t.clone(),
                    _ => ref_sha(&common, &full_ref),
                };
                row.insert("branch_tip".into(), json!(tip));
                row.insert("branch_tip_name".into(), json!(branch));
            }
        }
    }
}

fn fold_respawns(rows: &mut [Value]) {
    let mut newest: BTreeMap<(String, String), (f64, String)> = BTreeMap::new();
    for row in rows.iter() {
        let common = row.get("common").and_then(Value::as_str).unwrap_or("");
        let branch = row.get("branch").and_then(Value::as_str).unwrap_or("");
        if common.is_empty() || branch.is_empty() {
            continue;
        }
        let spawned = row.get("spawned_at").and_then(Value::as_f64).unwrap_or(0.0);
        let agent = row
            .get("agent")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_owned();
        let key = (common.to_owned(), branch.to_owned());
        if newest.get(&key).is_none_or(|(at, _)| spawned > *at) {
            newest.insert(key, (spawned, agent));
        }
    }
    for row in rows.iter_mut() {
        let common = row.get("common").and_then(Value::as_str).unwrap_or("");
        let branch = row.get("branch").and_then(Value::as_str).unwrap_or("");
        let Some((_, top)) = newest.get(&(common.to_owned(), branch.to_owned())) else {
            continue;
        };
        let agent = row.get("agent").and_then(Value::as_str).unwrap_or("");
        if top != agent && row.get("running") == Some(&Value::Bool(false)) {
            row.as_object_mut()
                .map(|m| m.insert("superseded_by".into(), json!(top)));
        }
    }
}

fn judge(row: &mut Value, now: f64, k: &Knobs) {
    let Some(obj) = row.as_object_mut() else {
        return;
    };
    let running = obj.get("running").and_then(Value::as_bool);
    let running_present = obj.get("running").is_some_and(|v| !v.is_null());
    let made = obj.get("commits").and_then(Value::as_u64);
    let lane = obj.get("lane").and_then(Value::as_bool).unwrap_or(true);
    let spawned = obj.get("spawned_at").and_then(Value::as_f64);
    let common = obj.get("common").and_then(Value::as_str).is_some();
    let git_unknown = obj
        .get("git_unknown")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    if !running_present {
        obj.insert("state".into(), json!(UNKNOWN));
        if obj.get("state_why").is_none_or(Value::is_null) {
            obj.insert("state_why".into(), json!(TAIL_UNREAD));
        }
    } else if running == Some(true) {
        let late =
            lane && made == Some(0) && spawned.is_some_and(|at| now - at >= k.first_commit_s);
        obj.insert("state".into(), json!(if late { LATE } else { WORKING }));
    } else if !common && !git_unknown {
        obj.insert("state".into(), json!(ENDED));
    } else {
        obj.insert("state".into(), json!(UNKNOWN));
        if obj.get("state_why").is_none_or(Value::is_null) {
            obj.insert("state_why".into(), json!(LIGHT_UNPLACED));
        }
    }
}

fn trunk_of(git: &crate::git::Git, common: &Path) -> Option<String> {
    let refs = [
        "refs/heads/main",
        "refs/remotes/origin/main",
        "refs/heads/master",
        "refs/remotes/origin/master",
    ];
    let has_override = crate::git::has_git_bin_override();
    let has = |r: &str| {
        if !has_override
            && fleetd_infra::revlist_cache::resolve_commit_ref_no_spawn(common, r).is_some()
        {
            return true;
        }
        git.call(common, &["rev-parse", "--verify", "-q", r], crate::git::How { read: true, ..Default::default() })
            .ok()
    };
    for r in refs {
        if has(r) {
            return Some(r.into());
        }
    }
    None
}

fn is_ancestor(git: &crate::git::Git, common: &Path, tip: &str, trunk: &str) -> Option<bool> {
    let run = || {
        let ran = git.call(
            common,
            &["merge-base", "--is-ancestor", tip, trunk],
            crate::git::How { read: true, ..Default::default() },
        );
        match ran.code {
            0 => Ok(true),
            1 => Ok(false),
            _ => Err(()),
        }
    };
    if crate::git::has_git_bin_override() {
        return run().ok();
    }
    let tip_sha = fleetd_infra::revlist_cache::resolve_ref_sha_no_spawn(common, tip).unwrap_or_default();
    let trunk_sha = fleetd_infra::revlist_cache::resolve_ref_sha_no_spawn(common, trunk).unwrap_or_default();
    fleetd_infra::revlist_cache::is_ancestor(common, &tip_sha, &trunk_sha, run).ok()
}

/// How many commits `trunk` has that `tip` lacks (`rev-list --left-right --count trunk...tip`, the left number): what a
/// proved-open branch shows beside its sha. None when git cannot count it. Cached per `(common, trunk_sha, tip_sha)`.
fn behind_count(git: &crate::git::Git, common: &Path, trunk: &str, tip: &str) -> Option<u64> {
    let trunk_sha = fleetd_infra::revlist_cache::resolve_ref_sha_no_spawn(common, trunk)
        .or_else(|| {
            let r = git.call(common, &["rev-parse", "--verify", "-q", trunk], crate::git::How { read: true, ..Default::default() });
            r.ok().then_some(r.out)
        })
        .unwrap_or_default();
    let tip_sha = fleetd_infra::revlist_cache::resolve_ref_sha_no_spawn(common, tip).unwrap_or_default();
    fleetd_infra::revlist_cache::count_left_right(common, &trunk_sha, &tip_sha, || {
        let ran = git.call(common, &["rev-list", "--left-right", "--count", &format!("{trunk}...{tip}")], crate::git::How { read: true, ..Default::default() });
        if ran.code != 0 {
            return Err("git rev-list failed".to_owned());
        }
        let mut parts = ran.out.split_whitespace();
        let left = parts.next().and_then(|s| s.parse::<u64>().ok()).ok_or_else(|| "git rev-list printed no count".to_owned())?;
        let right = parts.next().and_then(|s| s.parse::<u64>().ok()).ok_or_else(|| "git rev-list printed no count".to_owned())?;
        Ok((left, right))
    })
    .ok()
    .map(|(left, _)| left)
}

fn grade_repo(row: &Map<String, Value>, agent: &Agent) -> Option<PathBuf> {
    if let Some(common) = row.get("common").and_then(Value::as_str).filter(|c| !c.is_empty()) {
        return Some(PathBuf::from(common));
    }
    let cwd = Path::new(agent.cwd.as_deref()?);
    let gitdir = gitdir_of(cwd)?;
    Some(commondir_of(&gitdir))
}

fn grade_land(row: &mut Value, agent: &Agent, k: &Knobs) {
    if row.get("running").and_then(Value::as_bool) != Some(false)
        || row.get("clone_unbound").and_then(Value::as_bool) == Some(true)
        || row.get("placed").and_then(Value::as_bool) == Some(true)
    {
        return;
    }
    let Some(obj) = row.as_object() else { return };
    let Some(common) = grade_repo(obj, agent) else { return };
    let branch = obj.get("branch").and_then(Value::as_str).map(str::to_owned);
    let git = crate::git::Git {
        timeout: crate::resident::safe_duration(k.git_timeout_s.max(1.0)),
    };
    let Some(trunk) = trunk_of(&git, &common) else {
        return; // no readable trunk in this repo: cannot grade; the row keeps its UNKNOWN.
    };
    // The branch tip: the row's own `branch_tip` (a worktree read set it), else the branch ref in the grading repo. A lane
    // that named no branch and left no tip has nothing to grade and keeps its UNKNOWN.
    let tip = obj
        .get("branch_tip")
        .and_then(Value::as_str)
        .map(str::to_owned)
        .or_else(|| branch.as_deref().and_then(|b| ref_sha(&common, &format!("refs/heads/{b}"))));
    let Some(tip) = tip else { return };
    let name = obj
        .get("branch_tip_name")
        .and_then(Value::as_str)
        .map(str::to_owned)
        .or(branch);
    let why = name
        .as_deref()
        .map_or_else(|| "branch".to_owned(), |b| format!("branch {b}"));
    let Some(obj) = row.as_object_mut() else { return };
    obj.insert("common".into(), json!(common.to_string_lossy()));
    obj.insert("placed".into(), json!(true));
    obj.insert("branch_tip".into(), json!(tip));
    match is_ancestor(&git, &common, &tip, &trunk) {
        Some(true) => {
            obj.insert("state".into(), json!(LANDED));
            obj.insert("landed_tip".into(), json!(tip));
            obj.insert("landed_why".into(), json!(why));
            obj.insert("landed_on".into(), json!(trunk));
            obj.insert("ahead".into(), json!(0));
            obj.insert("git_unknown".into(), json!(false));
            obj.insert("state_why".into(), Value::Null);
        }
        Some(false) => {
            obj.insert("state".into(), json!(ENDED));
            obj.insert("landed_tip".into(), Value::Null);
            obj.insert("landed_why".into(), Value::Null);
            obj.insert("git_unknown".into(), json!(false));
            match behind_count(&git, &common, &trunk, &tip) {
                Some(n) => {
                    obj.insert("ahead".into(), json!(n));
                    obj.insert("state_why".into(), json!(format!("{why} is not on main ({n} behind)")));
                }
                None => {
                    obj.insert("state_why".into(), json!(format!("{why} is not on main")));
                }
            }
        }
        None => {
            // The ancestry read did not answer (a timeout, a corrupt object): a failed check is never a NO. It stays
            // UNKNOWN, and the why names the failed read, so a reader knows what would settle it.
            obj.insert("git_unknown".into(), json!(true));
            obj.insert(
                "state_why".into(),
                json!(format!("{why}'s ancestry did not read: its land outcome is UNKNOWN")),
            );
        }
    }
}

fn fill_dirty(rows: &mut [Value], k: &Knobs) {
    const MAX_PER_CALL: usize = 40;
    let git = crate::git::Git {
        timeout: crate::resident::safe_duration(k.git_timeout_s.max(1.0)),
    };
    let mut budget = MAX_PER_CALL;
    for row in rows.iter_mut() {
        if budget == 0 {
            break;
        }
        let Some(obj) = row.as_object_mut() else { continue };
        if obj.get("clone_unbound").and_then(Value::as_bool) == Some(true)
            || obj.get("exists").and_then(Value::as_bool) != Some(true)
        {
            continue;
        }
        let Some(tree) = obj.get("worktree").and_then(Value::as_str).filter(|p| !p.is_empty()).map(PathBuf::from) else {
            continue;
        };
        budget -= 1;
        let ran = git.call(
            &tree,
            &["status", "--porcelain=v1", "-z", "--untracked-files=normal"],
            crate::git::How { read: true, ..Default::default() },
        );
        if !ran.ok() {
            continue;
        }
        let files: Vec<String> = ran
            .out
            .split('\0')
            .filter(|f| !f.trim().is_empty() && f.len() > 3 && f.as_bytes()[2] == b' ')
            .map(str::to_owned)
            .collect();
        obj.insert("dirty".into(), json!(files.len()));
        obj.insert("dirty_files".into(), json!(files.iter().take(8).cloned().collect::<Vec<_>>()));
    }
}

fn gitdir_of(worktree: &Path) -> Option<PathBuf> {
    let dot = worktree.join(".git");
    match file_kind(&dot) {
        Kind::Dir => Some(dot),
        Kind::File => {
            let text = read_text(&dot, 4096)?;
            let got = text.trim().strip_prefix("gitdir:")?.trim();
            let path = PathBuf::from(got);
            Some(if path.is_absolute() {
                path
            } else {
                worktree.join(path)
            })
        }
        Kind::None => None,
    }
}

fn commondir_of(gitdir: &Path) -> PathBuf {
    match read_text(&gitdir.join("commondir"), 4096) {
        Some(text) if !text.trim().is_empty() => {
            let path = PathBuf::from(text.trim());
            if path.is_absolute() {
                path
            } else {
                gitdir.join(path)
            }
        }
        _ => gitdir.to_path_buf(),
    }
}

fn ref_sha(common: &Path, reference: &str) -> Option<String> {
    if !reference.starts_with("refs/") || !crate::gitfiles::refname_ok(reference.as_bytes()) {
        return None;
    }
    if let Some(loose) = read_text(&common.join(reference), 128) {
        let loose = loose.trim();
        if loose.len() >= 40 && loose.len() <= 64 && loose.chars().all(|c| c.is_ascii_hexdigit()) {
            return Some(loose.to_owned());
        }
    }
    match fleetd_infra::revlist_cache::lookup_packed_ref_status(common, reference) {
        fleetd_infra::revlist_cache::PackedRefStatus::Resolved(sha) => Some(sha),
        _ => None,
    }
}

fn reflog(path: &Path) -> Vec<(f64, String, String, String)> {
    let Some(text) = read_text(path, 1 << 20) else {
        return Vec::new();
    };
    reflog_text(&text)
}

fn reflog_text(text: &str) -> Vec<(f64, String, String, String)> {
    let mut events = Vec::new();
    for line in text.lines() {
        let (head, msg) = line.split_once('\t').unwrap_or((line, ""));
        let parts: Vec<&str> = head.split_whitespace().collect();
        if parts.len() < 4 {
            continue;
        }
        let Ok(at) = parts[parts.len() - 2].parse::<f64>() else {
            continue;
        };
        events.push((at, parts[0].to_owned(), parts[1].to_owned(), msg.to_owned()));
    }
    events
}

fn own_commits(
    events: &[(f64, String, String, String)],
    since: f64,
) -> (Vec<String>, Vec<String>, Option<f64>, Option<f64>) {
    let mut made = Vec::new();
    let mut kept = Vec::new();
    let mut first = None;
    let mut last = None;
    for (at, _old, new, msg) in events {
        if *at < since {
            continue;
        }
        if is_commit(msg) {
            if msg.starts_with("commit (amend)") && !kept.is_empty() {
                let n = kept.len() - 1;
                kept[n] = new.clone();
            } else {
                kept.push(new.clone());
            }
            made.push(new.clone());
            first = first.or(Some(*at));
            last = Some(*at);
        } else if let Some(i) = kept.iter().position(|k| k == new) {
            kept.truncate(i + 1);
        } else {
            kept.clear();
        }
    }
    (made, kept, first, last)
}

fn is_commit(msg: &str) -> bool {
    msg.starts_with("commit")
        || msg.starts_with("cherry-pick")
        || msg.starts_with("revert")
        || msg.starts_with("rebase (pick)")
        || msg.contains("Merge made by")
}

fn read_text(path: &Path, max: u64) -> Option<String> {
    read_capped(path, max)
        .ok()
        .flatten()
        .map(|b| String::from_utf8_lossy(&b).into_owned())
}

/// The file's bytes when it is at most `max`, or None when it is longer (the caller does not guess from a prefix).
/// NotFound is an error the caller matches.
fn read_capped(path: &Path, max: u64) -> io::Result<Option<Vec<u8>>> {
    let mut opts = OpenOptions::new();
    opts.read(true);
    let file = open_no_follow(path, &mut opts, true)?;
    let meta = file.metadata()?;
    if !meta.is_file() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "not a regular file",
        ));
    }
    if meta.len() > max {
        return Ok(None);
    }
    let mut out = Vec::new();
    file.take(max).read_to_end(&mut out)?;
    Ok(Some(out))
}

fn file_meta(path: &Path) -> io::Result<std::fs::Metadata> {
    let mut opts = OpenOptions::new();
    opts.read(true);
    let file = open_no_follow(path, &mut opts, true)?;
    file.metadata()
}

fn mtime_of(meta: &std::fs::Metadata) -> f64 {
    meta.mtime() as f64 + meta.mtime_nsec() as f64 / 1e9
}

fn mins(seconds: f64) -> i64 {
    (seconds / 60.0).floor().max(0.0) as i64
}

fn mins_exact(seconds: f64) -> i64 {
    seconds.floor().max(0.0) as i64
}

fn epoch(ts: &str) -> Option<f64> {
    fleetd_infra::time::strptime_head_epoch(ts).map(|s| s as f64)
}

/// The brief's own CLASS: line, wherever it stands.
fn class_of(text: &str) -> Option<String> {
    for line in text.split('\n') {
        let rest = line.trim_start_matches([' ', '\t']);
        if rest.len() < 6 || !rest.is_char_boundary(6) || !rest[..6].eq_ignore_ascii_case("class:") {
            continue;
        }
        let rest = rest[6..].trim_start_matches([' ', '\t']);
        let rest = rest.strip_prefix('\u{60}').unwrap_or(rest);
        let word: String = rest.chars().take_while(|c| c.is_ascii_alphanumeric() || *c == '-').collect();
        if word.len() >= 3 && word.starts_with(|c: char| c.is_ascii_alphanumeric()) {
            return Some(word.trim_end_matches('-').to_owned());
        }
    }
    None
}

fn find_branch(text: &str) -> Option<String> {
    let b = text.as_bytes();
    let mut i = 0;
    while i + 6 < b.len() {
        if b[i..].starts_with(b"lane/")
            && (i == 0 || !prev_word(b[i - 1]))
            && b[i + 5].is_ascii_alphanumeric()
        {
            let mut j = i + 6;
            while j < b.len()
                && (b[j].is_ascii_alphanumeric() || matches!(b[j], b'.' | b'_' | b'-'))
            {
                j += 1;
            }
            return Some(String::from_utf8_lossy(&b[i..j]).into_owned());
        }
        i += 1;
    }
    None
}

fn find_row(text: &str) -> Option<String> {
    let b = text.as_bytes();
    let mut i = 0;
    while i + 8 < b.len() {
        if b[i..].starts_with(b"task/") && (i == 0 || !prev_word(b[i - 1])) {
            let mut j = i + 5;
            while j < b.len() && b[j].is_ascii_digit() {
                j += 1;
            }
            if j - (i + 5) >= 3 {
                return Some(String::from_utf8_lossy(&b[i + 5..j]).into_owned());
            }
        }
        i += 1;
    }
    None
}

fn prev_word(c: u8) -> bool {
    c.is_ascii_alphanumeric() || matches!(c, b'_' | b'/' | b'.' | b'-')
}

fn candidates(text: &str) -> Vec<String> {
    let b = text.as_bytes();
    let mut out = Vec::new();
    let mut i = 0;
    while i < b.len() && out.len() < 24 {
        if b[i] == b'/' && (i == 0 || !path_prev(b[i - 1])) {
            let mut j = i + 1;
            while j < b.len() && path_char(b[j]) {
                j += 1;
            }
            while j > i && matches!(b[j - 1], b'.' | b',' | b':' | b';' | b')') {
                j -= 1;
            }
            let path = String::from_utf8_lossy(&b[i..j]);
            if path.matches('/').count() >= 2 && !out.iter().any(|p| p == &path) {
                out.push(path.into_owned());
            }
            i = j;
        } else {
            i += 1;
        }
    }
    out
}

fn path_prev(c: u8) -> bool {
    c.is_ascii_alphanumeric() || matches!(c, b'_' | b'.' | b'~' | b'$' | b'/' | b'-')
}

fn path_char(c: u8) -> bool {
    c.is_ascii_alphanumeric() || matches!(c, b'_' | b'.' | b'@' | b'+' | b'-' | b'/')
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Local running-verdict fixture for unit-testing `seat_rows` without a dev-dependency on `fleetd-planner`
    /// (the real `Census::running` + `seat_rows` cross-crate integration tests live in `fleetd-planner/tests/lane_census.rs`).
    fn running_verdicts(verdicts: &[(&str, Option<bool>)]) -> impl Fn(&Value, f64) -> Result<BTreeMap<String, Option<bool>>, String> {
        let map: BTreeMap<String, Option<bool>> = verdicts.iter().map(|(k, v)| ((*k).to_owned(), *v)).collect();
        move |_payload: &Value, _now: f64| Ok(map.clone())
    }

    #[test]
    fn epoch_reads_the_oracle_clock() {
        assert_eq!(epoch("2023-11-14T22:13:20.000Z"), Some(1_700_000_000.0));
    }

    #[test]
    fn a_seat_with_no_session_names_that() {
        let k = Knobs::of(&Map::new()).unwrap();
        let (rows, why) = seat_rows(None, "lead", 1_700_000_000.0, &k, false, &running_verdicts(&[]));
        assert!(rows.is_empty());
        assert_eq!(
            why.as_deref(),
            Some(
                "no live session of lead is known to this resident (it has fired no hook since the resident started)"
            )
        );
    }

    #[test]
    fn light_read_projects_seat_rows() {
        const NOW: i64 = 1_700_000_000;
        let dir = std::env::temp_dir().join(format!("census-tooth-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let proj = dir.join("proj");
        let sess = proj.join("sess");
        std::fs::create_dir_all(sess.join("subagents")).unwrap();
        let repo = dir.join("repo");
        let wt = dir.join("repo-wt").join("census-git");
        std::fs::create_dir_all(&repo).unwrap();
        git(&repo, &["init", "-q", "-b", "main"], None);
        std::fs::write(repo.join("README"), "seed\n").unwrap();
        git(&repo, &["add", "README"], None);
        git(&repo, &["commit", "-q", "-m", "seed"], Some(NOW - 7200));
        git(
            &repo,
            &[
                "worktree",
                "add",
                "-q",
                "-b",
                "lane/census-git",
                &wt.to_string_lossy(),
            ],
            None,
        );
        std::fs::write(wt.join("lane.txt"), "lane\n").unwrap();
        git(&wt, &["add", "lane.txt"], None);
        git(&wt, &["commit", "-q", "-m", "lane"], Some(NOW - 1000));

        let write = |id: &str,
                     kind: &str,
                     label: &str,
                     brief: &str,
                     spawned: i64,
                     mtime: i64,
                     stop: &str,
                     text: &str,
                     finished: bool| {
            let path = sess.join("subagents").join(format!("agent-{id}.jsonl"));
            let mut meta = serde_json::json!({"description": label, "agentType": kind});
            if finished {
                meta["finished"] = json!(true);
            }
            let meta_path = path.with_extension("meta.json");
            std::fs::write(&meta_path, serde_json::to_vec(&meta).unwrap()).unwrap();
            let user = json!({"type": "user", "timestamp": stamp(spawned), "message": {"role": "user", "content": brief}});
            let assistant = if stop == "end_turn" {
                json!({"type": "assistant", "timestamp": stamp(mtime), "message": {"role": "assistant", "content": [{"type": "text", "text": text}], "stop_reason": "end_turn"}})
            } else {
                json!({"type": "assistant", "timestamp": stamp(mtime), "message": {"role": "assistant", "content": [{"type": "tool_use", "id": "t", "name": "x", "input": {}}], "stop_reason": "tool_use"}})
            };
            std::fs::write(&path, format!("{user}\n{assistant}\n")).unwrap();
            touch(&path, mtime as u64);
            touch(
                &meta_path,
                if finished {
                    mtime as u64
                } else {
                    spawned as u64
                },
            );
        };
        write(
            "young",
            "builder",
            "young lane",
            "CLASS: cure\nWork task/22345 on lane/census-young\n",
            NOW - 600,
            NOW - 30,
            "tool_use",
            "",
            false,
        );
        write(
            "named",
            "builder",
            "named missing",
            "Build in /no/such-wt/census-named\n",
            NOW - 45 * 60,
            NOW - 60,
            "tool_use",
            "",
            false,
        );
        write(
            "ended",
            "builder",
            "ended lane",
            "CLASS: fix\nClose task/999\n",
            NOW - 50 * 60,
            NOW - 10 * 60,
            "end_turn",
            "done",
            false,
        );
        write(
            "old",
            "builder",
            "old lane",
            "old work\n",
            NOW - 300 * 60,
            NOW - 200 * 60,
            "end_turn",
            "done",
            false,
        );
        write(
            "young2",
            "builder",
            "young lane 2",
            "KIND: cure\nCLASS: slow-start\nWork task/22345\n",
            NOW - 600,
            NOW - 30,
            "tool_use",
            "",
            false,
        );
        write(
            "reader",
            "reader",
            "live reader",
            "read the diff\n",
            NOW - 300,
            NOW - 20,
            "tool_use",
            "",
            false,
        );
        write(
            "readone",
            "reader",
            "finished reader",
            "read once\n",
            NOW - 4000,
            NOW - 30 * 60,
            "end_turn",
            "done",
            false,
        );
        write(
            "stopped",
            "builder",
            "stopped by parent",
            "keep going\n",
            NOW - 800,
            NOW - 100,
            "tool_use",
            "",
            false,
        );
        write(
            "meta",
            "fixer",
            "meta finished",
            "fix it\n",
            NOW - 500,
            NOW - 40,
            "tool_use",
            "",
            true,
        );
        write(
            "git",
            "builder",
            "git lane",
            &format!("Work ONLY in {}\n", wt.display()),
            NOW - 4000,
            NOW - 50,
            "tool_use",
            "",
            false,
        );
        let note = "<task-notification>\n<task-id>stopped</task-id>\n<status>completed</status>\n</task-notification>".to_string();
        std::fs::write(
            parent_path(&proj),
            format!(
                "{}\n{}\n",
                json!({"type": "user", "timestamp": stamp(NOW - 7200), "message": {"content": "go"}}),
                json!({"type": "user", "timestamp": stamp(NOW - 90), "message": {"content": note}})
            ),
        )
        .unwrap();

        let k = Knobs::of(&Map::new()).unwrap();
        let now = NOW as f64;
        let empty = running_verdicts(&[]);
        let (rows, why) = seat_rows(None, "missing", now, &k, false, &empty);
        assert!(rows.is_empty());
        assert_eq!(
            why.as_deref(),
            Some("no live session of missing is known to this resident (it has fired no hook since the resident started)")
        );
        let bare = json!({"transcript_path": ""});
        let (rows, why) = seat_rows(Some(&bare), "bare", now, &k, false, &empty);
        assert!(rows.is_empty() && why.as_deref() == Some("no session transcript for this seat"));
        let agy = json!({"transcript_path": dir.join("brain/conv/.system_generated/logs/transcript.jsonl").to_string_lossy(), "session_id": "conv"});
        let agy_missing = |_: &Value, _: f64| Err::<BTreeMap<String, Option<bool>>, _>("agy conversation transcript did not read".to_owned());
        let (rows, why) = seat_rows(Some(&agy), "agy", now, &k, false, &agy_missing);
        assert!(rows.is_empty() && why.is_some_and(|w| w.contains("agy conversation transcript")), "a missing one is UNKNOWN, not no lanes");

        let lead =
            json!({"session_id": "sess", "transcript_path": parent_path(&proj).to_string_lossy()});
        let verdicts = running_verdicts(&[
            ("young", Some(true)),
            ("named", Some(true)),
            ("ended", Some(false)),
            ("old", Some(false)),
            ("reader", Some(true)),
            ("readone", Some(false)),
            ("stopped", Some(false)),
            ("meta", Some(false)),
            ("git", Some(true)),
            ("young2", Some(true)),
        ]);
        let (rows, why) = seat_rows(Some(&lead), "lead", now, &k, false, &verdicts);
        assert!(why.is_none(), "{why:?}");
        let ids: Vec<&str> = rows.iter().filter_map(|r| r["agent"].as_str()).collect();
        assert_eq!(
            ids,
            ["reader", "meta", "young", "young2", "stopped", "named", "ended", "git"]
        );
        let got = |id: &str| rows.iter().find(|r| r["agent"] == id).unwrap();
        let check = |id: &str,
                     state: &str,
                     running: bool,
                     commits: Option<u64>,
                     row: Option<&str>,
                     class: Option<&str>,
                     branch: Option<&str>,
                     lane: bool,
                     age: i64,
                     say: Option<&str>,
                     say_age: i64,
                     ended: Option<f64>| {
            let r = got(id);
            assert_eq!(r["state"], state, "{id}");
            assert_eq!(r["running"], running, "{id}");
            assert_eq!(
                r["commits"].as_u64(),
                commits,
                "{id} commits {}",
                r["commits"]
            );
            assert_eq!(r["row"], json!(row), "{id}");
            assert_eq!(r["class"], json!(class), "{id}");
            assert_eq!(r["branch"], json!(branch), "{id}");
            assert_eq!(r["lane"], lane, "{id}");
            assert_eq!(r["age_min"], age, "{id}");
            assert_eq!(r["last_say"], json!(say), "{id}");
            assert_eq!(r["last_say_read"], true, "{id}");
            assert_eq!(r["last_say_age_s"], say_age, "{id}");
            assert_eq!(r["placed"], false, "{id}");
            match ended {
                Some(at) => assert_eq!(r["ended_at"], at, "{id}"),
                None => assert!(r["ended_at"].is_null(), "{id}"),
            }
        };
        check(
            "reader", "working", true, None, None, None, None, false, 5, None, 20, None,
        );
        check(
            "meta",
            "ended without landing",
            false,
            None,
            None,
            None,
            None,
            true,
            8,
            None,
            40,
            Some(1_699_999_960.0),
        );
        check(
            "young",
            "working",
            true,
            None,
            Some("task/22345"),
            Some("cure"),
            Some("lane/census-young"),
            true,
            10,
            None,
            30,
            None,
        );
        check(
            "young2",
            "working",
            true,
            None,
            Some("task/22345"),
            Some("slow-start"),
            None,
            true,
            10,
            None,
            30,
            None,
        );
        check(
            "stopped",
            "ended without landing",
            false,
            None,
            None,
            None,
            None,
            true,
            13,
            None,
            100,
            Some(1_699_999_900.0),
        );
        check(
            "named",
            "no commit past the deadline",
            true,
            Some(0),
            None,
            None,
            None,
            true,
            45,
            None,
            60,
            None,
        );
        assert_eq!(got("named")["worktree"], "/no/such-wt/census-named");
        assert_eq!(got("named")["git_unknown"], true);
        assert_eq!(got("named")["state_why"], NAMED_UNREAD);
        check(
            "ended",
            "ended without landing",
            false,
            None,
            Some("task/999"),
            Some("fix"),
            None,
            true,
            50,
            Some("done"),
            600,
            Some(1_699_999_400.0),
        );
        let git = got("git");
        assert_eq!(git["state"], "working");
        assert_eq!(git["commits"], 1);
        assert_eq!(git["branch"], "lane/census-git");
        assert_eq!(git["branch_tip_name"], "lane/census-git");
        assert_eq!(git["exists"], true);
        assert_eq!(git["lane"], true);
        assert_eq!(git["running"], true);
        assert_eq!(git["age_min"], 66);
        assert_eq!(git["made"].as_array().map(Vec::len), Some(1));
        assert_eq!(git["kept"].as_array().map(Vec::len), Some(1));
        assert_eq!(git["tip"], git["made"][0]);
        assert_eq!(git["branch_tip"], git["tip"]);
        assert!(git["common"].is_string());
        assert!(git["git_unknown"].is_null());
        let _ = std::fs::remove_dir_all(&dir);
    }

    fn parent_path(proj: &Path) -> PathBuf {
        proj.join("sess.jsonl")
    }

    fn stamp(at: i64) -> String {
        let whole = fleetd_infra::time::UtcTimestamp::from_unix_parts(at, 0).unwrap().format_utc_seconds();
        let text = format!("{}.000Z", &whole[..19]);
        assert_eq!(epoch(&text), Some(at as f64), "{text}");
        text
    }

    fn touch(path: &Path, secs: u64) {
        let f = std::fs::OpenOptions::new().write(true).open(path).unwrap();
        let times = std::fs::FileTimes::new()
            .set_accessed(std::time::UNIX_EPOCH + std::time::Duration::from_secs(secs))
            .set_modified(std::time::UNIX_EPOCH + std::time::Duration::from_secs(secs));
        f.set_times(times).unwrap();
    }

    fn git(cwd: &Path, args: &[&str], at: Option<i64>) {
        let mut cmd = std::process::Command::new("git");
        cmd.args(args)
            .current_dir(cwd)
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("GIT_AUTHOR_NAME", "t")
            .env("GIT_AUTHOR_EMAIL", "t@example.invalid")
            .env("GIT_COMMITTER_NAME", "t")
            .env("GIT_COMMITTER_EMAIL", "t@example.invalid");
        if let Some(at) = at {
            let stamp = format!("@{at} +0000");
            cmd.env("GIT_AUTHOR_DATE", &stamp)
                .env("GIT_COMMITTER_DATE", &stamp);
        }
        let out = cmd.output().unwrap();
        assert!(
            out.status.success(),
            "{} {}",
            String::from_utf8_lossy(&out.stderr),
            args.join(" ")
        );
    }

    /// The three arms, exactly the row's falsifier:
    ///   (a) worktree gone + branch tip an ancestor of main  -> LANDED, naming that tip (`landed_tip`/`landed_why`);
    ///   (b) worktree gone + branch tip NOT an ancestor       -> ENDED (a proved negative), the branch graded, tip named;
    ///   (c) no worktree AND no readable repo (no cwd)        -> UNKNOWN naming what did not read (narrowed, never deleted).
    #[test]
    fn a_lane_with_no_worktree_grades_its_branch_before_answering_unknown() {
        const NOW: i64 = 1_700_000_000;
        let dir = std::env::temp_dir().join(format!("census-land-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let proj = dir.join("proj");
        let sess = proj.join("sess");
        std::fs::create_dir_all(sess.join("subagents")).unwrap();
        let repo = dir.join("repo");
        std::fs::create_dir_all(&repo).unwrap();
        git(&repo, &["init", "-q", "-b", "main"], None);
        std::fs::write(repo.join("README"), "seed\n").unwrap();
        git(&repo, &["add", "README"], None);
        git(&repo, &["commit", "-q", "-m", "seed"], Some(NOW - 7200));
        git(&repo, &["checkout", "-q", "-b", "lane/landed"], None);
        std::fs::write(repo.join("landed"), "landed\n").unwrap();
        git(&repo, &["add", "landed"], None);
        git(&repo, &["commit", "-q", "-m", "landed work"], Some(NOW - 1800));
        let landed_tip = String::from_utf8_lossy(
            &std::process::Command::new("git").arg("-C").arg(&repo).args(["rev-parse", "HEAD"]).output().unwrap().stdout,
        )
        .trim()
        .to_owned();
        git(&repo, &["checkout", "-q", "main"], None);
        git(&repo, &["merge", "-q", "--ff-only", "lane/landed"], None);
        git(&repo, &["checkout", "-q", "-b", "lane/open"], None);
        std::fs::write(repo.join("open"), "open\n").unwrap();
        git(&repo, &["add", "open"], None);
        git(&repo, &["commit", "-q", "-m", "open work"], Some(NOW - 1200));
        git(&repo, &["checkout", "-q", "main"], None);
        std::fs::write(repo.join("after"), "after\n").unwrap();
        git(&repo, &["add", "after"], None);
        git(&repo, &["commit", "-q", "-m", "after"], Some(NOW - 900));

        // Three lanes: each a `lane/…` brief naming a worktree that does NOT exist (so `exists` is false), each with a
        // transcript whose first record carries `cwd` = the repo (the recovery handle) — except the third, which has none.
        let write = |id: &str, branch: &str, cwd: Option<&Path>| {
            let path = sess.join("subagents").join(format!("agent-{id}.jsonl"));
            std::fs::write(path.with_extension("meta.json"), serde_json::to_vec(&json!({"description": id, "agentType": "builder", "finished": true})).unwrap()).unwrap();
            let mut user = json!({"type": "user", "timestamp": stamp(NOW - 3600),
                                  "message": {"role": "user", "content": format!("Work on {branch} in {}\n", dir.join("gone-wt").join(id).display())}});
            if let Some(c) = cwd {
                user["cwd"] = json!(c.to_string_lossy());
            }
            let assistant = json!({"type": "assistant", "timestamp": stamp(NOW - 600),
                                   "message": {"role": "assistant", "content": [{"type": "text", "text": "done"}], "stop_reason": "end_turn"}});
            let p = sess.join("subagents").join(format!("agent-{id}.jsonl"));
            std::fs::write(&p, format!("{user}\n{assistant}\n")).unwrap();
            touch(&p, (NOW - 600) as u64);
            touch(&p.with_extension("meta.json"), (NOW - 600) as u64);
        };
        write("landed", "lane/landed", Some(&repo));
        write("open", "lane/open", Some(&repo));
        write("nowhere", "lane/nowhere", None);

        let lead = json!({"session_id": "sess", "transcript_path": parent_path(&proj).to_string_lossy()});
        std::fs::write(parent_path(&proj), format!("{}\n", json!({"type": "user", "timestamp": stamp(NOW - 7200), "message": {"content": "go"}}))).unwrap();
        let k = Knobs::of(&Map::new()).unwrap();
        let verdicts = running_verdicts(&[
            ("landed", Some(false)),
            ("open", Some(false)),
            ("nowhere", Some(false)),
        ]);
        let (rows, why) = seat_rows(Some(&lead), "lead", NOW as f64, &k, true, &verdicts);
        assert!(why.is_none(), "{why:?}");
        let got = |id: &str| rows.iter().find(|r| r["agent"] == id).unwrap_or_else(|| panic!("no row {id}: {rows:?}"));

        // (a) LANDED from the branch, naming the tip: its worktree is gone, but the branch tip is an ancestor of main.
        let landed = got("landed");
        assert_eq!(landed["exists"], false, "the worktree is gone: {landed}");
        assert_eq!(landed["state"], LANDED, "a branch on main is landed, not UNKNOWN: {landed}");
        assert_eq!(landed["landed_tip"], json!(landed_tip), "the landed tip is named: {landed}");
        assert!(landed["landed_why"].as_str().unwrap_or("").contains("lane/landed"), "why names the branch: {landed}");

        // (b) a proved NON-ancestor branch reads ENDED (a definite negative), not UNKNOWN, and its tip sha and
        // behind-count are graded — the falsifier's "branch not an ancestor -> open, with sha and behind-count".
        let open = got("open");
        assert_eq!(open["exists"], false, "the worktree is gone: {open}");
        assert_eq!(open["state"], ENDED, "a proved non-landing is ended, never UNKNOWN: {open}");
        assert!(open.get("landed_tip").is_none_or(Value::is_null), "an open branch has no landed tip: {open}");
        let open_tip = String::from_utf8_lossy(
            &std::process::Command::new("git").arg("-C").arg(&repo).args(["rev-parse", "lane/open"]).output().unwrap().stdout,
        )
        .trim()
        .to_owned();
        assert_eq!(open["branch_tip"], json!(open_tip), "the open answer names the tip sha it graded: {open}");
        assert_eq!(open["ahead"], json!(1), "the open answer names the behind-count: {open}");
        assert!(open["state_why"].as_str().is_some_and(|w| w.contains("not on main") && w.contains("behind")), "the open why names the behind-count: {open}");

        // (c) no worktree and no cwd: nothing can place it, so UNKNOWN stays — naming what did not read.
        let nowhere = got("nowhere");
        assert_eq!(nowhere["exists"], false, "the worktree is gone: {nowhere}");
        assert_eq!(nowhere["state"], UNKNOWN, "with no branch and no repo the outcome stays UNKNOWN: {nowhere}");
        assert!(nowhere["state_why"].as_str().is_some_and(|w| w.contains("UNKNOWN")), "the why names the UNKNOWN: {nowhere}");
    }

    #[test]
    fn session_from_memo_uses_python_equality_for_version() {
        let dir = std::env::temp_dir().join(format!("lane-census-memo-v1-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("memo.json");
        for v in [json!(1), json!(1.0), json!(true)] {
            let doc = json!({"v": v, "seat": "Lead", "at": 95.0, "subagents": {"transcript_path": "/t"}});
            std::fs::write(&path, doc.to_string()).unwrap();
            let got = session_from_memo(&path, "lead", 100.0, 300.0, 65_536).unwrap();
            assert!(got.is_some(), "v {v} must be accepted");
        }
        for v in [json!("1"), json!(false), json!(2)] {
            let doc = json!({"v": v, "seat": "Lead", "at": 95.0, "subagents": {"transcript_path": "/t"}});
            std::fs::write(&path, doc.to_string()).unwrap();
            let got = session_from_memo(&path, "lead", 100.0, 300.0, 65_536).unwrap();
            assert!(got.is_none(), "v {v} must be rejected");
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn load_agent_label_utf8_crossing_byte_60_does_not_panic() {
        let dir = std::env::temp_dir().join(format!("g5-lane-census-utf8-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("agent-utf8.jsonl");
        let brief = format!("{}—tail", "a".repeat(59));
        let row = json!({"type": "user", "message": {"content": brief}});
        std::fs::write(&path, format!("{row}\n")).unwrap();
        let (agent, _, _) = load("utf8", &path, 65_536);
        assert!(agent.label.chars().count() <= 60);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn audit16_session_dir_rejects_traversal_and_absolute_session_id() {
        let abs = session_dir(&json!({"transcript_path": "/tmp/h/s.jsonl", "session_id": "/etc"}));
        assert_ne!(abs.as_deref(), Some(Path::new("/etc")), "absolute session_id must not replace parent dir");
        let trav = session_dir(&json!({"transcript_path": "/tmp/h/s.jsonl", "session_id": "../../etc"}));
        assert_ne!(
            trav.as_deref(),
            Some(Path::new("/tmp/h/../../etc")),
            "traversal session_id must not escape parent dir"
        );
    }
}

#[cfg(test)]
mod hardening_tests {
    use super::*;

    #[test]
    fn fill_tree_and_ref_sha_reject_branch_path_traversal() {
        let dir = std::env::temp_dir().join(format!("g5-census-harden-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let wt = dir.join("wt");
        let common = wt.join(".git");
        std::fs::create_dir_all(common.join("logs/refs/heads")).unwrap();
        let sha = "a".repeat(40);
        let outside_reflog = dir.join("escape-reflog");
        std::fs::write(
            &outside_reflog,
            format!("0000000000000000000000000000000000000000 {sha} Dev <dev@example.com> 1700000000 +0000\tcommit: escape\n"),
        )
        .unwrap();
        let outside_sha = dir.join("escape-sha");
        std::fs::write(&outside_sha, format!("{sha}\n")).unwrap();

        assert_eq!(ref_sha(&common, "../../escape-sha"), None);
        assert_eq!(ref_sha(&common, &outside_sha.to_string_lossy()), None);

        let agent = Agent {
            id: "a1".into(),
            label: String::new(),
            kind: None,
            spawned_at: Some(1_700_000_000.0),
            paths: Vec::new(),
            class: None,
            branch: None,
            row: None,
            cwd: None,
        };
        for head_body in [
            "ref: refs/heads/../../../../../escape-reflog\n".to_owned(),
            format!("ref: {}\n", outside_reflog.display()),
        ] {
            std::fs::write(common.join("HEAD"), head_body).unwrap();
            let mut row = Map::new();
            fill_tree(&mut row, &wt, &agent);
            assert_eq!(row.get("branch_tip"), None, "traversal must not read outside reflog");
            assert_eq!(row.get("branch_tip_name"), None, "traversal must not set branch_tip_name");
        }

        let mut k = Knobs::of(&Map::new()).unwrap();
        k.git_timeout_s = f64::INFINITY;
        let mut row = json!({"running": false, "common": common.to_string_lossy()});
        grade_land(&mut row, &agent, &k);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn agy_hook_transcript_spelling_recognized_and_read_by_lane_census() {
        let dir = std::env::temp_dir().join(format!("g5-census-agy-spelling-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let brain = dir.join("brain");
        let parent_logs = brain.join("parent-cid").join(".system_generated").join("logs");
        std::fs::create_dir_all(&parent_logs).unwrap();
        let canonical = parent_logs.join("transcript.jsonl");
        let hook_s = parent_logs.join("parent-cid.jsonl").to_string_lossy().into_owned();
        let canonical_s = canonical.to_string_lossy().into_owned();
        let dotdot_s = format!(
            "{}/parent-cid/./.system_generated/logs/sub/../parent-cid.jsonl",
            brain.to_string_lossy()
        );
        let other_s = parent_logs.join("other.jsonl").to_string_lossy().into_owned();

        // Recognition: any .jsonl under a conversation's logs names it, however agy spells the file (transcript_full.jsonl,
        // chunks/); a path outside one and `..` as <id> do not.
        assert!(is_agy(&canonical_s));
        assert!(is_agy(&hook_s));
        assert!(is_agy(&dotdot_s));
        assert!(is_agy(&other_s));
        assert!(!is_agy("../../.system_generated/logs/...jsonl"));
        assert!(!is_agy("../.system_generated/logs/transcript.jsonl"));
        assert!(!is_agy("/brain/..//.system_generated/logs/..jsonl"));
        assert!(!is_agy("/tmp/claude/sess.jsonl"));

        let k = Knobs::of(&Map::new()).unwrap();
        let running = |_: &Value, _: f64| Ok::<_, String>(BTreeMap::new());

        // Empty parent transcript on disk (no parent-cid.jsonl): hook spelling reads cleanly with no error.
        std::fs::write(&canonical, "").unwrap();
        let (rows, why) = seat_rows(Some(&json!({"transcript_path": hook_s})), "neon", 1_700_000_000.0, &k, false, &running);
        assert!(rows.is_empty() && why.is_none(), "empty agy transcript via hook spelling: {why:?}");

        // Parent transcript spawns a child whose transcript.jsonl exists: detected via both hook_s and dotdot_s and direct agy().
        let child_logs = brain.join("child-cid-1").join(".system_generated").join("logs");
        std::fs::create_dir_all(&child_logs).unwrap();
        std::fs::write(child_logs.join("transcript.jsonl"), "{}\n").unwrap();
        let spawn = json!({"type": "GENERIC", "content": format!("Created the following subagent: {}", json!({"conversationId": "child-cid-1"}))});
        std::fs::write(&canonical, format!("{spawn}\n")).unwrap();

        for p in [&hook_s, &dotdot_s] {
            let (rows, why) = seat_rows(Some(&json!({"transcript_path": p})), "neon", 1_700_000_000.0, &k, false, &running);
            assert!(why.is_none(), "seat_rows must read real transcript.jsonl for {p}: {why:?}");
            assert_eq!(rows.len(), 1, "seat_rows must detect child for {p}: {rows:?}");
            assert_eq!(rows[0]["id"], json!("child-cid-1"));
            assert_eq!(rows[0]["running"], json!(true));
            let (direct_rows, direct_why) = agy(p, 1_700_000_000.0, &k);
            assert!(direct_why.is_none(), "direct agy() must normalize {p}: {direct_why:?}");
            assert_eq!(direct_rows.len(), 1, "{direct_rows:?}");
            assert_eq!(direct_rows[0]["running"], json!(true));
        }

        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A helper that ended its turn with a background task of its own open still runs (agy says waiting_for_dependents): the
    /// lane rows say what the one census says of it, and an unread census is no rows.
    #[test]
    fn an_agy_lane_row_carries_the_one_censuss_verdict() {
        let dir = std::env::temp_dir().join(format!("g5-census-agy-one-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let logs = |cid: &str| {
            let logs = dir.join("brain").join(cid).join(".system_generated/logs");
            std::fs::create_dir_all(&logs).unwrap();
            logs.join("transcript.jsonl")
        };
        let spawn = json!({"type": "GENERIC", "content": format!("Created the following subagent: {}", json!({"conversationId": "kid"}))});
        std::fs::write(logs("p"), format!("{spawn}\n")).unwrap();
        std::fs::write(logs("kid"), format!("{}\n", json!({"type": "PLANNER_RESPONSE", "status": "DONE"}))).unwrap();
        let k = Knobs::of(&Map::new()).unwrap();
        let session = json!({"transcript_path": logs("p").to_string_lossy()});
        let now = crate::clock::now();
        let waits = |_: &Value, _: f64| Ok::<_, String>(BTreeMap::from([("kid".to_owned(), Some(true))]));
        let (rows, why) = seat_rows(Some(&session), "neon", now, &k, false, &waits);
        assert!(why.is_none() && rows.len() == 1, "{rows:?} {why:?}");
        assert_eq!((&rows[0]["running"], &rows[0]["state"], &rows[0]["ended_at"]), (&json!(true), &json!(WORKING), &Value::Null));
        let unread = |_: &Value, _: f64| Err::<BTreeMap<String, Option<bool>>, _>("over budget".to_owned());
        assert_eq!(seat_rows(Some(&session), "neon", now, &k, false, &unread), (Vec::new(), Some("over budget".to_owned())));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn agy_children_report_real_running_done_killed_and_unread_verdicts() {
        let dir = std::env::temp_dir().join(format!("g5-census-agy-verdicts-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let brain = dir.join("brain");
        let parent_dir = brain.join("parent-cid");
        let parent_logs = parent_dir.join(".system_generated").join("logs");
        let subagents_dir = parent_dir.join(".system_generated").join("subagents");
        std::fs::create_dir_all(&parent_logs).unwrap();
        std::fs::create_dir_all(&subagents_dir).unwrap();
        let canonical = parent_logs.join("transcript.jsonl");

        let mk_child = |cid: &str, content: &str| {
            let logs = brain.join(cid).join(".system_generated").join("logs");
            std::fs::create_dir_all(&logs).unwrap();
            let p = logs.join("transcript.jsonl");
            std::fs::write(&p, content).unwrap();
            p
        };
        mk_child("c-working", &format!("{}\n", json!({"type": "PLANNER_RESPONSE", "status": "DONE", "tool_calls": [{"name": "run"}]})));
        mk_child("c-done", &format!("{}\n", json!({"type": "PLANNER_RESPONSE", "status": "DONE"})));
        mk_child("c-killed", &format!("{}\n", json!({"type": "PLANNER_RESPONSE", "status": "RUNNING"})));
        std::fs::write(subagents_dir.join("c-killed.json"), json!({"state": "SUBAGENT_STATE_KILLED"}).to_string()).unwrap();

        // Unreadable child tail: a symlinked transcript.jsonl fails open_no_follow -> running is null (UNKNOWN).
        let unread_logs = brain.join("c-unread").join(".system_generated").join("logs");
        std::fs::create_dir_all(&unread_logs).unwrap();
        let target = dir.join("sym-target.jsonl");
        std::fs::write(&target, "{}\n").unwrap();
        std::os::unix::fs::symlink(&target, unread_logs.join("transcript.jsonl")).unwrap();

        let mut spawns = String::new();
        for cid in ["c-working", "c-done", "c-killed", "c-unread"] {
            let line = json!({"type": "GENERIC", "content": format!("Created the following subagent: {}", json!({"conversationId": cid}))});
            spawns.push_str(&format!("{line}\n"));
        }
        std::fs::write(&canonical, spawns).unwrap();

        let k = Knobs::of(&Map::new()).unwrap();
        let running = |_: &Value, _: f64| Ok::<_, String>(BTreeMap::new());
        let now = crate::clock::now();
        let (rows, why) = seat_rows(Some(&json!({"transcript_path": canonical.to_string_lossy()})), "neon", now, &k, false, &running);
        assert!(why.is_none(), "{why:?}");
        let by_id: HashMap<&str, &Value> = rows.iter().filter_map(|r| r["id"].as_str().map(|id| (id, r))).collect();
        assert_eq!(by_id["c-working"]["running"], json!(true), "{by_id:?}");
        assert_eq!(by_id["c-working"]["state"], json!(WORKING));
        assert_eq!(by_id["c-done"]["running"], json!(false), "{by_id:?}");
        assert_eq!(by_id["c-done"]["state"], json!(ENDED));
        assert_eq!(by_id["c-killed"]["running"], json!(false), "{by_id:?}");
        assert_eq!(by_id["c-killed"]["state"], json!(ENDED));
        assert_eq!(by_id["c-unread"]["running"], Value::Null, "{by_id:?}");
        assert_eq!(by_id["c-unread"]["state"], json!(UNKNOWN));

        // danger: refusal: a row whose helper ended with its agy process is "already worked" to nobody. This test's own
        // process holds the conversation's lock, and c-working last wrote before it started.
        let brief = json!({"type": "USER_INPUT", "content": "Work on task/31234"});
        let step = json!({"type": "PLANNER_RESPONSE", "status": "DONE", "tool_calls": [{"name": "run"}]});
        let cut = mk_child("c-working", &format!("{brief}\n{step}\n"));
        let session = json!({"transcript_path": canonical.to_string_lossy()});
        let held_rows = || running_helper_rows(Some(&session), "neon", now, &k, None).unwrap().into_keys().collect::<Vec<_>>();
        std::fs::File::options().write(true).open(&cut).unwrap().set_modified(std::time::SystemTime::now() - std::time::Duration::from_secs(10_800)).unwrap();
        assert_eq!(held_rows(), ["task/31234"], "whose process it was is not known: it holds its row");
        std::fs::create_dir_all(dir.join("presence")).unwrap();
        let lock = fs::LockGuard::try_exclusive(&dir.join("presence/parent-cid.lock")).unwrap();
        assert!(held_rows().is_empty(), "it ended with the process before this one");
        let (rows, _) = seat_rows(Some(&session), "neon", now, &k, false, &running);
        assert!(rows.iter().any(|r| r["id"] == "c-working" && r["running"] == false), "{rows:?}");
        std::fs::write(&cut, format!("{brief}\n{step}\n")).unwrap();
        assert_eq!(held_rows(), ["task/31234"], "a helper of the living process holds its row");
        drop(lock);

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn agy_lane_census_handles_transcript_full_chunks_and_large_parent_over_16mib() {
        let dir = std::env::temp_dir().join(format!("g5-census-agy-large-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let brain = dir.join("brain");
        let parent_logs = brain.join("parent-big").join(".system_generated").join("logs");
        let chunk_dir = parent_logs.join("chunks").join("transcript");
        let child_logs = brain.join("child-live").join(".system_generated").join("logs");
        std::fs::create_dir_all(&chunk_dir).unwrap();
        std::fs::create_dir_all(&child_logs).unwrap();

        let canonical = parent_logs.join("transcript.jsonl");
        let full = parent_logs.join("transcript_full.jsonl");
        let chunk = chunk_dir.join("00000001.jsonl");
        let canonical_s = canonical.to_string_lossy().into_owned();
        assert_eq!(agy_transcript_of(&full.to_string_lossy()).as_deref(), Some(canonical_s.as_str()));
        assert_eq!(agy_transcript_of(&chunk.to_string_lossy()).as_deref(), Some(canonical_s.as_str()));

        // Parent transcript > 16 MiB (mirrors long-lived AGY sessions whose transcript grows past 16 MiB).
        {
            use std::io::Write;
            let mut f = std::fs::File::create(&canonical).unwrap();
            let filler = json!({"step_index": 1, "type": "GENERIC", "content": "x".repeat(4000)}).to_string();
            let filler_line = format!("{filler}\n");
            for _ in 0..4300 {
                f.write_all(filler_line.as_bytes()).unwrap();
            }
            let spawn = json!({"type": "GENERIC", "content": format!("Created the following subagent: {}", json!({"conversationId": "child-live"}))});
            writeln!(f, "{spawn}").unwrap();
        }
        assert!(std::fs::metadata(&canonical).unwrap().len() > 16 * 1024 * 1024);
        std::fs::write(
            child_logs.join("transcript.jsonl"),
            format!("{}\n", json!({"type": "PLANNER_RESPONSE", "status": "DONE", "tool_calls": [{"name": "run_command"}]})),
        )
        .unwrap();

        let k = Knobs::of(&Map::new()).unwrap();
        let running = |_: &Value, _: f64| Ok::<_, String>(BTreeMap::new());
        let now = crate::clock::now();
        for p in [&canonical_s, &full.to_string_lossy().into_owned(), &chunk.to_string_lossy().into_owned()] {
            let (rows, why) = seat_rows(Some(&json!({"transcript_path": p})), "neon", now, &k, false, &running);
            assert!(why.is_none(), "seat_rows failed for {p}: {why:?}");
            assert_eq!(rows.len(), 1, "large >16 MiB AGY transcript must still report live child for {p}: {rows:?}");
            assert_eq!(rows[0]["id"], json!("child-live"));
            assert_eq!(rows[0]["running"], json!(true));
        }

        let _ = std::fs::remove_dir_all(&dir);
    }

    // danger: reached-people: a seat is told over and over to start a second helper on a row its helper works.
    #[test]
    fn a_devin_seats_running_helpers_hold_the_rows_their_spawn_names() {
        let dir = std::env::temp_dir().join(format!("g5-lane-census-devin-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join(".state")).unwrap();
        let store = dir.join("sessions.db");
        let con = rusqlite::Connection::open(&store).unwrap();
        con.execute_batch(
            "create table sessions (id text primary key);
             create table subagent_heads (session_id text, agent_id text, chain_node_id integer, updated_at integer,
                 primary key (session_id, agent_id));
             create table message_nodes (session_id text, node_id integer, chat_message text, unique (session_id, node_id));
             create table tool_call_state (session_id text, tool_call_id text, tool_call_json text,
                 primary key (session_id, tool_call_id));",
        )
        .unwrap();
        let node = |n: i64, msg: Value| {
            con.execute("insert into message_nodes values ('metal', ?1, ?2)", rusqlite::params![n, msg.to_string()]).unwrap();
        };
        let spawn = |n: i64, agent: &str, title: &str, task: &str| {
            let call = format!("call-{agent}");
            let doc = json!({"toolCallId": call, "rawInput": {"title": title, "task": task, "is_background": true}});
            con.execute("insert into tool_call_state values ('metal', ?1, ?2)", rusqlite::params![call, doc.to_string()]).unwrap();
            node(n, json!({"role": "tool", "tool_call_id": call, "content": format!("Background subagent started with agent_id={agent}")}));
        };
        let head = |agent: &str, n: i64| {
            con.execute("insert into subagent_heads values ('metal', ?1, ?2, 2000)", rusqlite::params![agent, n]).unwrap();
            node(n, json!({"role": "assistant", "tool_calls": [{"id": "x"}]}));
        };
        let tx = con.unchecked_transaction().unwrap();
        spawn(1, "a1", "14871 edit-blind-spot cure", "Mend the edit guard.");
        spawn(2, "a2", "14900 finished one", "Done work.");
        spawn(3, "a3", "cure the census", &format!("Work row task/24802.\n{FLEET_TRAILER}\ntask/14999"));
        node(4, json!({"role": "system", "content": "<subagent_completion_notification> [Background subagent with agent_id=a2 completed]"}));
        // The parent has talked on since, so the start notices are many steps back.
        for n in 100..2100 {
            node(n, json!({"role": "user", "content": "Background subagent started with agent_id=a1 (quoted, not a result)"}));
        }
        head("a1", 2100);
        head("a3", 2101);
        con.execute("update message_nodes set chat_message = ?1 where node_id = 4", [json!({"role": "system", "content": "Subagent agent_id=a2 completed"}).to_string()]).unwrap();
        con.execute("insert into subagent_heads values ('metal', 'a2', 3, 2000)", []).unwrap();
        tx.commit().unwrap();

        let session = json!({"session_id": "devin:metal", "store": store.to_string_lossy(), "since": 1000.0});
        let k = Knobs::of(&Map::new()).unwrap();
        let mut got = BTreeMap::new();
        for _ in 0..20 {
            got = running_helper_rows(Some(&session), "dv", 2000.0, &k, None).unwrap();
            if got.len() == 2 {
                break;
            }
        }
        assert_eq!(got.keys().map(String::as_str).collect::<Vec<_>>(), vec!["task/24802", "task/24871"], "{got:?}");
        assert_eq!(got["task/24871"], "in-agent helper a1 of dv");

        // The lane-fill read, from the seat's memo.
        let memo = json!({"v": 1, "seat": "dv", "at": 2000.0, "subagents": session});
        std::fs::write(dir.join(".state/stopguard-slots-dv.json"), memo.to_string()).unwrap();
        let rows = living_in_app_helper_rows(&dir, "dv", 2001.0, None).unwrap();
        assert_eq!(rows.into_iter().collect::<Vec<_>>(), vec!["task/24802".to_owned(), "task/24871".to_owned()]);
        let _ = std::fs::remove_dir_all(&dir);
    }

    // danger: reached-people: crashed pre-restart Devin helpers hold rows forever when memo_state drops top-level since.
    #[test]
    fn devin_top_level_since_drops_pre_restart_helpers_and_half_read_fails_closed() {
        let dir = std::env::temp_dir().join(format!("g5-lane-census-devin-14843-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join(".state")).unwrap();
        let store = dir.join("sessions.db");
        let con = rusqlite::Connection::open(&store).unwrap();
        con.execute_batch(
            "create table sessions (id text primary key);
             create table subagent_heads (session_id text, agent_id text, chain_node_id integer, updated_at real,
                 primary key (session_id, agent_id));
             create table message_nodes (session_id text, node_id integer, parent_node_id integer, chat_message text,
                 unique (session_id, node_id));
             create table tool_call_state (session_id text, tool_call_id text, tool_call_json text,
                 primary key (session_id, tool_call_id));",
        )
        .unwrap();
        let tx = con.unchecked_transaction().unwrap();
        tx.execute("insert into tool_call_state values ('metal', 'call-old', ?)", [json!({"rawInput": {"title": "task/24111", "task": "Old."}}).to_string()]).unwrap();
        tx.execute("insert into message_nodes values ('metal', 10, null, ?)", [json!({"role": "system", "content": "subagent"}).to_string()]).unwrap();
        tx.execute("insert into message_nodes values ('metal', 15, 9, ?)", [json!({"role": "tool", "tool_call_id": "call-old", "content": "Background subagent started with agent_id=dead_old"}).to_string()]).unwrap();
        tx.execute("insert into message_nodes values ('metal', 20, 10, ?)", [json!({"role": "tool", "content": "crash"}).to_string()]).unwrap();
        tx.execute("insert into subagent_heads values ('metal', 'dead_old', 20, 1000.0)", []).unwrap();
        tx.execute("insert into tool_call_state values ('metal', 'call-new', ?)", [json!({"rawInput": {"title": "task/24222", "task": "New."}}).to_string()]).unwrap();
        tx.execute("insert into message_nodes values ('metal', 30, null, ?)", [json!({"role": "system", "content": "subagent"}).to_string()]).unwrap();
        tx.execute("insert into message_nodes values ('metal', 35, 29, ?)", [json!({"role": "tool", "tool_call_id": "call-new", "content": "Background subagent started with agent_id=live_new"}).to_string()]).unwrap();
        tx.execute("insert into message_nodes values ('metal', 40, 30, ?)", [json!({"role": "tool", "content": "work"}).to_string()]).unwrap();
        tx.execute("insert into subagent_heads values ('metal', 'live_new', 40, 1900.0)", []).unwrap();
        tx.commit().unwrap();
        let memo = json!({"v": 1, "seat": "dv", "at": 2000.0, "since": 1500.0, "subagents": {"session_id": "devin:metal", "store": store.to_string_lossy()}});
        std::fs::write(dir.join(".state/stopguard-slots-dv.json"), memo.to_string()).unwrap();
        let rows = living_in_app_helper_rows(&dir, "dv", 2001.0, None).unwrap();
        assert_eq!(rows.into_iter().collect::<Vec<_>>(), vec!["task/24222".to_owned()]);
        // Missing tool_call_state row on a minimal schema (no parent_node_id) must fail closed, never silent empty.
        let half_store = dir.join("half.db");
        let con2 = rusqlite::Connection::open(&half_store).unwrap();
        con2.execute_batch(
            "create table subagent_heads (session_id text, agent_id text, chain_node_id integer, updated_at real);
             create table message_nodes (session_id text, node_id integer, chat_message text, unique (session_id, node_id));
             create table tool_call_state (session_id text, tool_call_id text, tool_call_json text);",
        ).unwrap();
        con2.execute("insert into message_nodes values ('m', 1, ?)", [json!({"role": "tool", "tool_call_id": "missing-tc", "content": "Background subagent started with agent_id=a1"}).to_string()]).unwrap();
        con2.execute("insert into message_nodes values ('m', 2, ?)", [json!({"role": "tool", "content": "run"}).to_string()]).unwrap();
        con2.execute("insert into subagent_heads values ('m', 'a1', 2, 2000.0)", []).unwrap();
        let sess = json!({"session_id": "devin:m", "store": half_store.to_string_lossy()});
        let err = running_helper_rows(Some(&sess), "dv", 2001.0, &Knobs::of(&Map::new()).unwrap(), None).unwrap_err();
        assert!(err.contains("incomplete") && err.contains("a1"), "half read must fail closed naming a1: {err}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn packed_zst_subagent_transcript_reads_agent_and_tail_14274() {
        use fleetd_infra::transcript::stored_frame;
        let dir = std::env::temp_dir().join(format!("g5-lane-census-zst-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let sess = dir.join("sess-1");
        let sub = sess.join("subagents");
        std::fs::create_dir_all(&sub).unwrap();
        assert_eq!(
            session_dir(&json!({"transcript_path": dir.join("sess-1.jsonl.zst")})),
            Some(sess.clone()),
            "session_dir must strip .jsonl.zst when session_id is omitted"
        );
        std::fs::write(
            sub.join("agent-p1.meta.json"),
            json!({"description": "packed helper", "agentType": "builder"}).to_string(),
        )
        .unwrap();
        let first = json!({
            "type": "user",
            "timestamp": "2026-12-25T10:00:00Z",
            "cwd": "/tmp/work",
            "message": {"content": "Fix task/24274 on lane/zst-test"}
        });
        let last = json!({
            "type": "assistant",
            "timestamp": "2026-12-25T10:05:00Z",
            "message": {"content": [{"type": "text", "text": "packed answer"}]}
        });
        let plain = format!("{first}\n{last}\n");
        let packed = sub.join("agent-p1.jsonl.zst");
        std::fs::write(&packed, stored_frame(plain.as_bytes())).unwrap();
        let k = Knobs::of(&Map::new()).unwrap();
        let now = mtime_of(&std::fs::metadata(&packed).unwrap()) + 10.0;
        let found = transcripts(&sess, now, &k).expect("transcripts");
        assert_eq!(found.len(), 1, "packed subagent must be discovered: {}", found.len());
        assert_eq!(found[0].id, "p1");
        let agent = kept_agent(&found[0].id, &found[0].path, Ident::of(&found[0].meta), &k);
        assert_eq!(agent.label, "packed helper");
        assert_eq!(agent.row.as_deref(), Some("14274"));
        let facts = kept_facts(&found[0].path, Ident::of(&found[0].meta), &k).expect("tail facts");
        assert_eq!(facts.text.as_deref(), Some("packed answer"));
        assert_eq!(facts.at.as_deref(), Some("2026-12-25T10:05:00Z"));
        // Corrupt packed transcript must fail closed (None tail, whole=false) instead of silent wrong text.
        std::fs::write(&packed, b"corrupt-zst").unwrap();
        let (_, whole, _) = load("p1", &packed, k.head_bytes);
        assert!(!whole, "corrupt packed head must mark whole=false");
        assert!(tail_facts_full(&packed, &k).is_none(), "corrupt packed tail must fail closed");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// danger: stuck: running_helper_rows re-reads 16 KiB meta.json + 32 KiB transcript head uncached for every
    /// living Claude subagent on every plan-lead-tick and lane-fill-nudge pass.
    #[cfg(target_os = "linux")]
    #[test]
    fn running_helper_rows_caches_claude_subagent_brief_and_meta_across_appends() {
        let dir = std::env::temp_dir().join(format!("g5-lane-census-claude-head-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let sess = dir.join("sess-c");
        let sub = sess.join("subagents");
        std::fs::create_dir_all(&sub).unwrap();
        let pad = "w".repeat(24 * 1024);
        let mut bases = Vec::new();
        for i in 0..8usize {
            let aid = format!("c{i:02}");
            std::fs::write(
                sub.join(format!("agent-{aid}.meta.json")),
                json!({"description": format!("builder helper {i}")}).to_string(),
            )
            .unwrap();
            let line1 = json!({
                "type": "user",
                "timestamp": "2026-12-25T10:00:00Z",
                "message": {"content": format!("Work on task/{} {pad}", 40100 + i)}
            });
            let body = format!("{line1}\n");
            std::fs::write(sub.join(format!("agent-{aid}.jsonl")), &body).unwrap();
            bases.push((aid, body));
        }
        let session = json!({"transcript_path": dir.join("sess-c.jsonl")});
        let k = Knobs::of(&Map::new()).unwrap();
        let now = mtime_of(&std::fs::metadata(sub.join("agent-c00.jsonl")).unwrap()) + 10.0;
        let all_running = |_s: &Value, _now: f64| -> Result<BTreeMap<String, Option<bool>>, String> {
            Ok((0..8usize).map(|i| (format!("c{i:02}"), Some(true))).collect())
        };

        let _settled = fleetd_infra::time::advance_test_clock(std::time::Duration::from_secs(10));
        let cold = running_helper_rows(Some(&session), "seat-c", now, &k, Some(&all_running)).unwrap();
        assert_eq!(cold.len(), 8, "expected 8 brief rows: {cold:?}");
        assert!(cold.contains_key("task/40100"));

        let r0 = fleetd_infra::proc::thread_read_bytes().unwrap();
        for _ in 0..20 {
            let warm = running_helper_rows(Some(&session), "seat-c", now, &k, Some(&all_running)).unwrap();
            assert_eq!(warm.len(), 8);
        }
        let warm_rchar = fleetd_infra::proc::thread_read_bytes().unwrap().saturating_sub(r0);
        // Uncached: 20 x 8 x 32 KiB = 5.12 MiB; cached with 128-byte proof: < 128 KiB.
        assert!(
            warm_rchar < 128 * 1024,
            "20 warm running_helper_rows calls over 8 living Claude subagents read {warm_rchar} B (expected < 128 KiB)"
        );

        // Appending a new turn to agent-c00.jsonl must stay a byte-0 proof hit and keep returning task/40100.
        let p0 = sub.join("agent-c00.jsonl");
        let appended = format!("{}{}\n", bases[0].1, json!({"type": "assistant", "message": {"content": "working"}}));
        std::fs::write(&p0, &appended).unwrap();
        let after_append = running_helper_rows(Some(&session), "seat-c", now, &k, Some(&all_running)).unwrap();
        assert!(after_append.contains_key("task/40100"));

        // Rewriting byte 0 with a new brief must invalidate immediately.
        let rewritten = format!(
            "{}\n",
            json!({"type": "user", "timestamp": "2026-12-25T10:01:00Z", "message": {"content": "Switched to task/49999"}})
        );
        std::fs::write(&p0, &rewritten).unwrap();
        let after_rewrite = running_helper_rows(Some(&session), "seat-c", now, &k, Some(&all_running)).unwrap();
        assert!(after_rewrite.contains_key("task/49999"), "rewritten brief must invalidate cache: {after_rewrite:?}");
        assert!(!after_rewrite.contains_key("task/40100"));

        let _ = std::fs::remove_dir_all(&dir);
    }

    // danger: stuck: a Claude helper stopped by TaskStop holds its row until age-out; SendMessage revives it, quiet and unreadable helpers stay held.
    #[test]
    fn claude_stopped_helper_releases_row_and_revives_on_send_message() {
        use std::io::Write as _;

        let dir = std::env::temp_dir().join(format!("g5-lane-census-t15336-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let global = dir.join("global");
        std::fs::create_dir_all(global.join(".state")).unwrap();
        let proj = dir.join("projects/p");
        let sess = proj.join("sess-stop");
        let sub = sess.join("subagents");
        std::fs::create_dir_all(&sub).unwrap();
        let parent_tx = proj.join("sess-stop.jsonl");
        std::fs::write(&parent_tx, "").unwrap();

        let now = crate::clock::now();
        let ts = |off: f64| fleetd_seats::record::epoch_ts(now + off).unwrap();
        let write_helper = |id: &str, row: &str, lines: &[Value]| {
            std::fs::write(sub.join(format!("agent-{id}.meta.json")), json!({"description": format!("Work {row}")}).to_string()).unwrap();
            let body: String = lines.iter().map(|l| format!("{l}\n")).collect();
            std::fs::write(sub.join(format!("agent-{id}.jsonl")), body).unwrap();
        };
        let brief = |row: &str, at: f64| json!({"type": "user", "timestamp": ts(at), "message": {"role": "user", "content": format!("Work {row}")}});
        let work = |at: f64| json!({"type": "assistant", "timestamp": ts(at), "message": {"role": "assistant", "stop_reason": "tool_use", "content": [{"type": "tool_use", "id": "b1", "name": "Bash", "input": {"command": "ls"}}]}});
        let interrupted = |at: f64| json!({"type": "user", "timestamp": ts(at), "interruptedBySystem": true, "message": {"role": "user", "content": [{"type": "text", "text": "[Request interrupted by user]"}]}});
        let resumed = |at: f64| json!({"type": "user", "timestamp": ts(at), "message": {"role": "user", "content": "Continue work"}});

        // 1. Quiet helper -> holds task/1533601
        write_helper("h_quiet", "task/1533601", &[brief("task/1533601", -60.0), work(-50.0)]);
        write_helper("h_int", "task/1533602", &[brief("task/1533602", -60.0), work(-50.0), interrupted(-30.0)]);
        // 3. Stopped via parent TaskStop toolUseResult WITHOUT helper interrupt line -> NOT living
        write_helper("h_pts", "task/1533603", &[brief("task/1533603", -60.0), work(-50.0)]);
        // 4. Stopped via interrupt AND THEN messaged again (SendMessage) -> LIVING again
        write_helper("h_rev_int", "task/1533604", &[brief("task/1533604", -60.0), work(-50.0), interrupted(-30.0), resumed(-20.0)]);
        // 5. Stopped via parent TaskStop AND THEN messaged again (SendMessage) -> LIVING again
        write_helper("h_rev_pts", "task/1533605", &[brief("task/1533605", -60.0), work(-50.0), resumed(-20.0)]);

        let stop_rec = |id: &str, at: f64| {
            json!({
                "type": "user",
                "timestamp": ts(at),
                "message": {"role": "user", "content": [{"type": "tool_result", "tool_use_id": format!("t_{id}"), "content": format!("Successfully stopped task: {id}")}]},
                "toolUseResult": {"message": format!("Successfully stopped task: {id}"), "task_id": id, "task_type": "local_agent"}
            })
        };
        std::fs::write(&parent_tx, format!("{}\n{}\n", stop_rec("h_pts", -30.0), stop_rec("h_rev_pts", -30.0))).unwrap();

        let session = json!({"session_id": "sess-stop", "transcript_path": parent_tx});
        std::fs::write(
            global.join(".state/stopguard-slots-seat-c.json"),
            json!({"v": 1, "seat": "seat-c", "at": now, "running": 3, "effective": 4, "subagents": session}).to_string(),
        )
        .unwrap();

        let k = Knobs::of(&Map::new()).unwrap();
        let expected: BTreeSet<String> = ["task/1533601", "task/1533604", "task/1533605"].into_iter().map(String::from).collect();
        let by_rows: BTreeSet<String> = running_helper_rows(Some(&session), "seat-c", now, &k, None).unwrap().into_keys().collect();
        assert_eq!(by_rows, expected, "running_helper_rows must exclude stopped and include quiet+revived");
        let by_living = living_in_app_helper_rows(&global, "seat-c", now, None).unwrap();
        assert_eq!(by_living, expected, "living_in_app_helper_rows must agree with running_helper_rows");

        // A bound census that names a helper without a verdict (its tail did not read) holds its row; an ended one does not.
        let census = |_: &Value, _: f64| Ok(BTreeMap::from([("h_quiet".to_owned(), None), ("h_int".to_owned(), Some(false))]));
        let judged: BTreeSet<String> = running_helper_rows(Some(&session), "seat-c", now, &k, Some(&census)).unwrap().into_keys().collect();
        assert_eq!(judged, BTreeSet::from(["task/1533601".to_owned()]), "no verdict holds, ended releases");

        // Unreadable symlinked helper transcript still holds its row in running_helper_rows.
        std::fs::write(sub.join("agent-h_unr.meta.json"), json!({"description": "Work task/1533606"}).to_string()).unwrap();
        let target = dir.join("sym.jsonl");
        std::fs::write(&target, format!("{}\n", brief("task/1533606", -60.0))).unwrap();
        std::os::unix::fs::symlink(&target, sub.join("agent-h_unr.jsonl")).unwrap();
        std::fs::OpenOptions::new().append(true).open(&parent_tx).unwrap().write_all(format!("{}\n", stop_rec("h_unr", -10.0)).as_bytes()).unwrap();
        let with_unr: BTreeSet<String> = running_helper_rows(Some(&session), "seat-c", now, &k, None).unwrap().into_keys().collect();
        assert!(with_unr.contains("task/1533606#?"), "unreadable helper must still hold its row: {with_unr:?}");

        // Helper waiting on its own background command (backgroundTaskId + tool-free end_turn) MUST still hold its row.
        let bg_start = json!({"type": "user", "timestamp": ts(-45.0), "toolUseResult": {"backgroundTaskId": "bg_w1"}, "message": {"role": "user", "content": [{"type": "tool_result", "tool_use_id": "b1", "content": "running"}]}});
        let end_turn = json!({"type": "assistant", "timestamp": ts(-35.0), "message": {"role": "assistant", "stop_reason": "end_turn", "content": [{"type": "text", "text": "Waiting on background build"}]}});
        write_helper("h_bg", "task/1533607", &[brief("task/1533607", -60.0), work(-50.0), bg_start, end_turn.clone()]);
        let with_bg: BTreeSet<String> = running_helper_rows(Some(&session), "seat-c", now, &k, None).unwrap().into_keys().collect();
        assert!(with_bg.contains("task/1533607"), "helper waiting on own background command must still hold its row: {with_bg:?}");

        // Parity between living_in_app_helper_rows (:424) and running_helper_rows (:892):
        // (a) plain tool-free end_turn (no finished:true, no open bg) -> GONE in BOTH;
        // (b) end_turn with open background start >100 KiB back (>64 KiB tail) -> HOLDS in BOTH;
        // (c) after <task-notification> + end_turn appended -> RELEASES in BOTH.
        std::fs::remove_file(sub.join("agent-h_unr.jsonl")).unwrap();
        std::fs::remove_file(sub.join("agent-h_unr.meta.json")).unwrap();
        write_helper("h_end_plain", "task/1533608", &[brief("task/1533608", -60.0), end_turn.clone()]);
        let pad = "z".repeat(3800);
        let mut far_lines = vec![
            brief("task/1533609", -120.0),
            work(-115.0),
            json!({"type": "user", "timestamp": ts(-110.0), "toolUseResult": {"backgroundTaskId": "bg_far_lc"}, "message": {"role": "user", "content": [{"type": "tool_result", "tool_use_id": "b1", "content": "running"}]}}),
        ];
        for i in 0..32 {
            far_lines.push(json!({"type": "assistant", "timestamp": ts(-100.0 + i as f64 * 0.5), "pad": pad}));
        }
        far_lines.push(end_turn.clone());
        write_helper("h_bg_far", "task/1533609", &far_lines);
        assert!(std::fs::metadata(sub.join("agent-h_bg_far.jsonl")).unwrap().len() > 120 * 1024);

        let rows_both_1: BTreeSet<String> = running_helper_rows(Some(&session), "seat-c", now, &k, None).unwrap().into_keys().collect();
        let living_both_1 = living_in_app_helper_rows(&global, "seat-c", now, None).unwrap();
        assert!(!rows_both_1.contains("task/1533608"), "running_helper_rows must release plain end_turn: {rows_both_1:?}");
        assert!(!living_both_1.contains("task/1533608"), "living_in_app_helper_rows must release plain end_turn: {living_both_1:?}");
        assert!(rows_both_1.contains("task/1533609"), "running_helper_rows must hold >64 KiB open bg: {rows_both_1:?}");
        assert!(living_both_1.contains("task/1533609"), "living_in_app_helper_rows must hold >64 KiB open bg: {living_both_1:?}");
        assert_eq!(living_both_1, rows_both_1, "living_in_app_helper_rows and running_helper_rows must agree");

        let bg_done = json!({"type": "user", "timestamp": ts(-10.0), "message": {"role": "user", "content": "<task-notification><task-id>bg_far_lc</task-id><status>completed</status></task-notification>"}});
        std::fs::OpenOptions::new()
            .append(true)
            .open(sub.join("agent-h_bg_far.jsonl"))
            .unwrap()
            .write_all(format!("{bg_done}\n{end_turn}\n").as_bytes())
            .unwrap();
        let rows_both_2: BTreeSet<String> = running_helper_rows(Some(&session), "seat-c", now, &k, None).unwrap().into_keys().collect();
        let living_both_2 = living_in_app_helper_rows(&global, "seat-c", now, None).unwrap();
        assert!(!rows_both_2.contains("task/1533609"), "running_helper_rows must release after <task-notification>: {rows_both_2:?}");
        assert!(!living_both_2.contains("task/1533609"), "living_in_app_helper_rows must release after <task-notification>: {living_both_2:?}");
        assert_eq!(living_both_2, rows_both_2, "living_in_app_helper_rows and running_helper_rows must agree after bg completion");

        // Expired deadline (`subagent_cap.count_budget_s = 0.0`) holds parent-stopped helper (`h_pts`) instead of dropping it,
        // and custom `subagent_cap.interrupt_marker = ""` disables interrupt reading (`h_int` holds).
        let mut s_zero = Map::new();
        s_zero.insert("subagent_cap.count_budget_s".into(), json!(0.0));
        s_zero.insert("subagent_cap.interrupt_marker".into(), json!(""));
        let k_zero = Knobs::of(&s_zero).unwrap();
        let held_zero: BTreeSet<String> = running_helper_rows(Some(&session), "seat-c", now, &k_zero, None).unwrap().into_keys().collect();
        assert!(held_zero.contains("task/1533603"), "0s budget must fail safe (hold h_pts): {held_zero:?}");
        assert!(held_zero.contains("task/1533602"), "empty interrupt_marker must disable interrupt stop (hold h_int): {held_zero:?}");

        let _ = std::fs::remove_dir_all(&dir);
    }
}
