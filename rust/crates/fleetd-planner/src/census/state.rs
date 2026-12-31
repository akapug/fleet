use super::census::*;

/// Earliest parseable RFC3339 timestamp among up to 16 complete records at the start of a transcript.
/// Returns `None` if no complete line in the head carries a valid RFC3339 `timestamp` (fail-open).
pub(super) fn first_head_ts(bytes: &[u8], truncated: bool) -> Option<f64> {
    let slice = if truncated {
        let whole = bytes.iter().rposition(|&b| b == b'\n').map_or(0, |i| i + 1);
        &bytes[..whole]
    } else {
        bytes
    };
    let mut min_ts: Option<f64> = None;
    let mut found = 0usize;
    for line in slice.split(|&b| b == b'\n').take(64) {
        if line.is_empty() {
            continue;
        }
        let Ok(probe) = serde_json::from_slice::<TsProbe<'_>>(line) else {
            continue;
        };
        let Some(ts_str) = probe.timestamp.as_deref() else {
            continue;
        };
        if let Some(ep) = fleetd_infra::time::UtcTimestamp::parse_rfc3339(ts_str).map(|t| t.as_unix_f64()) {
            min_ts = Some(min_ts.map_or(ep, |cur| cur.min(ep)));
            found += 1;
            if found >= TS_SAMPLE_MAX {
                break;
            }
        }
    }
    min_ts
}

#[derive(serde::Deserialize)]
pub(super) struct TsProbe<'a> {
    #[serde(borrow)]
    timestamp: Option<std::borrow::Cow<'a, str>>,
}

/// How many timestamped records the head and tail scans sample for their wall-clock estimate: enough to
/// smooth one stray record, few enough that the scan never walks a chunk's worth of lines. A sampling bound inside
/// the estimate, not an operator dial.
pub(super) const TS_SAMPLE_MAX: usize = 16;

/// The one workspace stamp ([`FileStamp`]): dev, ino, len, mtime and ctime all carried.
pub(super) fn file_stamp(st: &fs::Metadata) -> FileStamp {
    FileStamp::from_meta(st)
}

pub(super) type HarnessEntry = (i64, f64, String);

pub(super) const RESUME_INDEX_MIN_TTL_S: f64 = 60.0;
pub(super) const RESUME_CMDLINE_PROBE_BYTES: usize = 4096;
pub(super) const RESUME_CMDLINE_MAX_BYTES: u64 = 1 << 20;

#[derive(Clone)]
pub(super) struct ResumeProc {
    pub(super) pid: i64,
    pub(super) started: f64,
    pub(super) ticks: String,
    pub(super) config_dir: PathBuf,
}

/// Shared `/proc` `--resume` index across all sessions in a [`Census`], keyed by `proc` root and cached
/// for `max(Knobs::shell_snapshot_s, 15s)` so empty misses never re-walk every PID every 2 s.
pub(super) struct ResumeIndex {
    pub(super) proc: PathBuf,
    pub(super) at: Instant,
    pub(super) by_sid: Option<HashMap<String, Vec<ResumeProc>>>,
}

/// Cached live-harness lookup for one `(session, proc)` pair, bounded by `MEMO_MAX`.
/// Within `Knobs::shell_snapshot_s`, repeated lookups answer without walking `/proc` or `sessions/`;
/// past that window, proven live PIDs are verified in O(live) via `/proc/<pid>/stat` field 19 (~150 B)
/// rather than re-walking every `/proc/*/cmdline` (which read ~2 MB per walk on the hub).
pub(super) struct HarnessCache {
    pub(super) at: Instant,
    pub(super) live: Option<Vec<HarnessEntry>>,
}

/// Cached `tail_walk` verdict for an unchanged child transcript (`FileStamp`, `tail_bytes`, `interrupt_marker`,
/// `asked_min_stood_s`), bounded by `MEMO_MAX`, avoiding repeated 64 KiB tail reads and JSON decodes while a lane is running.
#[derive(Clone)]
pub(super) struct TailMemo {
    pub(super) stamp: FileStamp,
    pub(super) tail_bytes: u64,
    pub(super) interrupt_marker: String,
    pub(super) asked_min_stood_s: u64,
    pub(super) walk: Walk,
}

