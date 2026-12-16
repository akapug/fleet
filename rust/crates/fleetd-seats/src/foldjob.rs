//! The ONE OWNER of fold jobs: every fold runs in a child process outside the request, its record under
//! `<fleet global>/.state/folds/jobs/fold-<stamp>-<hex>.json`, its answer waited for inside `compaction.fold_receipt_wait_s`
//! and otherwise read by `fleet seat fold status <seat|job>`.
//!
//! Lifted from gen3, by behaviour: `fleetd/seats/foldjob.py` (`Jobs.start` one running job per seat, `Jobs._write`,
//! `Jobs.read`, `Jobs.running`/`_owned`, `run_child`, `wait_receipt`, `receipt_lines`, KEEP_RECORDS) and gen3
//! `rust/crates/fleetd-bin/src/cli_fold.rs` (`read_job`, `serve_status`). gen3 5915cee801 (11-20): "every fold runs as
//! a job outside the request, reads its source once"; gen5 regressed both (the dry run folded in the front's own
//! process, reading a transcript three times and cloning its records), and 12-08 22:08Z a 1.7 GB transcript's dry run
//! took the front's unit to its 16 GiB MemoryMax: the kernel OOM-killed it.
//!
//! What gen5 adds over gen3: THE MEMORY BOUND. The child bounds its own data to `compaction.fold_child_memory_bytes`
//! (`crate::foldprocess::child_main`), so a fold that needs more fails inside its own process with a named answer; and the
//! front refuses, before any child starts, a source whose fold would need more than that ([`Limits::admit`]).

use fleetd_infra::duty::CliAnswer;
use serde_json::{json, Map, Value};
use std::path::{Path, PathBuf};
use std::sync::{mpsc, Arc, Mutex};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

/// The fold child's data bound in bytes (RLIMIT_DATA), and the bound the front's guard holds a source's fold to.
pub const MEMORY_KEY: &str = "compaction.fold_child_memory_bytes";
/// Measured bytes of a fold's working set per byte of its source.
pub const RATIO_KEY: &str = "compaction.fold_working_set_ratio";
/// gen3's: seconds a fold child may run before it is ended.
pub const TIMEOUT_KEY: &str = "compaction.fold_child_timeout_s";
/// gen3's: seconds the verb waits for its job before answering a receipt.
pub const RECEIPT_KEY: &str = "compaction.fold_receipt_wait_s";
/// gen3's (`foldjob.py` `keep_s`): seconds a finished fold's work dir under `<fleet global>/.state/folds/<session>/`
/// (the fold before placement, a `.refused` fold, a `--from` check's prepared file) is kept after nothing in it changed.
pub const KEEP_KEY: &str = "compaction.fold_files_keep_s";
/// gen3 `keep_s`'s fallback: two days without a settings reader.
const KEEP_S_DEFAULT: f64 = 172800.0;
/// gen3 foldjob.py LEGACY_COPY: what the retired copy step left in a work dir.
const LEGACY_COPY: &str = "source-copy.jsonl";
/// gen3 foldjob.py KEEP_RECORDS: finished records kept; the oldest go first.
const KEEP_RECORDS: usize = 64;
/// gen3 cli_fold.rs MAX_JOB_BYTES: a record larger than this is not read.
const MAX_JOB_BYTES: u64 = 4 * 1024 * 1024;

/// A fold job's bounds, all settings (the shipped catalog's defaults, a home's override).
#[derive(Clone, Debug, PartialEq)]
pub struct Limits {
    pub memory_bytes: u64,
    pub working_set_ratio: f64,
    pub timeout: Duration,
    pub receipt_wait: Duration,
}

