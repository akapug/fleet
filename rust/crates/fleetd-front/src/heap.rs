//! `ops.stats` answers the latest line (`heap_census_latest`). Its settings are read again whenever the host override
//! changes, so a new stride applies from the next pass (crate::server census_loop). Each pass also runs the idle caches'
//! sweeps (fleetd_infra::heap::sweep).

use crate::settings::Settings;
use fleetd_infra::heap::{mallinfo, read_process_memory, Parts};
use fleetd_infra::heapsites;
use serde_json::{json, Value};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

/// The latest census line the census thread wrote.
#[derive(Default)]
pub struct HeapCensus {
    latest: Mutex<Option<Value>>,
}

impl HeapCensus {
    pub fn new() -> HeapCensus {
        HeapCensus::default()
    }

    /// The last whole census line, or None before the first.
    pub fn latest(&self) -> Option<Value> {
        self.latest.lock().unwrap_or_else(|e| e.into_inner()).clone()
    }

    fn keep(&self, line: Value) {
        *self.latest.lock().unwrap_or_else(|e| e.into_inner()) = Some(line);
    }
}

/// One census line, without its profile: the allocator's count of its heap, RssAnon and the thread count.
fn line(release: Option<&str>) -> Value {
    let mem = read_process_memory();
    let now = fleetd_infra::time::UtcTimestamp::now();
    json!({
        "at": now.map(|t| t.format_utc_seconds()),
        "ts": now.map(|t| t.as_unix_f64()),
        "pid": std::process::id(),
        "release": release,
        "rss_anon_bytes": mem.rss_anon_bytes,
        "vm_hwm_bytes": mem.vm_hwm_bytes,
        "threads": mem.threads,
        "malloc": mallinfo(),
    })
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
pub fn pass(front: &HeapCensus, release: Option<&str>, path: &Path, max_bytes: u64) -> Value {
    let started = Instant::now();
    fleetd_infra::heap::sweep();
    let mut line = line(release);
    // Only in a process whose allocator was started to profile.
    if let Some(profile) = path.parent().and_then(|p| fleetd_infra::alloc::dump_heap_profile(&p.join("heap-profiles"))) {
        let sites = profile.and_then(|p| {
            let sites = heapsites::Names::own().and_then(|names| heapsites::read(&p, names));
            Ok((sites.map_err(|e| e.to_string())?, p))
        });
        line["heap_profile"] = match sites {
            Ok((sites, at)) => by_site(&sites, &at),
            Err(e) => json!({"error": e}),
        };
        if let (Some(named), Some(malloc)) = (line["heap_profile"]["named_bytes"].as_u64(), mallinfo()) {
            line["parts"] = json!(Parts::of(named, &malloc));
        }
    }
    line["cost_ms"] = json!((started.elapsed().as_secs_f64() * 1e4).round() / 10.0);
    if let Err(e) = append(path, max_bytes, &line) {
        line["write_error"] = json!(format!("{}: {e}", path.display()));
    }
    front.keep(line.clone());
    line
}

/// The profile's reading: what each crate holds, and the biggest call sites one by one. `unnamed_bytes` is what no fleet
/// function was on the stack for.
fn by_site(sites: &[heapsites::Site], profile: &Path) -> Value {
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
/// stride, file or bound applies from the next pass. The stride counts from the last line; the first line is due at
/// once; 0 writes none until a stride is set again.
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

    #[test]
    fn a_census_line_carries_the_allocators_count_and_rotates_past_its_bound() {
        let census = HeapCensus::new();
        let dir = std::env::temp_dir().join(format!("heap-census-{}-{:?}", std::process::id(), Instant::now()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("census.jsonl");
        let first = pass(&census, Some("r1"), &path, 1 << 20);
        assert!(["arena", "in_use", "free"].iter().all(|f| first["malloc"][f].as_u64().is_some()), "{first}");
        assert_eq!(census.latest().unwrap(), first);
        // A bound below the file's size moves the line so far to .1.
        pass(&census, None, &path, 1);
        for file in ["census.jsonl", "census.jsonl.1"] {
            assert_eq!(std::fs::read_to_string(dir.join(file)).unwrap().lines().count(), 1, "{file}");
        }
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
        set(json!({"fleetd.heap_census_s": 3600}));
        let mut schedule = Schedule::new(&global, Settings::defaults());
        let t0 = Instant::now();
        let first = schedule.due(t0).expect("the first line is due at once");
        assert_eq!(first.heap_census, Duration::from_secs(3600));
        assert!(schedule.due(t0 + Duration::from_secs(2)).is_none(), "3600 s have not passed");
        set(json!({"fleetd.heap_census_s": 5}));
        let next = schedule.due(t0 + Duration::from_secs(6)).expect("the new 5 s stride applies to the next pass");
        assert_eq!(next.heap_census, Duration::from_secs(5));
        assert!(schedule.due(t0 + Duration::from_secs(8)).is_none(), "5 s from the last line have not passed");
        set(json!({"fleetd.heap_census_s": 0}));
        assert!(schedule.due(t0 + Duration::from_secs(60)).is_none(), "0 writes none");
        set(json!({"fleetd.heap_census_s": 30}));
        assert!(schedule.due(t0 + Duration::from_secs(62)).is_some(), "a stride set again writes once it is due");
        let _ = std::fs::remove_dir_all(&global);
    }

}

#[cfg(test)]
mod hardening_tests {
    use super::*;
    use std::os::unix::fs::symlink;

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
