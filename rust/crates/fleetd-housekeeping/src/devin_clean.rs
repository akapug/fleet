//!   (a) list dead conversations (unnamed by any live or archived seat record AND untouched >= clean_idle_days);
//!   (b) copy store (`sessions.db`, `-wal`, `-shm`) to `<backup_root>/<YYYYMMDD>` (never overwriting or deleting
//!   any existing backup), write `META.json` + `SHA256`, chmod `0400`, fsync;
//!   (c) verify copy matches (exact `SHA256` manifest, byte-for-byte match against live store, SQLite `PRAGMA
//!   quick_check` and full per-table kept-row snapshot on the backup copy);
//!   (d) verify no writer has the store open (if busy, defer cleanly — never stop any agent), open rw + write
//!   `PAUSED` state (with owner PID, backup dir, dead IDs, original modes) + `0400` backstop + re-check writers;
//!   (e) inside `BEGIN IMMEDIATE`, recompute the dead list and verify it matches step (a) identically, and verify
//!   the live store snapshot matches the checked copy;
//!   (f) delete dead conversations across all known session tables and `sessions` in one SQLite transaction;
//!   (g) compare EVERY kept row of EVERY table against the checked copy and run `PRAGMA foreign_key_check` before
//!   `COMMIT`;
//!   (h) run `PRAGMA quick_check`;
//!   (i) `VACUUM` + `PRAGMA wal_checkpoint(TRUNCATE)` to give space back, re-verify `quick_check`, kept rows, and
//!   backup integrity, then restore file modes (`VERIFIED` -> `RELEASED`).
//!
//! Crash & post-COMMIT safety:
//! - At the start of every pass, `recover_paused` checks for any `PAUSED` state left by a dead `fleetd` PID: if the
//!   store passes `quick_check`, every kept row matches the checked copy, and either all dead IDs are still present
//!   (rolled back) or all are gone (committed), it restores modes and marks `RELEASED`; anything else stays shut.
//! - After `COMMIT`, only `quick_check`, `compare-kept`, and backup integrity failures keep the store shut (`0400`);
//!   harmless space-reclaim failures (`VACUUM` ENOSPC, WAL busy, newly started writer) release the store once the
//!   three critical integrity checks pass.

use fleetd_infra::crypto::{blake3_hash, hex_encode, sha256, sha256_file};
use fleetd_infra::fs::{open_no_follow, read_regular, sync_dir};
use fleetd_infra::time::UtcTimestamp;
use rusqlite::config::DbConfig;
use rusqlite::types::ValueRef;
use rusqlite::{Connection, OpenFlags};
use serde_json::{json, Value};
use std::collections::{BTreeMap, BTreeSet};
use std::fs::{self, OpenOptions, Permissions};
use std::io::{self, Read, Write};
use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::time::Duration;

const CLEAN_PUSH_KIND: &str = "milestone";
const STEP_SOURCE: &str = "devin-stores";
const DAY_S: f64 = 86_400.0;
const ID_WORD: &str = r"[a-z0-9]+(?:-[a-z0-9]+)+";
const FULL_ID_WORD: &str = r"^[a-z0-9]+(?:-[a-z0-9]+)+$";
const SIDES: [&str; 3] = ["", "-wal", "-shm"];
const COPY_BUF: usize = 1 << 20;

/// Every Devin CLI table that hangs on `session_id` (verified against `devin-sessions-run-1224.sh` and live schema).
/// An unknown table with a `session_id` column fails closed before any deletion.
const KNOWN_SESSION_TABLES: [&str; 7] = [
    "live_row_times",
    "message_nodes",
    "prompt_history",
    "rendered_commits",
    "session_window_tools",
    "subagent_heads",
    "tool_call_state",
];

pub type OwnerPushFn = Box<dyn Fn(&str, &str, &str) -> bool>;
/// The front's notifier (`notify_cli::owner_push`: global, body, title, kind, source, reference), handed in by the
/// program above: this crate does not link the one that holds it.
pub type OwnerPushDoor = std::sync::Arc<dyn Fn(&Path, &str, &str, &str, &str, Option<&str>) -> bool + Send + Sync>;
pub type RecheckClockFn = Box<dyn Fn() -> f64>;
pub type WriterCheckFn = Box<dyn Fn(&Path) -> Result<Vec<String>, String>>;
pub type AfterCopyFn = Box<dyn Fn(&Path, &Path)>;
pub type BeforeRelistFn = Box<dyn Fn(&Path)>;
pub type PidAliveFn = Box<dyn Fn(u32) -> Result<bool, String>>;
pub type AfterCommitFn = Box<dyn Fn(&Path, &Path)>;

/// Environment and injectable seams for the monthly clean pass (`CleanEnv::live` in `gc_loop`, temp fixture in tests).
pub struct CleanEnv {
    pub backup_root: PathBuf,
    pub proc_root: PathBuf,
    pub min_free_bytes: u64,
    pub sqlite_tmp_dir: Option<PathBuf>,
    pub owner_push: OwnerPushFn,
    pub recheck_now: Option<RecheckClockFn>,
    pub check_writers: Option<WriterCheckFn>,
    pub after_copy: Option<AfterCopyFn>,
    pub before_relist: Option<BeforeRelistFn>,
    pub is_pid_alive: Option<PidAliveFn>,
    pub after_commit: Option<AfterCommitFn>,
    pub force_vacuum_err: Option<String>,
}

/// Default monthly backup root: `/work/<uid>/backups/devin-sessions`, resolved from the running process's uid.
fn default_backup_root() -> PathBuf {
    let uid = fs::metadata("/proc/self").map(|m| m.uid()).unwrap_or(1000);
    PathBuf::from("/work")
        .join(uid.to_string())
        .join("backups")
        .join("devin-sessions")
}

impl CleanEnv {
    /// Live production environment for the resident gc loop.
    pub fn live(global: &Path, push: OwnerPushDoor) -> Self {
        let push_global = global.to_path_buf();
        Self {
            backup_root: default_backup_root(),
            proc_root: PathBuf::from("/proc"),
            min_free_bytes: 60_000_000_000,
            sqlite_tmp_dir: None,
            owner_push: Box::new(move |body, title, reference| {
                push(
                    &push_global,
                    body,
                    title,
                    CLEAN_PUSH_KIND,
                    STEP_SOURCE,
                    Some(reference),
                )
            }),
            recheck_now: None,
            check_writers: None,
            after_copy: None,
            before_relist: None,
            is_pid_alive: None,
            after_commit: None,
            force_vacuum_err: None,
        }
    }
}

#[derive(Debug, Clone)]
pub(crate) struct CleanDone {
    pub deleted: usize,
    pub kept: usize,
    pub before_bytes: u64,
    pub after_bytes: u64,
    pub backup_dir: PathBuf,
    /// Present when a harmless post-COMMIT space-reclaim step failed; the store was still verified and released.
    pub space_not_reclaimed: Option<String>,
}

#[derive(Debug, Clone)]
pub(crate) enum CleanOutcome {
    /// Zero conversations met both rules (unnamed and untouched >= clean_idle_days); store untouched, no copy made.
    NoneDue { conversations: usize, named: usize },
    /// A writer currently holds the store open; deferred to wait for Devin's next pause (no agent stopped).
    Busy { holders: Vec<String>, dead_count: usize, made_copy: bool, backup_dir: Option<PathBuf> },
    /// Monthly clean completed, verified, and released.
    Cleaned(CleanDone),
}

/// Structured failure from cleaning or dead-PID recovery so callers report exact commit/shut/copy facts truthfully.
#[derive(Debug, Clone)]
pub(crate) struct CleanFailure {
    pub stage: &'static str,
    pub why: String,
    pub made_copy: bool,
    pub backup_dir: Option<PathBuf>,
    pub committed_deleted: Option<usize>,
    pub store_shut: bool,
}

impl CleanFailure {
    pub(crate) fn pre_copy(stage: &'static str, why: String) -> Self {
        Self { stage, why, made_copy: false, backup_dir: None, committed_deleted: None, store_shut: false }
    }

    fn pre_commit(stage: &'static str, why: String, backup_dir: PathBuf) -> Self {
        Self { stage, why, made_copy: true, backup_dir: Some(backup_dir), committed_deleted: None, store_shut: false }
    }

    fn post_commit_shut(stage: &'static str, why: String, backup_dir: PathBuf, gone: usize) -> Self {
        Self { stage, why, made_copy: true, backup_dir: Some(backup_dir), committed_deleted: Some(gone), store_shut: true }
    }
}

/// Outcome of inspecting `backup_root` for any `PAUSED` state left behind by a dead `fleetd` PID.
#[derive(Debug, Clone)]
pub(crate) enum RecoveryOutcome {
    /// No dead-PID `PAUSED` state found for this store.
    None,
    /// Dead-PID `PAUSED` state verified rolled back (all dead IDs still present, kept rows match backup, quick_check ok).
    RecoveredRolledBack { backup_dir: PathBuf, line: String },
    /// Dead-PID `PAUSED` state verified committed (all dead IDs gone, kept rows match backup, quick_check ok).
    RecoveredCommitted {
        backup_dir: PathBuf,
        deleted: usize,
        kept: usize,
        before_bytes: u64,
        after_bytes: u64,
        line: String,
    },
}

#[derive(Debug)]
struct DeadList {
    dead: BTreeSet<String>,
    total_sessions: usize,
    named_sessions: usize,
}

/// Per-table, per-session (or `"="` for non-session tables) row count and order-independent 128-bit sum of row hashes.
type StoreShot = BTreeMap<String, BTreeMap<String, (u64, u128)>>;

struct StoreMeta {
    dev: u64,
    ino: u64,
    modes: BTreeMap<String, u32>,
}

