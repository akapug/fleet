//! The age bounds on what fabd's own state root keeps: a finished job's result, the audit outbox, and the bare source
//! store of a project nobody submits to.
//!
//! What a round never removes: a result of a job that is not finished; one whose job the land's records still name
//! (HELD_BY, and this database's own land and step-reuse tables); a source store of a project with an open job, an
//! unsettled effect or land, a recent submit, or a ref that is no cache of an upload. A witness that does not read keeps
//! everything it speaks for. The names are read again inside the transaction that deletes the rows and before each folder
//! goes, so one that comes while the round runs holds its result too. The jobs and job_specs rows stay: every reader of an old job (job.get, the land's builder
//! gate and receipt checks) answers from them, and no setting ever bounded them.
//!
//! retention.mode decides what a round does, read again before every batch and every folder: `count` (the default) only
//! writes what it would remove to retention/would-remove.tsv, `remove` removes, `off` stops at once, with no restart
//! (`fab settings set retention.mode off --because WHY`).
//!
//! No age is trusted when the wall clock ran ahead of the time that passed, or this fabd began more than a day after the
//! last time its store saw: then a round removes nothing, lists nothing, notes no time and says so, until retention.mode is
//! set to remove by someone who has looked at the clock.
//!
//! The first pass that removes is saved: each row leaves the database only after it is synced
//! into retention/first-pass-until-DATE.jsonl.gz, which goes at that date (SAVED_DAYS). A line is one row,
//! {"table":NAME,"row":{COLUMN:VALUE}} with a blob as {"hex":TEXT}, so an INSERT OR IGNORE of its columns puts it back: a
//! round that ended before a saved row went saves it again. The folders of results/ are not in it.
//!
//! The database gives freed pages back to itself, not to the disk (auto_vacuum is 0 in every fabd database), so its file
//! stops growing and does not shrink.

use crate::sources::SourceStore;
use crate::sqlite_store::{canon_encode, database_in, whole_spec};
use crate::store::FabStore;
use crate::{FabConfig, FabError};
use fleetd_infra::fs::{create_private_dirs, open_no_follow, read_regular, replace_atomic, HeldDirectory, ReplaceOptions};
use rusqlite::{params, Connection, OpenFlags, OptionalExtension};
use serde_json::{json, Map, Value};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::io::{BufRead, BufReader, ErrorKind, Read, Seek, SeekFrom, Write};
use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, Instant};

/// Minutes a finished job's result (its job_results row and its folder under results/) is kept; 0 keeps every one.
pub const RESULT_RETENTION_MIN: &str = "job.result_retention_min";
pub const DEFAULT_RESULT_RETENTION_MIN: u64 = 10_080;
/// Days a project's source store is kept after its last submit; 0 keeps every one.
pub const REPO_RETENTION_DAYS: &str = "source.repo_retention_days";
pub const DEFAULT_REPO_RETENTION_DAYS: u64 = 30;
/// What a round does: `count` lists what it would remove, `remove` removes it, `off` nothing. Read live.
pub const MODE: &str = "retention.mode";
pub const DEFAULT_MODE: &str = "count";
/// Days the saved first pass is kept: a month in which someone may still ask for a row back.
const SAVED_DAYS: i64 = 30;
/// Bytes from which a closed log is packed: smaller ones hold little together.
const PACK_MIN_BYTES: u64 = 64 << 10;
/// Bytes from which a command argument is long: seven times the note that stands in its place.
const SPEC_TEXT_MIN_BYTES: usize = 1024;
/// `count` says what a cut would take, `cut` cuts, `restore` puts every text back, `off` nothing. It writes only while
/// retention.mode is remove. Read live.
pub const SPEC_TEXT_MODE: &str = "job.spec_text_mode";
pub const DEFAULT_SPEC_TEXT_MODE: &str = "count";
/// The land's records that hold a job's result while they name it: each a file, or a folder that is read whole, the folders
/// in it and the closed logs packed with zstd too, but for the git checkouts in it. The default is where the lander writes: a
/// log for each project, the closed logs beside it, and the orders it has not taken yet. One that is absent names nothing; one that does not read
/// holds every result, and so does one whose own folder is not there. An empty list says that no land record holds a result.
pub const HELD_BY: &str = "job.result_held_by";
pub const DEFAULT_HELD_BY: [&str; 1] = ["~/.fleet/_global/land"];

/// How a round goes. No settings: a house chooses what is removed and how old it is, never this; the fields are for tests.
#[derive(Debug, Clone)]
pub struct Pace {
    /// Seconds between rounds.
    pub sweep_s: u64,
    /// Seconds a round works before it leaves the rest to the next turn of the loop, and a new fabd waits before its first.
    pub round_s: u64,
    /// Rows one write transaction removes. fabd's writer waits for it, so it bounds that wait.
    pub batch_rows: usize,
    /// Minutes an audit_outbox row is kept after its operation (30 days); 0 keeps every one.
    pub outbox_min: u64,
    /// Days a finished job's long command texts stay in its spec; then each is kept once (spec_text.rs). 0 leaves them.
    pub spec_text_days: u64,
    /// Seconds after its last write from which a finished job's log is packed (fleetd_infra::joblog).
    pub pack_after_s: u64,
    /// The most logs one round packs, the largest first.
    pub pack_files: usize,
    /// Whether a new fabd's clock needs the kernel's word that a time source steers it. A box with none sets retention.mode.
    pub clock_sync: bool,
}

impl Default for Pace {
    fn default() -> Self { Self { sweep_s: 3600, round_s: 30, batch_rows: 100, outbox_min: 43_200, spec_text_days: 3, pack_after_s: 86_400, pack_files: 2000, clock_sync: true } }
}

/// Every setting read here, each live (server.rs reads_live).
pub const KEYS: [&str; 5] = [SPEC_TEXT_MODE, RESULT_RETENTION_MIN, REPO_RETENTION_DAYS, HELD_BY, MODE];

/// Seconds the wall clock may gain on the time that really passed before a round trusts no age.
const CLOCK_SLACK_S: u64 = 3600;
/// Seconds a start may lie after the last time this store is known to have seen, before its clock needs a word from outside.
const START_GAP_S: i64 = 86_400;
/// The folder under the state root for the list and the saved pass.
pub const DIR: &str = "retention";
const LIST: &str = "would-remove.tsv";
const STATE: &str = "state.json";
const MINUTE_MS: u64 = 60_000;
/// Batches of rows saved in one append, so a gzip member has enough to pack.
const SAVE_BATCHES: usize = 20;
/// The longest the loop sleeps before it reads the settings again.
const LOOK_S: u64 = 30;
const FINISHED: &str = "('SUCCEEDED','FAILED','CANCELLED')";

/// A setting's check at the config's door (daemon.rs), and what it must be.
pub fn validate(key: &str, v: &Value) -> Result<(), String> {
    let ok = match key {
        HELD_BY => v.as_array().is_some_and(|a| a.iter().all(|p| p.as_str().is_some_and(|p| p.starts_with('/') || p.starts_with("~/")))),
        MODE => matches!(v.as_str(), Some("off" | "count" | "remove")),
        SPEC_TEXT_MODE => matches!(v.as_str(), Some("off" | "count" | "cut" | "restore")),
        _ => v.as_u64().is_some(),
    };
    let want = match key {
        HELD_BY => "a list of paths, each absolute or under ~/",
        MODE => "off, count or remove",
        SPEC_TEXT_MODE => "off, count, cut or restore",
        _ => "a whole number >= 0 (0: keep every one)",
    };
    if ok { Ok(()) } else { Err(format!("policy.{key} must be {want}")) }
}

/// Whether a job that ended at this ms is past job.result_retention_min, so its result may be gone: the minutes, if so.
pub(crate) fn result_expired(settings: &BTreeMap<String, Value>, config: &FabConfig, ended_ms: u64) -> Option<u64> {
    let keep = crate::live_setting(settings, config, RESULT_RETENTION_MIN).and_then(Value::as_u64).unwrap_or(DEFAULT_RESULT_RETENTION_MIN);
    (keep > 0 && ended_ms.saturating_add(keep.saturating_mul(MINUTE_MS)) < crate::now_ms()).then_some(keep)
}

