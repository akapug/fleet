
use super::look::{text, Roots};
use super::{fmt_g, p99, FabSettings, LayerState, StackItem, P99_MIN_SAMPLES};
use crate::settings::value;
use serde_json::{Map, Value};
use std::collections::{BTreeMap, VecDeque};
use std::path::{Path, PathBuf};
use std::sync::Arc;

pub type HookCalls = Arc<dyn Fn() -> (f64, Vec<(f64, f64)>) + Send + Sync>;

/// Every bar and reader setting of the stack's layers, read at each look.
#[derive(Clone, Debug)]
pub struct Bars {
    pub load_per_core: f64,
    pub psi_cpu_pct: f64,
    pub psi_memory_pct: f64,
    pub mem_available_min_pct: f64,
    pub disk_free_min_pct: f64,
    pub disk_runway_min_h: f64,
    pub inodes_free_min_pct: f64,
    pub hook_p99_ms: f64,
    pub disk_paths: Vec<String>,
    pub hook_start_grace_s: f64,
    pub hook_min_calls: usize,
    /// The hook p99 sensor's second method's window in seconds, beside the ring's last calls by count.
    pub hook_recent_s: f64,
    pub call_walk: bool,
    pub pass_stale_multiple: f64,
    pub page_p50_ms: f64,
    pub page_p95_ms: f64,
    pub page_min_draws: usize,
    pub fab: FabSettings,
    pub live_max_behind_min: f64,
    pub routes_max_old: u64,
    /// The bars and readers of the layers above the hub the layers look reads (layers.rs).
    pub layers: super::layers::LayerSettings,
}

/// Seconds after hook-host start kept out of steady hook p99 and resident read rate.
pub const HOOK_START_GRACE_S: f64 = 420.0;
/// Memory PSI percentage bar above which the hub item breaks.
const PSI_MEMORY_PCT: f64 = 20.0;
/// Minimum hours of disk fill runway before flagging broken.
const DISK_RUNWAY_MIN_H: f64 = 48.0;
/// Console page draw p50 latency bar in milliseconds.
const PAGE_P50_MS: f64 = 100.0;
/// Console page draw p95 latency bar in milliseconds.
const PAGE_P95_MS: f64 = 250.0;
/// Max age in seconds before a fab capacity snapshot reads stale.
const FAB_MAX_AGE_S: f64 = 300.0;
/// Minimum percentage of fab nodes up before flagging broken.
const FAB_MIN_UP_PCT: f64 = 75.0;
/// Maximum disk fill percentage on a fab node before flagging broken.
const FAB_DISK_FILL_MAX_PCT: f64 = 95.0;
/// Maximum infrastructure failure percentage on fab jobs before flagging broken.
const FAB_INFRA_FAIL_MAX_PCT: f64 = 10.0;
/// Maximum minutes the live release may lag behind main before flagging broken.
const LIVE_MAX_BEHIND_MIN: f64 = 240.0;
/// Window in seconds for the hook p99 sensor's second method.
const HOOK_RECENT_S: f64 = 300.0;
/// Minimum free inode percentage before the hub layer reads broken.
const INODES_FREE_MIN_PCT: f64 = 10.0;
/// Minimum hook calls before the hook p99 sensor is a reading.
const HOOK_MIN_CALLS: usize = 100;