struct StateRecord<'a> {
    state: &'a str,
    what: &'a str,
    store: &'a Path,
    meta: &'a StoreMeta,
    dead_sha: &'a str,
    dead_ids: &'a BTreeSet<String>,
    backup_dir: &'a Path,
    before_bytes: u64,
    now: f64,
}

/// Inspect `env.backup_root` at the start of a pass for any `PAUSED` (or un-released `VERIFIED`) state belonging to
/// `store` whose owner PID is dead. If `quick_check` passes, every kept row matches the checked copy, and either all
/// recorded `dead_ids` are still present (rolled back) or all are gone (committed), restore original modes and mark
/// `RELEASED`. Anything else stays shut (`0400`) and returns `Err(CleanFailure { store_shut: true, .. })`.
pub(crate) fn recover_paused(
    store: &Path,
    now: f64,
    env: &CleanEnv,
) -> Result<RecoveryOutcome, CleanFailure> {
    if !env.backup_root.is_dir() {
        return Ok(RecoveryOutcome::None);
    }
    let store_str = store.to_string_lossy();
    let entries = match fs::read_dir(&env.backup_root) {
        Ok(rd) => rd,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(RecoveryOutcome::None),
        Err(e) => {
            return Err(CleanFailure {
                stage: "recover-paused",
                why: format!("cannot read backup root {}: {e}", env.backup_root.display()),
                made_copy: false,
                backup_dir: None,
                committed_deleted: None,
                store_shut: is_store_shut(store),
            });
        }
    };

    let mut paused: Vec<(f64, PathBuf, Value)> = Vec::new();
    for entry in entries {
        let Ok(entry) = entry else { continue };
        let path = entry.path();
        if !path.extension().is_some_and(|x| x == "state") {
            continue;
        }
        let Ok(bytes) = read_regular(&path) else { continue };
        let Ok(doc) = serde_json::from_slice::<Value>(&bytes) else { continue };
        let st = doc.get("state").and_then(Value::as_str).unwrap_or("");
        if (st == "PAUSED" || st == "VERIFIED") && doc.get("db").and_then(Value::as_str) == Some(store_str.as_ref()) {
            let at = doc.get("at").and_then(Value::as_f64).unwrap_or(0.0);
            paused.push((at, path, doc));
        }
    }
    if paused.is_empty() {
        return Ok(RecoveryOutcome::None);
    }
    paused.sort_by(|a, b| b.0.total_cmp(&a.0));
    let (_, state_path, doc) = paused.remove(0);

    let state_kind = doc.get("state").and_then(Value::as_str).unwrap_or("PAUSED");
    let pid = doc.get("pid").and_then(Value::as_u64).and_then(|v| u32::try_from(v).ok());
    let backup_dir = doc
        .get("backup_dir")
        .and_then(Value::as_str)
        .map(PathBuf::from)
        .unwrap_or_else(|| {
            let s = state_path.to_string_lossy();
            PathBuf::from(s.strip_suffix(".state").unwrap_or(&s))
        });
    let shut_err = |why: String, committed: Option<usize>| CleanFailure {
        stage: "recover-paused",
        why,
        made_copy: false,
        backup_dir: Some(backup_dir.clone()),
        committed_deleted: committed,
        store_shut: is_store_shut(store),
    };

    let Some(owner_pid) = pid else {
        return Err(shut_err(
            format!("state {} has no owner pid; manual look required", state_path.display()),
            None,
        ));
    };
    match check_pid_alive(env, owner_pid) {
        Ok(true) => return Ok(RecoveryOutcome::None),
        Ok(false) => {}
        Err(why) => return Err(shut_err(format!("cannot check owner pid {owner_pid}: {why}"), None)),
    }

    let (dev, ino) = verify_plain_store(store).map_err(|e| shut_err(e, None))?;
    let want_dev = doc.get("dev").and_then(Value::as_u64);
    let want_ino = doc.get("ino").and_then(Value::as_u64);
    if want_dev != Some(dev) || want_ino != Some(ino) {
        return Err(shut_err(
            format!("PAUSED state {} dev/ino does not match store {}", state_path.display(), store.display()),
            None,
        ));
    }
    let dead_sha = doc
        .get("list")
        .and_then(Value::as_str)
        .ok_or_else(|| shut_err(format!("PAUSED state {} missing list sha", state_path.display()), None))?
        .to_owned();
    let dead_ids: BTreeSet<String> = doc
        .get("dead_ids")
        .and_then(Value::as_array)
        .ok_or_else(|| shut_err(format!("PAUSED state {} missing dead_ids", state_path.display()), None))?
        .iter()
        .filter_map(Value::as_str)
        .map(str::to_owned)
        .collect();
    if dead_ids.is_empty() || dead_set_sha256(&dead_ids) != dead_sha {
        return Err(shut_err(
            format!("PAUSED state {} dead_ids do not match list sha", state_path.display()),
            None,
        ));
    }
    let modes_obj = doc
        .get("modes")
        .and_then(Value::as_object)
        .ok_or_else(|| shut_err(format!("PAUSED state {} missing modes", state_path.display()), None))?;
    let mut modes = BTreeMap::new();
    for (k, v) in modes_obj {
        let m = v
            .as_u64()
            .and_then(|n| u32::try_from(n).ok())
            .ok_or_else(|| shut_err(format!("PAUSED state {} has bad mode for {k:?}", state_path.display()), None))?;
        modes.insert(k.clone(), m);
    }
    let before_bytes = doc
        .get("before_bytes")
        .and_then(Value::as_u64)
        .unwrap_or_else(|| store_bytes(store));
    let meta = StoreMeta { dev, ino, modes };

    // A state left PAUSED before `chmod 0400`, or VERIFIED after modes came back, stands beside a writable store:
    // Devin may have written since, so comparing against the backup would falsely fail and alert "the store is shut".
    // Restore any side modes (-wal/-shm), mark RELEASED, and skip the backup compare.
    if !is_store_shut(store) {
        restore_side_modes(store, &meta.modes).map_err(|e| shut_err(e, None))?;
        tidy_tmp(&sibling_path(&backup_dir, ".tmp"));
        let what = format!(
            "auto-recovered dead pid {owner_pid} {state_kind} state: store is already writable, side modes restored and marked RELEASED without backup compare"
        );
        let rec = StateRecord {
            state: "RELEASED",
            what: &what,
            store,
            meta: &meta,
            dead_sha: &dead_sha,
            dead_ids: &dead_ids,
            backup_dir: &backup_dir,
            before_bytes,
            now,
        };
        write_state(&state_path, &rec).map_err(|e| shut_err(e, None))?;
        return Ok(RecoveryOutcome::RecoveredRolledBack {
            backup_dir,
            line: format!(
                "devin-stores: recovered dead pid {owner_pid} {state_kind} state on {} (store already writable; side modes restored, marked RELEASED)",
                store.display()
            ),
        });
    }

    // Verify backup manifest and read full backup snapshot.
    verify_backup_manifest(&backup_dir, store, dev, ino, &dead_sha)
        .map_err(|e| shut_err(format!("backup check failed during recovery: {e}"), None))?;
    let tmp_dir = sibling_path(&backup_dir, ".tmp");
    let backup_shot = verify_backup_sqlite(&backup_dir, &tmp_dir, &dead_ids)
        .map_err(|e| shut_err(format!("backup SQLite read failed during recovery: {e}"), None))?;

    // Open store read-only (works at 0400), verify quick_check and full snapshot.
    let con = Connection::open_with_flags(
        store,
        OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
    )
    .map_err(|e| shut_err(format!("store {} did not open read-only during recovery: {e}", store.display()), None))?;
    let _ = con.busy_timeout(Duration::from_secs(60));
    quick_check(&con, "store during PAUSED recovery").map_err(|e| shut_err(e, None))?;
    let live_shot = snapshot_store(&con, &dead_ids).map_err(|e| shut_err(e, None))?;

    let live_sessions = live_shot
        .get("sessions")
        .ok_or_else(|| shut_err("store has no sessions table during recovery".to_owned(), None))?;
    let present = dead_ids.iter().filter(|id| live_sessions.contains_key(id.as_str())).count();

    if present == dead_ids.len() {
        // Rolled back: every row (kept + dead counts) must match the checked backup.
        compare_shots(&backup_shot, &live_shot, "rolled-back store vs checked copy")
            .map_err(|e| shut_err(e, None))?;
        drop(con);
        tidy_tmp(&tmp_dir);
        let what = format!(
            "auto-recovered dead pid {owner_pid} PAUSED state: rolled back (all {} dead still present), store released",
            dead_ids.len()
        );
        let rec = StateRecord {
            state: "VERIFIED",
            what: &what,
            store,
            meta: &meta,
            dead_sha: &dead_sha,
            dead_ids: &dead_ids,
            backup_dir: &backup_dir,
            before_bytes,
            now,
        };
        write_state(&state_path, &rec).map_err(|e| shut_err(e, None))?;
        restore_modes(store, &meta.modes).map_err(|e| shut_err(e, None))?;
        probe_writer_release(store).map_err(|e| shut_err(e, None))?;
        write_state(&state_path, &StateRecord { state: "RELEASED", ..rec }).map_err(|e| shut_err(e, None))?;
        Ok(RecoveryOutcome::RecoveredRolledBack {
            backup_dir,
            line: format!(
                "devin-stores: recovered dead pid {owner_pid} PAUSED state on {} (rolled back, nothing deleted; modes restored)",
                store.display()
            ),
        })
    } else if present == 0 {
        // Committed: every kept row must match the checked backup and foreign keys must hold.
        let expected_kept = without_dead(&backup_shot, &dead_ids);
        compare_shots(&expected_kept, &live_shot, "committed store vs checked copy")
            .map_err(|e| shut_err(e, Some(dead_ids.len())))?;
        check_foreign_keys(&con).map_err(|e| shut_err(e, Some(dead_ids.len())))?;
        drop(con);
        tidy_tmp(&tmp_dir);
        let deleted = dead_ids.len();
        let kept = backup_shot
            .get("sessions")
            .map(|m| m.len().saturating_sub(deleted))
            .unwrap_or(0);
        let what = format!(
            "auto-recovered dead pid {owner_pid} PAUSED state: committed ({deleted} gone, {kept} kept, every kept row verified), store released"
        );
        let rec = StateRecord {
            state: "VERIFIED",
            what: &what,
            store,
            meta: &meta,
            dead_sha: &dead_sha,
            dead_ids: &dead_ids,
            backup_dir: &backup_dir,
            before_bytes,
            now,
        };
        write_state(&state_path, &rec).map_err(|e| shut_err(e, Some(deleted)))?;
        restore_modes(store, &meta.modes).map_err(|e| shut_err(e, Some(deleted)))?;
        probe_writer_release(store).map_err(|e| shut_err(e, Some(deleted)))?;
        write_state(&state_path, &StateRecord { state: "RELEASED", ..rec })
            .map_err(|e| shut_err(e, Some(deleted)))?;
        let after_bytes = store_bytes(store);
        Ok(RecoveryOutcome::RecoveredCommitted {
            backup_dir,
            deleted,
            kept,
            before_bytes,
            after_bytes,
            line: format!(
                "devin-stores: recovered dead pid {owner_pid} PAUSED state on {} (committed, {deleted} gone, {kept} kept; modes restored)",
                store.display()
            ),
        })
    } else {
        let gone = dead_ids.len() - present;
        Err(shut_err(
            format!(
                "partial delete found during dead pid {owner_pid} recovery: {gone} of {} dead conversations gone and {present} still present",
                dead_ids.len()
            ),
            Some(gone),
        ))
    }
}

