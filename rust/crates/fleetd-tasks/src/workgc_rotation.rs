//! The work-gc status rotation (gen3 `be82f1881098`, fabd/workgc.py `_rotate_status`, `_rotation_read`, `_rotation_lock`):
//! the kind-admitted rooms one `fab work gc` pass judges with `git status` are bounded by `work.reap.max_per_pass`, taken
//! in `(status_moved_ms, path)` order from the last applying pass's cursor, so every room is judged within
//! `ceil(N / budget)` passes. The cursor is `<common git dir>/fleet-work-gc-rotation.json`, shared with gen3's collector.
//! A preview reads it and never writes it. Moved here from fleetd-housekeeping's gc_work.rs, which ran it over every
//! registered room and judged none; the pass that judges is this crate's (crate::workgc).

use std::collections::BTreeMap;
use std::fs::OpenOptions;
use std::io::{ErrorKind, Read};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use fleetd_infra::fs::{open_no_follow, replace_atomic, LockGuard, ReplaceOptions};
use serde_json::{json, Value};

/// Gen3 `fabd/workgc.py` / `gcrun.rs` persisted rotation cursor filename under the common `.git` dir.
pub const ROTATION_FILE: &str = "fleet-work-gc-rotation.json";
/// Maximum byte length accepted for the work-gc rotation cursor snapshot (16 MiB).
pub const ROTATION_LIMIT: u64 = 16 << 20;
/// Setting key bounding how many kind-admitted rooms one pass judges with status reads.
pub const REAP_PER_PASS_KEY: &str = "work.reap.max_per_pass";

/// One room eligible for status-budget rotation, keyed by `(status_moved_ms, path)`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CandidateRoom {
    pub path: String,
    pub status_moved_ms: i64,
}

/// Persisted rotation cursor snapshot (`fleet-work-gc-rotation.json`, v1, gen3 `be82f1881098`).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Rotation {
    pub after: Option<(i64, String)>,
    pub deferred: BTreeMap<String, i64>,
}

/// Outcome of slicing one pass's status budget over candidate rooms.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RotationPass {
    pub selected: Vec<CandidateRoom>,
    pub deferred: Vec<(CandidateRoom, i64)>,
    pub max_deferred_passes: Option<i64>,
    pub next_state: Rotation,
}

impl Rotation {
    /// Read the persisted v1 rotation cursor without following symlinks or blocking on a FIFO.
    /// A missing file returns an empty default cursor; any non-regular file (symlink, directory,
    /// FIFO, device) or malformed snapshot is refused before any status read runs.
    pub fn read(path: &Path) -> Result<Self, String> {
        let p = path.display();
        let nonregular = || format!("the work-gc rotation cursor {p} is not a regular file");
        let file = match open_no_follow(path, OpenOptions::new().read(true), true) {
            Ok(f) => f,
            Err(e) if e.kind() == ErrorKind::NotFound => return Ok(Self::default()),
            Err(e) if e.kind() == ErrorKind::IsADirectory || e.raw_os_error() == Some(40) => return Err(nonregular()),
            Err(e) => return Err(format!("the work-gc rotation cursor {p} could not be read: {e}")),
        };
        if !file.metadata().map_err(|e| format!("the work-gc rotation cursor {p} stat failed: {e}"))?.is_file() {
            return Err(nonregular());
        }
        let mut raw = Vec::new();
        file.take(ROTATION_LIMIT + 1)
            .read_to_end(&mut raw)
            .map_err(|e| format!("the work-gc rotation cursor {p} read failed: {e}"))?;
        if raw.len() as u64 > ROTATION_LIMIT {
            return Err("the work-gc rotation cursor exceeds its read limit".into());
        }
        serde_json::from_slice::<Value>(&raw)
            .ok()
            .and_then(|doc| Self::decode(&doc))
            .ok_or_else(|| "the work-gc rotation cursor does not read as a v1 snapshot".to_string())
    }