impl Bars {
    pub fn read(values: &Map<String, Value>) -> Result<Bars, String> {
        let num = |key: &str| value(values, key).map(|v| v.as_f64().unwrap_or_default());
        Ok(Bars {
            load_per_core: {
                const HUB_LOAD_PER_CORE: f64 = 1.5;
                HUB_LOAD_PER_CORE
            },
            psi_cpu_pct: {
                const PSI_CPU_PCT: f64 = 40.0;
                PSI_CPU_PCT
            },
            psi_memory_pct: PSI_MEMORY_PCT,
            mem_available_min_pct: {
                const MEM_AVAILABLE_MIN_PCT: f64 = 10.0;
                MEM_AVAILABLE_MIN_PCT
            },
            disk_free_min_pct: num("stack.hub.disk_free_min_pct")?,
            disk_runway_min_h: DISK_RUNWAY_MIN_H,
            inodes_free_min_pct: INODES_FREE_MIN_PCT,
            hook_p99_ms: super::hook_bar::HOOK_P99_MS,
            disk_paths: value(values, "stack.hub.disk_paths")?
                .as_array()
                .map(|a| a.iter().filter_map(Value::as_str).map(str::to_owned).collect())
                .unwrap_or_default(),
            hook_start_grace_s: HOOK_START_GRACE_S,
            hook_min_calls: HOOK_MIN_CALLS,
            hook_recent_s: HOOK_RECENT_S,
            call_walk: true,
            pass_stale_multiple: PASS_STALE_MULTIPLE,
            page_p50_ms: PAGE_P50_MS,
            page_p95_ms: PAGE_P95_MS,
            page_min_draws: num("stack.hub.page_min_draws")? as usize,
            fab: FabSettings {
                queue_wait_max_min: 10.0,
                max_age_s: FAB_MAX_AGE_S,
                min_up_pct: FAB_MIN_UP_PCT,
                disk_fill_max_pct: FAB_DISK_FILL_MAX_PCT,
                infra_fail_max_pct: FAB_INFRA_FAIL_MAX_PCT,
            },
            live_max_behind_min: LIVE_MAX_BEHIND_MIN,
            routes_max_old: num("stack.routes.max_old")? as u64,
            layers: super::layers::LayerSettings::read(values)?,
        })
    }
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct HubReading {
    /// How long each watched disk lasts at the rate it fills (runway.rs), None where no front read it.
    pub disk_runways: Option<Result<Vec<super::runway::Runway>, String>>,
    /// The dead-trigger guard's verdicts, when a caller read them (a test injects a fixture); None reads none.
    pub dead_triggers: Option<Result<Vec<crate::dead_trigger::TriggerVerdict>, String>>,
    /// Whether door notes still reach seats, when a front bound the reader; None reads none.
    pub door_notes: Option<DoorNotes>,
    /// Guard facts whose answer passed its byte cap since the hook host started; None where no reader is bound.
    pub guard_facts_over: Option<Vec<GuardFactOver>>,
    pub cores: Option<usize>,
    pub load5: Option<f64>,
    pub load_per_core: Option<f64>,
    pub psi_cpu: Option<f64>,
    /// While a CPU bar is broken, the processes that used the most CPU, or why they did not read (births.rs `busiest`);
    /// None on a quiet look, and until the first read after the breach lands.
    pub busiest: Option<Result<String, String>>,
    pub psi_memory: Option<f64>,
    pub mem_available_pct: Option<f64>,
    /// The fullest filesystem of `stack.hub.disk_paths` by free blocks, and by free inodes, with the path it read.
    pub disk_free_pct: Option<(f64, String)>,
    pub inodes_free_pct: Option<(f64, String)>,
    /// True when `statvfs` succeeded on a dynamic-inode filesystem (`f_files == 0`, e.g. Btrfs) and no watched path
    /// reported a fixed inode table (`inodes_free_pct` is `None`).
    pub inodes_dynamic: bool,
    /// Calls past the 420 s start grace (`HOOK_START_GRACE_S`) of the hook host's start, and their p99 at 100 calls
    /// or more; the warm-up's calls and p99 beside them, kept out of the bar.
    pub hook_calls: usize,
    pub hook_p99_ms: Option<f64>,
    pub hook_start_calls: usize,
    pub hook_start_p99_ms: Option<f64>,
    pub hook_recent_calls: usize,
    pub hook_recent_p99_ms: Option<f64>,
    pub why: BTreeMap<&'static str, String>,
}

/// The cores online (`/sys/devices/system/cpu/online`, the list `sysconf(_SC_NPROCESSORS_ONLN)` counts): "0-23" or "0,2-5".
fn cores(sys: &Path) -> Option<usize> {
    let raw = text(&sys.join("devices/system/cpu/online"))?;
    raw.trim().split(',').try_fold(0usize, |n, part| {
        let (a, b) = part.split_once('-').unwrap_or((part, part));
        let (a, b): (usize, usize) = (a.trim().parse().ok()?, b.trim().parse().ok()?);
        let span = b.checked_sub(a)?.checked_add(1)?;
        n.checked_add(span)
    })
}

fn psi(raw: &str) -> Option<f64> {
    raw.lines()
        .filter(|l| l.starts_with("some "))
        .flat_map(str::split_whitespace)
        .find_map(|w| w.strip_prefix("avg60="))?
        .parse()
        .ok()
}

fn meminfo_pct(raw: &str) -> Option<f64> {
    let kb = |key: &str| -> Option<f64> {
        raw.lines()
            .find_map(|l| l.strip_prefix(key)?.strip_prefix(':'))?
            .split_whitespace()
            .next()?
            .parse()
            .ok()
    };
    let (total, avail) = (kb("MemTotal")?, kb("MemAvailable")?);
    (total > 0.0).then(|| 100.0 * avail / total)
}

pub fn sample_hub(roots: &Roots, bars: &Bars, hook: Option<&HookCalls>) -> HubReading {
    sample_hub_with_statvfs(roots, bars, hook, fleetd_infra::fs::statvfs)
}

fn sample_hub_with_statvfs(
    roots: &Roots,
    bars: &Bars,
    hook: Option<&HookCalls>,
    statvfs_fn: impl Fn(&Path) -> std::io::Result<fleetd_infra::fs::Space>,
) -> HubReading {
    let mut r = HubReading { cores: cores(&roots.sys), ..HubReading::default() };
    match text(&roots.proc.join("loadavg")).and_then(|t| t.split_whitespace().nth(1)?.parse::<f64>().ok()) {
        None => {
            r.why.insert("load_per_core", "loadavg unreadable".into());
        }
        Some(load5) => {
            r.load5 = Some(load5);
            match r.cores.filter(|c| *c > 0) {
                Some(c) => r.load_per_core = Some(load5 / c as f64),
                None => {
                    r.why.insert("load_per_core", "the cores online do not read (cpu/online)".into());
                }
            }
        }
    }
    for (kind, key) in [("cpu", "psi_cpu"), ("memory", "psi_memory")] {
        let got = text(&roots.proc.join("pressure").join(kind)).as_deref().and_then(psi);
        if got.is_none() {
            r.why.insert(key, format!("no PSI {kind}: pressure/{kind} does not read a some avg60"));
        }
        *(if kind == "cpu" { &mut r.psi_cpu } else { &mut r.psi_memory }) = got;
    }
    r.mem_available_pct = text(&roots.proc.join("meminfo")).as_deref().and_then(meminfo_pct);
    if r.mem_available_pct.is_none() {
        r.why.insert("mem_available_pct", "meminfo unreadable".into());
    }
    let mut saw_dynamic_inodes = false;
    for path in &bars.disk_paths {
        let at = match path.strip_prefix('~') {
            Some(rest) => match std::env::var_os("HOME") {
                Some(home) => PathBuf::from(home).join(rest.trim_start_matches('/')),
                None => {
                    let msg = format!("statvfs {path}: HOME is not set");
                    r.why.insert("disk_free_pct", msg.clone());
                    r.why.insert("inodes_free_pct", msg);
                    continue;
                }
            },
            None => PathBuf::from(path),
        };
        let space = match statvfs_fn(&at) {
            Ok(s) => s,
            Err(e) => {
                let msg = format!("statvfs {path}: {:?}", e.kind());
                r.why.insert("disk_free_pct", msg.clone());
                r.why.insert("inodes_free_pct", msg);
                continue;
            }
        };
        if space.total > 0 && space.files == 0 {
            saw_dynamic_inodes = true;
        }
        let pct = |free: u64, all: u64| (all > 0).then(|| 100.0 * free as f64 / all as f64);
        for (got, slot) in [
            (pct(space.avail, space.total), &mut r.disk_free_pct),
            (pct(space.files_avail, space.files), &mut r.inodes_free_pct),
        ] {
            if let Some(g) = got.filter(|g| slot.as_ref().is_none_or(|(least, _)| g < least)) {
                *slot = Some((g, path.clone()));
            }
        }
    }
    if r.inodes_free_pct.is_none() && saw_dynamic_inodes {
        r.inodes_dynamic = true;
    }
    let Some(hook) = hook else {
        r.why.insert("hook_p99_ms", "no hook host is bound to the stack look on this front".into());
        return r;
    };
    let (age_now, calls) = hook();
    let grace = bars.hook_start_grace_s;
    let walls: Vec<f64> = calls.iter().filter(|(age, _)| *age >= grace).map(|(_, w)| *w).collect();
    let warm: Vec<f64> = calls.iter().filter(|(age, _)| *age < grace).map(|(_, w)| *w).collect();
    (r.hook_start_calls, r.hook_start_p99_ms) = (warm.len(), p99(&warm));
    r.hook_calls = walls.len();
    // Below 100 calls a nearest-rank p99 IS the worst call: the setting may raise the floor, never lower it.
    let need = bars.hook_min_calls.max(P99_MIN_SAMPLES);
    if walls.len() >= need {
        r.hook_p99_ms = p99(&walls);
    } else {
        r.why.insert("hook_p99_ms", format!("{} hook calls timed since fleetd started (needs {need})", walls.len()));
    }
    let recent: Vec<f64> =
        calls.iter().filter(|(at, _)| *at >= grace && age_now - *at <= bars.hook_recent_s).map(|(_, w)| *w).collect();
    r.hook_recent_calls = recent.len();
    if recent.len() >= need {
        r.hook_recent_p99_ms = p99(&recent);
    }
    r
}

#[cfg(test)]
pub(super) fn sample_calls(manager: &Path) -> Option<BTreeMap<String, u64>> {
    let agents = manager.join("agents.slice");
    if !agents.is_dir() {
        return None;
    }
    let mut usec = BTreeMap::new();
    let mut stack = vec![(agents, 0)];
    while let Some((at, depth)) = stack.pop() {
        let Ok(dir) = std::fs::read_dir(&at) else { continue };
        for entry in dir.flatten() {
            if !entry.file_type().is_ok_and(|t| t.is_dir()) {
                continue;
            }
            let name = entry.file_name().to_string_lossy().into_owned();
            if name.starts_with("fleet-call-") && name.ends_with(".scope") {
                let used = text(&entry.path().join("cpu.stat")).and_then(|t| {
                    t.lines().find_map(|l| l.strip_prefix("usage_usec ")?.trim().parse::<u64>().ok())
                });
                if let Some(n) = used {
                    usec.insert(entry.path().to_string_lossy().into_owned(), n);
                }
            } else if name.ends_with(".slice") && depth < 3 && !super::look::slice_has_no_children(&entry) {
                stack.push((entry.path(), depth + 1));
            }
        }
    }
    Some(usec)
}

/// Whether load5 per core or cpu pressure is at or over its bar.
pub(super) fn cpu_broken(bars: &Bars, r: &HubReading) -> bool {
    r.load_per_core.is_some_and(|x| x >= bars.load_per_core) || r.psi_cpu.is_some_and(|x| x >= bars.psi_cpu_pct)
}

/// What a broken CPU reading says before its process names.
pub(super) const MOST_CPU: &str = "most CPU: ";

type Row<'a> = (Option<f64>, &'a str, &'a str, f64, bool, usize, &'a str);

pub fn hub_items(bars: &Bars, r: &HubReading) -> Vec<StackItem> {
    let rows: [Row; 7] = [
        (r.load_per_core, "load_per_core", "load5 per core", bars.load_per_core, true, 2, ""),
        (r.psi_cpu, "psi_cpu", "cpu pressure avg60", bars.psi_cpu_pct, true, 1, "%"),
        (r.psi_memory, "psi_memory", "memory pressure avg60", bars.psi_memory_pct, true, 1, "%"),
        (r.mem_available_pct, "mem_available_pct", "memory available", bars.mem_available_min_pct, false, 0, "%"),
        (r.disk_free_pct.as_ref().map(|d| d.0), "disk_free_pct", "disk free", bars.disk_free_min_pct, false, 0, "%"),
        (r.inodes_free_pct.as_ref().map(|d| d.0), "inodes_free_pct", "inodes free", bars.inodes_free_min_pct, false, 0, "%"),
        (r.hook_p99_ms, "hook_p99_ms", "hook p99", bars.hook_p99_ms, true, 0, "ms"),
    ];
    let mut items: Vec<StackItem> = rows
        .iter()
        .map(|&(got, key, name, bar, high, places, unit)| {
            let bar_text = format!("{}{}{unit}", if high { "< " } else { ">= " }, fmt_g(bar));
            // One low minimum proves a breach. A healthy minimum (or dynamic inodes) needs every path.
            let broken = got.is_some_and(|x| if high { x >= bar } else { x < bar });
            if let Some(why) = r.why.get(key).filter(|_| !broken) {
                return StackItem::new(name, LayerState::Unmeasured, why.clone(), bar_text);
            }
            match got {
                None if key == "inodes_free_pct" && r.inodes_dynamic => {
                    StackItem::new(name, LayerState::Ok, "dynamic (no fixed inode table)", bar_text)
                }
                None => StackItem::new(name, LayerState::Unmeasured, "unread", bar_text),
                Some(x) => {
                    let state = if broken { LayerState::Broken } else { LayerState::Ok };
                    let mut reading = format!("{x:.places$}{unit}");
                    // A broken CPU bar names the processes that eat the CPU.
                    if broken && super::births::EFFECTS.contains(&name) {
                        match &r.busiest {
                            Some(Ok(names)) => reading.push_str(&format!(", {MOST_CPU}{names}")),
                            Some(Err(why)) => reading.push_str(&format!(", {MOST_CPU}UNKNOWN ({why})")),
                            None => {}
                        }
                    }
                    StackItem::new(name, state, reading, bar_text)
                }
            }
        })
        .collect();
    let hook = items.last_mut().expect("the hook p99 row");
    if r.hook_start_calls > 0 {
        hook.reading.push_str(&format!(
            " (start warm-up kept out: {} calls in the first {}s, p99 {:.0}ms)",
            r.hook_start_calls,
            fmt_g(bars.hook_start_grace_s),
            r.hook_start_p99_ms.unwrap_or_default()
        ));
    }
    // A percentile with no count beside it cannot be read: the reading names the calls it was taken over.
    if r.hook_p99_ms.is_some() && r.hook_calls > 0 {
        hook.reading.push_str(&format!(" over {} calls", r.hook_calls));
    }
    if let Some(item) = dead_triggers(r) {
        items.push(item);
    }
    items.extend(r.door_notes.as_ref().map(door_notes_item));
    items.extend(guard_facts_over(r));
    items.extend(super::runway::item(&r.disk_runways, bars.disk_runway_min_h));
    items
}