fn check_pid_alive(env: &CleanEnv, pid: u32) -> Result<bool, String> {
    if let Some(hook) = env.is_pid_alive.as_ref() {
        return hook(pid);
    }
    if pid == std::process::id() {
        return Ok(true);
    }
    match fs::symlink_metadata(env.proc_root.join(pid.to_string())) {
        Ok(_) => Ok(true),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(false),
        Err(e) => Err(format!("stat {}/{pid} failed: {e}", env.proc_root.display())),
    }
}

fn is_store_shut(store: &Path) -> bool {
    fs::symlink_metadata(store)
        .map(|m| m.permissions().mode() & 0o200 == 0)
        .unwrap_or(false)
}

/// Run the monthly clean protocol (a)-(i) on one store.
pub(crate) fn clean_store(
    store: &Path,
    seats_dir: &Path,
    archive_dir: &Path,
    clean_idle_days: f64,
    now: f64,
    env: &CleanEnv,
) -> Result<CleanOutcome, CleanFailure> {
    // Step (a): strict read-only dead list over live + archived seat records and `sessions`.
    let (dev, ino) = verify_plain_store(store).map_err(|e| CleanFailure::pre_copy("list", e))?;
    if is_store_shut(store) {
        let mode = fs::symlink_metadata(store)
            .map(|m| m.permissions().mode() & 0o7777)
            .unwrap_or(0);
        return Err(CleanFailure {
            stage: "pause",
            why: format!(
                "store {} is already write-protected (mode {:o}); an earlier run stopped here",
                store.display(),
                mode
            ),
            made_copy: false,
            backup_dir: None,
            committed_deleted: None,
            store_shut: true,
        });
    }
    let list_a = compute_dead_list_from_path(store, seats_dir, archive_dir, clean_idle_days, now)
        .map_err(|e| CleanFailure::pre_copy("list", e))?;
    if list_a.dead.is_empty() {
        return Ok(CleanOutcome::NoneDue {
            conversations: list_a.total_sessions,
            named: list_a.named_sessions,
        });
    }

    // Pre-check writers before copying multi-GB files so an active Devin session waits for its next pause cleanly.
    let pre_writers = check_writers(env, store).map_err(|e| CleanFailure::pre_copy("writer-check", e))?;
    if !pre_writers.is_empty() {
        return Ok(CleanOutcome::Busy {
            holders: pre_writers,
            dead_count: list_a.dead.len(),
            made_copy: false,
            backup_dir: None,
        });
    }

    let before_bytes = store_bytes(store);
    let dead_sha = dead_set_sha256(&list_a.dead);

    // Ensure sufficient free space on store parent, backup root, and SQLite temp directory before copying or VACUUM.
    fs::create_dir_all(&env.backup_root).map_err(|e| {
        CleanFailure::pre_copy(
            "free-space",
            format!("backup root {} did not create: {e}", env.backup_root.display()),
        )
    })?;
    let _ = fs::set_permissions(&env.backup_root, Permissions::from_mode(0o700));
    check_free_space(store, &env.backup_root, before_bytes, env)
        .map_err(|e| CleanFailure::pre_copy("free-space", e))?;

    // Step (b): copy store to `<backup_root>/DATE` (atomic non-overwriting dir), write META.json + SHA256, 0400, fsync.
    let backup_dir = create_backup_dir(&env.backup_root, now).map_err(|e| CleanFailure::pre_copy("backup", e))?;
    let tmp_dir = sibling_path(&backup_dir, ".tmp");
    let state_path = sibling_path(&backup_dir, ".state");
    copy_store_to_backup(store, &backup_dir, dev, ino, &dead_sha, list_a.dead.len(), clean_idle_days, now)
        .map_err(|e| CleanFailure::pre_commit("backup", e, backup_dir.clone()))?;

    if let Some(hook) = env.after_copy.as_ref() {
        hook(store, &backup_dir);
    }

    // Step (c): verify copy matches byte-for-byte and reads whole with SQLite `PRAGMA quick_check` + row snapshot.
    // Still BEFORE opening any rw SQLite lock on `store`, so closing `store` after hashing drops no locks.
    let manifest = verify_backup_manifest(&backup_dir, store, dev, ino, &dead_sha)
        .map_err(|e| CleanFailure::pre_commit("verify-copy", e, backup_dir.clone()))?;
    verify_live_matches_backup(store, &backup_dir, &manifest)
        .map_err(|e| CleanFailure::pre_commit("verify-copy", e, backup_dir.clone()))?;
    let backup_shot = verify_backup_sqlite(&backup_dir, &tmp_dir, &list_a.dead)
        .map_err(|e| CleanFailure::pre_commit("verify-copy", e, backup_dir.clone()))?;

    // Step (d): verify no writer has the store open; gate with PAUSED state + 0400 backstop + re-check.
    let writers = check_writers(env, store)
        .map_err(|e| CleanFailure::pre_commit("writer-check", e, backup_dir.clone()))?;
    if !writers.is_empty() {
        tidy_tmp(&tmp_dir);
        return Ok(CleanOutcome::Busy {
            holders: writers,
            dead_count: list_a.dead.len(),
            made_copy: true,
            backup_dir: Some(backup_dir),
        });
    }

    let meta = capture_store_meta(store, dev, ino).map_err(|e| CleanFailure {
        stage: "pause",
        why: e,
        made_copy: true,
        backup_dir: Some(backup_dir.clone()),
        committed_deleted: None,
        store_shut: is_store_shut(store),
    })?;
    let con = open_rw_store(store)
        .map_err(|e| CleanFailure::pre_commit("pause", e, backup_dir.clone()))?;
    let make_state = |state: &'static str, what: &'static str| StateRecord {
        state,
        what,
        store,
        meta: &meta,
        dead_sha: &dead_sha,
        dead_ids: &list_a.dead,
        backup_dir: &backup_dir,
        before_bytes,
        now,
    };
    write_state(&state_path, &make_state("PAUSED", "monthly clean has the store; work not complete"))
        .map_err(|e| CleanFailure::pre_commit("pause", e, backup_dir.clone()))?;
    if let Err(e) = fs::set_permissions(store, Permissions::from_mode(0o400)) {
        drop(con);
        let _ = write_state(&state_path, &make_state("RELEASED", "aborted before chmod 0400; nothing deleted"));
        tidy_tmp(&tmp_dir);
        return Err(CleanFailure::pre_commit(
            "pause",
            format!("chmod 0400 on {} failed: {e}", store.display()),
            backup_dir,
        ));
    }

    // Re-verify no writer opened the store while we acquired the handle and set 0400.
    match check_writers(env, store) {
        Ok(w) if !w.is_empty() => {
            drop(con);
            let _ = restore_modes(store, &meta.modes);
            let _ = write_state(&state_path, &make_state("RELEASED", "aborted before BEGIN: store became busy; nothing deleted"));
            tidy_tmp(&tmp_dir);
            return Ok(CleanOutcome::Busy {
                holders: w,
                dead_count: list_a.dead.len(),
                made_copy: true,
                backup_dir: Some(backup_dir),
            });
        }
        Err(e) => {
            drop(con);
            let _ = restore_modes(store, &meta.modes);
            let _ = write_state(&state_path, &make_state("RELEASED", "aborted before BEGIN: writer check failed; nothing deleted"));
            tidy_tmp(&tmp_dir);
            return Err(CleanFailure::pre_commit("writer-check", e, backup_dir));
        }
        Ok(_) => {}
    }

    if let Some(hook) = env.before_relist.as_ref() {
        hook(store);
    }

    // Populate temp dead-id table before BEGIN IMMEDIATE.
    if let Err(e) = populate_dead_temp_table(&con, &list_a.dead) {
        drop(con);
        let _ = restore_modes(store, &meta.modes);
        let _ = write_state(&state_path, &make_state("RELEASED", "aborted before BEGIN: temp table failed; nothing deleted"));
        tidy_tmp(&tmp_dir);
        return Err(CleanFailure::pre_commit("delete", e, backup_dir));
    }

    // Steps (e), (f), (g) in ONE SQLite transaction. Any error rolls back and restores modes cleanly.
    let expected_kept = without_dead(&backup_shot, &list_a.dead);
    let tx_res = run_delete_transaction(
        &con,
        store,
        seats_dir,
        archive_dir,
        clean_idle_days,
        &list_a.dead,
        &backup_shot,
        &expected_kept,
        &meta,
        env,
    );
    let gone = match tx_res {
        Ok(n) => n,
        Err((stage, why)) => {
            let _ = con.execute_batch("ROLLBACK");
            drop(con);
            let _ = restore_modes(store, &meta.modes);
            let aborted_what = format!("aborted in {stage} before commit; transaction rolled back, nothing deleted");
            let _ = write_state(
                &state_path,
                &StateRecord {
                    state: "RELEASED",
                    what: &aborted_what,
                    store,
                    meta: &meta,
                    dead_sha: &dead_sha,
                    dead_ids: &list_a.dead,
                    backup_dir: &backup_dir,
                    before_bytes,
                    now,
                },
            );
            tidy_tmp(&tmp_dir);
            return Err(CleanFailure::pre_commit(stage, why, backup_dir));
        }
    };

    // COMMIT SUCCEEDED!
    if let Some(hook) = env.after_commit.as_ref() {
        hook(store, &backup_dir);
    }

    let kept = backup_shot
        .get("sessions")
        .map(|m| m.len().saturating_sub(gone))
        .unwrap_or(0);

    // Step (h): critical SQLite `PRAGMA quick_check` right after commit -> failure keeps store shut (0400).
    quick_check(&con, "store after commit")
        .map_err(|e| CleanFailure::post_commit_shut("quick-check", e, backup_dir.clone(), gone))?;

    // Step (i): `VACUUM` + WAL truncate + shut check. Harmless space-reclaim failures do NOT keep the store shut:
    // we still run the three critical checks (quick_check, kept-row compare, backup integrity) and then release.
    let space_err: Option<String> = (|| -> Result<(), String> {
        if let Some(forced) = env.force_vacuum_err.as_ref() {
            return Err(format!("VACUUM failed: {forced}"));
        }
        con.execute_batch("VACUUM")
            .map_err(|e| format!("VACUUM failed: {e}"))?;
        drain_wal_if_wal(&con)?;
        verify_shut(store, &meta, env)?;
        Ok(())
    })()
    .err();

    // Critical post-COMMIT checks: ONLY quick_check, compare-kept, and backup integrity keep the store shut.
    let check_label = if space_err.is_some() { "store after skipped vacuum" } else { "store after vacuum" };
    quick_check(&con, check_label)
        .map_err(|e| CleanFailure::post_commit_shut("quick-check", e, backup_dir.clone(), gone))?;
    let post_shot = snapshot_store(&con, &list_a.dead)
        .map_err(|e| CleanFailure::post_commit_shut("compare-kept", e, backup_dir.clone(), gone))?;
    compare_shots(&expected_kept, &post_shot, check_label)
        .map_err(|e| CleanFailure::post_commit_shut("compare-kept", e, backup_dir.clone(), gone))?;
    verify_backup_manifest(&backup_dir, store, dev, ino, &dead_sha)
        .map_err(|e| CleanFailure::post_commit_shut("verify-backup-final", e, backup_dir.clone(), gone))?;

    tidy_tmp(&tmp_dir);
    let summary = match &space_err {
        Some(why) => format!("{gone} gone, space not given back this time ({why}); store verified and released"),
        None => format!("monthly clean complete and verified: {gone} gone, {kept} kept"),
    };
    let verified_rec = StateRecord {
        state: "VERIFIED",
        what: &summary,
        store,
        meta: &meta,
        dead_sha: &dead_sha,
        dead_ids: &list_a.dead,
        backup_dir: &backup_dir,
        before_bytes,
        now,
    };
    write_state(&state_path, &verified_rec)
        .map_err(|e| CleanFailure::post_commit_shut("release", e, backup_dir.clone(), gone))?;
    drop(con);
    restore_modes(store, &meta.modes)
        .map_err(|e| CleanFailure::post_commit_shut("release", e, backup_dir.clone(), gone))?;
    probe_writer_release(store).map_err(|e| CleanFailure {
        stage: "release",
        why: e,
        made_copy: true,
        backup_dir: Some(backup_dir.clone()),
        committed_deleted: Some(gone),
        store_shut: is_store_shut(store),
    })?;
    write_state(&state_path, &StateRecord { state: "RELEASED", ..verified_rec }).map_err(|e| CleanFailure {
        stage: "release",
        why: e,
        made_copy: true,
        backup_dir: Some(backup_dir.clone()),
        committed_deleted: Some(gone),
        store_shut: false,
    })?;

    let after_bytes = store_bytes(store);
    Ok(CleanOutcome::Cleaned(CleanDone {
        deleted: gone,
        kept,
        before_bytes,
        after_bytes,
        backup_dir,
        space_not_reclaimed: space_err,
    }))
}

