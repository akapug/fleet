//! The heap census (duty 1): every long-lived in-memory structure of the front and its duties, each with its entries, heap bytes and bound, beside the allocator's own count of its heap (jemalloc or mallinfo2), the process's RssAnon and its thread count, one JSON line every `fleetd.heap_census_s` appended to `fleetd.heap_census_file` beneath the state root.
//!
//! Where a reading comes from: the front's own caches register here at start ([`register_front`]); each duty reports its
//! own long-lived state ([`Duty::census`]); and each crate reports the process-wide statics it keeps outside any duty
//! (its `heap_census()`, listed in [`CRATE_STATICS`]). Process memory is read from `/proc/self/status` only, never the
//! cgroup's `memory.peak` (which counts page cache), through fleetd_infra::heap.
//!
//! `ops.stats` answers the front's own caches live (`heap_census`) and the latest whole line (`heap_census_latest`): a
//! whole line reads every duty's state, which only the census thread does, so a stats call never waits on a duty's lock.

use crate::auth::Identities;
use crate::calls::Attempts;
use crate::meter::{Meter, SAMPLE_RING};
use crate::pager::Pager;
use crate::recorder::{Recorder, QUEUE_BYTES, QUEUE_MAX};
use crate::settings::Settings;
use fleetd_infra::duty::Duty;
use fleetd_infra::heap::{mallinfo, read_process_memory, set_pass_deadline, take_sampled, Parts, Reading, UNBOUNDED};
use serde_json::{json, Map, Value};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Condvar, Mutex, OnceLock};
use std::time::{Duration, Instant};

/// Finite upper bound on static counter + redaction reason keys in `recorder::Shared::counts`.
const RECORDER_COUNTER_KEYS_BOUND: usize = 64;

/// Multiplier bound on distinct static refusal reason keys per route in `meter::Row::refusals`.
const METER_REFUSAL_REASONS_PER_OP: usize = 32;

/// One crate's reader of its process-wide statics.
pub type CrateCensus = fn() -> Vec<Reading>;

/// Every crate's process-wide statics no duty owns (a fold memo keyed by path, an index per room), read once a line.
/// A crate whose statics hold nothing that grows is not listed.
pub const CRATE_STATICS: &[(&str, CrateCensus)] = &[
    ("fleetd-actuators", fleetd_actuators::heap_census),
    ("fleetd-chat", fleetd_chat::heap_census),
    ("fleetd-gates", fleetd_gates::heap_census),
    ("fleetd-hooks", fleetd_hooks::heap_census),
    ("fleetd-infra", fleetd_infra_census),
    ("registered", fleetd_infra::heap::registered),
    ("fleetd-release", fleetd_release::heap_census),
    ("fleetd-seats", fleetd_seats::heap_census),
    ("fleetd-store", fleetd_store::heap_census),
    ("fleetd-tasks", fleetd_tasks::heap_census),
];

/// fleetd-infra's own statics: the session gates (one per session, dropped when the session's last call ends).
fn fleetd_infra_census() -> Vec<Reading> {
    fleetd_infra::session_gate::heap_census()
}

type Probe = Box<dyn Fn() -> Reading + Send + Sync>;

/// The front's own resident caches (registered at start) and the latest whole census line the census thread wrote.
#[derive(Default)]
pub struct HeapCensus {
    probes: Mutex<Vec<Probe>>,
    latest: Mutex<Option<Value>>,
}

impl HeapCensus {
    pub fn new() -> HeapCensus {
        HeapCensus::default()
    }

    pub fn register(&self, probe: impl Fn() -> Reading + Send + Sync + 'static) {
        self.probes
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .push(Box::new(probe));
    }

    /// The front's own caches, live, by owner.
    pub fn snapshot(&self) -> Vec<Reading> {
        let probes = self.probes.lock().unwrap_or_else(|e| e.into_inner());
        let mut out: Vec<Reading> = probes.iter().map(|probe| probe()).collect();
        out.sort_by(|a, b| a.owner.cmp(&b.owner));
        out
    }

    /// The last whole census line, or None before the first.
    pub fn latest(&self) -> Option<Value> {
        self.latest.lock().unwrap_or_else(|e| e.into_inner()).clone()
    }

    fn keep(&self, line: Value) {
        *self.latest.lock().unwrap_or_else(|e| e.into_inner()) = Some(line);
    }
}

/// One whole census line: every structure (biggest first), what reading each source cost, the allocator's heap, RssAnon and
/// the thread count. `counted_bytes` is the heap the structures account for; `parts` splits what the allocator holds
/// resident ([`Parts`]): named by a reading, in use with no reading, kept by the allocator. The structures are
/// read inside `budget` (fleetd_infra::heap::peek): `skipped` names each one this pass did not read and why, and
/// `estimated` each one measured from a sample.
struct ClearDeadline;

impl Drop for ClearDeadline {
    fn drop(&mut self) {
        set_pass_deadline(None);
    }
}