impl Limits {
    /// Read every bound; one that does not read, or reads out of range, refuses the fold (never a guessed bound).
    pub fn read(settings: &dyn crate::host::Settings) -> Result<Limits, String> {
        let num = |key: &str| settings.number(key).map_err(|e| e.to_string());
        let memory = num(MEMORY_KEY)?;
        if !(memory >= 1.0 && memory <= u64::MAX as f64) {
            return Err(format!("{MEMORY_KEY} must be a positive byte count (got {memory})"));
        }
        let ratio = num(RATIO_KEY)?;
        if !ratio.is_finite() || ratio <= 0.0 {
            return Err(format!("{RATIO_KEY} must be positive (got {ratio})"));
        }
        let timeout = num(TIMEOUT_KEY)?;
        let timeout = if timeout.is_finite() && timeout > 0.0 {
            Duration::try_from_secs_f64(timeout)
                .map_err(|_| format!("{TIMEOUT_KEY} is out of range for a duration (got {timeout})"))?
        } else {
            return Err(format!("{TIMEOUT_KEY} must be positive (got {timeout})"));
        };
        let wait = num(RECEIPT_KEY)?;
        let receipt_wait = if wait.is_finite() && wait >= 0.0 {
            Duration::try_from_secs_f64(wait)
                .map_err(|_| format!("{RECEIPT_KEY} is out of range for a duration (got {wait})"))?
        } else {
            return Err(format!("{RECEIPT_KEY} must not be negative (got {wait})"));
        };
        Ok(Limits {
            memory_bytes: memory as u64,
            working_set_ratio: ratio,
            timeout,
            receipt_wait,
        })
    }

    /// THE FRONT'S GUARD: a source whose fold would need more than the child's bound is refused with a named reason before
    /// any process starts, never served into an out-of-memory kill.
    pub fn admit(&self, source_bytes: u64) -> Result<(), String> {
        if !self.working_set_ratio.is_finite() || self.working_set_ratio <= 0.0 {
            return Err(format!(
                "working_set_over_bound: {RATIO_KEY} is not a finite positive number ({})",
                self.working_set_ratio
            ));
        }
        let need = source_bytes as f64 * self.working_set_ratio;
        if !need.is_finite() || need > self.memory_bytes as f64 {
            return Err(format!(
                "working_set_over_bound: the source is {source_bytes} bytes and its fold needs about {} bytes ({RATIO_KEY} {}), \
                 over {MEMORY_KEY} {}",
                need.round() as u64,
                self.working_set_ratio,
                self.memory_bytes
            ));
        }
        Ok(())
    }
}

/// What runs one fold job: the job's JSON in, the child's one JSON answer out (`crate::foldchild::answer_for`'s shape:
/// `{report}`, `{why, over_bound}` or `{why, unfinished}`). The front's is [`child_runner`]; a test binds its own.
pub type Runner = Arc<dyn Fn(&Value, &Limits) -> Value + Send + Sync>;

/// The front's runner: `<exe> fold-child --memory-bytes N`, where `exe` is the running `fleetd` unless one is named.
pub fn child_runner(exe: Option<PathBuf>) -> Runner {
    Arc::new(move |job: &Value, limits: &Limits| {
        let exe = exe.clone().or_else(|| std::fs::read_link("/proc/self/exe").ok());
        run_child(exe.as_deref(), job, limits)
    })
}

/// gen3 `run_child`, through the shared bounded runner (fleetd_infra::child::bounded: spawned without forking the front,
/// a process group of its own, its pipes drained on threads, its whole group killed at the deadline; the child arms its
/// own PR_SET_PDEATHSIG against the pid named in FLEETD_FOLD_PARENT, so it never outlives the front): the
/// job on its stdin, its last stdout line its answer. A child past its time, one that ran out of its memory bound, one
/// that exited non-zero or answered no JSON is `{why, unfinished}`, naming which.
pub fn run_child(exe: Option<&Path>, job: &Value, limits: &Limits) -> Value {
    use std::os::unix::process::ExitStatusExt;
    let unfinished = |why: String| json!({"why": why, "unfinished": true});
    let Some(exe) = exe else {
        return unfinished("the fold's child has no binary to run (/proc/self/exe did not read)".to_owned());
    };
    let mut cmd = std::process::Command::new(exe);
    cmd.args(["fold-child", "--memory-bytes", &limits.memory_bytes.to_string()]);
    cmd.env(crate::foldprocess::PARENT_ENV, std::process::id().to_string());
    let got = match fleetd_infra::child::bounded(&mut cmd, Some(job.to_string().as_bytes()), limits.timeout) {
        Ok(got) => got,
        Err(err) => return unfinished(format!("the fold's child did not start: {err}")),
    };
    let Some(status) = got.status else {
        return unfinished(format!("the fold's child ran past {TIMEOUT_KEY} ({} s) and was ended", limits.timeout.as_secs()));
    };
    let err = got.err_text();
    if !status.success() {
        // Rust answers a failed allocation by printing this and aborting: the bound held, in the child, not the front.
        if err.contains("memory allocation of") || status.signal() == Some(fleetd_infra::proc::SIGABRT) {
            return unfinished(format!(
                "the fold's child ran out of its memory bound ({MEMORY_KEY} {} bytes) and ended; nothing was made",
                limits.memory_bytes
            ));
        }
        return unfinished(format!("the fold's child exited {status}: {}", tail(err.trim(), 400)));
    }
    let text = got.out_text();
    match text.trim().lines().last().map(serde_json::from_str::<Value>) {
        Some(Ok(answer)) if answer.is_object() => answer,
        _ => unfinished(format!("the fold's child answered no JSON: {}", tail(&text, 200))),
    }
}