/// What one round removed (or, counting, would remove), what it left for the next, and why it left it.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct Swept {
    pub result_rows: u64,
    pub result_dirs: u64,
    pub result_bytes: u64,
    pub outbox_rows: u64,
    pub repos: u64,
    pub repo_bytes: u64,
    /// Specs whose long texts were cut or put back; counting, all that a cut would change.
    pub specs: u64,
    pub spec_bytes: u64,
    /// Logs packed, and the bytes that gave back.
    pub packed_logs: u64,
    pub packed_bytes: u64,
    /// The longest one write transaction held fabd's store.
    pub longest_hold_us: u64,
    /// Work was left when the round's time ended.
    pub more: bool,
    /// What did not read or remove, each said once a round.
    pub kept: Vec<String>,
    /// Counting: a line for each thing it would remove. None: removing.
    pub list: Option<String>,
}

impl Swept {
    fn any(&self) -> bool { self.result_rows + self.result_dirs + self.outbox_rows + self.repos > 0 }

    /// Counting: list one thing in place of removing it, and say so. A field is a name, a number or a time.
    pub(crate) fn listed(&mut self, fields: &[&str]) -> bool {
        let Some(list) = self.list.as_mut() else { return false };
        list.push_str(&fields.join("\t"));
        list.push('\n');
        true
    }
}

/// The settings of one round, each a live config.set's value, else the policy file's.
struct Policy {
    mode: String,
    spec_mode: String,
    spec_s: i64,
    result_s: i64,
    outbox_s: i64,
    repo_s: i64,
    held_by: Vec<PathBuf>,
    /// Someone asked for removal in this fabd's own life, so its clock has been looked at. A count asked for is no such word:
    /// it is how one looks.
    set_live: bool,
}

pub struct Retention {
    config: FabConfig,
    store: Arc<Mutex<Box<dyn FabStore>>>,
    sources: Arc<SourceStore>,
    next_ms: AtomicU64,
    /// The mode of the last look: a change runs a round now.
    last: Mutex<String>,
    /// The wall clock, in ms, and the running time when this fabd began.
    born: (u64, Uptime),
    /// The clock this fabd began with is known to be right.
    trusted: AtomicBool,
    synced: fn() -> bool,
    packed: Mutex<Packed>,
}

impl Retention {
    /// synced: whether a time source steers this box's clock (fleetd_infra::time::clock_synced).
    pub fn new(config: &FabConfig, store: Arc<Mutex<Box<dyn FabStore>>>, sources: Arc<SourceStore>, synced: fn() -> bool) -> Self {
        Self {
            config: config.clone(), store, sources, last: Mutex::new(String::new()),
            born: (crate::now_ms(), Uptime::now()), trusted: AtomicBool::new(false), synced, packed: Mutex::default(),
            next_ms: AtomicU64::new(crate::now_ms().saturating_add(config.retention.round_s.saturating_mul(1000))),
        }
    }

    fn policy(&self) -> Result<Policy, FabError> {
        let store = self.store.lock().map_err(|_| FabError::internal("store lock poisoned"))?;
        let live = |key: &str| crate::live_setting(&store.snapshot().settings, &self.config, key);
        let read = |key: &str, default: u64| live(key).and_then(Value::as_u64).unwrap_or(default);
        let seconds = |n: u64, each: u64| i64::try_from(n.saturating_mul(each)).unwrap_or(i64::MAX);
        Ok(Policy {
            mode: live(MODE).and_then(Value::as_str).unwrap_or(DEFAULT_MODE).to_owned(),
            spec_mode: live(SPEC_TEXT_MODE).and_then(Value::as_str).unwrap_or(DEFAULT_SPEC_TEXT_MODE).to_owned(),
            spec_s: seconds(self.config.retention.spec_text_days, 86_400),
            result_s: seconds(read(RESULT_RETENTION_MIN, DEFAULT_RESULT_RETENTION_MIN), 60),
            outbox_s: seconds(self.config.retention.outbox_min, 60),
            repo_s: seconds(read(REPO_RETENTION_DAYS, DEFAULT_REPO_RETENTION_DAYS), 86_400),
            held_by: match live(HELD_BY).and_then(Value::as_array) {
                Some(paths) => paths.iter().filter_map(Value::as_str).map(|p| fleetd_infra::fs::configwrite::expand_path(p, None)).collect(),
                None => DEFAULT_HELD_BY.iter().map(|p| fleetd_infra::fs::configwrite::expand_path(p, None)).collect(),
            },
            set_live: store.snapshot().settings.get(MODE).and_then(Value::as_str) == Some("remove"),
        })
    }

    /// Whether the modes are still those the round began with: the live stop, asked before each batch and folder.
    fn still(&self, policy: &Policy) -> bool {
        self.store.lock().is_ok_and(|store| {
            let is = |key, default: &str, was: &str| crate::live_setting(&store.snapshot().settings, &self.config, key).and_then(Value::as_str).unwrap_or(default) == was;
            is(MODE, DEFAULT_MODE, &policy.mode) && is(SPEC_TEXT_MODE, DEFAULT_SPEC_TEXT_MODE, &policy.spec_mode)
        })
    }

    /// Seconds the loop may sleep before the next turn: to the next round, and never past LOOK_S, so a mode set live is seen.
    pub fn due_in_s(&self, now_ms: u64) -> u64 { self.next_ms.load(Ordering::Relaxed).saturating_sub(now_ms).div_ceil(1000).min(LOOK_S) }

    /// Run the round if it is due, or the mode changed, and say what it did. Called by the gc loop, never by a request.
    pub fn turn(&self, stopped: &dyn Fn() -> bool) {
        let now = crate::now_ms();
        let policy = match self.policy() {
            Ok(p) => p,
            Err(e) => { eprintln!("fabd: retention: no round: {}", e.message); return; }
        };
        let changed = self.last.lock().is_ok_and(|mut last| {
            let is = format!("{} {}", policy.mode, policy.spec_mode);
            let was = std::mem::replace(&mut *last, is.clone());
            !was.is_empty() && was != is
        });
        if !changed && self.next_ms.load(Ordering::Relaxed) > now { return; }
        let mut wait = self.config.retention.sweep_s.saturating_mul(1000);
        match self.run(&policy, now, stopped) {
            Ok(did) => {
                if did.more { wait = wait.min(1000); }
                if did.any() {
                    let (verb, end) = match &did.list {
                        Some(_) => ("would remove", format!("nothing removed (retention.mode count); the list is {}", self.dir().join(LIST).display())),
                        None => ("removed", format!("longest hold of the store {} us{}", did.longest_hold_us, if did.more { "; more is left" } else { "" })),
                    };
                    eprintln!("fabd: retention: {verb} {} result row(s), {} result folder(s) ({} bytes), {} outbox row(s), {} source store(s) ({} bytes); {end}",
                        did.result_rows, did.result_dirs, did.result_bytes, did.outbox_rows, did.repos, did.repo_bytes);
                }
                if did.packed_logs > 0 { eprintln!("fabd: retention: packed {} log(s), {} bytes smaller", did.packed_logs, did.packed_bytes); }
                if did.specs > 0 {
                    let verb = match (policy.mode.as_str(), policy.spec_mode.as_str()) {
                        ("remove", "cut") => "cut",
                        ("remove", "restore") => "put back",
                        _ => "would cut",
                    };
                    eprintln!("fabd: retention: {verb} the long command texts of {} old job(s), {} bytes ({SPEC_TEXT_MODE} {}); longest hold of the store {} us",
                        did.specs, did.spec_bytes, policy.spec_mode, did.longest_hold_us);
                }
                for why in &did.kept { eprintln!("fabd: retention: {why}"); }
            }
            Err(e) => eprintln!("fabd: retention: the round failed, nothing more removed: {}", e.message),
        }
        self.next_ms.store(crate::now_ms().saturating_add(wait), Ordering::Relaxed);
    }