/// Whether the rule bound to an act still reaches the seat that does it (fleetd-hooks `door_index::health`).
#[derive(Clone, Debug, Default, PartialEq)]
pub struct DoorNotes {
    /// How long ago the index was last made equal to the store; with `round_read` false, how long that has been waited for.
    pub index_age_s: f64,
    pub round_read: bool,
    /// Scope indexes the last round could not write, and store files it could not read.
    pub scopes_failed: usize,
    pub files_unread: usize,
    /// The folder a hook call reads holds an index.
    pub folder_found: bool,
    /// How long ago a line was last said; None when none is on record.
    pub line_age_s: Option<f64>,
    /// `door.index_stale_s` and `door.silent_s`.
    pub stale_s: f64,
    pub silent_s: f64,
}

/// The front's door-note reader, called once per hub look.
pub type DoorNotesRead = Arc<dyn Fn() -> DoorNotes + Send + Sync>;

/// Hub item `door notes`: Broken when the index is older than its store, stands where no call reads it, or no line was said
/// for `door.silent_s`. A fleet that did no bound act that long reads red too, and the row says what it counts.
fn door_notes_item(d: &DoorNotes) -> StackItem {
    let ago = fleetd_infra::time::ago_words;
    let bar = format!("index at most {} behind its store, a line in the last {}", ago(d.stale_s), ago(d.silent_s));
    if !d.round_read && d.index_age_s <= d.stale_s {
        return StackItem::new("door notes", LayerState::Unmeasured, "the store is not indexed yet since this start", bar);
    }
    let mut red = Vec::new();
    if !d.round_read {
        red.push(format!("the store is not indexed since this start, {} ago", ago(d.index_age_s)));
    } else if d.index_age_s > d.stale_s {
        red.push(format!("index last made from its store {} ago", ago(d.index_age_s)));
    }
    if d.scopes_failed > 0 {
        red.push(format!("{} scope index(es) not written", d.scopes_failed));
    }
    if d.files_unread > 0 {
        red.push(format!("{} store file(s) not read", d.files_unread));
    }
    if !d.folder_found {
        red.push("no index in the folder a hook call reads".to_owned());
    }
    match d.line_age_s {
        None => red.push("no line on record".to_owned()),
        Some(age) if age > d.silent_s => red.push(format!("last line {} ago", ago(age))),
        Some(age) if red.is_empty() => {
            let text = format!("index {} old, last line {} ago", ago(d.index_age_s), ago(age));
            return StackItem::new("door notes", LayerState::Ok, text, bar);
        }
        Some(_) => {}
    }
    StackItem::new("door notes", LayerState::Broken, red.join("; "), bar)
}

/// One guard fact whose answer passed its byte cap: the rule that asked got none, so its guard judged nothing.
#[derive(Clone, Debug, PartialEq)]
pub struct GuardFactOver {
    pub fact: String,
    pub times: u64,
    pub last_bytes: usize,
    pub cap: usize,
    pub last_at: f64,
    /// Whose guard it is, where a seat's record claims it; None: the stack's lead hears of it.
    pub keeper: Option<String>,
}

/// Amber, not broken: work goes on, a guard is blind, and a broken hub would hold every spawn. It counts from the
/// hook host's start, so the release that cures the fact clears it.
fn guard_facts_over(r: &HubReading) -> Option<StackItem> {
    let over = r.guard_facts_over.as_ref()?;
    let (name, bar) = ("guard facts over their cap", "every guard's fact answers within its byte cap");
    if over.is_empty() {
        return Some(StackItem::new(name, LayerState::Ok, "none since the hook host started", bar));
    }
    let said: Vec<String> = over.iter().map(over_said).collect();
    Some(StackItem::new(name, LayerState::Amber, join_few(&said), bar))
}

/// The item's words for one fact, which its keeper's page says too.
pub(super) fn over_said(o: &GuardFactOver) -> String {
    let at = fleetd_infra::time::UtcTimestamp::from_unix_parts(o.last_at.floor() as i64, 0)
        .map_or_else(|| "at an unread time".to_owned(), |t| t.format_utc_seconds());
    format!("{} judged nothing {} time(s), last {} of {} bytes {at}", o.fact, o.times, o.last_bytes, o.cap)
}

/// The dead-trigger guard's item: OK when every enabled trigger's target is live (or ignored via
/// `hub.dead_trigger_ignore`), Broken naming trigger -> target for each dead one, Unmeasured when the unit listing or
/// show batch did not read, and None when no dead-trigger reader is bound (such as pure/test looks).
fn dead_triggers(r: &HubReading) -> Option<StackItem> {
    let verdicts = match &r.dead_triggers {
        Some(Ok(v)) => v,
        Some(Err(why)) => return Some(StackItem::new("dead triggers", LayerState::Unmeasured, why.clone(), "every enabled trigger's target is live")),
        None => return None,
    };
    let reds = crate::dead_trigger::red_lines(verdicts);
    let bar = "every enabled trigger's target is live";
    if reds.is_empty() {
        let ignored = verdicts.iter().filter(|v| v.state == "ignored").count();
        let reading = if ignored == 0 {
            format!("{} enabled trigger(s), all live", verdicts.len())
        } else {
            format!("{} enabled trigger(s), {} live, {} ignored", verdicts.len(), verdicts.len() - ignored, ignored)
        };
        return Some(StackItem::new("dead triggers", LayerState::Ok, reading, bar));
    }
    Some(StackItem::new("dead triggers", LayerState::Broken, reds.join("; "), bar))
}


/// Each job's CPU seconds, calls and first call's CPU seconds so far: (job, (cpu_s, calls, first_s)), as `fleet q clock`
/// names the jobs.
pub type Totals = BTreeMap<String, (f64, u64, f64)>;

#[derive(Clone, Debug, Default, PartialEq)]
pub struct CostWindow {
    pub elapsed_s: f64,
    pub cpu_s: f64,
    pub share_pct: f64,
    /// Jobs that ran inside the window: (cpu_s, calls) spent in it.
    pub jobs: BTreeMap<String, (f64, u64)>,
    /// Jobs whose first call since this process started falls inside the window: that call's CPU seconds. A restart
    /// empties every in-memory cache, so a job's first call pays to fill them.
    pub cold: BTreeMap<String, f64>,
    /// Seconds since this process started when the window was read (the first mark is the earliest evidence of the
    /// process's clock): `stack.hub.front_start_grace_s` judges the whole window against it.
    pub since_start_s: f64,
}

/// What the hub look reads the clock's cost through: `(now, window_s)` to the window, None before a mark exists.
pub type CostRead = Arc<dyn Fn(f64, f64) -> Option<CostWindow> + Send + Sync>;

const MARKS_MAX: usize = 1500;

/// The marks a cost window is read between: (at, the clock's whole job CPU, each job's totals), one a minute at most.
#[derive(Default)]
pub struct CostMarks {
    marks: VecDeque<(f64, f64, Totals)>,
    /// The first mark ever: the earliest evidence of this process's clock, the start the grace counts from.
    started_at: Option<f64>,
}