/// The last `n` chars of `s`.
fn tail(s: &str, n: usize) -> String {
    let skip = s.chars().count().saturating_sub(n);
    s.chars().skip(skip).collect()
}

/// The fold jobs of one fleet global dir.
#[derive(Clone, Debug)]
pub struct Jobs {
    dir: PathBuf,
    /// The fleet global dir: the settings reader's home (`<global>/settings.json`), for [`KEEP_KEY`] the work-dir sweep reads.
    global: PathBuf,
}

/// Why a job did not start.
#[derive(Debug)]
pub enum NotStarted {
    /// gen3 `start`'s busy answer: the seat's running job's record.
    Busy(Map<String, Value>),
    /// The fold children running now hold the memory budget (`compaction.fold_child_memory_bytes` is what ALL of them
    /// may hold together: they share the front's unit and its MemoryMax): their records.
    MemoryHeld(Vec<Map<String, Value>>),
    /// Its record could not be written, so nothing ran.
    Unwritten(String),
}

/// A started job: its record, and the answer its thread sends when it ends.
pub struct Started {
    pub doc: Map<String, Value>,
    rx: mpsc::Receiver<CliAnswer>,
}

impl Started {
    /// gen3 `wait_receipt`: the job's answer if it ends inside `wait`.
    pub fn wait(&self, wait: Duration) -> Option<CliAnswer> {
        self.rx.recv_timeout(wait).ok()
    }
}

/// One admission at a time in this process: check-then-publish of a seat's running job (gen3 `_admission`).
static ADMISSION: Mutex<()> = Mutex::new(());

impl Jobs {
    pub fn at(global_dir: &Path) -> Jobs {
        Jobs {
            dir: global_dir.join(".state").join("folds").join("jobs"),
            global: global_dir.to_path_buf(),
        }
    }

    fn path(&self, id: &str) -> PathBuf {
        self.dir.join(format!("{id}.json"))
    }

    /// The record a receipt named (`fold-...`), or None.
    pub fn read_id(&self, id: &str) -> Option<Map<String, Value>> {
        if !valid_job_id(id) {
            return None;
        }
        let path = self.path(id);
        let meta = std::fs::symlink_metadata(&path).ok()?;
        if !meta.is_file() || meta.len() > MAX_JOB_BYTES {
            return None;
        }
        let raw = fleetd_infra::fs::read_regular(&path).ok()?;
        match serde_json::from_slice::<Value>(&raw).ok()? {
            Value::Object(doc) => Some(doc),
            _ => None,
        }
    }

    /// Every record on file, oldest first.
    pub fn records(&self) -> Vec<Map<String, Value>> {
        let Ok(entries) = std::fs::read_dir(&self.dir) else { return Vec::new() };
        let mut out: Vec<Map<String, Value>> = entries
            .flatten()
            .filter_map(|e| e.file_name().to_str().and_then(|n| n.strip_suffix(".json")).map(str::to_owned))
            .filter_map(|id| self.read_id(&id))
            .collect();
        out.sort_by(|a, b| {
            let at = |d: &Map<String, Value>| d.get("started_at").and_then(Value::as_f64).unwrap_or(0.0);
            at(a).total_cmp(&at(b)).then_with(|| text(a, "id").cmp(&text(b, "id")))
        });
        out
    }

    /// gen3 `read(key)`: the record a receipt named, else the newest job of the seat called `key`.
    pub fn read(&self, key: &str) -> Option<Map<String, Value>> {
        self.read_id(key).or_else(|| self.records().into_iter().rev().find(|d| text(d, "seat") == key))
    }