    fn dir(&self) -> PathBuf { self.config.data_dir.join(DIR) }

    /// One round, as of now_ms, under the settings of this moment.
    pub fn round(&self, now_ms: u64, stopped: &dyn Fn() -> bool) -> Result<Swept, FabError> { self.run(&self.policy()?, now_ms, stopped) }

    /// Why no age can be trusted: the wall clock leapt since this fabd began, or began far past the last time the store saw.
    /// Set forward, it makes everything old at once, and what goes does not come back when it is set right.
    fn clock_doubt(&self, policy: &Policy, db: &Connection, saved: &mut Saved, now_ms: u64) -> Result<Option<String>, FabError> {
        let ran_ms = self.born.0.saturating_add(self.born.1.passed_ms());
        if now_ms > ran_ms.saturating_add(CLOCK_SLACK_S * 1000) {
            return Ok(Some(format!("nothing is removed: the clock is {} s ahead of the time this fabd has run, so no age is known until it restarts", (now_ms - ran_ms) / 1000)));
        }
        if self.trusted.load(Ordering::Relaxed) { return Ok(None); }
        let now = i64::try_from(now_ms / 1000).unwrap_or(i64::MAX);
        // The last round's own time; before the first one, the newest operation from before this fabd began: one it took itself
        // has the time of the very clock in doubt.
        let seen = match saved.state.get("seen").and_then(Value::as_i64) {
            Some(at) => Some(at),
            None => db.query_row("SELECT created_at FROM operations WHERE created_at<?1 ORDER BY rowid DESC LIMIT 1",
                    params![i64::try_from(self.born.0 / 1000).unwrap_or(i64::MAX)], |r| r.get(0)).optional()
                .map_err(|e| FabError::internal(format!("retention reads the newest operation: {e}")))?,
        };
        if let Some(at) = seen.filter(|at| now > at.saturating_add(START_GAP_S) && !policy.set_live) {
            // Kept, so a restart does not take this fabd's own operations for an earlier time.
            if !saved.state.contains_key("seen") { saved.note(at)?; }
            return Ok(Some(format!("nothing is removed: this fabd began {} h after the last time its store saw ({}), so its clock may be wrong; if {} is right, set {MODE} to remove (fab settings set)",
                (now - at) / 3600, fleetd_infra::time::epoch_ts(at), fleetd_infra::time::epoch_ts(now))));
        }
        // Within a day it may still be wrong by hours, and only a time source can tell.
        if self.config.retention.clock_sync && !policy.set_live && !(self.synced)() {
            return Ok(Some(format!("nothing is removed: no time source has set this box's clock ({}) yet; if it is right, set {MODE} to remove (fab settings set)",
                fleetd_infra::time::epoch_ts(now))));
        }
        self.trusted.store(true, Ordering::Relaxed);
        Ok(None)
    }

    /// Reads go through a connection of their own, so only the deletes hold fabd's store.
    // writes: fleet's own
    fn run(&self, policy: &Policy, now_ms: u64, stopped: &dyn Fn() -> bool) -> Result<Swept, FabError> {
        let mut did = Swept::default();
        let path = database_in(&self.config.data_dir);
        if !path.is_file() { return Ok(did); } // a store that is no database keeps no rows to judge a result by
        let now = i64::try_from(now_ms / 1000).unwrap_or(i64::MAX);
        if !matches!(policy.mode.as_str(), "count" | "remove") { return Ok(did); }
        let mut saved = Saved::open(self.dir(), policy, now)?;
        let failed = |what: &'static str| move |e: rusqlite::Error| FabError::internal(format!("retention reads {what}: {e}"));
        let db = Connection::open_with_flags(&path, OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX).map_err(failed("the database"))?;
        db.busy_timeout(Duration::from_secs(5)).map_err(failed("the database"))?;
        if let Some(why) = self.clock_doubt(policy, &db, &mut saved, now_ms)? { did.kept.push(why); return Ok(did); }
        saved.seen(now, policy.mode == "remove")?;
        let counting = policy.mode == "count";
        if counting { did.list = Some(String::from("what\tproject\tname\tlast_used\tbytes\n")); }
        let end = Instant::now() + Duration::from_secs(self.config.retention.round_s);
        let halted = || stopped() || !self.still(policy);
        // A count holds nobody, and a cut one is no list to judge by.
        let over = || halted() || (!counting && Instant::now() >= end);
        let mut whole = true;
        if policy.result_s > 0 {
            // fabd's own land bridge keeps its receipts beside the database (lib.rs default_parts).
            let own = self.config.data_dir.join("land_receipts.json");
            let mut packed = self.packed.lock().unwrap_or_else(PoisonError::into_inner);
            let mut held = Held { db: &db, by: &policy.held_by, own: &own, read: HashMap::new(), packed: &mut packed, names: HashSet::new() };
            match held.look() {
                Err(why) => { whole = false; did.kept.push(format!("every result stays, {}", why.message)); }
                Ok(()) => {
                    let before = now.saturating_sub(policy.result_s);
                    let swept = self.sweep_result_rows(&mut held, before, &over, &mut saved, &mut did)
                        .and_then(|going| self.sweep_result_dirs(&mut held, before, &going, &over, &mut did));
                    // The other bounds do not wait for this one.
                    if let Err(e) = swept { whole = false; did.kept.push(format!("the results past their bound stay, {}", e.message)); }
                }
            }
        }
        if policy.outbox_s > 0 { self.sweep_outbox(&db, now.saturating_sub(policy.outbox_s), &over, &mut saved, &mut did)?; }
        if policy.repo_s > 0 {
            self.sources.retire_repos(now, policy.repo_s, &|project| idle_since(&db, project, now), &over, &mut did);
        }
        if (policy.spec_s > 0 || policy.spec_mode == "restore") && matches!(policy.spec_mode.as_str(), "count" | "cut" | "restore") { self.sweep_specs(policy, &db, now.saturating_sub(policy.spec_s), &over, &mut saved, &mut did)?; }
        // Last: a backlog of logs takes the whole of a round's time, and no other bound waits for it.
        self.pack_logs(&db, now, &over, &mut did)?;
        did.more = over() && !halted();
        if halted() { return Ok(did); }
        if let Some(list) = &did.list {
            replace_atomic(&self.dir().join(LIST), list.as_bytes(), ReplaceOptions { mode: 0o600 }).map_err(|e| FabError::internal(format!("{LIST}: {e}")))?;
        } else if !did.more && whole { saved.end()?; }
        Ok(did)
    }