impl CostMarks {
    /// Keep a mark at `at` unless one is under a minute old.
    pub fn mark(&mut self, at: f64, totals: &Totals) {
        if self.marks.back().is_none_or(|m| at - m.0 >= 60.0) {
            self.started_at.get_or_insert(at);
            let cpu = totals.values().map(|(c, _, _)| c).sum();
            self.marks.push_back((at, cpu, totals.clone()));
            while self.marks.len() > MARKS_MAX {
                self.marks.pop_front();
            }
        }
    }

    /// The cost from the newest mark at least `window_s` old (else the oldest held) to `now`'s totals.
    pub fn window(&self, window_s: f64, now: f64, totals: &Totals) -> Option<CostWindow> {
        let base = self.marks.iter().rev().find(|m| now - m.0 >= window_s).or_else(|| self.marks.front())?;
        let elapsed_s = now - base.0;
        if elapsed_s <= 0.0 {
            return None;
        }
        let cpu_s = totals.values().map(|(c, _, _)| c).sum::<f64>() - base.1;
        let (mut jobs, mut cold) = (BTreeMap::new(), BTreeMap::new());
        for (job, (cpu, calls, first)) in totals {
            let (was_cpu, was_calls, _) = base.2.get(job).copied().unwrap_or((0.0, 0, 0.0));
            if *calls > was_calls {
                jobs.insert(job.clone(), (cpu - was_cpu, calls - was_calls));
                if was_calls == 0 {
                    cold.insert(job.clone(), *first);
                }
            }
        }
        // An unknown start judges: a window no mark anchors is no evidence of a start to hold out.
        let since_start_s = self.started_at.map_or(f64::INFINITY, |at| now - at);
        Some(CostWindow { elapsed_s, cpu_s, share_pct: 100.0 * cpu_s / elapsed_s, jobs, cold, since_start_s })
    }
}

/// The clock's cost read off its own book (`Bones::job_costs`), marked once a minute at most.
pub fn clock_cost(book: impl Fn() -> Totals + Send + Sync + 'static) -> CostRead {
    let marks = std::sync::Mutex::new(CostMarks::default());
    Arc::new(move |now, window_s| {
        let totals = book();
        let mut marks = crate::clock::hold(&marks);
        let got = marks.window(window_s, now, &totals);
        marks.mark(now, &totals);
        got
    })
}

/// Multiple of a timed pass's own interval after which a missed completion reads stale.
pub const PASS_STALE_MULTIPLE: f64 = 2.0;
/// Seconds after the front starts whose whole bones.cost window is read as the start's cost.
const FRONT_START_GRACE_S: f64 = 600.0;

/// `bones.cost.window_s` (600 s), core CPU share cap (5%) and `bones.cost.tick_ms`, read at each look.
#[derive(Clone, Debug, PartialEq)]
pub struct CostSettings {
    pub window_s: f64,
    pub share_pct: f64,
    /// `stack.hub.front_start_grace_s`: seconds after this process starts whose whole clock cost window is the start's
    /// cost, read on its own and never broken. 0 judges every window, the start's included.
    pub start_grace_s: f64,
    pub tick_ms: BTreeMap<String, f64>,
    /// Calls a job or an obligation family needs inside the window, its first since start left out, before its cost per call is
    /// judged (default 5).
    pub family_calls: u64,
}

impl CostSettings {
    pub fn read(values: &Map<String, Value>) -> Result<CostSettings, String> {
        let tick_ms = match values.get("bones.cost.tick_ms").and_then(Value::as_object) {
            Some(m) if !m.is_empty() => m.iter().filter_map(|(k, v)| v.as_f64().map(|v| (k.clone(), v))).collect(),
            _ => BTreeMap::from([("*".to_owned(), 250.0)]),
        };
        /// Most % of one core the bones clock thread may spend over the 600 s cost window.
        const COST_SHARE_PCT: f64 = 5.0;
        /// Calls a job or an obligation family needs inside the window before its cost per call is judged.
        const FAMILY_CALLS: u64 = 5;
        Ok(CostSettings { window_s: 600.0, share_pct: COST_SHARE_PCT, start_grace_s: FRONT_START_GRACE_S, tick_ms, family_calls: FAMILY_CALLS })
    }

    /// A job's CPU ms a call: the budget its job id (an obligation's family) names, else its legacy `fleet q clock` alias
    /// ([`legacy_clock_job`]), else `*`.
    pub fn tick_budget(&self, job: &str) -> f64 {
        let star = self.tick_ms.get("*").copied().unwrap_or(250.0);
        self.tick_ms
            .get(job)
            .or_else(|| legacy_clock_job(job).and_then(|named| self.tick_ms.get(&named)))
            .or_else(|| obligation_family(job).and_then(|_| self.tick_ms.get("obligations")))
            .copied()
            .unwrap_or(star)
    }
}

/// The legacy `fleet q clock` alias for a registered job `id`: a tick,
/// file tail or deferred source `timer:kernel:<tick|tail|deferred>:<name>` was `source:<name>`, a subscription
/// `timer:kernel:sub:<name>` was `sub:<name>`; anything else has no legacy alias. So a `bones.cost.tick_ms` entry using
/// the older alias still budgets the job it named (docs/duty5-bones.md, "bones.cost.tick_ms job names").
pub fn legacy_clock_job(id: &str) -> Option<String> {
    let (kind, name) = id.strip_prefix("timer:kernel:")?.split_once(':')?;
    match kind {
        "tick" | "tail" | "deferred" => Some(format!("source:{name}")),
        "sub" => Some(format!("sub:{name}")),
        _ => None,
    }
}

/// The family an obligation's job is counted in: `obligation:relaunch/<seat>@<pid>` is `obligation:relaunch`.
fn obligation_family(job: &str) -> Option<&str> {
    job.starts_with("obligation:").then(|| job.split_once('/').map_or(job, |(family, _)| family))
}

pub fn clock_items(got: Option<&CostWindow>, settings: &CostSettings) -> Vec<StackItem> {
    let Some(got) = got.filter(|g| g.elapsed_s >= 60.0) else { return Vec::new() };
    let mut named: BTreeMap<&str, (f64, u64)> = BTreeMap::new();
    // A job's first call since start, in the window, is no part of its rate (`CostWindow::cold`): what is left is judged,
    // and a job with nothing left reads none. Not for obligations: each id is a job of its own whose one call is its first,
    // judged by family instead (default 5 calls).
    let mut cold: BTreeMap<&str, f64> = BTreeMap::new();
    for (job, (cpu, calls)) in &got.jobs {
        let family = obligation_family(job);
        let sum = named.entry(family.unwrap_or(job)).or_default();
        *sum = (sum.0 + cpu, sum.1 + calls);
        if let (None, Some(first)) = (family, got.cold.get(job)) {
            cold.insert(job, *first);
        }
    }
    let mut jobs: Vec<(&str, (f64, u64))> = named.into_iter().collect();
    jobs.sort_by(|a, b| b.1 .0.total_cmp(&a.1 .0).then_with(|| a.0.cmp(b.0)));
    let top = jobs.iter().take(3).map(|(job, (cpu, _))| format!("{job} {cpu:.1}s")).collect::<Vec<_>>().join(", ");
    let start_window = settings.start_grace_s > 0.0 && got.since_start_s < settings.start_grace_s;
    let cold_s: f64 = cold.values().sum();
    let steady_pct = 100.0 * (got.cpu_s - cold_s).max(0.0) / got.elapsed_s;
    let mut share = StackItem::new(
        "bones clock cpu",
        if start_window { LayerState::Ok } else if steady_pct >= settings.share_pct { LayerState::Broken } else { LayerState::Ok },
        format!(
            "{:.1}% of a core over {} ({:.1} CPU-s{}; top: {})",
            got.share_pct,
            fleetd_infra::time::pk_span(got.elapsed_s),
            got.cpu_s,
            if cold_s > 0.0 { format!(", {:.1} of it the first calls since start", cold_s) } else { String::new() },
            if top.is_empty() { "no job ran" } else { &top }
        ),
        format!("< {}% of a core", fmt_g(settings.share_pct)),
    );
    if start_window {
        share.reading.push_str(&format!("; inside the {} start window, read as the start's cost", fmt_g(settings.start_grace_s)));
    } else if cold_s > 0.0 {
        share.reading.push_str(&format!("; {steady_pct:.1}% of a core past the first calls since start"));
    }
    // (job, ms per call, calls judged, bar, ms over bar, the first call left out)
    type Judged<'a> = (&'a str, f64, u64, f64, f64, Option<f64>);
    let mut worst: Option<Judged> = None;
    for (job, (mut cpu, mut calls)) in jobs {
        // A few acts are no rate, and a cache that is refilled on the second call is as cold as one refilled on the first: a
        // job or an obligation family is judged once it has acted often enough. The share above counts every call.
        let first = cold.get(job).copied();
        if let Some(first) = first {
            (cpu, calls) = (cpu - first, calls - 1);
        }
        if calls < settings.family_calls {
            continue;
        }
        let bar = settings.tick_budget(job);
        let ms = 1000.0 * cpu / calls as f64;
        let over = if bar != 0.0 { ms / bar } else { f64::INFINITY };
        if worst.is_none_or(|w| over > w.4) {
            worst = Some((job, ms, calls, bar, over, first));
        }
    }
    let Some((job, ms, calls, bar, over, first)) = worst else { return vec![share] };
    let after = first.map_or_else(String::new, |f| format!(" after its first since start ({:.0}ms)", 1000.0 * f));
    vec![
        share,
        StackItem::new(
            "bones clock job",
            if start_window { LayerState::Ok } else if over > 1.0 { LayerState::Broken } else { LayerState::Ok },
            format!("{job} {ms:.0}ms per call over {calls} calls{after}"),
            format!("< {}ms per call ({job})", fmt_g(bar)),
        ),
    ]
}