    fn write(&self, doc: &Map<String, Value>) -> Result<(), String> {
        std::fs::create_dir_all(&self.dir).map_err(|e| format!("{}: {e}", self.dir.display()))?;
        let id = text(doc, "id");
        if !valid_job_id(&id) {
            return Err(format!("invalid fold job id {id:?}"));
        }
        let body = serde_json::to_vec_pretty(&Value::Object(doc.clone())).map_err(|e| e.to_string())?;
        fleetd_infra::fs::replace_atomic(&self.path(&id), &body, fleetd_infra::fs::ReplaceOptions { mode: 0o600 })
            .map_err(|e| e.to_string())
    }

    /// Hand `work` to its own thread under a new record and answer at once (gen3 `start`). A seat with a fold job running
    /// (its owner alive) gets that job's record back instead, and nothing starts.
    pub fn start(
        &self,
        seat: &str,
        kind: &str,
        new_session: Option<&str>,
        limits: &Limits,
        work: Box<dyn FnOnce() -> CliAnswer + Send>,
    ) -> Result<Started, NotStarted> {
        let doc = {
            let _admitted = ADMISSION.lock().unwrap_or_else(|p| p.into_inner());
            let running: Vec<Map<String, Value>> = self.records().into_iter().filter(running_and_owned).collect();
            if let Some(busy) = running.iter().find(|d| text(d, "seat") == seat) {
                return Err(NotStarted::Busy(busy.clone()));
            }
            // The children share the front's unit: what they hold together stays under the one bound.
            let held: u64 = running.iter().map(|d| d.get("memory_bytes").and_then(Value::as_u64).unwrap_or(limits.memory_bytes)).sum();
            if held.saturating_add(limits.memory_bytes) > limits.memory_bytes {
                return Err(NotStarted::MemoryHeld(running));
            }
            let now = now_s();
            let hex: String = crate::fold::uuid4().chars().filter(|c| *c != '-').take(8).collect();
            let mut doc = Map::new();
            doc.insert("id".into(), json!(format!("fold-{}-{hex}", stamp(now))));
            doc.insert("seat".into(), json!(seat));
            doc.insert("kind".into(), json!(kind));
            doc.insert("new_session".into(), json!(new_session));
            doc.insert("started_at".into(), json!(now));
            doc.insert("owner_pid".into(), json!(std::process::id()));
            doc.insert("owner_start".into(), json!(fleetd_infra::proc::process_starttime(std::process::id())));
            doc.insert("state".into(), json!("running"));
            doc.insert("memory_bytes".into(), json!(limits.memory_bytes));
            self.write(&doc).map_err(NotStarted::Unwritten)?;
            doc
        };
        self.tidy();
        let (tx, rx) = mpsc::channel();
        let (jobs, mut done) = (self.clone(), doc.clone());
        let spawned = std::thread::Builder::new().name(format!("foldjob-{}", text(&doc, "id"))).spawn(move || {
            let answer = std::panic::catch_unwind(std::panic::AssertUnwindSafe(work)).unwrap_or_else(|_| {
                CliAnswer::refuse(1, "fleet seat fold: the job failed: its work panicked".to_owned())
            });
            done.insert("state".into(), json!("done"));
            done.insert("ended_at".into(), json!(now_s()));
            done.insert("result".into(), answer.to_value());
            // An unwritten record costs the reader, never the waiter (gen3 `_run`).
            let _ = jobs.write(&done);
            let _ = tx.send(answer);
        });
        if let Err(err) = spawned {
            let mut lost = doc.clone();
            lost.insert("state".into(), json!("lost"));
            let _ = self.write(&lost);
            return Err(NotStarted::Unwritten(format!("the job's thread did not start: {err}")));
        }
        Ok(Started { doc, rx })
    }

    /// gen3 `tidy`: finished records past KEEP_RECORDS go, oldest first; a running one is never touched. And gen3
    /// `tidy`'s other half: the work dirs [`sweep_work_dirs`].
    fn tidy(&self) {
        let finished: Vec<String> =
            self.records().into_iter().filter(|d| text(d, "state") != "running").map(|d| text(&d, "id")).collect();
        for id in finished.iter().take(finished.len().saturating_sub(KEEP_RECORDS)) {
            if valid_job_id(id) {
                let _ = std::fs::remove_file(self.path(id));
            }
        }
        self.sweep_work_dirs();
    }

    /// gen3 `keep_s`: `compaction.fold_files_keep_s`, or two days when it does not read (gen3 falls back on
    /// KeyError/TypeError/ValueError).
    fn keep_s(&self) -> f64 {
        crate::duty::read_settings_map(&self.global)
            .ok()
            .and_then(|m| m.get(KEEP_KEY).and_then(Value::as_f64))
            .filter(|v| v.is_finite() && *v >= 0.0)
            .unwrap_or(KEEP_S_DEFAULT)
    }