/// The census's incremental memos, held by the resident across calls.
#[derive(Default)]
pub struct Census {
    pub(super) owners: HashMap<(PathBuf, String), PathBuf>,
    /// Each transcript's background shell starts (`shell_started`, bounded by `Knobs::shell_memo_max`).
    pub(super) starts: ShellStarts,
    /// Per-transcript earliest head timestamp cache (`transcript_head_ts`), keyed by path + `FileStamp`.
    pub(super) head_ts: HashMap<PathBuf, (FileStamp, Option<f64>)>,
    pub(super) settled: HashMap<PathBuf, (FileStamp, bool)>,
    /// Unchanged running child transcripts' parsed `tail_walk` verdicts, keyed by path.
    pub(super) tails: HashMap<PathBuf, TailMemo>,
    /// Per-(session, proc) live-harness lookup cache (`cached_harness_started`).
    pub(super) harnesses: HashMap<(PathBuf, PathBuf), HarnessCache>,
    /// Shared `/proc` `--resume` scan cache across all sessions for `max(shell_snapshot_s, 15s)`.
    pub(super) resume_index: Option<ResumeIndex>,
    /// How many full live-harness lookups (registry + optional `/proc` resume walk) this census took.
    pub harness_walks: u64,
    /// How many full `/proc` `--resume` directory scans this census ran to populate `resume_index`.
    pub resume_proc_walks: u64,
    /// The last pass over the process table's task-output holders and when it was taken (`Knobs::shell_snapshot_s`): the
    /// one every census of this process shares ([`shared_holders`]).
    pub(super) procs: Option<(Instant, Arc<Holders>)>,
    /// How many times this census found its pass past the window and asked for a newer one (the bound its tooth reads).
    pub walks: u64,
    /// Unchanged agy child transcript (running, waiting) verdicts (`agy_is_running`), keyed by child path.
    pub(super) agy_tails: HashMap<PathBuf, (FileStamp, u64, (bool, bool))>,
    /// Unchanged agy subagent kill descriptors (`agy_killed`), keyed by descriptor path.
    pub(super) agy_killed: HashMap<PathBuf, (FileStamp, bool)>,
    /// Each Workflow run's journal: its stamp, the bytes read, and the helpers it says ended (`flow_ended`).
    pub(super) flows: HashMap<PathBuf, (FileStamp, u64, HashSet<String>)>,
    pub(super) shared_walks: bool,
}

/// A reader that did not read: its phase's words, or the walk's budget.
pub(super) struct Unread(pub(super) String);

pub(super) fn keep<K: std::hash::Hash + Eq + Clone, V>(table: &mut HashMap<K, V>, key: K, value: V) {
    keep_within(table, MEMO_MAX, key, value);
}

/// Keep `key` in `table` at no more than `max` rows. More than one is dropped when a setting lowered the bound under the table.
pub(super) fn keep_within<K: std::hash::Hash + Eq + Clone, V>(table: &mut HashMap<K, V>, max: usize, key: K, value: V) {
    while table.len() >= max && !table.contains_key(&key) {
        let Some(k) = table.keys().next().cloned() else { break };
        table.remove(&k);
    }
    table.insert(key, value);
}

pub(super) fn mtime(st: &fs::Metadata) -> f64 {
    st.mtime() as f64 + st.mtime_nsec() as f64 / 1e9
}

pub(super) fn budget_deadline(start: Instant, budget_s: f64) -> Instant {
    let secs = if budget_s.is_finite() { budget_s.clamp(0.0, 3600.0) } else { 0.0 };
    start
        .checked_add(fleetd_infra::time::safe_duration_secs(secs))
        .unwrap_or(start)
}

pub(super) const SHARED_WALK_S: f64 = 2.0;
/// The most verdicts the shared walk remembers; past it the table empties (entries live seconds anyway).
pub(super) const SHARED_WALK_MAX: usize = 8192;

/// What one transcript's [`Census::is_running_at`] answered, kept briefly for every census that asks the
/// same question: the verdict, the stamps of every file the verdict was read against ([`verdict_watch`]:
/// the transcript, its parent's, its `finished` record's and a workflow run's journal — a kept verdict
/// counts only while all still hold them, so a stop the harness wrote anywhere the walk reads misses the
/// memo and the next census walks again instead of serving the stale "running"), and what the walk left
/// in the asking census's `tails`/`settled` for the path, restored on a hit so `count`'s parts and
/// `helpers` read the same detail a cold call leaves.
#[derive(Clone)]
pub(super) struct SharedWalk {
    pub(super) at: Instant,
    pub(super) sess: PathBuf,
    /// `stop` and every knob the verdict reads, hashed: a settings change never reuses a verdict.
    pub(super) sig: u64,
    pub(super) age_cap: bool,
    pub(super) read: (bool, bool, Vec<Vec<String>>),
    pub(super) watch: Vec<(PathBuf, Option<FileStamp>)>,
    pub(super) tails: Option<TailMemo>,
    pub(super) settled: Option<(FileStamp, bool)>,
}

impl SharedWalk {
    /// Leave in `census` what the walked call left for `path`: its tail memo and settled stamp, so
    /// `count`'s parts and `helpers` read the same detail a cold call would have left.
    pub(super) fn restore(&self, census: &mut Census, path: &Path) {
        match &self.tails {
            Some(t) => {
                census.tails.insert(path.to_path_buf(), t.clone());
            }
            None => {
                census.tails.remove(path);
            }
        }
        match self.settled {
            Some(s) => {
                census.settled.insert(path.to_path_buf(), s);
            }
            None => {
                census.settled.remove(path);
            }
        }
    }
}

pub(super) fn shared_walk_table() -> &'static Mutex<HashMap<PathBuf, SharedWalk>> {
    static TABLE: OnceLock<Mutex<HashMap<PathBuf, SharedWalk>>> = OnceLock::new();
    TABLE.get_or_init(|| {
        Mutex::new(HashMap::new())
    })
}