// -- Fleet service slice class, timed passes, phone door, console pages ----------------------------------------------

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ServiceSliceReading {
    pub slice: String,
    pub cpu_idle: Option<u64>,
    pub cpu_weight: Option<u64>,
    pub why: Option<String>,
}

/// Hub item `fleet service slice class`: `Ok` when `cpu.idle == 0` and `cpu.weight == want_weight`,
/// `Broken` when off-class, fail-closed `Unmeasured` when cgroup files are unreadable.
pub fn service_slice_item(want_weight: u64, r: &ServiceSliceReading) -> StackItem {
    let bar = format!("cpu.idle 0, cpu.weight {want_weight}");
    let slice = if r.slice.is_empty() { "fleet.slice" } else { &r.slice };
    let idle_off = r.cpu_idle.is_some_and(|v| v != 0);
    let weight_off = r.cpu_weight.is_some_and(|v| v != want_weight);
    if idle_off || weight_off {
        let show = |v: Option<u64>| v.map_or_else(|| "unread".into(), |n| n.to_string());
        return StackItem::new(
            "fleet service slice class",
            LayerState::Broken,
            format!(
                "{slice} cpu.idle {} cpu.weight {} (wants cpu.idle 0, cpu.weight {want_weight})",
                show(r.cpu_idle),
                show(r.cpu_weight)
            ),
            bar,
        );
    }
    if r.cpu_idle == Some(0) && r.cpu_weight == Some(want_weight) {
        return StackItem::new(
            "fleet service slice class",
            LayerState::Ok,
            format!("{slice} cpu.idle 0 cpu.weight {want_weight}"),
            bar,
        );
    }
    StackItem::new(
        "fleet service slice class",
        LayerState::Unmeasured,
        r.why.clone().unwrap_or_else(|| format!("{slice} cgroup files unreadable")),
        bar,
    )
}

#[derive(Clone, Debug, PartialEq)]
pub struct TimedPass {
    pub id: String,
    pub last_at: Option<f64>,
    pub started_at: Option<f64>,
    /// `Some(why)` when the last run's outcome was `Outcome::Failed(why)`.
    pub failed: Option<String>,
    pub period_s: f64,
}

/// Reader for mounted periodic passes off the bones clock book.
pub type TimedPassesRead = Arc<dyn Fn() -> Vec<TimedPass> + Send + Sync>;

fn join_few(rows: &[String]) -> String {
    let head = rows.iter().take(5).cloned().collect::<Vec<_>>().join("; ");
    if rows.len() > 5 {
        format!("{head} and {} more", rows.len() - 5)
    } else {
        head
    }
}

pub(crate) fn fmt_read_bytes(bytes: u64) -> String {
    const KIB: u64 = 1024;
    const MIB: u64 = KIB * 1024;
    if bytes >= MIB {
        format!("{:.1}MiB", bytes as f64 / MIB as f64)
    } else if bytes >= KIB {
        format!("{}KiB", bytes / KIB)
    } else {
        format!("{bytes}B")
    }
}

/// Hub item `timed passes`: `Ok` when all mounted periodic passes ran within `pass_stale_multiple * period_s`
/// without failing, `Broken` naming stale/failed passes, `Unmeasured` when unbound or in initial startup grace.
pub fn timed_passes_item(bars: &Bars, passes: Option<&[TimedPass]>, at: f64) -> StackItem {
    let mult = bars.pass_stale_multiple;
    let bar = format!("each timed pass within {}x its interval", fmt_g(mult));
    let Some(list) = passes else {
        return StackItem::new("timed passes", LayerState::Unmeasured, "no timed-passes reader is bound on this front", bar);
    };
    if list.is_empty() {
        return StackItem::new("timed passes", LayerState::Unmeasured, "no mounted periodic passes yet", bar);
    }
    let mut bad = Vec::new();
    for p in list {
        let name = p
            .id
            .strip_prefix("timer:pass:")
            .or_else(|| p.id.strip_prefix("timer:kernel:tick:"))
            .or_else(|| p.id.strip_prefix("timer:"))
            .unwrap_or(&p.id);
        if let Some(why) = &p.failed {
            bad.push(format!("{name} failed: {why}"));
            continue;
        }
        let max_age = mult * p.period_s;
        if let Some(last) = p.last_at {
            let age = at - last;
            if age > max_age {
                bad.push(format!(
                    "{name} stale ({} ago, interval {})",
                    fleetd_infra::time::ago_words(age),
                    fleetd_infra::time::ago_words(p.period_s)
                ));
            }
        } else if let Some(started) = p.started_at {
            let age = at - started;
            if age > max_age {
                bad.push(format!(
                    "{name} never completed since start {} ago (interval {})",
                    fleetd_infra::time::ago_words(age),
                    fleetd_infra::time::ago_words(p.period_s)
                ));
            }
        }
    }
    if !bad.is_empty() {
        return StackItem::new("timed passes", LayerState::Broken, join_few(&bad), bar);
    }
    let completed = list.iter().filter(|p| p.last_at.is_some()).count();
    if completed == 0 {
        return StackItem::new(
            "timed passes",
            LayerState::Unmeasured,
            format!("{} periodic pass(es) in initial grace (awaiting first run)", list.len()),
            bar,
        );
    }
    let reading = if completed < list.len() {
        format!(
            "{completed}/{} passes within {}x interval ({} awaiting first run)",
            list.len(),
            fmt_g(mult),
            list.len() - completed
        )
    } else {
        format!("{} pass(es) within {}x interval", list.len(), fmt_g(mult))
    };
    StackItem::new("timed passes", LayerState::Ok, reading, bar)
}

/// Status of the console's optional tailnet ("phone") listener (`console.tailnet_bind`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum PhoneDoorStatus {
    /// `console.tailnet_bind` is empty (or `console.enabled` is false): no tailnet listener configured.
    Off,
    /// Tailnet listener bound and serving.
    Bound { addr: String, peers: usize },
    /// `console.tailnet_bind` was configured (or invalid) and failed or was refused to bind.
    Failed { addr: String, why: String },
}

/// Late-bound reader for the console's tailnet ("phone") listener status.
pub type PhoneDoorRead = Arc<dyn Fn() -> Option<PhoneDoorStatus> + Send + Sync>;