    /// gen3 `tidy`'s work-dir half: every dir under `<state>/folds/<session>/` whose newest change (the dir itself or any
    /// entry in it) is older than [`KEEP_KEY`] goes whole; inside a kept one the retired copy step's `source-copy.jsonl`
    /// and a killed writer's `*.tmp` go; a work or session dir left empty goes too.
    ///
    /// A RUNNING JOB'S WORK DIR IS NEVER TOUCHED (gen3 `foldjob.py:314,317-318`: "A running job's work dir is never
    /// touched", its `busy` set built from `self.live` and `self.running()`'s `work_dir`). gen5 records that same field
    /// (`duty.rs:4376` puts `work_dir` in the job doc), so the busy set is read the way gen3 reads it — from every
    /// running record whose owner still holds the job ([`running_and_owned`]). Without it a fold that has been quiet
    /// past the keep (a longer `keep_s`, a child computing before its first write) would be deleted under itself.
    fn sweep_work_dirs(&self) {
        let Some(folds) = self.dir.parent() else { return };
        let (keep, now) = (self.keep_s(), now_s());
        let busy: std::collections::BTreeSet<PathBuf> = self
            .records()
            .iter()
            .filter(|d| running_and_owned(d))
            .filter_map(|d| d.get("work_dir").and_then(Value::as_str))
            .map(|w| std::fs::canonicalize(w).unwrap_or_else(|_| PathBuf::from(w)))
            .collect();
        let sessions: Vec<PathBuf> = std::fs::read_dir(folds)
            .map(|entries| {
                entries
                    .flatten()
                    .map(|e| e.path())
                    .filter(|p| p.is_dir() && *p != self.dir)
                    .collect()
            })
            .unwrap_or_default();
        for session in sessions {
            let works: Vec<PathBuf> = std::fs::read_dir(&session)
                .map(|entries| entries.flatten().map(|e| e.path()).filter(|p| p.is_dir()).collect())
                .unwrap_or_default();
            for work in works {
                let real = std::fs::canonicalize(&work).unwrap_or_else(|_| work.clone());
                if busy.contains(&real) { continue; }
                let Some(newest) = newest_mtime(&work) else { continue };
                if now - newest > keep {
                    let _ = std::fs::remove_dir_all(&work);
                    continue;
                }
                if let Ok(entries) = std::fs::read_dir(&work) {
                    for entry in entries.flatten() {
                        let name = entry.file_name().to_string_lossy().into_owned();
                        if name == LEGACY_COPY || name.ends_with(".tmp") {
                            let _ = std::fs::remove_file(entry.path());
                        }
                    }
                }
                let _ = std::fs::remove_dir(&work); // only when that left it empty
            }
            let _ = std::fs::remove_dir(&session);
        }
    }

    /// `fleet seat fold status <seat|job> [--json]`: gen3 cli_fold.rs `serve_status`. A record left running by an owner that
    /// is gone reads LOST (gen3's sweep writes "lost"; this reads it so without a write).
    pub fn status(&self, key: &str, as_json: bool) -> CliAnswer {
        let Some(mut doc) = self.read(key) else {
            return CliAnswer::refuse(1, format!("fleet seat fold status: no fold job for {key} on this resident"));
        };
        if text(&doc, "state") == "running" && !running_and_owned(&doc) {
            doc.insert("state".into(), json!("lost"));
        }
        if as_json {
            return CliAnswer::out(0, vec![Value::Object(doc).to_string()]);
        }
        let (id, seat, kind) = (text(&doc, "id"), text(&doc, "seat"), text(&doc, "kind"));
        let state = text(&doc, "state");
        if state == "running" {
            let started = doc.get("started_at").and_then(Value::as_f64).unwrap_or_else(now_s);
            let mut lines = receipt_lines(&doc, "fleet seat fold");
            lines.push(format!("  running for {} s", (now_s() - started).max(0.0) as i64));
            return CliAnswer::out(0, lines);
        }
        let mut lines = vec![format!(
            "fleet seat fold status: job {id} for {seat} ({kind}) {}",
            if state == "lost" { "was LOST: its owner ended before it answered" } else { "ended" }
        )];
        let mut notes = Vec::new();
        let mut rc = if state == "lost" { 1 } else { 0 };
        if let Some(result) = doc.get("result").and_then(Value::as_object) {
            let words = |k: &str| {
                result.get(k).and_then(Value::as_array).map(|a| a.iter().filter_map(Value::as_str).map(str::to_owned).collect())
            };
            lines.extend(words("lines").unwrap_or_else(Vec::new));
            notes = words("notes").unwrap_or_default();
            rc = result.get("rc").and_then(Value::as_i64).unwrap_or(rc as i64) as i32;
        }
        CliAnswer { lines, notes, rc }
    }
}