pub fn line(front: &HeapCensus, duties: &[Arc<dyn Duty>], release: Option<&str>, budget: Duration) -> Value {
    let started = Instant::now();
    set_pass_deadline(started.checked_add(budget));
    let clear = ClearDeadline;
    take_sampled();
    let mut structures = front.snapshot();
    let mut cost = Map::new();
    cost.insert("front".into(), json!(ms(started)));
    for duty in duties {
        let at = Instant::now();
        structures.extend(duty.census());
        let key = format!("duty {}", duty.number());
        let spent = ms(at) + cost.get(&key).and_then(Value::as_f64).unwrap_or(0.0);
        cost.insert(key, json!(spent));
    }
    for (name, census) in CRATE_STATICS {
        let at = Instant::now();
        structures.extend(census());
        cost.insert((*name).into(), json!(ms(at)));
    }
    drop(clear);
    let read_ms = ms(started);
    structures.sort_by(|a, b| b.bytes.cmp(&a.bytes).then_with(|| a.owner.cmp(&b.owner)));
    let skipped: Map<String, Value> = structures
        .iter()
        .filter_map(|r| r.skipped.as_ref().map(|why| (r.owner.clone(), json!(why))))
        .collect();
    let estimated: Vec<&str> = structures.iter().filter(|r| r.estimate).map(|r| r.owner.as_str()).collect();
    let counted: u64 = structures.iter().filter_map(|r| r.bytes).fold(0u64, u64::saturating_add);
    let unbounded: Vec<&str> = structures
        .iter()
        .filter(|r| r.bound_kind == UNBOUNDED)
        .map(|r| r.owner.as_str())
        .collect();
    let at = Instant::now();
    let mem = read_process_memory();
    let malloc = mallinfo();
    cost.insert("process".into(), json!(ms(at)));
    let parts = malloc.map(|m| Parts::of(counted, &m));
    let now = fleetd_infra::time::UtcTimestamp::now();
    json!({
        "at": now.map(|t| t.format_utc_seconds()),
        "ts": now.map(|t| t.as_unix_f64()),
        "pid": std::process::id(),
        "release": release,
        "rss_anon_bytes": mem.rss_anon_bytes,
        "vm_hwm_bytes": mem.vm_hwm_bytes,
        "threads": mem.threads,
        "malloc": malloc,
        "counted_bytes": counted,
        "parts": parts,
        "unbounded": unbounded,
        "cost_ms": ms(started),
        "read_ms": read_ms,
        "budget_ms": u64::try_from(budget.as_millis()).unwrap_or(u64::MAX),
        "cost_ms_by_source": cost,
        "skipped": skipped,
        "estimated": estimated,
        "structures": structures,
    })
}

fn ms(since: Instant) -> f64 {
    (since.elapsed().as_secs_f64() * 1e4).round() / 10.0
}

/// Append `line` to `path` (private, created when absent), first renaming a file past `max_bytes` to `<path>.1`, the
/// one older generation kept.
pub fn append(path: &Path, max_bytes: u64, line: &Value) -> std::io::Result<()> {
    use std::os::unix::fs::OpenOptionsExt;
    match std::fs::symlink_metadata(path) {
        Ok(m) => {
            if !m.file_type().is_file() {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::InvalidInput,
                    "heap census path is not a regular file",
                ));
            }
            if m.len() >= max_bytes {
                let mut old = path.as_os_str().to_owned();
                old.push(".1");
                std::fs::rename(path, PathBuf::from(old))?;
            }
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
        Err(e) => return Err(e),
    }
    let mut text = serde_json::to_vec(line).map_err(std::io::Error::other)?;
    text.push(b'\n');
    let mut file = fleetd_infra::fs::open_no_follow(
        path,
        std::fs::OpenOptions::new().create(true).append(true).mode(0o600),
        false,
    )?;
    file.write_all(&text)
}

/// The census thread's one pass: build the line, append it, keep it for ops.stats.
pub fn pass(front: &HeapCensus, duties: &[Arc<dyn Duty>], release: Option<&str>, path: &Path, max_bytes: u64, budget: Duration) -> Value {
    let mut line = line(front, duties, release, budget);
    // Only in a process whose allocator was started to profile: what each call site holds, beside what the census can name.
    if let Some(profile) = path.parent().and_then(|p| fleetd_infra::alloc::dump_heap_profile(&p.join("heap-profiles"))) {
        let sites = profile.and_then(|p| Ok((fleetd_infra::heapsites::read(&p, Path::new("/proc/self/exe")).map_err(|e| e.to_string())?, p)));
        line["heap_profile"] = match sites {
            Ok((sites, at)) => by_site(&sites, &at),
            Err(e) => json!({"error": e}),
        };
    }
    if let Err(e) = append(path, max_bytes, &line) {
        line["write_error"] = json!(format!("{}: {e}", path.display()));
    }
    front.keep(line.clone());
    line
}

/// The profile's reading: what each crate holds, and the biggest call sites one by one. `unnamed_bytes` is what no fleet
/// function was on the stack for.
fn by_site(sites: &[fleetd_infra::heapsites::Site], profile: &Path) -> Value {
    let mut crates: std::collections::BTreeMap<&str, u64> = Default::default();
    for site in sites {
        *crates.entry(site.owner().unwrap_or_default()).or_default() += site.bytes;
    }
    let unnamed = crates.remove("").unwrap_or(0);
    json!({
        "path": profile,
        "named_bytes": crates.values().sum::<u64>(),
        "unnamed_bytes": unnamed,
        "crates": crates,
        "sites": sites.iter().take(SITES_NAMED).collect::<Vec<_>>(),
        "other_sites": sites.len().saturating_sub(SITES_NAMED),
    })
}

/// The call sites one census line names one by one; the rest are in their crate's sum.
const SITES_NAMED: usize = 100;

/// A census line's write failure (`write_error`, set by [`pass`]), or None for a line that reached its file.
pub fn write_error(line: &Value) -> Option<String> {
    line.get("write_error").and_then(Value::as_str).map(str::to_owned)
}

/// How long a trim ticker set to 0 (`fleetd.malloc_trim_s`, trims never) waits before it reads the setting again.
const TRIM_OFF_LOOK: Duration = Duration::from_secs(60);

/// What the front's heap trims have done since start: the last one's reading, how many released memory and the bytes
/// they released.
#[derive(Default)]
struct Trims {
    last: Option<Value>,
    trims: u64,
    released_bytes: u64,
    turns: u64,
}

/// The front's heap trim: every `fleetd.malloc_trim_s`, read again before each turn so a host override applies
/// live, it gives the arenas' free pages back when they hold at least `min_free_bytes`
/// (fleetd_infra::alloc::trim_if_fragmented), and keeps what each trim released for ops.stats. 0 trims never (the
/// rollback). The first trim is a stride after start: `until_warm` trims once the duties are warm (server.rs).
pub(crate) struct TrimTicker {
    stop: Arc<(Mutex<bool>, Condvar)>,
    thread: Mutex<Option<std::thread::JoinHandle<()>>>,
    trims: Arc<(Mutex<Trims>, Condvar)>,
}