#[allow(clippy::too_many_arguments)]
fn run_delete_transaction(
    con: &Connection,
    store: &Path,
    seats_dir: &Path,
    archive_dir: &Path,
    clean_idle_days: f64,
    dead_a: &BTreeSet<String>,
    backup_shot: &StoreShot,
    expected_kept: &StoreShot,
    meta: &StoreMeta,
    env: &CleanEnv,
) -> Result<usize, (&'static str, String)> {
    con.execute_batch("BEGIN IMMEDIATE")
        .map_err(|e| ("delete", format!("BEGIN IMMEDIATE failed: {e}")))?;

    // Step (e): ask list again inside the transaction — MUST match step (a) identically.
    let recheck_now = env.recheck_now.as_ref().map_or_else(crate::unix_now_f64, |f| f());
    let list_e = compute_dead_list_from_con(con, store, seats_dir, archive_dir, clean_idle_days, recheck_now)
        .map_err(|e| ("relist", e))?;
    if list_e.dead != *dead_a {
        let only_a: Vec<&String> = dead_a.difference(&list_e.dead).take(5).collect();
        let only_e: Vec<&String> = list_e.dead.difference(dead_a).take(5).collect();
        return Err((
            "relist",
            format!(
                "re-list differed from step (a): initial {} vs re-list {} (only initial: {:?}, only re-list: {:?})",
                dead_a.len(),
                list_e.dead.len(),
                only_a,
                only_e
            ),
        ));
    }

    // Verify the live store at BEGIN still matches the checked backup identically.
    let live_begin_shot = snapshot_store(con, dead_a).map_err(|e| ("relist", e))?;
    compare_shots(backup_shot, &live_begin_shot, "live store at BEGIN vs checked backup")
        .map_err(|e| ("relist", e))?;

    // Step (f): delete dead conversations across every existing known child table + `sessions` in this one transaction.
    let existing = list_tables(con).map_err(|e| ("delete", e))?;
    for table in KNOWN_SESSION_TABLES {
        if existing.iter().any(|t| t == table) {
            let sql = format!("DELETE FROM {} WHERE session_id IN (SELECT id FROM temp.dead_clean_ids)", quote_ident(table));
            con.execute(&sql, [])
                .map_err(|e| ("delete", format!("DELETE from {table} failed: {e}")))?;
        }
    }
    let gone = con
        .execute("DELETE FROM sessions WHERE id IN (SELECT id FROM temp.dead_clean_ids)", [])
        .map_err(|e| ("delete", format!("DELETE from sessions failed: {e}")))?;
    if gone != dead_a.len() {
        return Err((
            "delete",
            format!("deleted {gone} sessions, expected {}", dead_a.len()),
        ));
    }

    // Step (g): compare EVERY kept row of EVERY table against the checked copy, BEFORE commit.
    let post_del_shot = snapshot_store(con, dead_a).map_err(|e| ("compare-kept", e))?;
    compare_shots(expected_kept, &post_del_shot, "every kept row before commit")
        .map_err(|e| ("compare-kept", e))?;
    check_foreign_keys(con).map_err(|e| ("compare-kept", e))?;

    verify_shut(store, meta, env).map_err(|e| ("compare-kept", e))?;
    con.execute_batch("COMMIT")
        .map_err(|e| ("delete", format!("COMMIT failed: {e}")))?;
    Ok(gone)
}

fn check_foreign_keys(con: &Connection) -> Result<(), String> {
    let mut fk = con
        .prepare("PRAGMA foreign_key_check")
        .map_err(|e| format!("foreign_key_check prepare failed: {e}"))?;
    let bad = fk
        .query_map([], |r| Ok(r.get::<_, String>(0).unwrap_or_default()))
        .map_err(|e| format!("foreign_key_check failed: {e}"))?
        .next();
    if let Some(row) = bad {
        let tbl = row.unwrap_or_else(|_| "?".to_owned());
        return Err(format!("foreign_key_check failed on table {tbl}"));
    }
    Ok(())
}

fn verify_plain_store(store: &Path) -> Result<(u64, u64), String> {
    let md = fs::symlink_metadata(store)
        .map_err(|e| format!("store {} did not stat: {e}", store.display()))?;
    if md.file_type().is_symlink() || !md.is_file() {
        return Err(format!("store {} is not a plain regular file", store.display()));
    }
    let my_uid = current_uid()?;
    if md.uid() != my_uid {
        return Err(format!("store {} is owned by uid {}, not {my_uid}", store.display(), md.uid()));
    }
    Ok((md.dev(), md.ino()))
}