/// gen3 `receipt_lines`.
pub fn receipt_lines(doc: &Map<String, Value>, verb: &str) -> Vec<String> {
    let fold = doc.get("new_session").and_then(Value::as_str).map(|s| format!(", fold {s}")).unwrap_or_default();
    let id = text(doc, "id");
    vec![
        format!("{verb}: job {id} for {} is running ({}{fold})", text(doc, "seat"), text(doc, "kind")),
        format!("  it runs under the resident; `fleet seat fold status {id}` reads its result"),
    ]
}

/// gen3 `_owned`: a record left running whose owner (pid and start time) is alive.
fn running_and_owned(doc: &Map<String, Value>) -> bool {
    if text(doc, "state") != "running" {
        return false;
    }
    let Some(pid) = doc.get("owner_pid").and_then(Value::as_u64).and_then(|p| u32::try_from(p).ok()) else { return false };
    let Some(start) = doc.get("owner_start").and_then(Value::as_i64) else { return false };
    fleetd_infra::proc::process_starttime(pid) == Some(start)
}

fn valid_job_id(id: &str) -> bool {
    id.starts_with("fold-") && !id.contains(['/', '\\', '\0']) && !id.contains("..")
}

fn text(doc: &Map<String, Value>, key: &str) -> String {
    doc.get(key).and_then(Value::as_str).unwrap_or_default().to_owned()
}

/// gen3 `tidy`'s `newest`: the newest mtime among a path itself and every entry directly in it, as seconds since the epoch.
fn newest_mtime(path: &Path) -> Option<f64> {
    let secs = |t: SystemTime| t.duration_since(UNIX_EPOCH).map(|d| d.as_secs_f64()).ok();
    let mut newest = secs(std::fs::symlink_metadata(path).ok()?.modified().ok()?)?;
    if let Ok(entries) = std::fs::read_dir(path) {
        for entry in entries.flatten() {
            if let Ok(m) = entry.metadata() {
                if let Some(t) = m.modified().ok().and_then(secs) {
                    newest = newest.max(t);
                }
            }
        }
    }
    Some(newest)
}

fn now_s() -> f64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_secs_f64()).unwrap_or(0.0)
}

/// gen3 `time.strftime("%Y%m%dT%H%M%SZ", gmtime)`.
fn stamp(secs: f64) -> String {
    let s = secs as i64;
    let (days, rem) = (s.div_euclid(86_400), s.rem_euclid(86_400));
    let (y, m, d) = fleetd_infra::time::civil_from_days(days);
    format!("{y:04}{m:02}{d:02}T{:02}{:02}{:02}Z", rem / 3600, (rem % 3600) / 60, rem % 60)
}

#[cfg(test)]
mod hardening_tests {
    use super::*;
    use std::collections::BTreeMap;

    struct MapSettings(BTreeMap<String, Value>);

    impl crate::host::Settings for MapSettings {
        fn get(&self, key: &str) -> Result<Value, String> {
            self.0.get(key).cloned().ok_or_else(|| format!("missing {key}"))
        }
    }

    fn base_settings() -> MapSettings {
        let mut m = BTreeMap::new();
        m.insert(MEMORY_KEY.to_owned(), json!(1024 * 1024));
        m.insert(RATIO_KEY.to_owned(), json!(2.0));
        m.insert(TIMEOUT_KEY.to_owned(), json!(60.0));
        m.insert(RECEIPT_KEY.to_owned(), json!(5.0));
        MapSettings(m)
    }