impl TrimTicker {
    pub(crate) fn start(global: PathBuf) -> TrimTicker {
        TrimTicker::start_with(global, fleetd_infra::alloc::TRIM_FREE_THRESHOLD, TRIM_OFF_LOOK)
    }

    fn start_with(global: PathBuf, min_free_bytes: usize, off_look: Duration) -> TrimTicker {
        let stop = Arc::new((Mutex::new(false), Condvar::new()));
        let trims = Arc::new((Mutex::new(Trims::default()), Condvar::new()));
        let (stop_bg, trims_bg) = (Arc::clone(&stop), Arc::clone(&trims));
        let thread = std::thread::Builder::new()
            .name("fleetd-heap-trim".into())
            .spawn(move || loop {
                let every = fleetd_infra::dutyio::fold("fleetd-heap-trim", || trim_stride(&global));
                let (lock, cv) = &*stop_bg;
                let guard = lock.lock().unwrap_or_else(|e| e.into_inner());
                let wait = if every.is_zero() { off_look } else { every };
                let (guard, _) = cv.wait_timeout_while(guard, wait, |stopped| !*stopped).unwrap_or_else(|e| e.into_inner());
                if *guard {
                    break;
                }
                drop(guard);
                fleetd_infra::dutyio::fold("fleetd-heap-trim", || {
                    if !every.is_zero() && !trim_stride(&global).is_zero() {
                        trim(&trims_bg.0, min_free_bytes);
                    }
                });
                let (lock, cv) = &*trims_bg;
                let mut t = lock.lock().unwrap_or_else(|e| e.into_inner());
                t.turns = t.turns.saturating_add(1);
                cv.notify_all();
            })
            .ok();
        TrimTicker { stop, thread: Mutex::new(thread), trims }
    }

    pub(crate) fn stop(&self) {
        let (lock, cv) = &*self.stop;
        *lock.lock().unwrap_or_else(|e| e.into_inner()) = true;
        cv.notify_all();
        if let Some(thread) = self.thread.lock().unwrap_or_else(|e| e.into_inner()).take() {
            let _ = thread.join();
        }
    }

    /// The last trim's reading with the count and released bytes of every trim since start, or null before the first.
    pub(crate) fn report(&self) -> Value {
        report(&self.trims.0)
    }

    #[cfg(test)]
    fn wait_turns(&self, min_turns: u64, timeout: Duration) -> (u64, Value) {
        let (lock, cv) = &*self.trims;
        let guard = lock.lock().unwrap_or_else(|e| e.into_inner());
        let (guard, _) = cv
            .wait_timeout_while(guard, timeout, |t| t.turns < min_turns)
            .unwrap_or_else(|e| e.into_inner());
        (guard.turns, report_locked(&guard))
    }

    #[cfg(test)]
    fn wait_trimmed(&self, timeout: Duration) -> Value {
        let (lock, cv) = &*self.trims;
        let guard = lock.lock().unwrap_or_else(|e| e.into_inner());
        let (guard, _) = cv
            .wait_timeout_while(guard, timeout, |t| t.last.is_none())
            .unwrap_or_else(|e| e.into_inner());
        report_locked(&guard)
    }
}

/// `fleetd.malloc_trim_s` as the host override reads now (the default when it does not read).
fn trim_stride(global: &Path) -> Duration {
    Settings::read(global).map_or_else(|_| Settings::defaults().malloc_trim, |(s, _)| s.malloc_trim)
}

/// One trim when the arenas hold at least `min_free_bytes` free -> whether it released memory; a trim that did is kept
/// with its RssAnon before and after, the bytes released (before - after) and what it cost.
fn trim(trims: &Mutex<Trims>, min_free_bytes: usize) -> bool {
    let before = read_process_memory().rss_anon_bytes;
    let started = Instant::now();
    if !fleetd_infra::alloc::trim_if_fragmented(min_free_bytes) {
        return false;
    }
    let cost_ms = started.elapsed().as_secs_f64() * 1000.0;
    let after = read_process_memory().rss_anon_bytes;
    let released = before.zip(after).map(|(b, a)| b.saturating_sub(a));
    let mut t = trims.lock().unwrap_or_else(|e| e.into_inner());
    t.trims += 1;
    t.released_bytes += released.unwrap_or(0);
    t.last = Some(json!({
        "at": fleetd_infra::time::UtcTimestamp::now().map(|t| t.format_utc_seconds()),
        "rss_anon_before_bytes": before,
        "rss_anon_after_bytes": after,
        "released_bytes": released,
        "cost_ms": cost_ms,
    }));
    true
}

fn report_locked(t: &Trims) -> Value {
    match &t.last {
        Some(last) => json!({"last": last, "trims": t.trims, "released_bytes": t.released_bytes}),
        None => Value::Null,
    }
}

fn report(trims: &Mutex<Trims>) -> Value {
    report_locked(&trims.lock().unwrap_or_else(|e| e.into_inner()))
}

/// How often the census looks at the host override's stat for a change to its settings.
const SETTINGS_LOOK: Duration = Duration::from_secs(1);

/// The host override's identity: a change to any of these is a write, and the census reads its settings again.
type Stamp = Option<fleetd_infra::filecache::FileStamp>;

fn stamp(path: &Path) -> Stamp {
    std::fs::metadata(path).ok().map(|m| fleetd_infra::filecache::FileStamp::from_meta(&m))
}

/// When the census writes its next line, under the settings as the host override reads now
/// (`<global>/settings.json`, crate::settings::Settings::load): read again within a second of each change, so a new
/// stride, file, bound or budget applies from the next pass. The stride counts from the last line; the first line
/// is due at once; 0 writes none until a stride is set again.
pub struct Schedule {
    global: PathBuf,
    fallback: Settings,
    read: Option<(Stamp, Settings)>,
    looked: Option<Instant>,
    last: Option<Instant>,
}

impl Schedule {
    /// A schedule over `global`'s host override; `fallback` answers while the override does not read (a clock that
    /// does not read: Settings::read's one error).
    pub fn new(global: &Path, fallback: Settings) -> Schedule {
        Schedule { global: global.to_path_buf(), fallback, read: None, looked: None, last: None }
    }

