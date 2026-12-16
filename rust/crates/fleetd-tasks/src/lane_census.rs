//! One seat's lanes, ported from gen3 `Ledger.seat_rows` (fleetd/hooks/laneledger.py `rows`).
//!
//! The caller passes the session the hook host last saw (`transcript_path`, and `session_id` when the transcript is not
//! named for its directory). No session is gen3's own why, never an empty success. The walk reads transcripts, not the
//! process table. `seat_rows(..., full)` mirrors gen3's own `full`:
//!
//!   * the LIGHT read (`full=false`) answers only liveness and never spawns git, so a finished lane with a checkout stays
//!     UNKNOWN on its land outcome — this is the lane-end resident's per-lane tick, which must not run git per lane.
//!   * the FULL read (`full=true`) grades each finished lane's land outcome from its BRANCH before leaving it UNKNOWN, as
//!     gen3's `fleet q lanes --seat` does (`serve` reads `seat_rows(full=True)`): a tip on main reads LANDED naming the
//!     tip, a proved non-ancestor reads ENDED with its behind-count, and only a lane neither its worktree nor a transcript
//!     CWD can place (or no readable trunk) stays UNKNOWN, naming what did not read (task/13528).
//!
//! Not this read, said rather than guessed: a separate clone's ownership (`clone_root`), a transcript hint that is not
//! the checkout's own HEAD, and whether the lane's harness process is still the one that wrote the tail
//! (`harness_started`). An Antigravity session's children are read from the parent's spawn envelopes and each child's
//! descriptor/tail verdict (gen3 `subagents.agy_rows`).

use crate::record::normalize_id;
use crate::settings::{list, number, text};
use fleetd_infra::fs::{self, open_no_follow};
use serde_json::{json, Map, Value};
use std::collections::{BTreeMap, HashMap};
use std::fs::OpenOptions;
use std::io::{self, Read, Seek, SeekFrom};
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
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

/// The settings the light read uses, with gen3's shipped defaults.
#[derive(Clone, Debug)]
pub struct Knobs {
    pub live_max_age_s: f64,
    pub tail_bytes: u64,
    pub head_bytes: u64,
    pub show_s: f64,
    pub first_commit_s: f64,
    pub lane_types: Vec<String>,
    pub worktree_pattern: String,
    /// `lane_ledger.git_timeout_s`: the bound on one branch ancestry read (`merge-base --is-ancestor`, `rev-list`). A call
    /// past it reads as UNKNOWN, never a guessed verdict (gen3 `is_ancestor`'s own timeout, task/13528).
    pub git_timeout_s: f64,
    /// `lane_ledger.read_cache_bytes`: the most the kept reads of unchanged transcripts may weigh (`Kept`). 0 keeps none.
    pub read_cache_bytes: u64,
}

impl Knobs {
    /// From the state root's flat settings. A value outside its shipped range refuses the read.
    pub fn of(v: &Map<String, Value>) -> Result<Knobs, String> {
        let bytes = |key, default, min, max| -> Result<u64, String> {
            Ok(number(v, key, default, min, max)?.max(0.0) as u64)
        };
        Ok(Knobs {
            live_max_age_s: number(v, "subagent_cap.live_max_age_s", 14400.0, 60.0, 604_800.0)?,
            tail_bytes: bytes("subagent_cap.tail_bytes", 65536.0, 4096.0, 4_194_304.0)?,
            head_bytes: bytes("lane_ledger.head_bytes", 262_144.0, 4096.0, 16_777_216.0)?,
            show_s: number(v, "lane_ledger.ended_show_min", 120.0, 1.0, 1440.0)? * 60.0,
            first_commit_s: number(v, "lane_ledger.first_commit_min", 20.0, 1.0, 1440.0)? * 60.0,
            lane_types: list(v, "lane_ledger.lane_agent_types", &["builder", "fixer"])?,
            worktree_pattern: text(v, "lane_ledger.worktree_pattern", "-wt[/-]")?,
            git_timeout_s: number(v, "lane_ledger.git_timeout_s", 5.0, 1.0, 300.0)?,
            read_cache_bytes: bytes("lane_ledger.read_cache_bytes", READ_CACHE_BYTES as f64, 0.0, 1_073_741_824.0)?,
        })
    }
}