fn current_uid() -> Result<u32, String> {
    fs::metadata("/proc/self")
        .map(|m| m.uid())
        .map_err(|e| format!("cannot read /proc/self uid: {e}"))
}

fn store_bytes(store: &Path) -> u64 {
    SIDES
        .iter()
        .filter_map(|s| fs::metadata(sibling_path(store, s)).ok())
        .filter(|m| m.is_file())
        .map(|m| m.len())
        .sum()
}

fn sibling_path(base: &Path, suffix: &str) -> PathBuf {
    if suffix.is_empty() {
        return base.to_path_buf();
    }
    let mut os = base.as_os_str().to_os_string();
    os.push(suffix);
    PathBuf::from(os)
}

fn compute_dead_list_from_path(
    store: &Path,
    seats_dir: &Path,
    archive_dir: &Path,
    clean_idle_days: f64,
    now: f64,
) -> Result<DeadList, String> {
    let con = Connection::open_with_flags(
        store,
        OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
    )
    .map_err(|e| format!("{} did not open read-only: {e}", store.display()))?;
    let _ = con.busy_timeout(Duration::from_secs(2));
    compute_dead_list_from_con(&con, store, seats_dir, archive_dir, clean_idle_days, now)
}

fn compute_dead_list_from_con(
    con: &Connection,
    store: &Path,
    seats_dir: &Path,
    archive_dir: &Path,
    clean_idle_days: f64,
    now: f64,
) -> Result<DeadList, String> {
    if !clean_idle_days.is_finite() || clean_idle_days <= 0.0 {
        return Err(format!("invalid clean_idle_days: {clean_idle_days}"));
    }
    let named_tokens = read_all_named_tokens(seats_dir, archive_dir)?;
    let full_id = fleetd_infra::regex::python(FULL_ID_WORD)?;
    let mut stmt = con
        .prepare("SELECT id, last_activity_at FROM sessions")
        .map_err(|e| format!("{} did not read sessions: {e}", store.display()))?;
    let rows = stmt
        .query_map([], |r| {
            let id: String = r.get(0)?;
            let at = match r.get_ref(1)? {
                ValueRef::Integer(i) => Some(i as f64),
                ValueRef::Real(f) if f.is_finite() => Some(f),
                _ => None,
            };
            Ok((id, at))
        })
        .map_err(|e| format!("{} did not query sessions: {e}", store.display()))?;

    let mut total_sessions = 0usize;
    let mut named_sessions = 0usize;
    let mut dead = BTreeSet::new();
    for row in rows {
        let (id, at_opt) = row.map_err(|e| format!("{} row read failed: {e}", store.display()))?;
        let Some(at) = at_opt else {
            return Err(format!("UNKNOWN: session {id} in {} has null or non-finite last_activity_at", store.display()));
        };
        total_sessions += 1;
        if named_tokens.contains(&id) {
            named_sessions += 1;
            continue;
        }
        if (now - at) / DAY_S >= clean_idle_days {
            if !full_id.is_match(&id) {
                return Err(format!(
                    "UNKNOWN: dead session id {id:?} does not match hyphenated id pattern and cannot be proven unnamed"
                ));
            }
            dead.insert(id);
        }
    }
    Ok(DeadList { dead, total_sessions, named_sessions })
}

/// Strictly read every `.json` file under `seats_dir` (required non-empty) and `archive_dir` (optional if absent,
/// fail-closed if unreadable or holding any malformed/unreadable `.json` file) and collect all hyphenated id tokens.
fn read_all_named_tokens(seats_dir: &Path, archive_dir: &Path) -> Result<BTreeSet<String>, String> {
    let word = fleetd_infra::regex::python(ID_WORD)?;
    let mut tokens = BTreeSet::new();
    for (dir, required) in [(seats_dir, true), (archive_dir, false)] {
        let entries = match fs::read_dir(dir) {
            Ok(rd) => rd,
            Err(e) if !required && e.kind() == io::ErrorKind::NotFound => continue,
            Err(e) => return Err(format!("UNKNOWN: record dir {} did not read ({e})", dir.display())),
        };
        let mut files = Vec::new();
        for entry in entries {
            let entry = entry.map_err(|e| format!("UNKNOWN: entry in {} did not read ({e})", dir.display()))?;
            let path = entry.path();
            if path.extension().is_some_and(|x| x == "json") {
                files.push(path);
            }
        }
        files.sort();
        if required && files.is_empty() {
            return Err(format!("UNKNOWN: live record dir {} has no .json records", dir.display()));
        }
        for file in files {
            let bytes = read_regular(&file)
                .map_err(|e| format!("UNKNOWN: record {} did not read ({e})", file.display()))?;
            let text = String::from_utf8(bytes)
                .map_err(|_| format!("UNKNOWN: record {} is not UTF-8", file.display()))?;
            let doc: Value = serde_json::from_str(&text)
                .map_err(|e| format!("UNKNOWN: record {} did not parse ({e})", file.display()))?;
            walk_strings(&doc, &word, &mut tokens);
        }
    }
    Ok(tokens)
}

fn walk_strings(doc: &Value, word: &fleetd_infra::regex::Regex, tokens: &mut BTreeSet<String>) {
    match doc {
        Value::Object(map) => {
            for v in map.values() {
                walk_strings(v, word, tokens);
            }
        }
        Value::Array(items) => {
            for v in items {
                walk_strings(v, word, tokens);
            }
        }
        Value::String(s) => {
            for m in word.find_iter(s) {
                tokens.insert(m.as_str().to_owned());
            }
        }
        _ => {}
    }
}

fn dead_set_sha256(dead: &BTreeSet<String>) -> String {
    let mut joined = String::new();
    for id in dead {
        joined.push_str(id);
        joined.push('\n');
    }
    hex_encode(&sha256(&[joined.as_bytes()]))
}

fn check_free_space(store: &Path, backup_root: &Path, store_sz: u64, env: &CleanEnv) -> Result<(), String> {
    let need = env.min_free_bytes.max(store_sz.saturating_mul(2));
    let tmp_dir = env.sqlite_tmp_dir.clone().unwrap_or_else(|| {
        std::env::var_os("SQLITE_TMPDIR")
            .or_else(|| std::env::var_os("TMPDIR"))
            .map(PathBuf::from)
            .unwrap_or_else(|| PathBuf::from("/var/tmp"))
    });
    let store_parent = store
        .parent()
        .ok_or_else(|| format!("store {} has no parent dir", store.display()))?;
    for dir in [store_parent, backup_root, tmp_dir.as_path()] {
        let space = fleetd_infra::fs::statvfs(dir)
            .map_err(|e| format!("statvfs {} failed: {e}", dir.display()))?;
        if space.avail < need {
            return Err(format!(
                "insufficient free space at {}: {} bytes free < {} bytes required",
                dir.display(),
                space.avail,
                need
            ));
        }
    }
    Ok(())
}

/// Atomically create a new backup directory under `backup_root`: `YYYYMMDD` first, then `YYYYMMDD-HHMMSS` and
/// numeric suffixes so an existing backup (such as `20261224`) is NEVER overwritten or deleted.
fn create_backup_dir(backup_root: &Path, now: f64) -> Result<PathBuf, String> {
    let ts = UtcTimestamp::from_unix_parts(now as i64, 0)
        .ok_or_else(|| format!("invalid timestamp {now}"))?;
    let date = ts.format_utc_date().replace('-', "");
    let secs = ts.format_utc_seconds();
    let hms: String = secs.chars().skip(11).filter(|c| c.is_ascii_digit()).collect();

    let mut candidates = vec![date.clone(), format!("{date}-{hms}")];
    for n in 2..=100u32 {
        candidates.push(format!("{date}-{hms}-{n}"));
    }
    for name in candidates {
        let dir = backup_root.join(&name);
        if sibling_path(&dir, ".state").exists() || sibling_path(&dir, ".tmp").exists() {
            continue;
        }
        match fs::create_dir(&dir) {
            Ok(()) => {
                fs::set_permissions(&dir, Permissions::from_mode(0o700))
                    .map_err(|e| format!("chmod 0700 {} failed: {e}", dir.display()))?;
                return Ok(dir);
            }
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => continue,
            Err(e) => return Err(format!("mkdir {} failed: {e}", dir.display())),
        }
    }
    Err(format!("could not allocate unused backup folder under {}", backup_root.display()))
}

#[allow(clippy::too_many_arguments)]
fn copy_store_to_backup(
    store: &Path,
    backup_dir: &Path,
    dev: u64,
    ino: u64,
    dead_sha: &str,
    dead_count: usize,
    clean_idle_days: f64,
    now: f64,
) -> Result<(), String> {
    let mut copied_names = Vec::new();
    for side in SIDES {
        let src = sibling_path(store, side);
        if !src.exists() {
            if side.is_empty() {
                return Err(format!("store {} vanished before copy", store.display()));
            }
            continue;
        }
        let name = format!("sessions.db{side}");
        let dst = backup_dir.join(&name);
        copy_file_synced(&src, &dst)?;
        copied_names.push(name);
    }

    let meta = json!({
        "db": store.to_string_lossy(),
        "dev": dev,
        "ino": ino,
        "list": dead_sha,
        "dead_count": dead_count,
        "clean_idle_days": clean_idle_days,
        "at": now,
    });
    let meta_path = backup_dir.join("META.json");
    write_new_synced(&meta_path, serde_json::to_string(&meta).unwrap().as_bytes())?;
    copied_names.push("META.json".to_owned());
    copied_names.sort();

    let mut manifest = String::new();
    for name in &copied_names {
        let digest = sha256_file(&backup_dir.join(name))
            .map_err(|e| format!("sha256 {} failed: {e}", backup_dir.join(name).display()))?;
        manifest.push_str(&format!("{digest}  {name}\n"));
    }
    let sha_path = backup_dir.join("SHA256");
    write_new_synced(&sha_path, manifest.as_bytes())?;

    for name in copied_names.iter().map(String::as_str).chain(std::iter::once("SHA256")) {
        let p = backup_dir.join(name);
        fs::set_permissions(&p, Permissions::from_mode(0o400))
            .map_err(|e| format!("chmod 0400 {} failed: {e}", p.display()))?;
    }
    fsync_dir(backup_dir)?;
    if let Some(parent) = backup_dir.parent() {
        fsync_dir(parent)?;
    }
    Ok(())
}