/// Hub item `phone door`: `Ok` when bound or cleanly unconfigured, `Broken` when configured and refused/failed,
/// `Unmeasured` when unbound.
pub fn phone_door_item(status: Option<&PhoneDoorStatus>) -> StackItem {
    let bar = "bound when console.tailnet_bind is set";
    match status {
        None => StackItem::new("phone door", LayerState::Unmeasured, "no phone door status bound on this front", bar),
        Some(PhoneDoorStatus::Off) => {
            StackItem::new("phone door", LayerState::Ok, "off (console.tailnet_bind empty)", bar)
        }
        Some(PhoneDoorStatus::Bound { addr, peers }) => {
            StackItem::new("phone door", LayerState::Ok, format!("bound {addr} ({peers} peer(s))"), bar)
        }
        Some(PhoneDoorStatus::Failed { addr, why }) => {
            let reading = if addr.is_empty() { why.clone() } else { format!("{addr}: {why}") };
            StackItem::new("phone door", LayerState::Broken, reading, bar)
        }
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ConsolePageReads {
    pub bytes: u64,
    pub measured: u64,
    pub unmeasured: u64,
    /// Each measuring thread's summed rchar under its actor label (`name#tid`), per page — the item
    /// merges them console-wide so the largest reader THREADS are named, same-named pool workers apart.
    pub threads: BTreeMap<String, u64>,
}

/// One console page's warm draw timings, budget overruns and read totals (`fleetd-console`
/// `PageMetrics::page_times` + `overweight` + `page_reads`).
#[derive(Clone, Debug, PartialEq)]
pub struct ConsolePageSample {
    pub page: String,
    pub draws: usize,
    pub p50_ms: Option<f64>,
    pub p95_ms: Option<f64>,
    pub second_ms: Option<f64>,
    /// Draws that ran the hold's cold fill inline — kept out of `draws`/`p50_ms`/`p95_ms` as cold draws.
    pub cold_fills: usize,
    /// p95 over the cold-fill draws' walls — what a cold-fill draw waits for.
    pub cold_fill_p95_ms: Option<f64>,
    /// Budget overrun descriptions, e.g. `"bytes 300000 > 262144"`, empty when within budget.
    pub overweight: Vec<String>,
    /// The page's own read bytes since the console started; `None` when no build was measured.
    pub reads: Option<ConsolePageReads>,
}

/// Late-bound reader for console page timings and budget overruns.
pub type ConsolePagesRead = Arc<dyn Fn() -> Option<Vec<ConsolePageSample>> + Send + Sync>;

const PAGE_P95_TWO_OVER_DRAWS: usize = 20;

/// Hub item `console pages`: `Ok` when warm draws meet bar (or `< page_min_draws` warm-up),
/// `Broken` naming slow or overweight pages, `Unmeasured` when unbound.
pub fn console_pages_item(bars: &Bars, pages: Option<&[ConsolePageSample]>) -> StackItem {
    let bar = format!(
        "p50 < {}ms, p95 < {}ms (min {} warm draws; under {} the p95 break wants two over)",
        fmt_g(bars.page_p50_ms),
        fmt_g(bars.page_p95_ms),
        bars.page_min_draws,
        PAGE_P95_TWO_OVER_DRAWS
    );
    let Some(list) = pages else {
        return StackItem::new("console pages", LayerState::Unmeasured, "no console page metrics bound on this front", bar);
    };
    let mut read_rows: Vec<(u64, String)> = list
        .iter()
        .filter_map(|p| {
            // A total since the console started: said with its builds, or it reads as one draw's.
            p.reads
                .as_ref()
                .filter(|r| r.measured > 0 || r.bytes > 0)
                .map(|r| (r.bytes, format!("{} {} in {} builds", p.page, fmt_read_bytes(r.bytes), r.measured)))
        })
        .collect();
    read_rows.sort_by(|a, b| b.0.cmp(&a.0).then_with(|| a.1.cmp(&b.1)));
    let unmeasured: u64 = list.iter().filter_map(|p| p.reads.as_ref()).map(|r| r.unmeasured).sum();
    let mut thread_bytes: BTreeMap<&str, u64> = BTreeMap::new();
    for p in list {
        if let Some(r) = p.reads.as_ref() {
            for (actor, bytes) in &r.threads {
                let slot = thread_bytes.entry(actor.as_str()).or_insert(0);
                *slot = slot.saturating_add(*bytes);
            }
        }
    }
    let mut thread_rows: Vec<(u64, &str)> = thread_bytes.into_iter().map(|(a, b)| (b, a)).collect();
    thread_rows.sort_by(|a, b| b.0.cmp(&a.0).then_with(|| a.1.cmp(b.1)));
    let threads_clause = if thread_rows.is_empty() {
        String::new()
    } else {
        let said: Vec<String> = thread_rows.iter().map(|(bytes, actor)| format!("{actor} {}", fmt_read_bytes(*bytes))).collect();
        format!("; reader threads: {}", join_few(&said))
    };
    let reads_clause = if read_rows.is_empty() {
        if unmeasured > 0 {
            format!("; reads unmeasured ({unmeasured} builds)")
        } else {
            String::new()
        }
    } else {
        let mut clause = format!("; reads since start: {}", join_few(&read_rows.into_iter().map(|(_, s)| s).collect::<Vec<_>>()));
        if unmeasured > 0 {
            clause.push_str(&format!(" ({unmeasured} unmeasured"));
            clause.push(')');
        }
        clause
    };
    let cold_rows: Vec<String> = list
        .iter()
        .filter(|p| p.cold_fills > 0)
        .map(|p| match p.cold_fill_p95_ms {
            Some(p95) => format!("{} {} cold-fill (p95 {:.0}ms)", p.page, p.cold_fills, p95),
            None => format!("{} {} cold-fill", p.page, p.cold_fills),
        })
        .collect();
    let cold_clause = if cold_rows.is_empty() {
        String::new()
    } else {
        format!("; cold-fill draws: {}", join_few(&cold_rows))
    };
    let mut bad = Vec::new();
    let mut judged: Vec<&ConsolePageSample> = Vec::new();
    for p in list {
        if !p.overweight.is_empty() {
            bad.push(format!("{} overweight ({})", p.page, p.overweight.join(", ")));
        }
        if p.draws >= bars.page_min_draws {
            let slow_p50 = p.p50_ms.is_some_and(|v| v >= bars.page_p50_ms);
            let slow_p95 = p.p95_ms.is_some_and(|v| v >= bars.page_p95_ms)
                && (p.draws >= PAGE_P95_TWO_OVER_DRAWS || p.second_ms.is_some_and(|v| v >= bars.page_p95_ms));
            if slow_p50 || slow_p95 {
                bad.push(format!(
                    "{} p50 {:.0}ms p95 {:.0}ms over {} warm draws",
                    p.page,
                    p.p50_ms.unwrap_or_default(),
                    p.p95_ms.unwrap_or_default(),
                    p.draws
                ));
            }
            judged.push(p);
        }
    }
    if !bad.is_empty() {
        return StackItem::new("console pages", LayerState::Broken, format!("{}{reads_clause}{threads_clause}{cold_clause}", join_few(&bad)), bar);
    }
    if let Some(worst) = judged.iter().copied().max_by(|a, b| {
        a.p95_ms
            .unwrap_or(0.0)
            .total_cmp(&b.p95_ms.unwrap_or(0.0))
            .then_with(|| a.p50_ms.unwrap_or(0.0).total_cmp(&b.p50_ms.unwrap_or(0.0)))
            .then_with(|| a.page.cmp(&b.page))
    }) {
        return StackItem::new(
            "console pages",
            LayerState::Ok,
            format!(
                "{} page(s) within bar (slowest {}: p50 {:.0}ms, p95 {:.0}ms over {} warm draws){}{}{}",
                judged.len(),
                worst.page,
                worst.p50_ms.unwrap_or_default(),
                worst.p95_ms.unwrap_or_default(),
                worst.draws,
                reads_clause,
                threads_clause,
                cold_clause
            ),
            bar,
        );
    }
    let max_draws = list.iter().map(|p| p.draws).max().unwrap_or(0);
    let reading = if list.is_empty() {
        format!("warm-up: 0 warm draws (needs {} per page){}{threads_clause}{cold_clause}", bars.page_min_draws, reads_clause)
    } else {
        format!(
            "warm-up: max {max_draws} warm draws across {} page(s) (needs {}){}{threads_clause}{cold_clause}",
            list.len(),
            bars.page_min_draws,
            reads_clause
        )
    };
    StackItem::new("console pages", LayerState::Ok, reading, bar)
}


#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct FstrimStatus {
    pub state: Option<String>,
    pub started: Option<String>,
    pub why: Option<String>,
}

/// Bound fstrim probe taking `stack.hub.discard_probe_timeout_s` (bound only on live resident or tests).
pub type DiscardProbe = Arc<dyn Fn(u64) -> FstrimStatus + Send + Sync>;

pub fn fstrim_status(timeout_s: u64) -> FstrimStatus {
    let mut cmd = std::process::Command::new("systemctl");
    cmd.args(["show", "fstrim.service", "-p", "ActiveState", "-p", "ExecMainStartTimestamp"])
        .env("LC_ALL", "C");
    match fleetd_infra::child::bounded(&mut cmd, None, std::time::Duration::from_secs(timeout_s.max(1))) {
        Ok(b) if b.ok() => {
            let mut state = None;
            let mut started = None;
            for line in b.out_text().lines() {
                if let Some((k, v)) = line.split_once('=') {
                    match k {
                        "ActiveState" => state = Some(v.to_owned()),
                        "ExecMainStartTimestamp" => started = Some(v.to_owned()),
                        _ => {}
                    }
                }
            }
            FstrimStatus { state, started, why: None }
        }
        Ok(b) if !b.finished() => FstrimStatus {
            why: Some(format!("fstrim state unread: timed out after {}s", timeout_s.max(1))),
            ..FstrimStatus::default()
        },
        Ok(b) => {
            let said: String = b.err_text().trim().chars().take(160).collect();
            FstrimStatus {
                why: Some(format!("systemctl exited {}: {said}", b.code().unwrap_or(-1))),
                ..FstrimStatus::default()
            }
        }
        Err(e) => FstrimStatus {
            why: Some(format!("fstrim state unread: {e}")),
            ..FstrimStatus::default()
        },
    }
}

pub fn sample_discards(
    roots: &Roots,
    at: f64,
    probe: Option<&DiscardProbe>,
    timeout_s: u64,
) -> crate::work_passes::checks::DiscardSample {
    use crate::work_passes::checks::{parse_block_stat, parse_psi_io, DiscardSample};
    let mut names = Vec::new();
    let supported = match std::fs::read_dir(roots.sys.join("block")) {
        Ok(rd) => {
            for entry in rd.flatten() {
                let name = entry.file_name().to_string_lossy().into_owned();
                if !name.starts_with('.') {
                    names.push(name);
                }
            }
            names.sort();
            true
        }
        Err(_) => false,
    };
    let mut devices = BTreeMap::new();
    let mut why = BTreeMap::new();
    for name in names {
        let stat_path = roots.sys.join("block").join(&name).join("stat");
        match fleetd_infra::fs::read_no_follow(&stat_path, 4096, false) {
            Ok((bytes, _)) => {
                let text = String::from_utf8_lossy(&bytes);
                if let Some(row) = parse_block_stat(&text) {
                    devices.insert(name, row);
                }
            }
            Err(e) => {
                why.insert(name, e.kind().to_string());
            }
        }
    }
    let psi_io = match super::look::read(&roots.proc.join("pressure/io")) {
        Ok(raw) => match parse_psi_io(&raw) {
            Ok(v) => Some(v),
            Err(e) => {
                why.insert("psi_io".into(), e);
                None
            }
        },
        Err(e) => {
            why.insert("psi_io".into(), e.kind().to_string());
            None
        }
    };
    let fstrim = if !supported {
        FstrimStatus::default()
    } else if let Some(p) = probe {
        p(timeout_s)
    } else {
        FstrimStatus { why: Some("not configured".into()), ..FstrimStatus::default() }
    };
    DiscardSample {
        at,
        supported,
        devices,
        psi_io,
        fstrim_state: fstrim.state,
        fstrim_started: fstrim.started,
        fstrim_why: fstrim.why,
        why,
        storm_since: None,
    }
}

/// Hub item `discard/fstrim activity`: omitted when `stack.hub.discard_guard_enabled` is false (node resident)
/// or on synthetic trees without `/sys/block`; fail-closed `Unmeasured` when enabled and unbound or unreadable.
pub fn discard_guard_item(
    enabled: bool,
    cfg: &crate::work_passes::checks::DiscardConfig,
    sample: Option<&crate::work_passes::checks::DiscardSample>,
    verdict: Option<&crate::work_passes::checks::DiscardVerdict>,
) -> Option<StackItem> {
    if !enabled {
        return None;
    }
    if let Some(v) = verdict {
        let state = match v.state.as_str() {
            "ok" => LayerState::Ok,
            "amber" => LayerState::Amber,
            "broken" => LayerState::Broken,
            _ => LayerState::Unmeasured,
        };
        return Some(StackItem::new(v.item.clone(), state, v.reading.clone(), v.bar.clone()));
    }
    if sample.is_some_and(|s| !s.supported) {
        return None;
    }
    Some(StackItem::new(
        "discard/fstrim activity",
        LayerState::Unmeasured,
        "no discard guard probe bound on this front",
        crate::work_passes::checks::discard_bar(cfg),
    ))
}


pub const SKILLS_BAR: &str = "all skills the selected culture ships present";

const CULTURE_KINDS: [&str; 8] = [
    "rules",
    "skills",
    "roles",
    "seat_guides",
    "store",
    "hooks",
    "templates",
    "settings",
];

/// Selected-culture skills coverage reading.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct SkillsHealth {
    pub culture: String,
    pub expected: Option<usize>,
    pub present: Option<usize>,
    pub missing: Vec<String>,
    pub error: Option<String>,
}