    /// The settings to write a line under when one is due at `now` (the line is then counted as written at `now`), else
    /// None.
    pub fn due(&mut self, now: Instant) -> Option<Settings> {
        if self.looked.is_none_or(|at| now.saturating_duration_since(at) >= SETTINGS_LOOK) {
            self.looked = Some(now);
            let path = self.global.join(crate::settings::SETTINGS_FILE);
            let seen = stamp(&path);
            if self.read.as_ref().is_none_or(|(was, _)| *was != seen) {
                let settings = Settings::load(&self.global).unwrap_or_else(|_| self.fallback.clone());
                self.read = Some((seen, settings));
            }
        }
        let settings = self.read.as_ref().map_or(&self.fallback, |(_, s)| s);
        let every = settings.heap_census;
        if every.is_zero() || self.last.is_some_and(|at| now.saturating_duration_since(at) < every) {
            return None;
        }
        self.last = Some(now);
        Some(settings.clone())
    }
}

/// Borrowed handles to every resident cache owned by a `Front`, used to register weak census probes at startup.
pub(crate) struct FrontCaches<'a> {
    pub identities: &'a Arc<Identities>,
    pub attempts: &'a Arc<Attempts>,
    pub pager: &'a Arc<Pager>,
    pub meter: &'a Arc<Meter>,
    pub recorder: &'a Arc<OnceLock<Recorder>>,
    pub refusal_notice: &'a Arc<crate::refusal_notice::RefusalNotice>,
    pub routes_len: usize,
    pub settings: &'a Settings,
}

fn reading(
    owner: &str,
    source_field: &str,
    entries: usize,
    bound: Option<usize>,
    bytes: Option<u64>,
    bound_bytes: Option<u64>,
    bound_kind: &str,
) -> Reading {
    Reading {
        owner: owner.to_owned(),
        source_field: source_field.to_owned(),
        entries,
        bound,
        bytes,
        bound_bytes,
        bound_kind: bound_kind.to_owned(),
        ..Reading::default()
    }
}