    fn decode(snapshot: &Value) -> Option<Self> {
        let obj = snapshot.as_object()?;
        if obj.get("v").and_then(Value::as_i64) != Some(1) { return None; }
        let after = match obj.get("after")? {
            Value::Null => None,
            Value::Array(items) if items.len() == 2 => Some((items[0].as_i64()?, items[1].as_str()?.to_string())),
            _ => return None,
        };
        let deferred = obj.get("deferred")?.as_object()?.iter()
            .map(|(path, val)| val.as_i64().filter(|a| (1..i64::MAX).contains(a)).map(|a| (path.clone(), a)))
            .collect::<Option<BTreeMap<_, _>>>()?;
        Some(Self { after, deferred })
    }

    /// Atomically persist the v1 rotation snapshot with mode `0o600` via a sibling temp file.
    pub fn write(&self, path: &Path) -> Result<(), String> {
        let payload = json!({ "v": 1, "after": self.after, "deferred": self.deferred });
        let raw = serde_json::to_vec(&payload).map_err(|e| format!("serialize rotation cursor: {e}"))?;
        if raw.len() as u64 > ROTATION_LIMIT {
            return Err("the work-gc rotation cursor exceeds its write limit".into());
        }
        replace_atomic(path, &raw, ReplaceOptions { mode: 0o600 })
            .map_err(|e| format!("write rotation cursor {}: {e}", path.display()))
    }
}

/// Rotate candidate rooms in deterministic `(status_moved_ms, path)` order starting strictly after
/// `state.after`, wrapping around so every room is judged within `ceil(N / budget)` passes.
pub fn rotate_status(candidates: &[CandidateRoom], budget: usize, state: &Rotation) -> RotationPass {
    fn candidate_key(r: &CandidateRoom) -> (i64, &str) {
        (r.status_moved_ms, r.path.as_str())
    }
    let mut selected = candidates.to_vec();
    selected.sort_by(|a, b| candidate_key(a).cmp(&candidate_key(b)));
    if let Some((ms, ref after_path)) = state.after {
        let idx = selected.partition_point(|r| candidate_key(r) <= (ms, after_path.as_str()));
        selected.rotate_left(idx);
    }
    let omitted = selected.split_off(budget.min(selected.len()));
    let next_after = selected.last().map(|r| (r.status_moved_ms, r.path.clone())).or_else(|| state.after.clone());
    let mut deferred_ages = BTreeMap::new();
    let deferred = omitted.into_iter().map(|room| {
        let age = state.deferred.get(&room.path).copied().unwrap_or(0) + 1;
        deferred_ages.insert(room.path.clone(), age);
        (room, age)
    }).collect();
    let max_deferred_passes = deferred_ages.values().copied().max();
    RotationPass { selected, deferred, max_deferred_passes, next_state: Rotation { after: next_after, deferred: deferred_ages } }
}

/// Execute one rotation pass against `common_gitdir/fleet-work-gc-rotation.json`.
///
/// Always validates and reads the cursor BEFORE invoking `judge`; takes the exclusive `.lock` and
/// persists the updated cursor ONLY when `apply` is true, `judge` succeeds (`true`), and the state
/// changed. Dry previews (`apply == false`) never create or mutate the cursor or lock file.
pub fn run_rotation_pass<F>(
    common_gitdir: &Path,
    candidates: &[CandidateRoom],
    budget: usize,
    apply: bool,
    mut judge: F,
) -> Result<RotationPass, String>
where
    F: FnMut(&[CandidateRoom]) -> bool,
{
    let cursor = common_gitdir.join(ROTATION_FILE);
    let _lock = apply.then(|| {
        let mut lock_os = cursor.as_os_str().to_owned();
        lock_os.push(".lock");
        let lock_path = PathBuf::from(lock_os);
        LockGuard::exclusive_until(&lock_path, Instant::now() + Duration::from_secs(30), Duration::from_millis(10))
            .map_err(|e| format!("the work-gc rotation lock {} failed: {e}", lock_path.display()))
    }).transpose()?;
    let state = Rotation::read(&cursor)?;
    let pass = rotate_status(candidates, budget, &state);
    let judged = judge(&pass.selected);
    if apply && judged && pass.next_state != state {
        pass.next_state.write(&cursor)?;
    }
    Ok(pass)
}