    /// Pack the logs of finished jobs that nothing wrote for pack_after_s, the largest first. A log that does not pack stays
    /// as it is and is named. Every reader opens a log through fleetd_infra::joblog.
    fn pack_logs(&self, db: &Connection, now: i64, over: &dyn Fn() -> bool, did: &mut Swept) -> Result<(), FabError> {
        let dir = self.config.data_dir.join("results");
        let before = now.saturating_sub(i64::try_from(self.config.retention.pack_after_s).unwrap_or(i64::MAX));
        let ctx = |e: rusqlite::Error| FabError::internal(format!("retention reads the ended attempts: {e}"));
        // Packed only on the store's own word: the job's result is past the age, and this attempt's row says it ended.
        let mut ended = db.prepare(&format!("SELECT 1 FROM projects p CROSS JOIN job_results r CROSS JOIN jobs j CROSS JOIN attempts a
            WHERE r.project_id=p.project_id AND r.job_id=?1 AND r.finished_at<?3 AND j.project_id=p.project_id AND j.job_id=?1 AND j.state IN {FINISHED}
            AND a.project_id=p.project_id AND a.job_id=?1 AND a.attempt_id=?2 AND a.state IN ('FINISHED','ABORTED')")).map_err(ctx)?;
        let jobs = match std::fs::read_dir(&dir) {
            Ok(jobs) => jobs,
            Err(e) if e.kind() == ErrorKind::NotFound => return Ok(()),
            Err(e) => { did.kept.push(format!("no log is packed, {} does not open: {e}", dir.display())); return Ok(()); }
        };
        let mut logs = Vec::new();
        for job in jobs.flatten() {
            if over() { break; }
            let name = job.file_name();
            if !name.to_str().is_some_and(|n| n.starts_with("job_")) || !job.file_type().is_ok_and(|t| t.is_dir()) { continue; }
            let Ok(files) = std::fs::read_dir(job.path()) else { continue };
            for file in files.flatten() {
                if !file.file_name().to_str().is_some_and(|n| n.starts_with("att_") && n.ends_with(".log")) { continue; }
                let Ok(m) = file.metadata() else { continue };
                if m.is_file() && m.len() >= PACK_MIN_BYTES && m.mtime() < before { logs.push((m.len(), m.mtime(), file.path())); }
            }
        }
        logs.sort_unstable_by(|a, b| b.cmp(a));
        let mut failed = 0u64;
        let mut taken = 0;
        for (bytes, mtime, path) in logs {
            if over() || taken >= self.config.retention.pack_files { break; }
            let job = path.parent().and_then(Path::file_name).and_then(|n| n.to_str());
            let (Some(job), Some(attempt)) = (job, path.file_stem().and_then(|n| n.to_str())) else { continue };
            if !ended.exists(params![job, attempt, before]).map_err(ctx)? { continue; }
            taken += 1;
            let name = path.strip_prefix(&dir).unwrap_or(&path).display().to_string();
            if did.listed(&["log to pack", "", &name, &fleetd_infra::time::epoch_ts(mtime), &bytes.to_string()]) { continue; }
            match fleetd_infra::joblog::pack(&path) {
                Ok(Some(packed)) => { did.packed_logs += 1; did.packed_bytes += bytes.saturating_sub(packed); }
                Ok(None) => {}
                Err(e) => { if failed == 0 { did.kept.push(format!("results/{name} stays plain: {e}")); } failed += 1; }
            }
        }
        if failed > 1 { did.kept.push(format!("{failed} logs stay plain")); }
        Ok(())
    }

    /// Remove the outbox's oldest rows past the bound, but never its newest, which the next one links to.
    fn sweep_outbox(&self, db: &Connection, before: i64, over: &dyn Fn() -> bool, saved: &mut Saved, did: &mut Swept) -> Result<(), FabError> {
        let ctx = |e: rusqlite::Error| FabError::internal(format!("retention reads the outbox: {e}"));
        let some = self.config.retention.batch_rows.saturating_mul(SAVE_BATCHES);
        let mut past = 0i64;
        if did.list.is_some() {
            let mut by: BTreeMap<String, (u64, i64, i64)> = BTreeMap::new();
            let mut st = db.prepare("SELECT a.project_id, a.seq, o.created_at FROM (SELECT * FROM audit_outbox WHERE seq>?1 ORDER BY seq LIMIT ?2) a
                CROSS JOIN operations o ON o.project_id=a.project_id AND o.op_id=a.op_id
                WHERE o.created_at<?3 AND a.seq<(SELECT MAX(seq) FROM audit_outbox) ORDER BY a.seq").map_err(ctx)?;
            loop {
                let was = past;
                let mut got = st.query(params![past, i64::try_from(some).unwrap_or(i64::MAX), before]).map_err(ctx)?;
                while let Some(row) = got.next().map_err(ctx)? {
                    past = row.get(1).map_err(ctx)?;
                    let at: i64 = row.get(2).map_err(ctx)?;
                    let of = by.entry(row.get(0).map_err(ctx)?).or_insert((0, at, at));
                    *of = (of.0 + 1, of.1.min(at), of.2.max(at));
                }
                if past == was || over() { break; }
            }
            for (project, (rows, first, last)) in by {
                did.outbox_rows += rows;
                did.listed(&["outbox rows", &project, &format!("{rows} since {}", fleetd_infra::time::epoch_ts(first)), &fleetd_infra::time::epoch_ts(last), ""]);
            }
            return Ok(());
        }
        while !over() {
            let mut rows = Vec::new();
            {
                let mut st = db.prepare_cached("SELECT a.* FROM (SELECT * FROM audit_outbox WHERE seq>?1 ORDER BY seq LIMIT ?2) a
                    CROSS JOIN operations o ON o.project_id=a.project_id AND o.op_id=a.op_id
                    WHERE o.created_at<?3 AND a.seq<(SELECT MAX(seq) FROM audit_outbox) ORDER BY a.seq").map_err(ctx)?;
                let mut got = st.query(params![past, i64::try_from(some).unwrap_or(i64::MAX), before]).map_err(ctx)?;
                while let Some(row) = got.next().map_err(ctx)? { rows.push((row.get::<_, i64>("seq").map_err(ctx)?, line_of("audit_outbox", row).map_err(ctx)?)); }
            }
            let Some(through) = rows.last().map(|(seq, _)| *seq) else { return Ok(()) };
            saved.keep(rows.iter().map(|(_, line)| line.as_str()))?;
            while !over() {
                let gone = self.write(did, |store| store.retire_outbox(before, through, self.config.retention.batch_rows))?;
                did.outbox_rows += gone;
                if gone == 0 { break; }
            }
            // Rows of a younger operation can stay between: go on past them.
            past = through;
        }
        Ok(())
    }

    /// Take the long command texts out of each finished job's spec past the bound, or count them, or put them all back. How
    /// far it came is kept with the round's state, so an old spec is read once and not in every round.
    fn sweep_specs(&self, policy: &Policy, db: &Connection, before: i64, over: &dyn Fn() -> bool, saved: &mut Saved, did: &mut Swept) -> Result<(), FabError> {
        let ctx = |e: rusqlite::Error| FabError::internal(format!("retention reads the specs: {e}"));
        let writes = policy.mode == "remove" && policy.spec_mode != "count";
        let restores = policy.spec_mode == "restore";
        if restores && !writes { return Ok(()); }
        let key = if !writes { "spec_count" } else if restores { "spec_restore" } else { "spec_cut" };
        // What a cut left to do is no longer known once texts went back, and the other way round.
        if writes { for other in ["spec_count", "spec_restore", "spec_cut"] { if other != key { saved.state.remove(other); } } }
        let kept = saved.state.get(key).filter(|k| k["min"] == json!(SPEC_TEXT_MIN_BYTES)).cloned().unwrap_or_default();
        let whole = |v: &Value| v.as_u64().unwrap_or(0);
        let mut cursor = kept["past"].as_i64().unwrap_or(0);
        let mut saved_past = cursor;
        let mut blocked = false;
        let mut missing_specs = 0u64;
        let mut first_missing: Option<(String, String, String)> = None;
        let mut by: BTreeMap<String, (u64, u64)> = kept["by"].as_object().into_iter().flatten().map(|(p, n)| (p.clone(), (whole(&n[0]), whole(&n[1])))).collect();
        let before = if restores { i64::MAX } else { before };
        while !over() {
            let mut rows = Vec::new();
            let mut last_cursor = cursor;
            let mut last_saved = saved_past;
            let mut ended = true;
            {
                let mut st = db.prepare_cached(&format!("SELECT s.rowid, s.created_at, s.project_id, s.job_id,
                        CASE WHEN s.created_at<?3 AND j.state IN {FINISHED} AND (?4=0 OR length(s.spec)>=?4) THEN s.spec END
                    FROM job_specs s CROSS JOIN jobs j ON j.project_id=s.project_id AND j.job_id=s.job_id
                    WHERE s.rowid>?1 ORDER BY s.rowid LIMIT ?2")).map_err(ctx)?;
                let least = if restores { 0 } else { i64::try_from(SPEC_TEXT_MIN_BYTES).unwrap_or(i64::MAX) };
                let mut got = st.query(params![cursor, i64::try_from(self.config.retention.batch_rows).unwrap_or(i64::MAX), before, least]).map_err(ctx)?;
                while let Some(r) = got.next().map_err(ctx)? {
                    // Rows go in by time: past the first young one there is no old one.
                    if r.get::<_, i64>(1).map_err(ctx)? >= before { ended = true; break; }
                    ended = false;
                    let rowid: i64 = r.get(0).map_err(ctx)?;
                    last_cursor = rowid;
                    let Some(was) = r.get::<_, Option<Vec<u8>>>(4).map_err(ctx)? else {
                        if !blocked { last_saved = rowid; }
                        continue;
                    };
                    let change = if restores {
                        let mut spec: Value = serde_json::from_slice(&was).unwrap_or_default();
                        let (was_cut, missing_sha) = whole_spec(db, &mut spec).map_err(ctx)?;
                        if let Some(sha) = missing_sha {
                            blocked = true;
                            missing_specs += 1;
                            if first_missing.is_none() {
                                first_missing = Some((r.get(2).map_err(ctx)?, r.get(3).map_err(ctx)?, sha));
                            }
                            continue;
                        }
                        was_cut.then(|| (canon_encode(&spec), Vec::new()))
                    } else { crate::spec_text::cut(&was, SPEC_TEXT_MIN_BYTES) };
                    if !blocked { last_saved = rowid; }
                    let Some((now, texts)) = change else { continue };
                    rows.push(crate::spec_text::Rewrite { project: r.get(2).map_err(ctx)?, job: r.get(3).map_err(ctx)?, was, now, texts });
                }
            }
            if writes && !rows.is_empty() { self.write(did, |store| store.rewrite_specs(&rows))?; }
            for row in &rows {
                let of = by.entry(row.project.clone()).or_default();
                let bytes = row.was.len().abs_diff(row.now.len()) as u64;
                *of = (of.0 + 1, of.1 + bytes);
                if writes { did.specs += 1; did.spec_bytes += bytes; }
            }
            cursor = last_cursor;
            saved_past = last_saved;
            if ended { break; }
        }
        if let Some((project, job, sha)) = first_missing {
            did.kept.push(format!(
                "restore left {missing_specs} cut spec(s) untouched because job_spec_texts lacks sha256 {sha} (first: {project}/{job}); do not drop job_spec_texts"
            ));
        }
        if !writes {
            for (project, (jobs, bytes)) in &by {
                did.specs += jobs;
                did.spec_bytes += bytes;
                did.listed(&["spec texts", project, &format!("{jobs} jobs"), "", &bytes.to_string()]);
            }
        }
        let now = json!({"min": SPEC_TEXT_MIN_BYTES, "past": saved_past, "by": by});
        if saved.state.get(key) == Some(&now) { return Ok(()); }
        saved.state.insert(key.into(), now);
        saved.write()
    }

    /// One write transaction on fabd's store, timed, and the same time and more left free after it for everybody else.
    fn write(&self, did: &mut Swept, run: impl FnOnce(&mut dyn FabStore) -> Result<u64, FabError>) -> Result<u64, FabError> {
        let held = {
            let mut store = self.store.lock().map_err(|_| FabError::internal("store lock poisoned"))?;
            let at = Instant::now();
            let gone = run(store.as_mut())?;
            (gone, at.elapsed())
        };
        did.longest_hold_us = did.longest_hold_us.max(u64::try_from(held.1.as_micros()).unwrap_or(u64::MAX));
        if held.0 > 0 { std::thread::sleep((held.1 * 2).clamp(Duration::from_millis(5), Duration::from_secs(1))); }
        Ok(held.0)
    }

    /// Remove each result row past the bound that no land record holds; the jobs it chose.
    fn sweep_result_rows(&self, held: &mut Held, before: i64, over: &dyn Fn() -> bool, saved: &mut Saved, did: &mut Swept) -> Result<HashSet<String>, FabError> {
        let db = held.db;
        let ctx = |e: rusqlite::Error| FabError::internal(format!("retention reads the results: {e}"));
        let old: Vec<(String, String, i64)> = {
            let mut st = db.prepare(&format!("SELECT r.project_id, r.job_id, r.finished_at FROM job_results r CROSS JOIN jobs j ON j.project_id=r.project_id AND j.job_id=r.job_id
                WHERE r.finished_at<?1 AND j.state IN {FINISHED}")).map_err(ctx)?;
            let rows = st.query_map(params![before], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?, r.get(2)?))).map_err(ctx)?;
            rows.filter(|r| r.as_ref().map_or(true, |(_, job, _)| !held.names.contains(job))).collect::<rusqlite::Result<_>>().map_err(ctx)?
        };
        for some in old.chunks(self.config.retention.batch_rows.saturating_mul(SAVE_BATCHES)) {
            if over() { return Ok(HashSet::new()); }
            if did.list.is_some() {
                for (project, job, at) in some { did.listed(&["result row", project, job, &fleetd_infra::time::epoch_ts(*at), ""]); }
                did.result_rows += some.len() as u64;
                continue;
            }
            if saved.on() {
                let mut lines = Vec::new();
                for table in ["job_results", "job_result_steps"] {
                    let mut st = db.prepare_cached(&format!("SELECT * FROM {table} WHERE project_id=?1 AND job_id=?2")).map_err(ctx)?;
                    for (project, job, _) in some {
                        let mut rows = st.query(params![project, job]).map_err(ctx)?;
                        while let Some(row) = rows.next().map_err(ctx)? { lines.push(line_of(table, row).map_err(ctx)?); }
                    }
                }
                saved.keep(lines.iter().map(String::as_str))?;
            }
            let jobs: Vec<(String, String)> = some.iter().map(|(p, j, _)| (p.clone(), j.clone())).collect();
            for batch in jobs.chunks(self.config.retention.batch_rows) {
                if over() { return Ok(HashSet::new()); }
                held.look()?; // Read here, so the look under the store's lock has little left to read.
                did.result_rows += self.write(did, |store| store.retire_results(batch, before, &mut |jobs| held.free(jobs)))?;
            }
        }
        // Removed, their rows are gone when the folders are judged; only a count still sees them.
        Ok(if did.list.is_some() { old.into_iter().map(|(_, job, _)| job).collect() } else { HashSet::new() })
    }

    /// Remove each result under results/ that no row, open job or land record names and that nothing wrote since the bound:
    /// a job's folder, or a log kept under its digest as the Python fabd kept it.
    // writes: fleet's own
    fn sweep_result_dirs(&self, held: &mut Held, before: i64, going: &HashSet<String>, over: &dyn Fn() -> bool, did: &mut Swept) -> Result<(), FabError> {
        let db = held.db;
        let dir = self.config.data_dir.join("results");
        let results = match open_dir(&dir) {
            Ok(d) => d,
            Err(e) if e.kind() == ErrorKind::NotFound => return Ok(()),
            Err(e) => { did.kept.push(format!("every result folder stays, {} does not open: {e}", dir.display())); return Ok(()); }
        };
        // The names first: a job admitted after this read is in no name read before it.
        let names = results.list_names()?;
        let ctx = |e: rusqlite::Error| FabError::internal(format!("retention reads the kept results: {e}"));
        let mut st = db.prepare(&format!("SELECT job_id FROM job_results UNION ALL SELECT job_id FROM jobs WHERE state NOT IN {FINISHED}
            UNION ALL SELECT log_ref FROM job_results WHERE log_ref IS NOT NULL UNION ALL SELECT log_ref FROM job_result_steps
            UNION ALL SELECT output_ref FROM job_result_steps WHERE output_ref IS NOT NULL")).map_err(ctx)?;
        let kept: HashSet<String> = st.query_map([], |r| r.get(0)).map_err(ctx)?.collect::<rusqlite::Result<_>>().map_err(ctx)?;
        let mut of = db.prepare("SELECT p.project_id FROM projects p CROSS JOIN jobs j WHERE j.project_id=p.project_id AND j.job_id=?1").map_err(ctx)?;
        let base = results.stat()?;
        let mut failed = 0u64;
        for name in names {
            if over() { break; }
            let Some(name) = name.to_str().filter(|n| (!kept.contains(*n) || going.contains(*n)) && !held.names.contains(*n)) else { continue };
            let is_job = name.strip_prefix("job_").is_some_and(|t| !t.is_empty() && t.bytes().all(|b| b.is_ascii_alphanumeric()));
            let is_log = name.len() == 64 && name.bytes().all(|b| b.is_ascii_hexdigit());
            if !is_job && !is_log { continue; }
            let Ok(st) = results.stat_child(name.as_ref()) else { continue };
            if !st.matches_mount(base.dev, base.mnt_id) || st.is_dir() != is_job { continue; }
            let (bytes, newest) = if is_job {
                let Some(tree) = results.open_dir_child(name.as_ref()).ok().and_then(|d| Tree::of(&d).ok()) else { continue };
                (tree.bytes, tree.newest)
            } else if st.kind() == "regular file" { (st.blocks * 512, st.mtime) } else { continue };
            if newest >= before { continue; }
            if did.list.is_none() && held.names_now(name)? { continue; }
            let project: String = if did.list.is_none() { String::new() } else { of.query_row(params![name], |r| r.get(0)).optional().map_err(ctx)?.unwrap_or_default() };
            let removed = if did.listed(&["result folder", &project, name, &fleetd_infra::time::epoch_ts(newest), &bytes.to_string()]) { Ok(()) }
                else if is_job { std::fs::remove_dir_all(dir.join(name)) } else { results.unlink_child(name.as_ref(), false) };
            match removed {
                Ok(()) => { did.result_dirs += 1; did.result_bytes += bytes; }
                Err(e) => { if failed == 0 { did.kept.push(format!("results/{name} was not removed: {e}")); } failed += 1; }
            }
        }
        if failed > 1 { did.kept.push(format!("{failed} result folders were not removed")); }
        Ok(())
    }
}

/// A moment on a clock nobody sets: Linux's uptime, which counts a suspend too; elsewhere the process's own.
struct Uptime(Option<f64>, Instant);

impl Uptime {
    fn now() -> Self {
        // fail-open-allow: with no uptime to read, the process's own clock below judges the same leap.
        let up = std::fs::read_to_string("/proc/uptime").ok().and_then(|t| t.split_whitespace().next()?.parse().ok());
        Self(up, Instant::now())
    }

    fn passed_ms(&self) -> u64 {
        let passed = match (self.0, Self::now().0) {
            (Some(then), Some(now)) => Duration::try_from_secs_f64(now - then).unwrap_or_default(),
            _ => self.1.elapsed(),
        };
        u64::try_from(passed.as_millis()).unwrap_or(u64::MAX)
    }
}

/// One row as a saved line.
fn line_of(table: &str, row: &rusqlite::Row<'_>) -> rusqlite::Result<String> {
    use rusqlite::types::ValueRef;
    let mut cells = Map::new();
    for (at, name) in row.as_ref().column_names().into_iter().enumerate() {
        let cell = match row.get_ref(at)? {
            ValueRef::Null => Value::Null,
            ValueRef::Integer(n) => json!(n),
            ValueRef::Real(n) => json!(n),
            ValueRef::Text(t) => json!(String::from_utf8_lossy(t)),
            ValueRef::Blob(b) => json!({"hex": fleetd_infra::crypto::hex_encode(b)}),
        };
        cells.insert(name.to_owned(), cell);
    }
    Ok(json!({"table": table, "row": cells}).to_string())
}

/// Whether a name is one that keep() gives a saved pass.
fn is_saved_pass(name: &str) -> bool {
    name.strip_prefix("first-pass-until-").and_then(|n| n.strip_suffix(".jsonl.gz"))
        .is_some_and(|date| !date.is_empty() && date.bytes().all(|b| b.is_ascii_digit() || b == b'-'))
}

/// The first removing pass, kept under the state root until its date. `state` outlives the file, so the pass is first once;
/// it also holds the time of the last round whose clock was trusted (`seen`).
struct Saved { dir: PathBuf, state: BTreeMap<String, Value>, save: bool, ends: i64 }

impl Saved {
    fn open(dir: PathBuf, policy: &Policy, now: i64) -> Result<Self, FabError> {
        let state: BTreeMap<String, Value> = match read_regular(&dir.join(STATE)) {
            Ok(raw) => serde_json::from_slice(&raw).map_err(|e| FabError::internal(format!("{}: {e}; nothing is removed", dir.join(STATE).display())))?,
            Err(e) if e.kind() == ErrorKind::NotFound => BTreeMap::new(),
            Err(e) => return Err(FabError::internal(format!("{}: {e}; nothing is removed", dir.join(STATE).display()))),
        };
        // This name is removed and cut: only one that keep() gives, in this folder, is taken.
        if let Some(file) = state.get("file").filter(|f| !f.as_str().is_some_and(is_saved_pass)) {
            return Err(FabError::internal(format!("{}: {file} is no saved first pass; nothing is removed", dir.join(STATE).display())));
        }
        let done = state.get("done").and_then(Value::as_bool).unwrap_or(false);
        Ok(Self { dir, state, save: !done && policy.mode == "remove", ends: now.saturating_add(SAVED_DAYS * 86_400) })
    }

    /// Note a trusted time and, removing, end the saved pass at its date: a count removes nothing, this copy neither.
    // writes: fleet's own
    fn seen(&mut self, now: i64, removing: bool) -> Result<(), FabError> {
        let done = self.state.get("done").and_then(Value::as_bool).unwrap_or(false);
        if removing && done && self.state.get("ends").and_then(Value::as_i64).is_some_and(|at| at <= now) {
            if let Some(file) = self.file() {
                match std::fs::remove_file(&file) {
                    Ok(()) => eprintln!("fabd: retention: removed {}, the saved first pass, at its date", file.display()),
                    Err(e) if e.kind() == ErrorKind::NotFound => {}
                    Err(e) => return Err(FabError::internal(format!("{}: {e}", file.display()))),
                }
                self.state.remove("file");
            }
        }
        let last = self.state.get("seen").and_then(Value::as_i64).unwrap_or(now);
        self.note(last.max(now))
    }

    fn note(&mut self, at: i64) -> Result<(), FabError> {
        create_private_dirs(&self.dir)?;
        self.state.insert("seen".into(), json!(at));
        self.write()
    }

    fn on(&self) -> bool { self.save }

    fn file(&self) -> Option<PathBuf> { self.state.get("file").and_then(Value::as_str).map(|f| self.dir.join(f)) }

    // writes: fleet's own
    fn write(&self) -> Result<(), FabError> {
        replace_atomic(&self.dir.join(STATE), json!(self.state).to_string().as_bytes(), ReplaceOptions { mode: 0o600 })
            .map_err(|e| FabError::internal(format!("{STATE}: {e}")))
    }

    /// Append lines as one gzip member and sync it. An error means they are not kept, and the caller removes none of them.
    // writes: fleet's own
    fn keep<'a>(&mut self, lines: impl Iterator<Item = &'a str>) -> Result<(), FabError> {
        if !self.save { return Ok(()); }
        let file = match self.file() {
            Some(file) => file,
            None => {
                let date = fleetd_infra::time::UtcTimestamp::from_unix_parts(self.ends, 0).map(|t| t.format_utc_date())
                    .ok_or_else(|| FabError::internal("the saved pass's end is no date; nothing is removed"))?;
                self.state.insert("file".into(), json!(format!("first-pass-until-{date}.jsonl.gz")));
                self.state.insert("ends".into(), json!(self.ends));
                self.state.insert("bytes".into(), json!(0));
                self.write()?;
                let file = self.dir.join(format!("first-pass-until-{date}.jsonl.gz"));
                eprintln!("fabd: retention: the rows of this first pass are saved in {} until {date}", file.display());
                file
            }
        };
        let ctx = |e: std::io::Error| FabError::internal(format!("saving to {}: {e}; those rows stay", file.display()));
        let out = open_no_follow(&file, std::fs::OpenOptions::new().create(true).append(true).mode(0o600), false).map_err(ctx)?;
        // Past what was synced is a member a stop cut short: a reader could not get over it.
        let synced = self.state.get("bytes").and_then(Value::as_u64).unwrap_or(0);
        // A file moved away or cut would be filled with zeros up to there, and nothing after them could be read back.
        if out.metadata().map_err(ctx)?.len() < synced {
            return Err(ctx(std::io::Error::other(format!("it is shorter than the {synced} bytes saved before; put it back"))));
        }
        out.set_len(synced).map_err(ctx)?;
        let mut gzip = Command::new("gzip").arg("-c").stdin(Stdio::piped()).stdout(out.try_clone().map_err(ctx)?).stderr(Stdio::null()).spawn().map_err(ctx)?;
        let mut fed = Ok(());
        if let Some(mut input) = gzip.stdin.take() {
            for line in lines {
                fed = input.write_all(line.as_bytes()).and_then(|()| input.write_all(b"\n"));
                if fed.is_err() { break; }
            }
        }
        let ended = gzip.wait().map_err(ctx)?;
        fed.map_err(ctx)?;
        if !ended.success() { return Err(ctx(std::io::Error::other(format!("gzip {ended}")))); }
        out.sync_all().map_err(ctx)?;
        self.state.insert("bytes".into(), json!(out.metadata().map_err(ctx)?.len()));
        self.write()
    }

    /// The pass is over: nothing after it is saved.
    fn end(&mut self) -> Result<(), FabError> {
        if !self.save || self.file().is_none() { return Ok(()); }
        self.state.insert("done".into(), json!(true));
        self.write()
    }
}

/// The folder at path, no link followed, open so that its names can be read (HeldDirectory::open holds a path only).
pub(crate) fn open_dir(path: &Path) -> std::io::Result<HeldDirectory> {
    let (parent, name, _) = HeldDirectory::open_parent_of(path)?;
    parent.open_dir_child(&name)
}

/// A tree on one mount: its bytes on disk and its newest write. A tree that does not read, or that another mount enters, is
/// an error, so the caller keeps it.
pub(crate) struct Tree {
    pub bytes: u64,
    pub newest: i64,
    /// A keep mark or a worktree folder is in it.
    pub keep: bool,
    /// It holds a link or a special file, which a source store never does.
    pub odd: bool,
}

impl Tree {
    pub(crate) fn of(dir: &HeldDirectory) -> std::io::Result<Self> {
        let base = dir.stat()?;
        let mut tree = Self { bytes: base.blocks * 512, newest: base.mtime, keep: false, odd: false };
        tree.walk(dir, base.dev, base.mnt_id)?;
        Ok(tree)
    }

    fn walk(&mut self, dir: &HeldDirectory, dev: u64, mnt: Option<u64>) -> std::io::Result<()> {
        for name in dir.list_names()? {
            let st = dir.stat_child(&name)?;
            if !st.matches_mount(dev, mnt) { return Err(std::io::Error::other("another mount")); }
            self.bytes += st.blocks * 512;
            self.newest = self.newest.max(st.mtime);
            self.keep |= name == ".fab-keep" || (st.is_dir() && name == "worktrees");
            self.odd |= !st.is_dir() && st.kind() != "regular file";
            if st.is_dir() { self.walk(&dir.open_dir_child(&name)?, dev, mnt)?; }
        }
        Ok(())
    }
}

/// What is at path, a link followed; None only when nothing is. A link to nothing is an error: what it names is unread.
fn there(path: &Path) -> std::io::Result<Option<std::fs::Metadata>> {
    match std::fs::metadata(path) {
        Ok(m) => Ok(Some(m)),
        Err(e) if e.kind() == ErrorKind::NotFound => match std::fs::symlink_metadata(path) {
            Err(gone) if gone.kind() == ErrorKind::NotFound => Ok(None),
            Ok(_) => Err(std::io::Error::new(e.kind(), format!("{} is a link to nothing", path.display()))),
            Err(e) => Err(e),
        },
        Err(e) => Err(e),
    }
}

/// The jobs that the land's records or this database's own evidence rows name. A name once seen holds for the whole round.
struct Held<'a> { db: &'a Connection, by: &'a [PathBuf], own: &'a Path, read: HashMap<PathBuf, Seen>, packed: &'a mut Packed, names: HashSet<String> }

/// What each packed log names. One is written once and unpacks to hundreds of megabytes, so it is read once a process.
type Packed = HashMap<PathBuf, (Stamp, HashSet<String>)>;

/// A file as it was read: which file it was ([which]), its stamp once it had settled, how far its whole lines went, and the last bytes before that point.
struct Seen { id: Which, stamp: Option<Stamp>, to: u64, tail: Vec<u8> }

/// Its device, its inode number and its birth: a number is given again once its file is gone, the three together never.
type Which = (u64, u64, Option<std::time::SystemTime>);
fn which(m: &std::fs::Metadata) -> Which { (m.dev(), m.ino(), m.created().ok()) } // fail-open-allow: a file system without births has the other two

/// How many bytes before the point a log was read to must still be there for the read to go on from it.
const TAIL: usize = 4096;
/// How many folders deep a folder of records is read; one below that is unread, so it holds every result.
const DEEP: usize = 4;

/// Which file it was, how long, and when it last changed.
type Stamp = (u64, u64, u64, i64, i64, i64, i64);

impl Held<'_> {
    /// Read what was written since the last look. What cannot be read is an error, so the caller keeps every result.
    fn look(&mut self) -> Result<(), FabError> {
        let ctx = |e: rusqlite::Error| FabError::internal(format!("the land tables do not read: {e}"));
        let mut st = self.db.prepare_cached("SELECT job_id FROM land_ledger WHERE job_id IS NOT NULL UNION SELECT job_id FROM land_results
                UNION SELECT job_id FROM land_candidates UNION SELECT first_job FROM land_flakes UNION SELECT rerun_job FROM land_flakes
                UNION SELECT current_candidate_job FROM land_operations WHERE current_candidate_job IS NOT NULL
                UNION SELECT fused_job FROM step_reuse_scopes WHERE fused_job IS NOT NULL UNION SELECT job_id FROM step_reuse_trials").map_err(ctx)?;
        for row in st.query_map([], |r| r.get::<_, String>(0)).map_err(ctx)? { self.names.insert(row.map_err(ctx)?); }
        for path in self.by {
            // A queue that moved, is not mounted or was never here is unread, not empty.
            if !path.is_absolute() || !path.parent().is_some_and(Path::is_dir) {
                return Err(FabError::internal(format!("the folder of {} is not there ({HELD_BY}; [] says that no land record holds a result)", path.display())));
            }
        }
        for path in self.by.iter().map(PathBuf::as_path).chain([self.own]) {
            names_in(path, &mut self.read, self.packed, &mut self.names).map_err(|e| FabError::internal(format!("{} does not read: {e}", path.display())))?;
        }
        Ok(())
    }

    fn names_now(&mut self, job: &str) -> Result<bool, FabError> { self.look()?; Ok(self.names.contains(job)) }

    /// Those of jobs that nothing names now.
    fn free<'j>(&mut self, jobs: &'j [(String, String)]) -> Result<Vec<&'j (String, String)>, FabError> {
        self.look()?;
        Ok(jobs.iter().filter(|(_, job)| !self.names.contains(job)).collect())
    }
}

/// Whether `path` is a git checkout (`.git` inside) or a bare repository, by the three things git itself asks for: the file
/// `HEAD` and the folders `objects` and `refs`. What is one is not read, so a folder with some of them is none.
fn is_git_repo(path: &Path) -> std::io::Result<bool> {
    if there(&path.join(".git"))?.is_some() { return Ok(true); }
    let folder = |name| Ok::<_, std::io::Error>(there(&path.join(name))?.is_some_and(|m| m.is_dir()));
    Ok(there(&path.join("HEAD"))?.is_some_and(|m| m.is_file()) && folder("objects")? && folder("refs")?)
}

/// Every file under the folder at path, but for the git checkouts and bare repos there: the lander keeps them for each
/// project, and its records are beside them. A folder too deep, or an entry that is neither a file nor a folder, is an error.
fn files_under(path: &Path, deep: usize, into: &mut Vec<(PathBuf, std::fs::Metadata)>) -> std::io::Result<()> {
    if deep == 0 { return Err(std::io::Error::other(format!("{} is too deep, and nothing reads it", path.display()))); }
    for entry in std::fs::read_dir(path)? {
        let path = entry?.path();
        match there(&path)? {
            Some(m) if m.is_file() => into.push((path, m)),
            Some(m) if m.is_dir() => if !is_git_repo(&path)? { files_under(&path, deep - 1, into)?; },
            Some(_) => return Err(std::io::Error::other(format!("{} is no file, and nothing reads it", path.display()))),
            None => {} // a ticket answered since the listing
        }
    }
    Ok(())
}

fn ids(line: &[u8], into: &mut HashSet<String>) {
    for word in line.split(|b| !b.is_ascii_alphanumeric() && *b != b'_') {
        if word.len() > 4 && word.starts_with(b"job_") { into.insert(String::from_utf8_lossy(word).into_owned()); }
    }
}

/// own-stamp: the retention walk reads a file's own metadata while it lists names
/// Add every job id (job_ and letters or digits) in the file at path, or in the files under the folder there, but for a file
/// that has not changed since `seen` noted it; of a log that only grew, the new lines. What it cannot read is an error.
fn names_in(path: &Path, seen: &mut HashMap<PathBuf, Seen>, packed: &mut Packed, into: &mut HashSet<String>) -> std::io::Result<()> {
    let Some(meta) = there(path)? else { return Ok(()) };
    let mut files = Vec::new();
    if meta.is_dir() { files_under(path, DEEP, &mut files)?; }
    else if meta.is_file() { files.push((path.to_owned(), meta.clone())); }
    else { return Err(std::io::Error::other("neither a file nor a folder")); }
    let mut line = Vec::new();
    for (file, m) in files {
        let stamp = (m.dev(), m.ino(), m.len(), m.mtime(), m.mtime_nsec(), m.ctime(), m.ctime_nsec());
        // One written just now can be written again within the same tick of its clock: it is read again next time.
        let settled = i64::try_from(crate::now_ms() / 1000).unwrap_or(0) > m.ctime().saturating_add(1);
        // A file that went between the listing and this read: a ticket answered, or a log just packed under another name.
        let gone = |e: &std::io::Error| -> std::io::Result<bool> { Ok(meta.is_dir() && e.kind() == ErrorKind::NotFound && there(&file)?.is_none()) };
        if file.extension().is_some_and(|x| x == "zst") {
            if let Some((_, names)) = packed.get(&file).filter(|(was, _)| *was == stamp) { into.extend(names.iter().cloned()); continue; }
            // fail-open-allow: every error but a gone file is carried out, and the caller then keeps every result.
            let mut read = match fleetd_infra::transcript::zst_reader(&file) {
                Ok(r) => BufReader::new(r),
                Err(e) if gone(&e)? => continue,
                Err(e) => return Err(e),
            };
            let mut names = HashSet::new();
            loop {
                line.clear();
                if read.read_until(b'\n', &mut line)? == 0 { break; }
                ids(&line, &mut names);
            }
            into.extend(names.iter().cloned());
            packed.retain(|was, _| was.exists());
            if settled { packed.insert(file, (stamp, names)); }
            continue;
        }
        if seen.get(&file).is_some_and(|s| s.stamp == Some(stamp)) { continue; }
        // fail-open-allow: every error but a gone file is carried out, and the caller then keeps every result.
        let mut open = match std::fs::File::open(&file) {
            Ok(f) => f,
            Err(e) if gone(&e)? => continue,
            Err(e) => return Err(e),
        };
        // The lander's log grows all the time and is hundreds of megabytes, and this look also runs under the store's lock. Only
        // a log (.jsonl) is read on from there: any other record can be written anew in place, with a new job before an old end.
        let (mut to, mut tail) = (0, Vec::new());
        let om = open.metadata()?;
        let id = which(&om);
        let grows = file.extension().is_some_and(|x| x == "jsonl");
        if let Some(was) = seen.get(&file).filter(|s| grows && s.id == id && !s.tail.is_empty() && s.to <= om.len()) {
            let mut now = vec![0; was.tail.len()];
            open.seek(SeekFrom::Start(was.to - was.tail.len() as u64))?;
            match open.read_exact(&mut now) {
                Ok(()) if now == was.tail => (to, tail) = (was.to, now),
                Ok(()) => { open.seek(SeekFrom::Start(0))?; }
                Err(e) if e.kind() == ErrorKind::UnexpectedEof => { open.seek(SeekFrom::Start(0))?; }
                Err(e) => return Err(e),
            }
        }
        let mut read = BufReader::new(open);
        loop {
            line.clear();
            let n = read.read_until(b'\n', &mut line)?;
            if n == 0 { break; }
            ids(&line, into);
            // A line still being written is read again from its start.
            if line.last() != Some(&b'\n') { break; }
            to += n as u64;
            tail.extend_from_slice(&line[n.saturating_sub(TAIL)..]);
            tail.drain(..tail.len().saturating_sub(TAIL));
        }
        let same_open = id == which(&m);
        seen.insert(file, Seen { id, stamp: (settled && same_open).then_some(stamp), to, tail });
    }
    Ok(())
}

/// The second since which nothing was submitted to project, or why its source store stays. Only positive witnesses count:
/// repo_freshness holds each project's last submit (its trigger writes it with the job's spec), whatever rows went since.
fn idle_since(db: &Connection, project: &str, now: i64) -> Result<i64, String> {
    let unread = |e: rusqlite::Error| format!("its rows do not read: {e}");
    let (observed, submitted) = db.query_row("SELECT f.observed_at, f.last_submit_at FROM projects p JOIN repo_freshness f ON f.project_id=p.project_id WHERE p.project_id=?1",
            params![project], |r| Ok((r.get::<_, i64>(0)?, r.get::<_, Option<i64>>(1)?)))
        .optional().map_err(unread)?.ok_or("no project row or no freshness row")?;
    let since = observed.max(submitted.unwrap_or(observed));
    if observed <= 0 || since > now { return Err("its freshness is no past time".into()); }
    let open: bool = db.query_row(&format!("SELECT EXISTS(SELECT 1 FROM jobs WHERE project_id=?1 AND state NOT IN {FINISHED})
            OR EXISTS(SELECT 1 FROM effects WHERE project_id=?1 AND state NOT IN ('DONE','NOT_STARTED'))
            OR EXISTS(SELECT 1 FROM land_operations WHERE project_id=?1 AND state NOT IN ('LANDED','FAILED','CANCELLED'))"),
        params![project], |r| r.get(0)).map_err(unread)?;
    if open { return Err("an open job, effect or land".into()); }
    Ok(since)
}

#[cfg(test)]
mod tail_resume_tests {
    use super::*;

    /// A file truncated below its cached tail offset rewinds to byte 0 and reads its new job id instead of failing with UnexpectedEof.
    #[test]
    fn a_truncated_record_rewinds_to_zero_without_unexpected_eof() {
        let dir = std::env::temp_dir().join(format!("fab-retention-trunc-{}-{}", std::process::id(), crate::now_ms()));
        std::fs::create_dir_all(&dir).unwrap();
        let file = dir.join("shop.jsonl");
        std::fs::write(&file, "{\"job\":\"job_short\"}\n").unwrap();
        let m = std::fs::metadata(&file).unwrap();
        let mut seen = HashMap::from([(file.clone(), Seen {
            id: which(&m),
            stamp: None,
            to: 8192,
            tail: vec![b'x'; TAIL],
        })]);
        let mut packed = Packed::new();
        let mut names = HashSet::new();
        names_in(&file, &mut seen, &mut packed, &mut names).unwrap();
        assert!(names.contains("job_short"), "{names:?}");
        let _ = std::fs::remove_dir_all(&dir);
    }
}