/// Register every resident cache in `fleetd-front` using `Weak` handles so `HeapCensus` creates no reference cycles.
pub(crate) fn register_front(census: &HeapCensus, c: FrontCaches<'_>) {
    let ids_key = Arc::downgrade(c.identities);
    census.register(move || {
        let entries = ids_key.upgrade().map_or(0, |id| id.census_counts().0);
        reading("auth.identities", "auth.rs:Snapshot::by_key", entries, None, None, None, "identities.file")
    });
    let ids_known = Arc::downgrade(c.identities);
    census.register(move || {
        let entries = ids_known.upgrade().map_or(0, |id| id.census_counts().1);
        reading("auth.identities.known_names", "auth.rs:Snapshot::known_names", entries, None, None, None, "identities.file")
    });
    let ids_name = Arc::downgrade(c.identities);
    census.register(move || {
        let entries = ids_name.upgrade().map_or(0, |id| id.census_counts().2);
        reading("auth.identities.by_name_seat", "auth.rs:Snapshot::by_name_seat", entries, None, None, None, "identities.file")
    });
    let ids_label = Arc::downgrade(c.identities);
    census.register(move || {
        let entries = ids_label.upgrade().map_or(0, |id| id.census_counts().3);
        reading("auth.identities.seat_label_lower", "auth.rs:Snapshot::seat_label_lower", entries, None, None, None, "identities.file")
    });

    let max_conn = c.settings.max_connections;
    let attempt_memo = c.settings.attempt_memo;
    let att_run = Arc::downgrade(c.attempts);
    census.register(move || {
        let entries = att_run.upgrade().map_or(0, |a| a.census_counts().0);
        reading("calls.attempts.running", "calls.rs:Memo::running", entries, Some(max_conn), None, None, "fleetd.max_connections")
    });
    let att_done = Arc::downgrade(c.attempts);
    census.register(move || {
        let entries = att_done.upgrade().map_or(0, |a| a.census_counts().1);
        reading("calls.attempts.done", "calls.rs:Memo::done", entries, Some(attempt_memo), None, None, "fleetd.attempt_memo")
    });
    let att_ord = Arc::downgrade(c.attempts);
    census.register(move || {
        let entries = att_ord.upgrade().map_or(0, |a| a.census_counts().2);
        reading("calls.attempts.order", "calls.rs:Memo::order", entries, Some(attempt_memo), None, None, "fleetd.attempt_memo")
    });

    let page_held = c.settings.page_held_bytes as u64;
    let pg_cur = Arc::downgrade(c.pager);
    census.register(move || {
        let (entries, _, bytes) = pg_cur.upgrade().map_or((0, 0, 0), |p| p.census_counts());
        reading("pager.hold.by_cursor", "pager.rs:Hold::by_cursor", entries, None, Some(bytes as u64), Some(page_held), "fleetd.page_held_bytes")
    });
    let pg_ord = Arc::downgrade(c.pager);
    census.register(move || {
        let (_, entries, _) = pg_ord.upgrade().map_or((0, 0, 0), |p| p.census_counts());
        reading("pager.hold.order", "pager.rs:Hold::order", entries, None, None, Some(page_held), "fleetd.page_held_bytes")
    });

    let routes_len = c.routes_len;
    let m_rows = Arc::downgrade(c.meter);
    census.register(move || {
        let entries = m_rows.upgrade().map_or(0, |m| m.census_counts().0);
        reading("meter.rows", "meter.rs:Meter::rows", entries, Some(routes_len), None, None, "routes.table")
    });
    let m_ref = Arc::downgrade(c.meter);
    census.register(move || {
        let entries = m_ref.upgrade().map_or(0, |m| m.census_counts().1);
        reading(
            "meter.row_refusals",
            "meter.rs:Row::refusals",
            entries,
            Some(routes_len.saturating_mul(METER_REFUSAL_REASONS_PER_OP)),
            None,
            None,
            "routes.table_x_reasons",
        )
    });
    let rn_told = Arc::downgrade(c.refusal_notice);
    census.register(move || {
        let entries = rn_told.upgrade().map_or(0, |r| r.census_count());
        reading(
            "refusal_notice.told",
            "refusal_notice.rs:RefusalNotice::told",
            entries,
            Some(crate::refusal_notice::MAX_LATCH),
            None,
            None,
            "refusal_notice.max_latch",
        )
    });
    let m_callers = Arc::downgrade(c.meter);
    census.register(move || {
        let entries = m_callers.upgrade().map_or(0, |m| m.refused_callers());
        // One more an op: the callers past the names it keeps, counted together.
        let most = routes_len.saturating_mul(crate::meter::REFUSED_CALLERS_KEPT + 1);
        reading("meter.row_refused_by", "meter.rs:Row::refused_by", entries, Some(most), None, None, "routes.table_x_callers")
    });
    let m_hook = Arc::downgrade(c.meter);
    census.register(move || {
        let entries = m_hook.upgrade().map_or(0, |m| m.census_counts().2);
        reading("meter.hook_samples_ms", "meter.rs:Meter::hook_samples_ms", entries, Some(SAMPLE_RING), None, None, "meter.sample_ring")
    });
    let m_unanswered = Arc::downgrade(c.meter);
    census.register(move || {
        let entries = m_unanswered.upgrade().map_or(0, |m| m.census_counts().3);
        reading("meter.unanswered_at", "meter.rs:Meter::unanswered_at", entries, Some(SAMPLE_RING), None, None, "meter.sample_ring")
    });
    let m_refused = Arc::downgrade(c.meter);
    census.register(move || {
        let entries = m_refused.upgrade().map_or(0, |m| m.census_counts().4);
        reading("meter.refused_at", "meter.rs:Meter::refused_at", entries, Some(SAMPLE_RING), None, None, "meter.sample_ring")
    });

    let rec_q = Arc::downgrade(c.recorder);
    census.register(move || {
        let (items, held) = rec_q
            .upgrade()
            .and_then(|cell| cell.get().map(Recorder::census_counts))
            .map_or((0, 0), |r| (r.0, r.1));
        reading("recorder.queue", "recorder.rs:Queue::items", items, Some(QUEUE_MAX), Some(held as u64), Some(QUEUE_BYTES as u64), "recorder.queue_max_and_bytes")
    });
    let rec_c = Arc::downgrade(c.recorder);
    census.register(move || {
        let counts = rec_c
            .upgrade()
            .and_then(|cell| cell.get().map(Recorder::census_counts))
            .map_or(0, |r| r.2);
        reading("recorder.counts", "recorder.rs:Shared::counts", counts, Some(RECORDER_COUNTER_KEYS_BOUND), None, None, "recorder.counter_keys")
    });
    let rec_s = Arc::downgrade(c.recorder);
    census.register(move || {
        let (sizes, cap) = rec_s
            .upgrade()
            .and_then(|cell| cell.get().map(Recorder::census_counts))
            .map_or((0, None), |r| (r.3, Some(r.5)));
        reading("recorder.writer_sizes", "recorder.rs:Writer::sizes", sizes, None, None, cap, "fleetd.front_record_cap_bytes")
    });
    let rec_a = Arc::downgrade(c.recorder);
    census.register(move || {
        let allow = rec_a
            .upgrade()
            .and_then(|cell| cell.get().map(Recorder::census_counts))
            .map_or(0, |r| r.4);
        reading("recorder.allow", "recorder.rs:Knobs::allow", allow, None, None, None, "fleetd.front_record_allow")
    });

    // The hooks' seat-attribution clean-history tips (fleetd-hooks facts/attribution_clean.rs), a process-wide static.
    census.register(|| {
        let (tips, bound, _, _, _, _, _, _, _) = fleetd_hooks::facts::attribution_clean_census();
        reading("hooks.attribution.clean_tips", "attribution_clean.rs:CleanState::tips", tips, Some(bound), None, None, "attribution_clean.TIPS_PER_REPO*REPOS_MAX")
    });
    census.register(|| {
        let (_, _, pushes, bound, _, _, _, _, _) = fleetd_hooks::facts::attribution_clean_census();
        reading("hooks.attribution.not_clean", "attribution_clean.rs:CleanState::not_clean", pushes, Some(bound), None, None, "attribution_clean.NOT_CLEAN_MAX")
    });
    census.register(|| {
        let (_, _, _, _, counts, bound, _, _, _) = fleetd_hooks::facts::attribution_clean_census();
        reading("hooks.attribution.revlist_counts", "attribution_clean.rs:CleanState::revlist_counts", counts, Some(bound), None, None, "attribution_clean.REVLIST_CACHE_MAX")
    });
    census.register(|| {
        let (_, _, _, _, _, _, entries, bound, bytes) = fleetd_hooks::facts::attribution_clean_census();
        reading(
            "hooks.attribution.bound_for_push",
            "attribution_clean.rs:BoundCache::entries",
            entries,
            Some(bound),
            Some(bytes),
            None,
            "attribution_clean.BOUND_CACHE_MAX",
        )
    });

    // The front's bounded /proc/<pid>/environ cache (caller.rs).
    census.register(crate::caller::proc_environ_cache_reading);

    // The front's stat-keyed sidecar/config/auth caches for `fleetd-proxy-usage` (proxyusage.rs).
    census.register(|| {
        let c = crate::proxyusage::proxy_usage_cache_census();
        reading(
            "proxyusage.seats",
            "proxyusage.rs:MeterCache::seats",
            c.seats,
            Some(c.seats_bound),
            Some(c.seats_bytes),
            None,
            "proxyusage.seat_cache_max",
        )
    });
    census.register(|| {
        let c = crate::proxyusage::proxy_usage_cache_census();
        reading(
            "proxyusage.configs",
            "proxyusage.rs:MeterCache::configs",
            c.configs,
            Some(c.configs_bound),
            Some(c.configs_bytes),
            None,
            "proxyusage.config_cache_max",
        )
    });
    census.register(|| {
        let c = crate::proxyusage::proxy_usage_cache_census();
        reading(
            "proxyusage.auth_files",
            "proxyusage.rs:MeterCache::auth_files",
            c.auth_files,
            Some(c.auth_bound),
            Some(c.auth_bytes),
            None,
            "proxyusage.auth_cache_max",
        )
    });
    census.register(|| {
        let (entries, bytes) = crate::proxyusage::proxy_usage_seen_census();
        reading(
            "proxyusage.seen",
            "proxyusage.rs:ProxyUsageMeter::seen",
            entries,
            Some(crate::proxyusage::SEEN_CACHE_MAX),
            Some(bytes),
            None,
            "proxyusage.seen_cache_max",
        )
    });

    census.register(crate::autoswitch_pass_census_reading);

    census.register(|| {
        let c = crate::proxyusage::notary_witness_loop_census();
        reading(
            "notary.witness_loop.seen",
            "notary/witness.rs:SeatWitnessLoop::seen",
            c.seen_entries,
            None,
            Some(c.seen_bytes),
            None,
            "notary.seats",
        )
    });
    census.register(|| {
        let c = crate::proxyusage::notary_witness_loop_census();
        reading(
            "notary.witness_loop.refused",
            "notary/witness.rs:SeatWitnessLoop::refused",
            c.refused_entries,
            Some(crate::notary::witness::REFUSED_GAP_CAP),
            Some(c.refused_bytes),
            None,
            "notary.witness_refused_gap_cap",
        )
    });
    census.register(|| {
        reading(
            "notary.witness_loop.scanned_heads",
            "notary/witness.rs:ScannedLog::heads",
            0,
            None,
            None,
            None,
            "per call, dropped before pass ends",
        )
    });
}