/// The subagent payload of one seat's fresh free-slots memo, or None when the memo is absent or stale
/// (gen3 `capacity.slots_memo_state` "fresh", as duty 10's `pace::Census::fresh` reads it). A memo that is there and
/// does not read is an error, said, never a silent "no session".
pub fn session_from_memo(
    path: &Path,
    seat: &str,
    now: f64,
    memo_s: f64,
    max_bytes: u64,
) -> Result<Option<Value>, String> {
    let (bytes, _) = match fs::read_no_follow(path, max_bytes, false) {
        Ok(got) => got,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(format!("{} did not read ({e})", path.display())),
    };
    let doc: Value = fleetd_infra::json::decode(&bytes)
        .map_err(|e| format!("{} does not read ({e})", path.display()))?;
    if doc["seat"].as_str().map(str::to_lowercase) != Some(seat.to_lowercase())
        || !fleetd_infra::json::py_eq_int(doc.get("v"), 1)
    {
        return Ok(None);
    }
    match doc["at"].as_f64() {
        Some(at) if (0.0..memo_s).contains(&(now - at)) => {
            Ok(doc.get("subagents").filter(|s| s.is_object()).cloned())
        }
        _ => Ok(None),
    }
}

/// Each subagent's running verdict for a session at a clock: {agent id: running, None when its tail did not read}, or
/// UNKNOWN naming why (gen3 `subagents.is_running`, which duty 10's census owns).
pub type Running<'a> = dyn Fn(&Value, f64) -> Result<BTreeMap<String, Option<bool>>, String> + 'a;

/// `(rows, why)` for one seat's session. `why` set means nothing could be read. Rows are newest spawn first.
///
/// `full` is gen3's `seat_rows(full=...)`: the LIGHT read (false) never spawns a process and answers only liveness, so a
/// finished lane stays UNKNOWN on its land outcome — that is the lane-end resident's tick, which must not run git per
/// lane. The FULL read (true) grades each finished lane's land outcome from its BRANCH before leaving it UNKNOWN
/// (task/13528), as gen3's `fleet q lanes --seat` does (`serve` reads `seat_rows(full=True)`): a tip on main reads LANDED
/// naming the tip, a proved non-ancestor reads ENDED with its behind-count, and only a lane with neither a worktree nor a
/// transcript CWD (or no readable trunk) stays UNKNOWN — naming what did not read.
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
        return agy(path, now, k);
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
    // Each row is held beside the agent it was built from: a FULL read grades a finished lane's land outcome from its
    // branch, and the agent's spawn CWD is the one repo handle that survives a cleaned-up worktree (task/13528).
    if k.read_cache_bytes == 0 {
        forget_kept();
    }
    let mut pairs: Vec<(Arc<Agent>, Value)> = Vec::new();
    for found in found {
        let ident = Ident::of(&found.meta);
        let mtime = mtime_of(&found.meta);
        // The tail and the verdict first: a stopped lane past lane_ledger.ended_show_min is left out on those alone, so its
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

/// gen3 `subagents.session_dir`.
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
    path.strip_suffix(".jsonl").map(PathBuf::from)
}

/// Normalize an agy conversation transcript path into its canonical on-disk spelling
/// (`.../<id>/.system_generated/logs/transcript.jsonl`), or return `None` when `path` does not name
/// an agy conversation transcript.
///
/// agy 1.5.30 hook payloads report `transcriptPath` as `<brain>/<id>/.system_generated/logs/<id>.jsonl`,
/// while agy writes only `<brain>/<id>/.system_generated/logs/transcript.jsonl`. Lexical `.` and `..`
/// components are resolved first so traversal cannot smuggle `..` as `<id>` or shift parent depth.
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
    let n = parts.len();
    if n < 4 || parts[n - 3..n - 1] != [".system_generated", "logs"] {
        return None;
    }
    let id = parts[n - 4];
    if id.is_empty() || id == "." || id == ".." || id.contains(['\\', '\0']) {
        return None;
    }
    let file = parts[n - 1];
    if file != "transcript.jsonl" && file.strip_suffix(".jsonl") != Some(id) {
        return None;
    }
    parts[n - 1] = "transcript.jsonl";
    let joined = parts.join("/");
    Some(if is_abs { format!("/{joined}") } else { joined })
}

/// Rewrite agy 1.5.30's hook transcript spelling (`.../<id>/.system_generated/logs/<id>.jsonl`) to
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

const AGY_MAX_BYTES: u64 = 16 << 20;
const AGY_PROOF_BYTES: u64 = 64;

/// True when the parent's subagent descriptor marks `cid` explicitly killed (`SUBAGENT_STATE_KILLED`),
/// matching gen3 `subagents._agy_killed`.
fn agy_killed(parent_dir: &Path, cid: &str) -> bool {
    let meta = parent_dir
        .join(".system_generated")
        .join("subagents")
        .join(format!("{cid}.json"));
    let Ok((bytes, _)) = fs::read_no_follow(&meta, 16_384, false) else {
        return false;
    };
    fleetd_infra::json::decode::<Value>(&bytes)
        .ok()
        .and_then(|doc| doc.get("state").and_then(Value::as_str).map(|s| s == "SUBAGENT_STATE_KILLED"))
        .unwrap_or(false)
}