impl SkillsHealth {
    pub fn error(culture: impl Into<String>, err: impl Into<String>) -> Self {
        Self {
            culture: culture.into(),
            expected: None,
            present: None,
            missing: Vec::new(),
            error: Some(err.into()),
        }
    }
}

/// Held skills coverage reading stamped with the look instant (`now`).
#[derive(Clone, Debug, PartialEq)]
pub struct SkillsSnapshot {
    pub at: f64,
    pub reading: SkillsHealth,
}

/// Late-bound reader for selected-culture skills coverage, called once per hub look (never per query).
pub type SkillsRead = Arc<dyn Fn() -> SkillsHealth + Send + Sync>;

fn is_valid_culture_name(name: &str) -> bool {
    !name.is_empty()
        && name.bytes().next().is_some_and(|b| b.is_ascii_lowercase())
        && name.bytes().all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
}

fn is_safe_culture_rel(rel: &str) -> bool {
    !rel.is_empty()
        && !rel.contains('\\')
        && Path::new(rel)
            .components()
            .all(|c| matches!(c, std::path::Component::Normal(_)))
}

fn manifest_faults(dir: &Path, doc: &Map<String, Value>) -> Vec<String> {
    let mut out = Vec::new();
    let dir_name = dir.file_name().and_then(|s| s.to_str()).unwrap_or_default();
    if doc.get("name").and_then(Value::as_str) != Some(dir_name) {
        out.push(format!(
            "manifest name {:?} is not the directory's name {:?}",
            doc.get("name"),
            dir_name
        ));
    }
    if doc.get("version").and_then(Value::as_str).is_none_or(str::is_empty) {
        out.push("manifest version is not a string".into());
    }
    let Some(carries) = doc.get("carries").and_then(Value::as_object) else {
        out.push("manifest carries is not an object".into());
        return out;
    };
    let mut keys: Vec<&String> = carries.keys().collect();
    keys.sort();
    for kind in keys {
        if !CULTURE_KINDS.contains(&kind.as_str()) {
            out.push(format!(
                "manifest carries an unknown kind {:?} (known: {})",
                kind,
                CULTURE_KINDS.join(", ")
            ));
            continue;
        }
        let val = &carries[kind];
        if val.is_null() {
            continue;
        }
        let Some(rel) = val.as_str() else {
            out.push(format!("manifest part {kind} is not a path inside the culture: {val}"));
            continue;
        };
        if !is_safe_culture_rel(rel) {
            out.push(format!("manifest part {kind} is not a path inside the culture: {rel:?}"));
            continue;
        }
        if !dir.join(rel).exists() {
            out.push(format!("manifest part {kind} names {rel}, which is not there"));
        }
    }
    out
}

/// The selected culture's shipped skills, each name with its folder, sorted by name: the
/// culture's directory in its usual order, its manifest checked, then each
/// `<skills part>/<name>/SKILL.md`. Shallow directory read + stat only. One reader for the hub's coverage item and the
/// release follower, which links each one the hub lacks, so what the follower links is what the coverage expects.
pub fn culture_skills(
    culture: &str,
    global_dir: &Path,
    installed_dir: Option<&str>,
    release_root: Option<&Path>,
) -> Result<Vec<(String, PathBuf)>, String> {
    let culture = culture.trim();
    if !is_valid_culture_name(culture) {
        return Err(format!("fleet.culture is not a culture directory name: {culture:?}"));
    }
    let installed = installed_dir
        .map(str::trim)
        .filter(|s| !s.is_empty() && !matches!(*s, "." | "..") && !s.contains(['/', '\\']))
        .unwrap_or("cultures");
    // The order: <release>/culture/<c>, then <global>/<installed>/<c>, then <release>/contrib/cultures/<c>.
    let dir = release_root
        .map(|r| r.join("culture").join(culture))
        .filter(|p| p.is_dir())
        .or_else(|| {
            let p = global_dir.join(installed).join(culture);
            p.is_dir().then_some(p)
        })
        .or_else(|| {
            (culture != "plain")
                .then(|| release_root.map(|r| r.join("contrib/cultures").join(culture)))
                .flatten()
                .filter(|p| p.is_dir())
        });
    let Some(dir) = dir else {
        return Err(format!("culture manifest is missing: {culture}"));
    };
    let manifest_path = dir.join("culture.json");
    let raw = match fleetd_infra::filecache::read_bounded(&manifest_path, 256 << 10) {
        Ok(bytes) => bytes,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            return Err(format!("culture manifest is missing: {}", dir.display()));
        }
        Err(e) => {
            return Err(format!("culture.json does not read: {e}"));
        }
    };
    let doc: Value = match serde_json::from_slice(&raw) {
        Ok(v) => v,
        Err(e) => return Err(format!("culture.json does not read: {e}")),
    };
    let Some(obj) = doc.as_object() else {
        return Err("culture.json is not an object".into());
    };
    let faults = manifest_faults(&dir, obj);
    if !faults.is_empty() {
        return Err(faults.join("; "));
    }
    let mut expected = Vec::new();
    if let Some(rel) = obj
        .get("carries")
        .and_then(Value::as_object)
        .and_then(|c| c.get("skills"))
        .and_then(Value::as_str)
    {
        let base = dir.join(rel);
        let rd = match std::fs::read_dir(&base) {
            Ok(rd) => rd,
            Err(e) => return Err(format!("skills part unreadable: {e}")),
        };
        for entry in rd {
            let entry = match entry {
                Ok(e) => e,
                Err(e) => return Err(format!("skills part entry unreadable: {e}")),
            };
            let name = entry.file_name().to_string_lossy().into_owned();
            if !name.starts_with('.') && base.join(&name).join("SKILL.md").is_file() {
                let path = base.join(&name);
                expected.push((name, path));
            }
        }
        expected.sort();
    }
    Ok(expected)
}