    /// A RUNNING JOB'S WORK DIR IS NEVER TOUCHED (gen3 `foldjob.py:314,317-318`). The sweep reads its busy set from every
    /// running record whose owner still holds the job — the same `work_dir` field gen3 reads, which `duty.rs:4376` writes.
    /// Without it a fold quiet past the keep (a small `keep_s`, or a child computing before its first write) is deleted
    /// under itself. The control beside it: the same quiet age with NO running record IS swept.
    #[test]
    fn tidy_never_sweeps_a_running_jobs_work_dir() {
        let nanos = SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |d| d.as_nanos());
        let root = std::env::temp_dir().join(format!("foldjob-busy-{}-{nanos}", std::process::id()));
        let global = root.join("global");
        let jobs = Jobs::at(&global);
        std::fs::create_dir_all(&jobs.dir).unwrap();
        std::fs::write(global.join("settings.json"), json!({"compaction.fold_files_keep_s": 300}).to_string()).unwrap();

        let session = global.join(".state").join("folds").join("66666666-6666-4666-8666-666666666666");
        let running = session.join("20261209T000000Z-aaaabbbb");
        let idle = session.join("20261209T010000Z-ccccdddd");
        for d in [&running, &idle] {
            std::fs::create_dir_all(d).unwrap();
            std::fs::write(d.join("fold.jsonl"), "{}\n").unwrap();
            // Age the dir and its one file well past keep_s=300.
            let old = SystemTime::now() - std::time::Duration::from_secs(3600);
            for p in [d.clone(), d.join("fold.jsonl")] {
                std::fs::File::open(&p).unwrap().set_modified(old).unwrap();
            }
        }
        let start = fleetd_infra::proc::process_starttime(std::process::id()).expect("this process's start time reads");
        std::fs::write(
            jobs.path("fold-20261209T000000Z-aaaabbbb"),
            json!({"id": "fold-20261209T000000Z-aaaabbbb", "seat": "seat-a", "state": "running", "started_at": 1.0,
                   "owner_pid": std::process::id(), "owner_start": start, "work_dir": running.to_string_lossy()})
            .to_string(),
        )
        .unwrap();

        jobs.tidy();

        assert!(running.exists(), "a running job's work dir is never touched, whatever its quiet time (gen3 foldjob.py:314)");
        assert!(!idle.exists(), "control: the same quiet age with no running record IS swept, so the busy set held the other");
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn tidy_never_deletes_json_outside_jobs_dir_via_tampered_id() {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0, |d| d.as_nanos());
        let root = std::env::temp_dir().join(format!("foldjob-harden-tidy-{}-{nanos}", std::process::id()));
        let global = root.join("global");
        let jobs = Jobs::at(&global);
        std::fs::create_dir_all(&jobs.dir).unwrap();
        let victim = global.join(".state").join("victim.json");
        std::fs::write(&victim, b"keep").unwrap();

        let tampered = json!({
            "id": "../../victim",
            "seat": "seat-a",
            "state": "done",
            "started_at": 1.0
        });
        std::fs::write(jobs.dir.join("fold-00000000T000000Z-00000001.json"), tampered.to_string()).unwrap();

        for idx in 0..KEEP_RECORDS {
            let id = format!("fold-20260101T000000Z-{idx:08x}");
            let rec = json!({
                "id": id,
                "seat": "seat-a",
                "state": "done",
                "started_at": 100.0 + idx as f64
            });
            std::fs::write(jobs.dir.join(format!("{id}.json")), rec.to_string()).unwrap();
        }

        jobs.tidy();
        assert!(victim.exists(), "tidy must never delete files outside jobs dir via tampered JSON id");
        assert!(jobs.read_id("fold-..\\victim").is_none());
        assert!(jobs.read_id("fold-a..b").is_none());
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn limits_read_and_admit_reject_overflow_and_non_finite_values() {
        let mut huge_timeout = base_settings();
        huge_timeout.0.insert(TIMEOUT_KEY.to_owned(), json!(1e30));
        assert!(Limits::read(&huge_timeout).is_err(), "1e30 timeout must return Err, not panic");

        let mut huge_wait = base_settings();
        huge_wait.0.insert(RECEIPT_KEY.to_owned(), json!(1e30));
        assert!(Limits::read(&huge_wait).is_err(), "1e30 receipt_wait must return Err, not panic");

        let nan_limits = Limits {
            memory_bytes: 1024,
            working_set_ratio: f64::NAN,
            timeout: Duration::from_secs(10),
            receipt_wait: Duration::ZERO,
        };
        assert!(nan_limits.admit(1_000_000).is_err(), "NaN working_set_ratio must fail closed, not admit");
    }
}