fn copy_file_synced(src: &Path, dst: &Path) -> Result<(), String> {
    let mut reader = open_no_follow(src, OpenOptions::new().read(true), false)
        .map_err(|e| format!("open {} failed: {e}", src.display()))?;
    let mut writer = open_no_follow(dst, OpenOptions::new().write(true).create_new(true), false)
        .map_err(|e| format!("create {} failed: {e}", dst.display()))?;
    let mut buf = vec![0u8; COPY_BUF];
    loop {
        let n = reader.read(&mut buf).map_err(|e| format!("read {} failed: {e}", src.display()))?;
        if n == 0 {
            break;
        }
        writer
            .write_all(&buf[..n])
            .map_err(|e| format!("write {} failed: {e}", dst.display()))?;
    }
    writer.sync_all().map_err(|e| format!("fsync {} failed: {e}", dst.display()))
}

fn write_new_synced(path: &Path, bytes: &[u8]) -> Result<(), String> {
    let mut f = open_no_follow(path, OpenOptions::new().write(true).create_new(true), false)
        .map_err(|e| format!("create {} failed: {e}", path.display()))?;
    f.write_all(bytes)
        .map_err(|e| format!("write {} failed: {e}", path.display()))?;
    f.sync_all()
        .map_err(|e| format!("fsync {} failed: {e}", path.display()))
}

fn fsync_dir(dir: &Path) -> Result<(), String> {
    sync_dir(dir).map_err(|e| format!("fsync dir {} failed: {e}", dir.display()))
}

fn verify_backup_manifest(
    backup_dir: &Path,
    store: &Path,
    dev: u64,
    ino: u64,
    dead_sha: &str,
) -> Result<BTreeMap<String, String>, String> {
    let sha_bytes = read_regular(&backup_dir.join("SHA256"))
        .map_err(|e| format!("read {}/SHA256 failed: {e}", backup_dir.display()))?;
    let sha_text = String::from_utf8(sha_bytes)
        .map_err(|_| format!("{}/SHA256 is not UTF-8", backup_dir.display()))?;
    let mut want = BTreeMap::new();
    for line in sha_text.lines() {
        let (digest, name) = line
            .split_once("  ")
            .ok_or_else(|| format!("malformed SHA256 line in {}: {line:?}", backup_dir.display()))?;
        want.insert(name.to_owned(), digest.to_owned());
    }
    let allowed: BTreeSet<String> = ["META.json", "sessions.db", "sessions.db-wal", "sessions.db-shm"]
        .into_iter()
        .map(str::to_owned)
        .collect();
    if !want.contains_key("META.json") || !want.contains_key("sessions.db") {
        return Err(format!("backup {} missing META.json or sessions.db in SHA256", backup_dir.display()));
    }
    if !want.keys().all(|k| allowed.contains(k)) {
        return Err(format!("backup {} SHA256 names unexpected files", backup_dir.display()));
    }

    let mut actual_entries = BTreeSet::new();
    for entry in fs::read_dir(backup_dir).map_err(|e| format!("read_dir {} failed: {e}", backup_dir.display()))? {
        let entry = entry.map_err(|e| format!("read_dir entry {} failed: {e}", backup_dir.display()))?;
        actual_entries.insert(entry.file_name().to_string_lossy().into_owned());
    }
    let mut expected_entries: BTreeSet<String> = want.keys().cloned().collect();
    expected_entries.insert("SHA256".to_owned());
    if actual_entries != expected_entries {
        return Err(format!(
            "backup {} contents {:?} differ from manifest {:?}",
            backup_dir.display(),
            actual_entries,
            expected_entries
        ));
    }

    for (name, expected_hash) in &want {
        let p = backup_dir.join(name);
        let md = fs::symlink_metadata(&p).map_err(|e| format!("stat {} failed: {e}", p.display()))?;
        if !md.file_type().is_file() {
            return Err(format!("backup entry {} is not a regular file", p.display()));
        }
        let got_hash = sha256_file(&p).map_err(|e| format!("sha256 {} failed: {e}", p.display()))?;
        if got_hash != *expected_hash {
            return Err(format!("backup file {} hash mismatch: got {got_hash}, want {expected_hash}", p.display()));
        }
    }

    let meta_bytes = read_regular(&backup_dir.join("META.json"))
        .map_err(|e| format!("read META.json failed: {e}"))?;
    let meta: Value = serde_json::from_slice(&meta_bytes)
        .map_err(|e| format!("parse META.json failed: {e}"))?;
    if meta.get("db").and_then(Value::as_str) != Some(&store.to_string_lossy())
        || meta.get("dev").and_then(Value::as_u64) != Some(dev)
        || meta.get("ino").and_then(Value::as_u64) != Some(ino)
        || meta.get("list").and_then(Value::as_str) != Some(dead_sha)
    {
        return Err(format!("backup META.json in {} does not match this store/run", backup_dir.display()));
    }
    Ok(want)
}

fn verify_live_matches_backup(
    store: &Path,
    backup_dir: &Path,
    manifest: &BTreeMap<String, String>,
) -> Result<(), String> {
    for side in ["", "-wal"] {
        let live = sibling_path(store, side);
        let name = format!("sessions.db{side}");
        let bk_file = backup_dir.join(&name);
        if live.exists() != bk_file.exists() {
            return Err(format!(
                "store sidecar {} presence changed during copy (live={}, backup={})",
                name,
                live.exists(),
                bk_file.exists()
            ));
        }
        if live.exists() {
            let live_hash = sha256_file(&live).map_err(|e| format!("sha256 live {} failed: {e}", live.display()))?;
            let bk_hash = manifest
                .get(&name)
                .ok_or_else(|| format!("manifest missing {name}"))?;
            if live_hash != *bk_hash {
                return Err(format!("live {} differs from backup copy (live {live_hash} != backup {bk_hash})", live.display()));
            }
        }
    }
    Ok(())
}

/// Open the read-only backup through hardlinks in `<tmp_dir>/links` (so SQLite's WAL `-shm` file stays out of the
/// immutable `0400` backup dir), run `PRAGMA quick_check`, and compute the full row snapshot.
fn verify_backup_sqlite(backup_dir: &Path, tmp_dir: &Path, dead: &BTreeSet<String>) -> Result<StoreShot, String> {
    let links = tmp_dir.join("links");
    unlink_links(&links);
    fs::create_dir_all(&links).map_err(|e| format!("mkdir {} failed: {e}", links.display()))?;
    let _ = fs::set_permissions(&links, Permissions::from_mode(0o700));

    let res = (|| -> Result<StoreShot, String> {
        for side in ["", "-wal"] {
            let src = backup_dir.join(format!("sessions.db{side}"));
            if src.exists() {
                fs::hard_link(&src, links.join(format!("sessions.db{side}")))
                    .map_err(|e| format!("hard_link {} failed: {e}", src.display()))?;
            }
        }
        if backup_dir.join("sessions.db-wal").exists() || backup_dir.join("sessions.db-shm").exists() {
            open_no_follow(
                &links.join("sessions.db-shm"),
                OpenOptions::new().write(true).create_new(true),
                false,
            )
            .map_err(|e| format!("create temp -shm failed: {e}"))?;
        }
        let link_db = links.join("sessions.db");
        let con = Connection::open_with_flags(
            &link_db,
            OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
        )
        .map_err(|e| format!("backup SQLite open failed: {e}"))?;
        let _ = con.set_db_config(DbConfig::SQLITE_DBCONFIG_NO_CKPT_ON_CLOSE, true);
        let _ = con.busy_timeout(Duration::from_secs(60));
        quick_check(&con, "backup copy")?;
        let shot = snapshot_store(&con, dead)?;
        let sessions = shot.get("sessions").ok_or_else(|| "backup has no sessions table".to_owned())?;
        if !dead.iter().all(|id| sessions.contains_key(id)) {
            return Err("dead list is not a subset of backup sessions".to_owned());
        }
        Ok(shot)
    })();

    unlink_links(&links);
    res
}

fn unlink_links(links: &Path) {
    for side in SIDES {
        let p = links.join(format!("sessions.db{side}"));
        if p.exists() || fs::symlink_metadata(&p).is_ok() {
            let _ = fs::remove_file(&p);
        }
    }
    let _ = fs::remove_dir(links);
}

fn tidy_tmp(tmp_dir: &Path) {
    unlink_links(&tmp_dir.join("links"));
    let _ = fs::remove_dir(tmp_dir);
}

fn quick_check(con: &Connection, what: &str) -> Result<(), String> {
    let mut stmt = con
        .prepare("PRAGMA quick_check")
        .map_err(|e| format!("quick_check prepare ({what}) failed: {e}"))?;
    let got: Vec<String> = stmt
        .query_map([], |r| r.get::<_, String>(0))
        .map_err(|e| format!("quick_check query ({what}) failed: {e}"))?
        .collect::<Result<_, _>>()
        .map_err(|e| format!("quick_check row ({what}) failed: {e}"))?;
    if got != ["ok"] {
        return Err(format!("quick_check of {what} failed: {:?}", got.iter().take(3).collect::<Vec<_>>()));
    }
    Ok(())
}