/// The verdict-relevant `stop` and knobs hashed for [`SharedWalk::sig`]: every field `is_running_at`,
/// `tail_walk`, the parent's stop search and the pause hold can read. The spawn door's reservations, the
/// process-table snapshot windows and the count-level quiet/asked filters are not verdict content, and the
/// per-call deadline only decides whether a read finishes (an unread answer is never kept).
pub(super) fn shared_sig(stop: &str, k: &Knobs) -> u64 {
    use std::hash::{Hash, Hasher};
    let mut h = std::collections::hash_map::DefaultHasher::new();
    stop.hash(&mut h);
    k.live_max_age_s.to_bits().hash(&mut h);
    k.tail_bytes.hash(&mut h);
    k.notify_window_bytes.hash(&mut h);
    k.notify_scan_max.hash(&mut h);
    k.stop_statuses.hash(&mut h);
    k.interrupt_marker.hash(&mut h);
    k.waiting_marker.hash(&mut h);
    k.asked_min_stood_s.to_bits().hash(&mut h);
    k.machine_wait_commands.hash(&mut h);
    k.shell_memo_max.hash(&mut h);
    h.finish()
}

/// The session transcript `sess`'s stop envelopes live in — the walk's `notified_until` parent, the
/// pause hold's `parent_stopped_at_with` and the shared walk's parent stamp read the same file
/// ([`Census::is_running_at_walk`]).
pub(super) fn parent_transcript(sess: &Path) -> PathBuf {
    sess.parent()
        .and_then(|dir| {
            sess.file_name()
                .and_then(|n| n.to_str())
                .and_then(|sid| fleetd_infra::transcript::in_folder(dir, sid).map(|(p, _)| p))
        })
        .unwrap_or_else(|| with_ext(sess, "jsonl"))
}

/// The files one transcript's running verdict is read against, for the shared walk's freshness stamps:
/// the transcript itself, the parent transcript its stop envelopes and pause note live in, the
/// `finished` record [`finished_record`] reads beside it, and — for a Workflow helper — the run's
/// `journal.jsonl` [`Census::flow_ended`] reads. An append or a new file anywhere in the list misses
/// the kept verdict; what no file holds (a `/proc` holder dying) stays bounded by [`SHARED_WALK_S`].
pub(super) fn verdict_watch(sess: &Path, path: &Path) -> Vec<PathBuf> {
    let mut watch = vec![path.to_path_buf(), parent_transcript(sess), finished_meta_path(path)];
    if let Some(flow) = path.parent().filter(|d| d.parent().and_then(Path::file_name).is_some_and(|n| n == "workflows")) {
        watch.push(flow.join("journal.jsonl"));
    }
    watch
}

/// The shared verdict for `path` when it is fresh: `age_cap`/`sig`/`sess` all agreeing, inside
/// [`SHARED_WALK_S`], and every file of [`verdict_watch`] still holding the stamp the walk read — any
/// append to one of them (a helper's `finished` record or its stop in the parent) misses and the
/// caller walks again.
pub(super) fn shared_walk_get(sess: &Path, path: &Path, age_cap: bool, sig: u64) -> Option<SharedWalk> {
    let hit = shared_walk_table()
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .get(path)
        .filter(|e| e.sess == sess && e.age_cap == age_cap && e.sig == sig && e.at.elapsed().as_secs_f64() < SHARED_WALK_S)
        .cloned()?;
    hit.watch
        .iter()
        .all(|(p, s)| FileStamp::of_file(p) == *s)
        .then_some(hit)
}

/// Keep the verdict `census` just computed for `path`, with the `tails`/`settled` state it left behind
/// and the stamps of every file of [`verdict_watch`] the verdict was read against.
pub(super) fn shared_walk_keep(sess: &Path, path: &Path, age_cap: bool, sig: u64, read: (bool, bool, Vec<Vec<String>>), census: &Census) {
    let mut table = shared_walk_table().lock().unwrap_or_else(|e| e.into_inner());
    if table.len() >= SHARED_WALK_MAX && !table.contains_key(path) {
        table.retain(|_, e| e.at.elapsed().as_secs_f64() < SHARED_WALK_S);
        if table.len() >= SHARED_WALK_MAX {
            table.clear();
        }
    }
    table.insert(
        path.to_path_buf(),
        SharedWalk {
            at: Instant::now(),
            sess: sess.to_path_buf(),
            sig,
            age_cap,
            read,
            watch: verdict_watch(sess, path)
                .into_iter()
                .map(|p| {
                    let stamp = FileStamp::of_file(&p);
                    (p, stamp)
                })
                .collect(),
            tails: census.tails.get(path).cloned(),
            settled: census.settled.get(path).copied(),
        },
    );
}

/// [`Census::is_running_at`] test seam: how many verdicts the shared walk actually computed (memo misses).
#[cfg(test)]
pub(super) static SHARED_WALK_WALKS: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