/// True when an `agy` subagent transcript is still active, False when its last record is a completed tool-free
/// `PLANNER_RESPONSE`, or None when the tail could not be read (gen3 `subagents._agy_is_running`).
fn agy_is_running(child_path: &Path, k: &Knobs) -> Option<bool> {
    let (bytes, cut) = fs::read_no_follow(child_path, k.tail_bytes, true).ok()?;
    let text = String::from_utf8_lossy(&bytes);
    let mut lines: Vec<&str> = text.split('\n').collect();
    if cut && !lines.is_empty() {
        lines.remove(0);
    }
    let mut last: Option<Map<String, Value>> = None;
    for line in lines.iter().rev() {
        if line.trim().is_empty() {
            continue;
        }
        if let Ok(Value::Object(obj)) = fleetd_infra::json::decode::<Value>(line.as_bytes()) {
            last = Some(obj);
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

/// gen3 `subagents.agy_rows`: each recent child conversation spawned by an `agy` parent transcript, with its running
/// verdict read from its kill descriptor and transcript tail.
fn agy(path: &str, now: f64, k: &Knobs) -> (Vec<Value>, Option<String>) {
    let normalized = agy_transcript_of(path);
    let path = normalized.as_deref().unwrap_or(path);
    if k.read_cache_bytes == 0 {
        forget_kept();
    }
    let ids = match agy_ids_kept(Path::new(path), k) {
        Ok(ids) => ids,
        Err(why) => {
            return (
                Vec::new(),
                Some(format!("the agy subagent transcripts did not read ({why})")),
            )
        }
    };
    let parent = Path::new(path);
    let parent_dir = parent
        .parent()
        .and_then(|p| p.parent())
        .and_then(|p| p.parent());
    let brain = parent_dir.and_then(|p| p.parent());
    let mut out = Vec::new();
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
        let running = if agy_killed(parent_dir, &id) {
            Some(false)
        } else {
            agy_is_running(&child, k)
        };
        let spawned_at = st.ctime() as f64 + st.ctime_nsec() as f64 / 1e9;
        let age_s = (now - mtime).max(0.0) as i64;
        let (state, state_why) = match running {
            Some(true) => (WORKING, None),
            Some(false) => (ENDED, None),
            None => (UNKNOWN, Some(TAIL_UNREAD)),
        };
        out.push(json!({
            "id": id,
            "agent": id,
            "label": id,
            "path": child.to_string_lossy(),
            "running": running,
            "spawned_at": spawned_at,
            "mtime": mtime,
            "ended_at": (running == Some(false)).then_some(mtime),
            "age_s": age_s,
            "age_min": mins(now - spawned_at),
            "lane": true,
            "state": state,
            "state_why": state_why,
        }));
    }
    (out, None)
}

fn scan_agy_ids(bytes: &[u8], ids: &mut Vec<String>) {
    for line in String::from_utf8_lossy(bytes).lines() {
        if !line.contains("Created the following subagent:") {
            continue;
        }
        let Ok(rec) = fleetd_infra::json::decode::<Value>(line.as_bytes()) else {
            continue;
        };
        let Some(content) = rec.get("content").and_then(Value::as_str) else {
            continue;
        };
        for cid in conversation_ids(content) {
            if !ids.contains(&cid) {
                ids.push(cid);
            }
        }
    }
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
/// bytes gained since the last whole line. `read_cache_bytes == 0` bypasses the cache. Files over 16 MiB return
/// empty without reading (preserving `read_capped(path, 16 << 20)` semantics).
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
    if len > AGY_MAX_BYTES {
        return Ok(Vec::new());
    }
    let cap = k.read_cache_bytes;
    if cap == 0 {
        let mut bytes = Vec::new();
        file.take(AGY_MAX_BYTES).read_to_end(&mut bytes)?;
        let mut ids = Vec::new();
        scan_agy_ids(&bytes, &mut ids);
        return Ok(ids);
    }
    let ident = Ident::of(&meta);
    let prior = kept(cap, |c| c.hit_agy(path, ident));
    if let Some(AgyHit::Exact(ids)) = prior {
        return Ok(ids);
    }
    let (mut cursor, mut ids) = match prior {
        Some(AgyHit::Append { cursor, proof, ids })
            if cursor <= len
                && read_proof(&mut file, cursor).ok().as_deref() == Some(proof.as_slice()) =>
        {
            (cursor, ids)
        }
        _ => (0u64, Vec::new()),
    };
    let chunk_start = cursor;
    file.seek(SeekFrom::Start(chunk_start))?;
    let mut chunk = Vec::new();
    (&mut file).take(AGY_MAX_BYTES.saturating_sub(chunk_start)).read_to_end(&mut chunk)?;
    scan_agy_ids(&chunk, &mut ids);
    if let Some(last_nl) = chunk.iter().rposition(|&b| b == b'\n') {
        cursor = chunk_start.saturating_add((last_nl + 1) as u64);
    }
    let proof_start = cursor.saturating_sub(AGY_PROOF_BYTES);
    let proof = if proof_start >= chunk_start {
        let lo = (proof_start - chunk_start) as usize;
        let hi = (cursor - chunk_start) as usize;
        chunk[lo..hi].to_vec()
    } else {
        read_proof(&mut file, cursor).unwrap_or_default()
    };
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
        for e in rd {
            let e = e.map_err(|err| {
                format!(
                    "the session's subagent folder did not read ({}): {err}",
                    folder.display()
                )
            })?;
            let name = e.file_name().to_string_lossy().into_owned();
            if !(name.starts_with("agent-") && name.ends_with(".jsonl")) {
                continue;
            }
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
            let ident = if meta.ino() == 0 {
                e.path().to_string_lossy().into_owned()
            } else {
                format!("{}:{}", meta.dev(), meta.ino())
            };
            if seen.contains_key(&ident) {
                continue;
            }
            seen.insert(ident, ());
            let id = format!(
                "{prefix}{}",
                &name["agent-".len()..name.len() - ".jsonl".len()]
            );
            out.push(Found {
                id,
                path: e.path(),
                meta,
            });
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
    /// The spawn CWD the transcript's first record names (gen3 `Agent.load` `self.cwd`). The ONE handle that survives its
    /// worktree: a lane whose checkout was cleaned up still shares its repo's object store and refs, so its branch can be
    /// graded against main through any checkout of the same repo (task/13528).
    cwd: Option<String>,
}

/// One transcript's agent, and whether every read under it answered (`whole`): a read or parse that failed reads as
/// nothing here, as gen3's does, but is never kept, so the next call reads again.
fn load(id: &str, path: &Path, head_bytes: u64) -> (Agent, bool) {
    let meta_path = path.with_extension("meta.json"); // agent-x.jsonl -> agent-x.meta.json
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
    let head = match read_capped(path, head_bytes) {
        Ok(Some(b)) => b,
        Ok(None) => Vec::new(),
        Err(_) => {
            whole = false;
            Vec::new()
        }
    };
    let text = String::from_utf8_lossy(&head);
    let first = text.split('\n').next().unwrap_or("");
    let rec = fleetd_infra::json::decode::<Value>(first.as_bytes()).unwrap_or_else(|_| {
        whole &= head.is_empty();
        Value::Null
    });
    let mut spawned = rec.get("timestamp").and_then(Value::as_str).and_then(epoch);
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
    (agent, whole)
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
/// What one kept transcript costs beyond the strings it holds: its path key, the map slot, the two Arcs.
const ENTRY_OVERHEAD: usize = 256;

/// A file's identity as the census keeps a read against it: (dev, ino, len, mtime_ns, ctime_ns). A file whose identity
/// has not moved is taken to hold the bytes it held, as the task record's `proved_id` takes its ledger.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
struct Ident([i64; 5]);

impl Ident {
    fn of(m: &std::fs::Metadata) -> Ident {
        let ns = |s: i64, n: i64| s.saturating_mul(1_000_000_000).saturating_add(n);
        Ident([m.dev() as i64, m.ino() as i64, m.len() as i64, ns(m.mtime(), m.mtime_nsec()), ns(m.ctime(), m.ctime_nsec())])
    }
}

/// What the census last read of one transcript, under the identity it read it at: its tail's facts, and its agent with
/// the identity of the meta.json beside it (None: none was there). A read that did not answer is never kept.
struct Entry {
    ident: Ident,
    /// The (head_bytes, tail_bytes) it was read under: a moved setting reads again.
    bounds: (u64, u64),
    facts: Option<Arc<Said>>,
    agent: Option<(Option<Ident>, Arc<Agent>)>,
    weight: usize,
    used: u64,
}

impl Entry {
    fn reweigh(&mut self, path: &Path) -> usize {
        let facts = self.facts.as_ref().map_or(0, |f| f.text.as_ref().map_or(0, String::len) + f.at.as_ref().map_or(0, String::len));
        self.weight = ENTRY_OVERHEAD + path.as_os_str().len() + facts + self.agent.as_ref().map_or(0, |(_, a)| a.weight());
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

/// The lane census's kept reads (079e7cf6 #4): each call read a 256 KiB head and a 64 KiB tail of every live subagent
/// transcript, 330 MB a call on the hub, though gen3 reads a head "once per agent; kept, never read again"
/// (`lane_ledger.head_bytes`). Keyed by path; one per front, shared by every seat's read and by the light and full reads.
/// Bounded by `lane_ledger.read_cache_bytes`, the least recently used read leaving first.
#[derive(Default)]
struct Kept {
    entries: HashMap<PathBuf, Entry>,
    agy: HashMap<PathBuf, AgyEntry>,
    bytes: usize,
    clock: u64,
}

static KEPT: Mutex<Option<Kept>> = Mutex::new(None);

/// `f` over the kept reads, trimmed to `cap` bytes first, so a lowered `lane_ledger.read_cache_bytes` holds at the next
/// read, never only at the next keep. A cap of 0 never comes here: it reads around the cache (`forget_kept`).
fn kept<T>(cap: u64, f: impl FnOnce(&mut Kept) -> T) -> T {
    let mut held = KEPT.lock().unwrap_or_else(|e| e.into_inner());
    let c = held.get_or_insert_with(Kept::default);
    c.trim(cap);
    f(c)
}

/// `lane_ledger.read_cache_bytes` 0, the rollback: drop whatever the cache held, so nothing it kept answers again.
fn forget_kept() {
    *KEPT.lock().unwrap_or_else(|e| e.into_inner()) = None;
}

impl Kept {
    /// Drop the least recently used reads until what is kept weighs at most `cap` bytes.
    fn trim(&mut self, cap: u64) {
        while self.bytes as u64 > cap {
            let old_e = self.entries.iter().min_by_key(|(_, e)| e.used).map(|(p, e)| (p.clone(), e.used));
            let old_a = self.agy.iter().min_by_key(|(_, e)| e.used).map(|(p, e)| (p.clone(), e.used));
            match (old_e, old_a) {
                (Some((pe, ue)), Some((pa, ua))) => {
                    if ue <= ua {
                        if let Some(gone) = self.entries.remove(&pe) {
                            self.bytes = self.bytes.saturating_sub(gone.weight);
                        }
                    } else if let Some(gone) = self.agy.remove(&pa) {
                        self.bytes = self.bytes.saturating_sub(gone.weight);
                    }
                }
                (Some((pe, _)), None) => {
                    if let Some(gone) = self.entries.remove(&pe) {
                        self.bytes = self.bytes.saturating_sub(gone.weight);
                    }
                }
                (None, Some((pa, _))) => {
                    if let Some(gone) = self.agy.remove(&pa) {
                        self.bytes = self.bytes.saturating_sub(gone.weight);
                    }
                }
                (None, None) => break,
            }
        }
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

    /// The entry for `path` read at `ident` under `bounds`, touched; None when there is none or it was read otherwise.
    fn hit(&mut self, path: &Path, ident: Ident, bounds: (u64, u64)) -> Option<&Entry> {
        self.clock += 1;
        let clock = self.clock;
        let e = self.entries.get_mut(path).filter(|e| e.ident == ident && e.bounds == bounds)?;
        e.used = clock;
        Some(e)
    }

    /// Keep what `fill` puts in `path`'s entry at `ident`, a stale entry started over, then trim to `cap` bytes.
    fn keep(&mut self, path: &Path, ident: Ident, bounds: (u64, u64), cap: u64, fill: impl FnOnce(&mut Entry)) {
        self.clock += 1;
        let clock = self.clock;
        let e = self.entries.entry(path.to_path_buf()).or_insert_with(|| Entry { ident, bounds, facts: None, agent: None, weight: 0, used: 0 });
        if e.ident != ident || e.bounds != bounds {
            *e = Entry { ident, bounds, facts: None, agent: None, weight: e.weight, used: 0 };
        }
        e.used = clock;
        fill(e);
        let before = e.weight;
        let after = e.reweigh(path);
        self.bytes = self.bytes.saturating_sub(before).saturating_add(after);
        self.trim(cap);
    }
}

/// The transcript's tail facts: kept when its identity has not moved, else read (and kept when the read answered).
/// With `lane_ledger.read_cache_bytes` 0 it is read every time and nothing is kept.
fn kept_facts(path: &Path, ident: Ident, k: &Knobs) -> Option<Arc<Said>> {
    let cap = k.read_cache_bytes;
    if cap == 0 {
        return tail_facts(path, k).map(Arc::new);
    }
    let bounds = (k.head_bytes, k.tail_bytes);
    if let Some(facts) = kept(cap, |c| c.hit(path, ident, bounds).and_then(|e| e.facts.clone())) {
        return Some(facts);
    }
    let facts = Arc::new(tail_facts(path, k)?);
    kept(cap, |c| c.keep(path, ident, bounds, cap, |e| e.facts = Some(Arc::clone(&facts))));
    Some(facts)
}

/// The transcript's agent: kept when neither it nor its meta.json moved, else read (and kept when every read answered).
/// With `lane_ledger.read_cache_bytes` 0 it is read every time and nothing is kept.
fn kept_agent(id: &str, path: &Path, ident: Ident, k: &Knobs) -> Arc<Agent> {
    let cap = k.read_cache_bytes;
    if cap == 0 {
        return Arc::new(load(id, path, k.head_bytes).0);
    }
    let bounds = (k.head_bytes, k.tail_bytes);
    let meta = match std::fs::symlink_metadata(path.with_extension("meta.json")) {
        Ok(m) => Some(Some(Ident::of(&m))),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Some(None),
        Err(_) => None,
    };
    if let Some(meta) = meta {
        let hit = kept(cap, |c| {
            c.hit(path, ident, bounds).and_then(|e| e.agent.as_ref().filter(|(m, _)| *m == meta).map(|(_, a)| Arc::clone(a)))
        });
        if let Some(agent) = hit {
            return agent;
        }
    }
    let (agent, whole) = load(id, path, k.head_bytes);
    let agent = Arc::new(agent);
    if let (Some(meta), true) = (meta, whole) {
        kept(cap, |c| c.keep(path, ident, bounds, cap, |e| e.agent = Some((meta, Arc::clone(&agent)))));
    }
    agent
}

fn tail_facts(path: &Path, k: &Knobs) -> Option<Said> {
    let (bytes, cut) = fs::read_no_follow(path, k.tail_bytes, true).ok()?;
    let text = String::from_utf8_lossy(&bytes);
    let mut lines: Vec<&str> = text.split('\n').collect();
    if cut {
        lines.remove(0);
    }
    Some(tail_walk(&lines))
}

fn tail_walk(lines: &[&str]) -> Said {
    let mut said_text = None;
    let mut said_at = None;
    for line in lines {
        let Ok(rec) = fleetd_infra::json::decode::<Value>(line.as_bytes()) else {
            continue;
        };
        if rec.get("type").and_then(Value::as_str) != Some("assistant") {
            continue;
        }
        if let Some(ts) = rec.get("timestamp").and_then(Value::as_str) {
            said_at = Some(ts.to_owned());
        }
        if let Some(body) = assistant_text(&rec) {
            said_text = Some(body);
        }
    }
    Said {
        text: said_text,
        at: said_at,
    }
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
            // gen3 `_row`: an unlocated named lane reads no owned branch from the parent checkout (refs are refused for an
            // unlocated lane), so the LIGHT read leaves it UNKNOWN here — this must stay byte-identical to gen3. The FULL
            // read recovers the repo from the spawn CWD and grades the branch in `grade_land`, below (task/13528).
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

/// The trunk reference a repo grades against (gen3 `base_branch`): `main` when it is there, else the origin default, else
/// `master`, else `main`. A ref that does not resolve is not a trunk: the caller reads the grading as unread, never a NO.
fn trunk_of(git: &crate::git::Git, common: &Path) -> Option<String> {
    let has = |args: &[&str]| git.call(common, args, crate::git::How { read: true, ..Default::default() }).ok();
    if has(&["rev-parse", "--verify", "-q", "refs/heads/main"]) {
        return Some("refs/heads/main".into());
    }
    for r in ["refs/remotes/origin/main", "refs/heads/master", "refs/remotes/origin/master"] {
        if has(&["rev-parse", "--verify", "-q", r]) {
            return Some(r.into());
        }
    }
    None
}

/// One `merge-base --is-ancestor <tip> <trunk>` in `common` (gen3 `is_ancestor`, run as `git --git-dir <common> merge-base`
/// in `common`): `Some(true)` an ancestor, `Some(false)` a proved non-ancestor, `None` the read did not answer (rc not 0/1,
/// or the call did not run). A failed read is never a cached negative.
fn is_ancestor(git: &crate::git::Git, common: &Path, tip: &str, trunk: &str) -> Option<bool> {
    let ran = git.call(common, &["merge-base", "--is-ancestor", tip, trunk], crate::git::How { read: true, ..Default::default() });
    match ran.code {
        0 => Some(true),
        1 => Some(false),
        _ => None,
    }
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
            return Err(());
        }
        let mut parts = ran.out.split_whitespace();
        let left = parts.next().and_then(|s| s.parse::<u64>().ok()).ok_or(())?;
        let right = parts.next().and_then(|s| s.parse::<u64>().ok()).ok_or(())?;
        Ok((left, right))
    })
    .ok()
    .map(|(left, _)| left)
}

/// The repo a finished lane's branch can be graded in when its worktree is gone: the row's own `common` (a worktree that
/// still reads sets it), else the common git dir of the spawn CWD the transcript named (gen3 `Agent.load`
/// `common_of_checkout(self.cwd)`). `None` means neither a worktree nor a cwd placed this lane — nothing to grade in.
fn grade_repo(row: &Map<String, Value>, agent: &Agent) -> Option<PathBuf> {
    if let Some(common) = row.get("common").and_then(Value::as_str).filter(|c| !c.is_empty()) {
        return Some(PathBuf::from(common));
    }
    let cwd = Path::new(agent.cwd.as_deref()?);
    let gitdir = gitdir_of(cwd)?;
    Some(commondir_of(&gitdir))
}

/// Grade a FINISHED lane's land outcome from its BRANCH before leaving it UNKNOWN (task/13528). gen3's `fleet q lanes
/// --seat` reads `seat_rows(full=True)`, whose `_landed_for`/`_landed_by_ancestry`/`_cherry_for` ask the branch's ancestry
/// of main: a tip on main is LANDED with that tip named; a tip proved off main is a definite negative (ENDED); the branch
/// is read from the checkout the row's worktree or the transcript's CWD names, so a lane whose worktree was cleaned up is
/// still graded. Only when neither a worktree nor a cwd places the lane, or no readable trunk can grade the tip, does the
/// row stay UNKNOWN — and then the why names what did not read. This narrows UNKNOWN; it never turns a failed read into a
/// verdict, and never calls an ancestor out of a read that did not answer.
fn grade_land(row: &mut Value, agent: &Agent, k: &Knobs) {
    // Only a FINISHED lane is graded: a running lane's land outcome is not yet a question, and an unbound clone's
    // ownership is unproven so neither a positive nor a negative is this read's to say (gen3's `clone_unbound` arm). A row
    // a full read already placed keeps that placement; a row with no work of its own (`made`/`kept`/`branch_tip` all empty
    // and no branch to read) has nothing main could be short of and stays as it judged.
    if row.get("running").and_then(Value::as_bool) != Some(false)
        || row.get("clone_unbound").and_then(Value::as_bool) == Some(true)
        || row.get("placed").and_then(Value::as_bool) == Some(true)
    {
        return;
    }
    // The grading repo: the row's own `common` (a worktree that still reads sets it), else the common git dir of the spawn
    // CWD the transcript named (gen3 `_row`'s `agent.common`, which `Agent.load` derives from `cwd`). This is the ONE handle
    // that survives a cleaned-up worktree, and it is why the named-unread arm below is gradable rather than doomed. With
    // neither, nothing can place the lane: it keeps its UNKNOWN.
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
    // Record the placement and the graded tip, so a reader sees the proof (gen3 `_place` sets `placed`/`common`;
    // `landed_tip`/`landed_why`/`landed_on` name the tip and the main it reached).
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
            // A PROVED negative: `merge-base --is-ancestor` answered 1, so the branch is not on main. This is gen3's
            // ENDED — a definite non-landing, never UNKNOWN. The behind-count is what a reader sees beside the sha.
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

/// gen3 `laneledger._dirty_for`: bounded per-call `git status --porcelain=v1 -z --untracked-files=normal` over each
/// existing lane worktree in a full read. Unreadable trees stay null (UNKNOWN), never zero.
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
    let packed = read_text(&common.join("packed-refs"), 1 << 20).unwrap_or_default();
    for line in packed.lines() {
        let mut parts = line.splitn(2, ' ');
        let sha = parts.next().unwrap_or("");
        let name = parts.next().unwrap_or("").trim();
        if name == reference
            && (40..=64).contains(&sha.len())
            && sha.chars().all(|c| c.is_ascii_hexdigit())
        {
            return Some(sha.to_owned());
        }
    }
    None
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

/// gen3 laneledger.py `_epoch`: `float(calendar.timegm(time.strptime(ts[:19], "%Y-%m-%dT%H:%M:%S")))`.
fn epoch(ts: &str) -> Option<f64> {
    fleetd_infra::time::strptime_head_epoch(ts).map(|s| s as f64)
}

fn class_of(text: &str) -> Option<String> {
    for line in text.lines() {
        let t = line.trim_start();
        let rest = t
            .strip_prefix("CLASS:")
            .or_else(|| t.strip_prefix("class:"))?;
        let rest = rest.trim_start().trim_start_matches('`');
        let word: String = rest
            .chars()
            .take_while(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || *c == '-')
            .collect();
        if word.len() >= 3
            && word
                .chars()
                .next()
                .is_some_and(|c| c.is_ascii_alphanumeric())
        {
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

    /// Duty 10's census as the front's composition binds it: the running verdicts this read takes.
    fn planner() -> impl Fn(&Value, f64) -> Result<BTreeMap<String, Option<bool>>, String> {
        let census = std::sync::Mutex::new(fleetd_planner::census::Census::default());
        let k = fleetd_planner::census::Knobs {
            live_max_age_s: 14400.0,
            tail_bytes: 65536,
            notify_window_bytes: 67_108_864,
            notify_scan_max: 64,
            stop_statuses: ["completed", "failed", "killed", "stopped"].map(String::from).to_vec(),
            interrupt_marker: "[Request interrupted by user".into(),
            waiting_marker: "background work of its own still running".into(),
            count_budget_s: 30.0,
            shell_search_max: 400,
            shell_snapshot_s: 2.0,
            shell_memo_max: 4096,
        };
        move |payload: &Value, now: f64| census.lock().unwrap_or_else(|p| p.into_inner()).running(payload, now, &k)
    }

    #[test]
    fn epoch_reads_the_oracle_clock() {
        assert_eq!(epoch("2023-11-14T22:13:20.000Z"), Some(1_700_000_000.0));
    }

    #[test]
    fn a_seat_with_no_session_names_that() {
        let k = Knobs::of(&Map::new()).unwrap();
        let (rows, why) = seat_rows(None, "lead", 1_700_000_000.0, &k, false, &planner());
        assert!(rows.is_empty());
        assert_eq!(
            why.as_deref(),
            Some(
                "no live session of lead is known to this resident (it has fired no hook since the resident started)"
            )
        );
    }

    /// The light read against gen3 `Ledger.seat_rows` on this fixture (fab job_f061564e50c4d251d75e0df7).
    #[test]
    fn light_read_matches_gen3_seat_rows() {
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
            "CLASS: cure\nWork task/12345 on lane/census-young\n",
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
        let (rows, why) = seat_rows(None, "missing", now, &k, false, &planner());
        assert!(rows.is_empty());
        assert_eq!(
            why.as_deref(),
            Some("no live session of missing is known to this resident (it has fired no hook since the resident started)")
        );
        let bare = json!({"transcript_path": ""});
        let (rows, why) = seat_rows(Some(&bare), "bare", now, &k, false, &planner());
        assert!(rows.is_empty() && why.as_deref() == Some("no session transcript for this seat"));
        let agy = json!({"transcript_path": dir.join("brain/conv/.system_generated/logs/transcript.jsonl").to_string_lossy(), "session_id": "conv"});
        let (rows, why) = seat_rows(Some(&agy), "agy", now, &k, false, &planner());
        assert!(rows.is_empty() && why.is_none(), "{why:?}");

        let lead =
            json!({"session_id": "sess", "transcript_path": parent_path(&proj).to_string_lossy()});
        let (rows, why) = seat_rows(Some(&lead), "lead", now, &k, false, &planner());
        assert!(why.is_none(), "{why:?}");
        let ids: Vec<&str> = rows.iter().filter_map(|r| r["agent"].as_str()).collect();
        assert_eq!(
            ids,
            ["reader", "meta", "young", "stopped", "named", "ended", "git"]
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
            Some("task/12345"),
            Some("cure"),
            Some("lane/census-young"),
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

    /// A lane whose worktree is GONE still grades its land outcome from its BRANCH before answering UNKNOWN (task/13528).
    /// The light read's own doc says a finished lane with a checkout "stays UNKNOWN on its land outcome" because gen3's
    /// light read never reads main — but gen3's `fleet q lanes --seat` (lane_ledger.py `serve` → `seat_rows(full=True)`)
    /// DOES grade: `_landed_for`/`_landed_by_ancestry`/`_cherry_for` ask `merge-base --is-ancestor` whether the lane's own
    /// branch tip is on main, from the checkout the transcript's CWD names when the worktree itself is gone. gen5 ported
    /// only the full=False light read and never grades, so a cleaned-up lane reads `UNKNOWN (the named worktree did not
    /// read ...)` even when its branch is on main — the bug this fixes.
    ///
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
        // A real repo: `main` with a base commit, a `lane/landed` branch merged ff into main, and a `lane/open` branch left
        // off main. Both branches are created and their worktree never sits in a directory a lane names (the lanes below
        // name `-wt/...` paths that do NOT exist), so the worktree is GONE and only the transcript CWD (the repo) remains.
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
        // `lane/open` branches off main and gains its own commit, so main never contains it (a proved non-ancestor), and
        // main then moves ahead of it by one commit so the behind-count is a real number (1), not 0.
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
        let (rows, why) = seat_rows(Some(&lead), "lead", NOW as f64, &k, true, &planner());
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
        // main holds one commit ('after') that lane/open lacks -> behind 1.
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
        let (agent, _) = load("utf8", &path, 65_536);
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

        // Recognition: accept canonical, hook <id>.jsonl, and normalized ./.. forms; reject non-matching and `..` as <id>.
        assert!(is_agy(&canonical_s));
        assert!(is_agy(&hook_s));
        assert!(is_agy(&dotdot_s));
        assert!(!is_agy(&other_s));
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
        let spawn = json!({"content": format!("Created the following subagent: {}", json!({"conversationId": "child-cid-1"}))});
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
            let line = json!({"content": format!("Created the following subagent: {}", json!({"conversationId": cid}))});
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

        let _ = std::fs::remove_dir_all(&dir);
    }
}