fn list_tables(con: &Connection) -> Result<Vec<String>, String> {
    let mut stmt = con
        .prepare("SELECT name FROM sqlite_master WHERE type = 'table' ORDER BY 1")
        .map_err(|e| format!("sqlite_master query failed: {e}"))?;
    let rows = stmt
        .query_map([], |r| r.get::<_, String>(0))
        .map_err(|e| format!("sqlite_master read failed: {e}"))?;
    let out = rows
        .collect::<Result<Vec<_>, _>>()
        .map_err(|e| format!("sqlite_master row failed: {e}"));
    out
}

fn table_columns(con: &Connection, table: &str) -> Result<Vec<String>, String> {
    let sql = format!("PRAGMA table_info({})", quote_ident(table));
    let mut stmt = con
        .prepare(&sql)
        .map_err(|e| format!("table_info({table}) failed: {e}"))?;
    let rows = stmt
        .query_map([], |r| r.get::<_, String>(1))
        .map_err(|e| format!("table_info({table}) read failed: {e}"))?;
    let out = rows
        .collect::<Result<Vec<_>, _>>()
        .map_err(|e| format!("table_info({table}) row failed: {e}"));
    out
}

fn quote_ident(name: &str) -> String {
    format!("\"{}\"", name.replace('"', "\"\""))
}

/// Full per-table, per-session snapshot matching `devin-sessions-run-1224.sh` (`shot`).
fn snapshot_store(con: &Connection, dead: &BTreeSet<String>) -> Result<StoreShot, String> {
    let names = list_tables(con)?;
    let mut out: StoreShot = BTreeMap::new();
    let mut has_docsize = false;
    let mut has_message_nodes = false;

    for table in &names {
        if table == "message_search_docsize" {
            has_docsize = true;
            continue;
        }
        if table.starts_with("message_search") {
            continue;
        }
        if table == "message_nodes" {
            has_message_nodes = true;
        }
        let cols = table_columns(con, table)?;
        let key_col = if table == "sessions" {
            Some("id")
        } else if cols.iter().any(|c| c == "session_id") {
            if !KNOWN_SESSION_TABLES.contains(&table.as_str()) {
                return Err(format!("the store hangs an unknown table on session_id: {table}"));
            }
            Some("session_id")
        } else {
            None
        };

        let bucket = out.entry(table.clone()).or_default();
        if let Some(key) = key_col {
            let sql = format!("SELECT {}, * FROM {}", quote_ident(key), quote_ident(table));
            hash_query_rows(con, &sql, dead, bucket)?;
        } else {
            let sql = format!("SELECT '=', * FROM {}", quote_ident(table));
            hash_query_rows(con, &sql, &BTreeSet::new(), bucket)?;
        }
    }

    if has_docsize && has_message_nodes {
        let bucket = out.entry("message_search".to_owned()).or_default();
        let sql = "SELECT n.session_id, d.id, d.sz FROM message_search_docsize d LEFT JOIN message_nodes n ON n.row_id = d.id";
        hash_query_rows(con, sql, dead, bucket)?;
    }
    Ok(out)
}

fn hash_query_rows(
    con: &Connection,
    sql: &str,
    dead: &BTreeSet<String>,
    bucket: &mut BTreeMap<String, (u64, u128)>,
) -> Result<(), String> {
    let mut stmt = con.prepare(sql).map_err(|e| format!("snapshot prepare `{sql}` failed: {e}"))?;
    let col_count = stmt.column_count();
    let mut rows = stmt.query([]).map_err(|e| format!("snapshot query `{sql}` failed: {e}"))?;
    let mut buf = Vec::with_capacity(256);
    while let Some(row) = rows.next().map_err(|e| format!("snapshot row `{sql}` failed: {e}"))? {
        let key = match row.get_ref(0).map_err(|e| format!("snapshot key `{sql}` failed: {e}"))? {
            ValueRef::Text(b) => String::from_utf8_lossy(b).into_owned(),
            ValueRef::Null => "?".to_owned(),
            ValueRef::Integer(i) => i.to_string(),
            ValueRef::Real(f) => f.to_string(),
            ValueRef::Blob(b) => hex_encode(b),
        };
        if dead.contains(&key) {
            let entry = bucket.entry(key).or_insert((0, 0));
            entry.0 += 1;
            continue;
        }
        buf.clear();
        for idx in 1..col_count {
            match row.get_ref(idx).map_err(|e| format!("snapshot col {idx} `{sql}` failed: {e}"))? {
                ValueRef::Null => buf.push(b'N'),
                ValueRef::Integer(i) => {
                    buf.push(b'I');
                    buf.extend_from_slice(&i.to_le_bytes());
                }
                ValueRef::Real(f) => {
                    buf.push(b'R');
                    buf.extend_from_slice(&f.to_bits().to_le_bytes());
                }
                ValueRef::Text(b) => {
                    buf.push(b'T');
                    buf.extend_from_slice(&(b.len() as u64).to_le_bytes());
                    buf.extend_from_slice(b);
                }
                ValueRef::Blob(b) => {
                    buf.push(b'B');
                    buf.extend_from_slice(&(b.len() as u64).to_le_bytes());
                    buf.extend_from_slice(b);
                }
            }
        }
        let digest = blake3_hash(&buf);
        let word = u128::from_be_bytes(digest[..16].try_into().unwrap());
        let entry = bucket.entry(key).or_insert((0, 0));
        entry.0 += 1;
        entry.1 = entry.1.wrapping_add(word);
    }
    Ok(())
}

fn without_dead(shot: &StoreShot, dead: &BTreeSet<String>) -> StoreShot {
    shot.iter()
        .map(|(table, sessions)| {
            let kept = sessions
                .iter()
                .filter(|(id, _)| !dead.contains(id.as_str()))
                .map(|(id, v)| (id.clone(), *v))
                .collect();
            (table.clone(), kept)
        })
        .collect()
}

fn compare_shots(expected: &StoreShot, actual: &StoreShot, what: &str) -> Result<(), String> {
    if expected == actual {
        return Ok(());
    }
    let mut diffs = Vec::new();
    let tables: BTreeSet<&String> = expected.keys().chain(actual.keys()).collect();
    for t in tables {
        let a = expected.get(t);
        let b = actual.get(t);
        if a != b {
            let keys: BTreeSet<&String> = a
                .into_iter()
                .flat_map(|m| m.keys())
                .chain(b.into_iter().flat_map(|m| m.keys()))
                .collect();
            let count = keys
                .into_iter()
                .filter(|k| a.and_then(|m| m.get(*k)) != b.and_then(|m| m.get(*k)))
                .count();
            diffs.push(format!("{t}({count})"));
        }
    }
    Err(format!("NOT IDENTICAL ({what}): differs in {}", diffs.join(", ")))
}

fn capture_store_meta(store: &Path, dev: u64, ino: u64) -> Result<StoreMeta, String> {
    let md = fs::symlink_metadata(store)
        .map_err(|e| format!("stat {} failed: {e}", store.display()))?;
    if md.dev() != dev || md.ino() != ino {
        return Err(format!("store {} inode changed before pause", store.display()));
    }
    let db_mode = md.permissions().mode() & 0o7777;
    if db_mode & 0o200 == 0 {
        return Err(format!(
            "store {} is already write-protected (mode {:o}); an earlier run stopped here",
            store.display(),
            db_mode
        ));
    }
    let mut modes = BTreeMap::new();
    for side in SIDES {
        let p = sibling_path(store, side);
        let mode = fs::symlink_metadata(&p)
            .ok()
            .map(|m| m.permissions().mode() & 0o7777)
            .unwrap_or(db_mode);
        modes.insert(side.to_owned(), mode);
    }
    Ok(StoreMeta { dev, ino, modes })
}

fn open_rw_store(store: &Path) -> Result<Connection, String> {
    let con = Connection::open_with_flags(
        store,
        OpenFlags::SQLITE_OPEN_READ_WRITE | OpenFlags::SQLITE_OPEN_NO_MUTEX,
    )
    .map_err(|e| format!("open rw {} failed: {e}", store.display()))?;
    let _ = con.set_db_config(DbConfig::SQLITE_DBCONFIG_NO_CKPT_ON_CLOSE, true);
    let _ = con.busy_timeout(Duration::from_secs(60));
    con.execute_batch("PRAGMA foreign_keys = ON;")
        .map_err(|e| format!("PRAGMA foreign_keys failed: {e}"))?;
    Ok(con)
}

fn populate_dead_temp_table(con: &Connection, dead: &BTreeSet<String>) -> Result<(), String> {
    con.execute_batch("CREATE TEMP TABLE dead_clean_ids(id TEXT PRIMARY KEY);")
        .map_err(|e| format!("create temp table failed: {e}"))?;
    let mut ins = con
        .prepare("INSERT INTO temp.dead_clean_ids(id) VALUES (?1)")
        .map_err(|e| format!("prepare temp insert failed: {e}"))?;
    for id in dead {
        ins.execute([id])
            .map_err(|e| format!("insert dead id {id} failed: {e}"))?;
    }
    Ok(())
}