/// Register the console's bounded `RoomRows::held` cache using a `Weak` handle so `HeapCensus` owns no reference cycle.
pub(crate) fn register_console_chat(census: &HeapCensus, chat: &Arc<fleetd_console::ChatPage>) {
    let weak = Arc::downgrade(chat);
    census.register(move || {
        let (entries, bound, bytes, bound_bytes) = weak.upgrade().map_or((0, 0, Some(0), 0), |c| c.room_rows_census());
        reading("console.chat.room_rows", "fleetd-console/chat.rs:RoomRows::held", entries, (bound > 0).then_some(bound), bytes, (bound_bytes > 0).then_some(bound_bytes), "console.max_memo_entries+json_cache_max_bytes")
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The trim ticker keeps its own stride under `fleetd.malloc_trim_s`: past it, arenas holding at least the threshold
    /// free are trimmed and the report says what the trim released; 0 trims never (the rollback). Moved here with the trim
    /// from the proxy-usage ticker, which trimmed on its own meter stride with no setting to stop it.
    #[cfg(all(target_os = "linux", target_env = "gnu"))]
    #[test]
    fn the_trim_ticker_trims_fragmented_arenas_on_its_stride_and_0_trims_never() {
        let root = std::env::temp_dir().join(format!("fleet-heap-trim-ticker-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        // Keep `off` and `on` on separate config roots: sharing one `settings.json` let the main thread overwrite 0 with
        // 1 before `off`'s thread ran its first `trim_stride` read under CPU contention (job_2b070fd07d326dd256d94ef6).
        let off_root = root.join("off");
        let on_root = root.join("on");
        std::fs::create_dir_all(&off_root).unwrap();
        std::fs::create_dir_all(&on_root).unwrap();
        assert_eq!(Settings::defaults().malloc_trim, Duration::from_secs(60));
        std::fs::write(off_root.join(crate::settings::SETTINGS_FILE), r#"{"fleetd.malloc_trim_s": 0}"#).unwrap();
        std::fs::write(on_root.join(crate::settings::SETTINGS_FILE), r#"{"fleetd.malloc_trim_s": 1}"#).unwrap();
        // Fragment glibc arenas with ~15.5 MiB of interior 32 KiB holes pinned by interleaved live chunks.
        let mut pinned: Vec<Vec<u8>> = Vec::new();
        let mut dropped: Vec<Vec<u8>> = Vec::new();
        for i in 0..512usize {
            let mut buf = vec![0u8; 32 << 10];
            for off in (0..buf.len()).step_by(4096) {
                buf[off] = (i & 0xff) as u8 ^ 0x3c;
            }
            if i % 32 == 0 || i == 511 {
                pinned.push(buf);
            } else {
                dropped.push(buf);
            }
        }
        drop(dropped);
        let free_before = fleetd_infra::alloc::arena_free_bytes().expect("mallinfo2 on Linux glibc");
        assert!(free_before >= 8 << 20, "expected >= 8 MiB free in arenas, got {free_before}");
        // Short off-look so `off` wakes past its wait multiple times while arenas are fragmented and proves 0 skips trim.
        let off = TrimTicker::start_with(off_root, 0, Duration::from_millis(50));
        let on = TrimTicker::start_with(on_root, 4 << 20, TRIM_OFF_LOOK);
        let said = on.wait_trimmed(Duration::from_secs(10));
        on.stop();
        let (off_turns, off_said) = off.wait_turns(2, Duration::from_secs(10));
        off.stop();
        let _ = std::fs::remove_dir_all(&root);
        assert!(off_turns >= 2, "0-stride ticker did not complete 2 turns within 10 s: turns={off_turns}");
        assert!(off_said.is_null(), "a ticker started at 0 trimmed: {off_said}");
        assert_eq!(std::hint::black_box(&pinned).len(), 17);
        assert!(said["trims"].as_u64().is_some_and(|n| n >= 1), "no trim within 10 s at a 1 s stride over {free_before} B free: {said}");
        for field in ["rss_anon_before_bytes", "rss_anon_after_bytes", "released_bytes"] {
            assert!(said["last"][field].as_u64().is_some(), "trim.last.{field}: {said}");
        }
        assert!(said["last"]["cost_ms"].as_f64().is_some(), "{said}");
    }

    #[test]
    fn self_status_reads_live_process_memory() {
        let mem = read_process_memory();
        assert!(mem.vm_hwm_bytes.is_some_and(|n| n > 0), "{mem:?}");
        assert!(mem.rss_anon_bytes.is_some_and(|n| n > 0), "{mem:?}");
    }

    const BUDGET: Duration = Duration::from_millis(200);

    #[test]
    fn a_census_line_carries_mallinfo2_rss_anon_and_threads_and_rotates_past_its_bound() {
        let census = HeapCensus::new();
        let held = Arc::new(Mutex::new(Vec::<u8>::new()));
        let probe = Arc::clone(&held);
        census.register(move || {
            let v = probe.lock().unwrap();
            Reading::new("test.held", "heap.rs:tests::held", UNBOUNDED).of(v.len(), &*v)
        });
        let dir = std::env::temp_dir().join(format!("heap-census-{}-{:?}", std::process::id(), Instant::now()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("census.jsonl");
        let first = pass(&census, &[], Some("r1"), &path, 1 << 20, BUDGET);
        for field in ["arena", "in_use", "free", "mmap", "keepcost"] {
            assert!(first["malloc"][field].as_u64().is_some(), "malloc.{field}: {first}");
        }
        assert!(first["rss_anon_bytes"].as_u64().is_some_and(|n| n > 0), "{first}");
        assert!(first["threads"].as_u64().is_some_and(|n| n >= 1), "{first}");
        assert!(first["unbounded"].as_array().unwrap().contains(&json!("test.held")), "{}", first["unbounded"]);
        let held_bytes = |line: &Value| {
            line["structures"].as_array().unwrap().iter().find(|r| r["owner"] == "test.held").unwrap()["bytes"].as_u64().unwrap()
        };
        let small = held_bytes(&first);
        held.lock().unwrap().extend(std::iter::repeat_n(7u8, 1 << 20));
        let grown = pass(&census, &[], Some("r1"), &path, 1 << 20, BUDGET);
        let big = held_bytes(&grown);
        assert!(big >= small + (1 << 20), "{small} -> {big}");
        // The count is the structure's own: one entry per byte held, none before.
        let held_entries = |line: &Value| line["structures"].as_array().unwrap().iter().find(|r| r["owner"] == "test.held").unwrap()["entries"].as_u64();
        assert_eq!((held_entries(&first), held_entries(&grown)), (Some(0), Some(1 << 20)), "{}", grown["structures"][0]);
        assert_eq!(held_bytes(&census.latest().unwrap()), big);
        // The biggest structure leads the line.
        assert_eq!(grown["structures"][0]["owner"], "test.held", "{}", grown["structures"][0]);
        held.lock().unwrap().clear();
        held.lock().unwrap().shrink_to_fit();
        let dropped = held_bytes(&pass(&census, &[], None, &path, 1 << 20, BUDGET));
        assert!(dropped < small + 4096, "{big} -> {dropped}");
        // A bound below the file's size rotates it before the next line: the three lines so far move to .1.
        pass(&census, &[], None, &path, 1, BUDGET);
        let mut old = path.as_os_str().to_owned();
        old.push(".1");
        assert_eq!(std::fs::read_to_string(PathBuf::from(old)).unwrap().lines().count(), 3);
        assert_eq!(std::fs::read_to_string(&path).unwrap().lines().count(), 1);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Before, the census read its stride once at start (900 s set live, lines still every 300 s).
    #[test]
    fn a_stride_set_live_applies_from_the_next_pass() {
        let global = std::env::temp_dir().join(format!("heap-schedule-{}-{:?}", std::process::id(), Instant::now()));
        std::fs::create_dir_all(&global).unwrap();
        let file = global.join(crate::settings::SETTINGS_FILE);
        // As `fleet settings set` writes it: a new file renamed over the old.
        let set = |v: Value| {
            let next = global.join("settings.json.next");
            std::fs::write(&next, serde_json::to_vec(&v).unwrap()).unwrap();
            std::fs::rename(&next, &file).unwrap();
        };
        set(json!({"fleetd.heap_census_s": 3600, "fleetd.heap_census_budget_ms": 150}));
        let mut schedule = Schedule::new(&global, Settings::defaults());
        let t0 = Instant::now();
        let first = schedule.due(t0).expect("the first line is due at once");
        assert_eq!((first.heap_census, first.heap_census_budget), (Duration::from_secs(3600), Duration::from_millis(150)));
        assert!(schedule.due(t0 + Duration::from_secs(2)).is_none(), "3600 s have not passed");
        set(json!({"fleetd.heap_census_s": 5}));
        let next = schedule.due(t0 + Duration::from_secs(6)).expect("the new 5 s stride applies to the next pass");
        assert_eq!((next.heap_census, next.heap_census_budget), (Duration::from_secs(5), Duration::from_millis(200)));
        assert!(schedule.due(t0 + Duration::from_secs(8)).is_none(), "5 s from the last line have not passed");
        set(json!({"fleetd.heap_census_s": 0}));
        assert!(schedule.due(t0 + Duration::from_secs(60)).is_none(), "0 writes none");
        set(json!({"fleetd.heap_census_s": 30}));
        assert!(schedule.due(t0 + Duration::from_secs(62)).is_some(), "a stride set again writes once it is due");
        let _ = std::fs::remove_dir_all(&global);
    }

    /// Before, the pass waited for the request and then walked every entry.
    #[test]
    fn a_pass_stays_inside_its_budget_over_a_held_and_a_big_structure() {
        use std::collections::HashMap;
        let census = HeapCensus::new();
        let entries = |tag: &str| -> HashMap<String, Value> {
            (0..100_000).map(|n| (format!("{tag}/{n}"), json!({"title": "t".repeat(300), "n": n, "tags": ["a", "b"]}))).collect()
        };
        let held = Arc::new(Mutex::new(entries("held")));
        let big = Arc::new(Mutex::new(entries("big")));
        for (owner, m) in [("test.held", Arc::clone(&held)), ("test.big", Arc::clone(&big))] {
            census.register(move || Reading::new(owner, "heap.rs:tests", UNBOUNDED).read(&m, |r, v| r.of(v.len(), v)));
        }
        let (locked_tx, locked_rx) = std::sync::mpsc::channel();
        let (release_tx, release_rx) = std::sync::mpsc::channel::<()>();
        let request = {
            let held = Arc::clone(&held);
            std::thread::spawn(move || {
                let _g = held.lock().unwrap();
                locked_tx.send(()).unwrap();
                let _ = release_rx.recv();
            })
        };
        locked_rx.recv().unwrap();
        // The pass's own work is judged on this thread's CPU clock: its wall clock (`cost_ms`) also counts the time a
        // busy node keeps the thread off a core (450.8 ms in a land gate, job_0181cffe8d0407d6584d7fe2, green
        // alone and 64 of 64 under 16 loaded copies of this binary, job_cfaa868913bf3fcd5acc224d), which no pass can
        // bound. A pass that walked every entry spends its CPU here; one that waited on the held lock never returns.
        let cpu = || fleetd_infra::time::thread_cpu().expect("this thread's CPU clock");
        let cpu_before = cpu();
        let line = line(&census, &[], None, BUDGET);
        let spent = cpu() - cpu_before;
        release_tx.send(()).unwrap();
        request.join().unwrap();
        assert!(
            spent < BUDGET,
            "the pass spent {spent:?} of CPU, past its {BUDGET:?} budget: wall {} ms, read {} ms, by source {}",
            line["cost_ms"],
            line["read_ms"],
            line["cost_ms_by_source"]
        );
        assert_eq!(line["skipped"]["test.held"], "skipped: busy", "{}", line["skipped"]);
        assert!(line["estimated"].as_array().unwrap().contains(&json!("test.big")), "{}", line["estimated"]);
        assert_eq!(line["budget_ms"], 200);
    }

    /// The line's three parts must add up to the process's resident memory, with a freed known block in `kept_bytes`
    /// and a held one in `named_bytes`. One-sided against RssAnon here (a sibling test's malloc_trim lowers it, never
    /// raises it); both sides are judged on a front of its own (tests/duty01_heap_census.rs).
    #[test]
    fn a_census_lines_parts_add_up_to_resident_memory() {
        // 32 KiB blocks stay under the mmap threshold, in an arena; every 64th is held, so the freed rest cannot trim.
        let (mut held, mut freed) = (Vec::new(), Vec::new());
        for i in 0..8192usize {
            let block = vec![1u8; 32 << 10];
            if i % 64 == 63 { held.push(block) } else { freed.push(block) }
        }
        let held = Arc::new(Mutex::new(held));
        let census = HeapCensus::new();
        let probe = Arc::clone(&held);
        census.register(move || {
            let v = probe.lock().unwrap();
            Reading::new("test.held", "heap.rs:tests::held", UNBOUNDED).of(v.len(), &*v)
        });
        drop(freed);
        let line = line(&census, &[], None, BUDGET);
        let part = |k: &str| line["parts"][k].as_u64().unwrap_or_else(|| panic!("no parts.{k}: {line}"));
        let (named, unnamed, kept) = (part("named_bytes"), part("unnamed_bytes"), part("kept_bytes"));
        let rss = line["rss_anon_bytes"].as_u64().unwrap();
        assert_eq!(named + unnamed + kept, part("resident_bytes"), "{}", line["parts"]);
        assert!(named + unnamed + kept + (48 << 20) >= rss, "{named} + {unnamed} + {kept} < {rss}");
        assert!(named >= 4 << 20 && kept >= 200 << 20, "named {named}, unnamed {unnamed}, kept {kept}");
        assert_eq!(std::hint::black_box(&held).lock().unwrap().len(), 128);
    }

    #[test]
    fn crate_statics_registers_tasks_lane_census_kept() {
        let out = line(&HeapCensus::new(), &[], None, BUDGET);
        let kept = out["structures"]
            .as_array()
            .expect("structures array")
            .iter()
            .find(|r| r["owner"] == "tasks.lane_census.kept")
            .expect("tasks.lane_census.kept must be reported via CRATE_STATICS");
        assert_eq!(kept["source_field"], "lane_census.rs:KEPT");
        assert_eq!(kept["bound_kind"], "lane_ledger.read_cache_bytes");
        assert_eq!(kept["bound_bytes"], fleetd_tasks::lane_census::READ_CACHE_BYTES);
    }
}

#[cfg(test)]
mod hardening_tests {
    use super::*;
    use std::os::unix::fs::symlink;

    #[test]
    fn hardening_line_handles_max_budget_and_u64_max_byte_sum() {
        let census = HeapCensus::new();
        census.register(|| Reading::new("test.max_a", "heap.rs:hardening", UNBOUNDED).bytes(u64::MAX));
        census.register(|| Reading::new("test.max_b", "heap.rs:hardening", UNBOUNDED).bytes(u64::MAX));
        let out = line(&census, &[], None, Duration::MAX);
        assert_eq!(out["budget_ms"], json!(u64::MAX), "huge budget_ms must saturate: {out}");
        assert_eq!(out["counted_bytes"], json!(u64::MAX), "counted_bytes must saturate: {out}");
    }

    #[test]
    fn hardening_append_refuses_symlink_even_when_target_exceeds_max_bytes() {
        let dir = std::env::temp_dir().join(format!(
            "hardening-heap-symlink-{}-{:?}",
            std::process::id(),
            Instant::now()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("census.jsonl");
        let mut old = path.as_os_str().to_owned();
        old.push(".1");
        let old_path = PathBuf::from(old);
        symlink("/tmp/hardening-symlink-target-longer-than-bound", &path).unwrap();
        let res = append(&path, 8, &json!({"ok": true}));
        let rotated = old_path.symlink_metadata().is_ok();
        let _ = std::fs::remove_dir_all(&dir);
        assert!(res.is_err(), "append must refuse symlink instead of rotating it away");
        assert!(!rotated, "append must not rename a symlink to <path>.1");
    }
}