/// Measure selected-culture skills coverage against `skills_hub`:
/// shallow directory read + stat only (never reads `SKILL.md` contents), fail-closed on missing/invalid manifest or hub.
pub fn sample_skills_health(
    culture: &str,
    global_dir: &Path,
    installed_dir: Option<&str>,
    release_root: Option<&Path>,
    skills_hub: Result<Option<PathBuf>, String>,
) -> SkillsHealth {
    let culture = culture.trim();
    let expected: Vec<String> = match culture_skills(culture, global_dir, installed_dir, release_root) {
        Ok(shipped) => shipped.into_iter().map(|(name, _)| name).collect(),
        Err(e) => return SkillsHealth::error(culture, e),
    };
    let hub_dir = match skills_hub {
        Ok(Some(p)) if p.is_dir() => p,
        Ok(_) => return SkillsHealth::error(culture, "skills hub is absent or not configured"),
        Err(e) => return SkillsHealth::error(culture, e),
    };
    let missing: Vec<String> = expected
        .iter()
        .filter(|name| !hub_dir.join(name).join("SKILL.md").is_file())
        .cloned()
        .collect();
    let total = expected.len();
    SkillsHealth {
        culture: culture.to_owned(),
        expected: Some(total),
        present: Some(total - missing.len()),
        missing,
        error: None,
    }
}

pub fn skills_item(look_s: f64, got: Option<&SkillsSnapshot>, now: f64) -> StackItem {
    let Some(got) = got else {
        return StackItem::new(
            "skills",
            LayerState::Unmeasured,
            "no skills coverage reader bound on this front",
            SKILLS_BAR,
        );
    };
    if now - got.at > 4.0 * look_s {
        return StackItem::new(
            "skills",
            LayerState::Unmeasured,
            format!("last read {} ago", fleetd_infra::time::ago_words(now - got.at)),
            SKILLS_BAR,
        );
    }
    let r = &got.reading;
    if let Some(err) = &r.error {
        return StackItem::new(
            "skills",
            LayerState::Unmeasured,
            format!("culture {}: {err}", r.culture),
            SKILLS_BAR,
        );
    }
    let (Some(present), Some(expected)) = (r.present, r.expected) else {
        return StackItem::new(
            "skills",
            LayerState::Unmeasured,
            format!("culture {}: skills counts unread", r.culture),
            SKILLS_BAR,
        );
    };
    let mut text = format!("culture {}: {present}/{expected} skills present", r.culture);
    if !r.missing.is_empty() {
        let shown: Vec<&str> = r.missing.iter().take(8).map(String::as_str).collect();
        text.push_str("; missing: ");
        text.push_str(&shown.join(", "));
        if r.missing.len() > 8 {
            text.push_str(&format!(" and {} more", r.missing.len() - 8));
        }
        StackItem::new("skills", LayerState::Broken, text, SKILLS_BAR)
    } else {
        StackItem::new("skills", LayerState::Ok, text, SKILLS_BAR)
    }
}

#[cfg(test)]
mod hardening_w2_tests {
    use super::*;

    #[test]
    fn the_door_notes_row_is_red_for_each_way_the_path_goes_silent() {
        let good = DoorNotes { index_age_s: 40.0, round_read: true, folder_found: true, line_age_s: Some(3600.0),
            stale_s: 600.0, silent_s: 86_400.0, ..DoorNotes::default() };
        assert_eq!(door_notes_item(&good).state, LayerState::Ok);
        for (bad, says) in [
            (DoorNotes { index_age_s: 601.0, ..good.clone() }, "index last made"),
            (DoorNotes { round_read: false, index_age_s: 601.0, ..good.clone() }, "not indexed since"),
            (DoorNotes { scopes_failed: 1, ..good.clone() }, "not written"),
            (DoorNotes { files_unread: 1, ..good.clone() }, "not read"),
            (DoorNotes { folder_found: false, ..good.clone() }, "a hook call reads"),
            (DoorNotes { line_age_s: None, ..good.clone() }, "no line on record"),
            (DoorNotes { line_age_s: Some(86_401.0), ..good.clone() }, "last line 1d ago"),
        ] {
            let item = door_notes_item(&bad);
            assert!(item.state == LayerState::Broken && item.reading.contains(says), "{says}: {item:?}");
        }
        let waiting = DoorNotes { round_read: false, folder_found: false, line_age_s: None, ..good };
        assert_eq!(door_notes_item(&waiting).state, LayerState::Unmeasured, "a start has not read the store yet");
    }

    #[test]
    fn sample_hub_does_not_panic_on_overflowing_cpu_online_range() {
        let dir = std::env::temp_dir().join(format!("g5-hub-cores-ovf-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let cpu_dir = dir.join("sys/devices/system/cpu");
        std::fs::create_dir_all(&cpu_dir).unwrap();
        std::fs::write(cpu_dir.join("online"), format!("0-{}\n", usize::MAX)).unwrap();
        let roots = Roots { proc: dir.join("proc"), sys: dir.join("sys") };
        let bars = Bars::read(&Map::new()).unwrap();
        let reading = sample_hub(&roots, &bars, None);
        let _ = std::fs::remove_dir_all(&dir);
        assert_eq!(reading.cores, None);
    }

    #[test]
    fn dynamic_inode_filesystem_reads_ok_while_statvfs_error_stays_unmeasured() {
        let dir = std::env::temp_dir().join(format!("g5-hub-dyn-inodes-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let roots = Roots { proc: dir.join("proc"), sys: dir.join("sys") };
        let mut settings = Map::new();
        settings.insert("stack.hub.disk_paths".into(), Value::Array(vec![Value::String("/overflow".into())]));
        let bars = Bars::read(&settings).unwrap();

        let btrfs = sample_hub_with_statvfs(&roots, &bars, None, |_| {
            Ok(fleetd_infra::fs::Space { total: 1000, avail: 600, files: 0, files_avail: 0 })
        });
        let btrfs_items = hub_items(&bars, &btrfs);
        let inodes = btrfs_items.iter().find(|i| i.item == "inodes free").unwrap();
        assert_eq!(inodes.state, LayerState::Ok, "dynamic-inode fs (f_files==0) must read Ok, not Unmeasured: {inodes:?}");
        assert!(inodes.reading.starts_with("dynamic"), "{inodes:?}");

        let fixed_low = sample_hub_with_statvfs(&roots, &bars, None, |_| {
            Ok(fleetd_infra::fs::Space { total: 1000, avail: 600, files: 1000, files_avail: 50 })
        });
        let fixed_items = hub_items(&bars, &fixed_low);
        let fixed_inodes = fixed_items.iter().find(|i| i.item == "inodes free").unwrap();
        assert_eq!(fixed_inodes.state, LayerState::Broken, "{fixed_inodes:?}");
        assert_eq!(fixed_inodes.reading, "5%");

        let err_read = sample_hub_with_statvfs(&roots, &bars, None, |_| {
            Err(std::io::Error::new(std::io::ErrorKind::NotFound, "missing"))
        });
        let err_items = hub_items(&bars, &err_read);
        let err_inodes = err_items.iter().find(|i| i.item == "inodes free").unwrap();
        assert_eq!(err_inodes.state, LayerState::Unmeasured, "{err_inodes:?}");
        assert!(err_inodes.reading.contains("statvfs /overflow"), "{err_inodes:?}");
    }
}