fn drain_wal_if_wal(con: &Connection) -> Result<(), String> {
    let mode: String = con
        .query_row("PRAGMA journal_mode", [], |r| r.get(0))
        .map_err(|e| format!("PRAGMA journal_mode failed: {e}"))?;
    if !mode.eq_ignore_ascii_case("wal") {
        return Ok(());
    }
    for _ in 0..3 {
        let busy: i64 = con
            .query_row("PRAGMA wal_checkpoint(TRUNCATE)", [], |r| r.get(0))
            .map_err(|e| format!("wal_checkpoint(TRUNCATE) failed: {e}"))?;
        if busy == 0 {
            return Ok(());
        }
    }
    Err("the write-ahead log could not be emptied (busy after 3 tries)".to_owned())
}

fn restore_modes(store: &Path, modes: &BTreeMap<String, u32>) -> Result<(), String> {
    for side in SIDES {
        let p = sibling_path(store, side);
        if p.exists() {
            if let Some(&m) = modes.get(side) {
                fs::set_permissions(&p, Permissions::from_mode(m))
                    .map_err(|e| format!("restore mode {:o} on {} failed: {e}", m, p.display()))?;
            }
        }
    }
    Ok(())
}

fn restore_side_modes(store: &Path, modes: &BTreeMap<String, u32>) -> Result<(), String> {
    for side in ["-wal", "-shm"] {
        let p = sibling_path(store, side);
        if !p.exists() {
            continue;
        }
        let target = modes.get(side).copied().or_else(|| {
            let cur = fs::symlink_metadata(&p).ok()?.permissions().mode() & 0o7777;
            if cur & 0o200 == 0 {
                modes.get("").copied()
            } else {
                None
            }
        });
        if let Some(m) = target {
            fs::set_permissions(&p, Permissions::from_mode(m))
                .map_err(|e| format!("restore mode {:o} on {} failed: {e}", m, p.display()))?;
        }
    }
    Ok(())
}

fn probe_writer_release(store: &Path) -> Result<(), String> {
    let con = open_rw_store(store)?;
    con.execute_batch("BEGIN IMMEDIATE; ROLLBACK;")
        .map_err(|e| format!("post-release write probe failed: {e}"))
}

fn write_state(state_path: &Path, rec: &StateRecord<'_>) -> Result<(), String> {
    let dead_list: Vec<&str> = rec.dead_ids.iter().map(String::as_str).collect();
    let doc = json!({
        "state": rec.state,
        "what": rec.what,
        "pid": std::process::id(),
        "db": rec.store.to_string_lossy(),
        "dev": rec.meta.dev,
        "ino": rec.meta.ino,
        "modes": rec.meta.modes,
        "list": rec.dead_sha,
        "dead_ids": dead_list,
        "backup_dir": rec.backup_dir.to_string_lossy(),
        "before_bytes": rec.before_bytes,
        "at": rec.now,
    });
    let tmp = sibling_path(state_path, ".new");
    {
        let mut f = open_no_follow(
            &tmp,
            OpenOptions::new().write(true).create(true).truncate(true),
            false,
        )
        .map_err(|e| format!("write state {} failed: {e}", tmp.display()))?;
        f.write_all(serde_json::to_string(&doc).unwrap().as_bytes())
            .map_err(|e| format!("write state {} failed: {e}", tmp.display()))?;
        f.sync_all()
            .map_err(|e| format!("fsync state {} failed: {e}", tmp.display()))?;
    }
    fs::rename(&tmp, state_path)
        .map_err(|e| format!("rename state {} failed: {e}", state_path.display()))?;
    if let Some(parent) = state_path.parent() {
        fsync_dir(parent)?;
    }
    Ok(())
}

fn verify_shut(store: &Path, meta: &StoreMeta, env: &CleanEnv) -> Result<(), String> {
    let md = fs::symlink_metadata(store)
        .map_err(|e| format!("stat {} during shut check failed: {e}", store.display()))?;
    let mode = md.permissions().mode() & 0o7777;
    if mode != 0o400 || md.dev() != meta.dev || md.ino() != meta.ino {
        return Err(format!(
            "store {} mode or inode changed under this run (mode {:o}, dev/ino {}/{})",
            store.display(),
            mode,
            md.dev(),
            md.ino()
        ));
    }
    let writers = check_writers(env, store)?;
    if !writers.is_empty() {
        return Err(format!("writer appeared while store was gated: {}", writers.join(", ")));
    }
    Ok(())
}

fn check_writers(env: &CleanEnv, store: &Path) -> Result<Vec<String>, String> {
    if let Some(hook) = env.check_writers.as_ref() {
        return hook(store);
    }
    find_store_writers(&env.proc_root, store, std::process::id())
}

/// Inspect `proc_root` for any process other than `self_pid` that holds `store` (or its `-wal`/`-shm` sidecars) open
/// for writing (or any `devin` process holding the store at all). Read-only `fleetd` holders (whose `sessions.db` fd
/// has `O_RDONLY`, even though SQLite opens `-wal`/`-shm` `O_RDWR`) are allowed; unreadable same-uid `/proc/<pid>/fd`
/// or `fdinfo` entries fail closed.
pub(crate) fn find_store_writers(proc_root: &Path, store: &Path, self_pid: u32) -> Result<Vec<String>, String> {
    let db_canon = fs::canonicalize(store)
        .map_err(|e| format!("canonicalize {} failed: {e}", store.display()))?;
    let db_md = fs::metadata(&db_canon)
        .map_err(|e| format!("stat {} failed: {e}", db_canon.display()))?;
    let db_id = (db_md.dev(), db_md.ino());
    let db_str = db_canon.to_string_lossy().into_owned();
    let wal_str = format!("{db_str}-wal");
    let shm_str = format!("{db_str}-shm");
    let sidecar_ids: BTreeSet<(u64, u64)> = ["-wal", "-shm"]
        .iter()
        .filter_map(|s| fs::metadata(sibling_path(&db_canon, s)).ok())
        .map(|m| (m.dev(), m.ino()))
        .collect();
    let my_uid = fs::metadata(proc_root.join("self"))
        .or_else(|_| fs::metadata("/proc/self"))
        .map(|m| m.uid())
        .map_err(|e| format!("cannot read own uid: {e}"))?;

    let entries = fs::read_dir(proc_root)
        .map_err(|e| format!("cannot read {}: {e}", proc_root.display()))?;
    let mut writers = Vec::new();
    for entry in entries {
        let entry = entry.map_err(|e| format!("read_dir {} failed: {e}", proc_root.display()))?;
        let name = entry.file_name();
        let Some(name_str) = name.to_str() else { continue };
        let Ok(pid) = name_str.parse::<u32>() else { continue };
        if pid == self_pid {
            continue;
        }
        let pid_dir = entry.path();
        let pid_md = match fs::symlink_metadata(&pid_dir) {
            Ok(m) => m,
            Err(e) if e.kind() == io::ErrorKind::NotFound => continue,
            Err(e) => return Err(format!("stat {} failed: {e}", pid_dir.display())),
        };
        let fd_dir = pid_dir.join("fd");
        let fds = match fs::read_dir(&fd_dir) {
            Ok(rd) => rd,
            Err(e) if e.kind() == io::ErrorKind::NotFound => continue,
            Err(e) if e.kind() == io::ErrorKind::PermissionDenied && pid_md.uid() != my_uid => continue,
            Err(e) => return Err(format!("cannot inspect {} for pid {pid}: {e}", fd_dir.display())),
        };

        let mut holds_db_ro = false;
        let mut holds_db_rw = false;
        let mut holds_sidecar = false;
        for fd_entry in fds {
            let Ok(fd_entry) = fd_entry else { continue };
            let fd_path = fd_entry.path();
            let target = match fs::read_link(&fd_path) {
                Ok(t) => t,
                Err(e) if e.kind() == io::ErrorKind::NotFound => continue,
                Err(_) => continue,
            };
            let target_s = target.to_string_lossy();
            let stripped = target_s.strip_suffix(" (deleted)").unwrap_or(&target_s);
            let fd_id = fs::metadata(&fd_path).ok().map(|m| (m.dev(), m.ino()));
            let is_db = stripped == db_str || fd_id == Some(db_id);
            let is_sidecar = stripped == wal_str
                || stripped == shm_str
                || fd_id.is_some_and(|id| sidecar_ids.contains(&id));

            if is_db {
                let fd_name = fd_entry.file_name();
                let info_path = pid_dir.join("fdinfo").join(&fd_name);
                let info_bytes = match read_regular(&info_path) {
                    Ok(b) => b,
                    Err(e) if e.kind() == io::ErrorKind::NotFound => continue,
                    Err(e) => return Err(format!("cannot read {}: {e}", info_path.display())),
                };
                let info = String::from_utf8_lossy(&info_bytes);
                let flags = parse_fdinfo_flags(&info)
                    .ok_or_else(|| format!("unparseable flags in {}", info_path.display()))?;
                if flags & 3 == 0 {
                    holds_db_ro = true;
                } else {
                    holds_db_rw = true;
                }
            } else if is_sidecar {
                holds_sidecar = true;
            }
        }
        if !holds_db_ro && !holds_db_rw && !holds_sidecar {
            continue;
        }
        let comm = match read_regular(&pid_dir.join("comm")) {
            Ok(b) => String::from_utf8_lossy(&b).trim().to_owned(),
            Err(e) if e.kind() == io::ErrorKind::NotFound => continue,
            Err(e) => return Err(format!("cannot read {}/comm: {e}", pid_dir.display())),
        };
        if holds_db_rw || (holds_sidecar && !holds_db_ro) || comm == "devin" {
            writers.push(format!("{pid} ({comm})"));
        }
    }
    writers.sort();
    Ok(writers)
}

fn parse_fdinfo_flags(text: &str) -> Option<u32> {
    for line in text.lines() {
        if let Some(rest) = line.strip_prefix("flags:") {
            return u32::from_str_radix(rest.trim(), 8).ok();
        }
    }
    None
}
