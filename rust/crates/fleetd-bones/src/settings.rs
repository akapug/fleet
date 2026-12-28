
use fleetd_infra::filecache::FileStamp;
use serde_json::{Map, Value};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;

/// Named default file-count cap for the `/trace` incremental transcript Shape cache (`trace.cache_max_files`).
pub const DEFAULT_TRACE_CACHE_MAX_FILES: usize = 2048;
/// Named default heap-byte cap for the `/trace` incremental transcript Shape cache (`trace.cache_max_bytes`).
pub const DEFAULT_TRACE_CACHE_MAX_BYTES: usize = 67_108_864;


/// `bones.ledger_read_max_bytes`'s bound (Rule 4): the most one ledger input hands its job in one run; the rest comes
/// on the next run (`more`).
pub const LEDGER_READ_MAX_BYTES: u64 = 4 << 20;
/// `bones.inotify_buffer_bytes`: one read of the kernel's inotify queue, shared by the bones clock's watchers and the
/// tasks board's.
pub const INOTIFY_BUFFER_BYTES: usize = 64 << 10;
pub const UNITS_READ_TIMEOUT: Duration = Duration::from_secs(5);
pub const OUTCOMES_FILE: &str = ".state/bones-outcomes.jsonl";
/// `bones.outcomes_lock_wait_s`: how long one outcome-row append waits on another writer of the record (a remedy's
/// effect has happened; its row must land).
pub const OUTCOMES_LOCK_WAIT: Duration = Duration::from_secs(5);
/// `bones.outcomes_lock_poll_s`: the outcome-record lock's retry step.
pub const OUTCOMES_LOCK_POLL: Duration = Duration::from_millis(10);
/// `bones.ring_events`: recent kernel events kept in memory for `fleet q events`.
pub const RING_EVENTS: usize = 2000;
/// `bones.retain_days`: days a closed obligation stays listed before pruning.
pub const RETAIN_DAYS: u64 = 7;
/// `bones.read_timeout_s`: default bounded read timeout in seconds for external queries.
pub const READ_TIMEOUT_S: u64 = 60;

#[derive(Clone, Copy, Debug)]
enum Kind {
    Count { default: u64, min: u64, max: u64 },
    Number { default: f64, min: f64, max: f64 },
    Bool { default: bool },
    Words { default: &'static [&'static str] },
    /// A whole number stored as text in the catalog (e.g. `servicetier.slice_cpu_weight`: `"100"`) or JSON integer.
    TextCount { default: u64, min: u64, max: u64 },
    Text { default: &'static str },
}

struct Spec {
    key: &'static str,
    kind: Kind,
}

const SPECS: &[Spec] = &[
    Spec {
        key: "bones.job_budget_s",
        kind: Kind::Number {
            default: 30.0,
            min: 0.0,
            max: 3600.0,
        },
    },
    Spec {
        key: "clock.offload_slow_s",
        kind: Kind::Number {
            default: 2.0,
            min: 0.0,
            max: 3600.0,
        },
    },
    Spec {
        key: "bones.bnw.live_max_min",
        kind: Kind::Count {
            default: 60,
            min: 1,
            max: 10_080,
        },
    },
    Spec { key: "stack.hub.births_per_s_bar", kind: Kind::Number { default: 150.0, min: 0.0, max: 1_000_000.0 } },
    Spec { key: "stack.hub.births_storm_per_s", kind: Kind::Number { default: 400.0, min: 0.0, max: 1_000_000.0 } },
    Spec { key: "stack.hub.births_slice_s", kind: Kind::Number { default: 1.0, min: 0.0, max: 10.0 } },
    Spec { key: "stack.hub.births_seat_bar_per_s", kind: Kind::Number { default: 100.0, min: 0.0, max: 1_000_000.0 } },
    Spec { key: "stack.hub.births_seat_window_s", kind: Kind::Count { default: 60, min: 0, max: 86_400 } },
    Spec { key: "stack.hub.births_seat_stop", kind: Kind::Bool { default: true } },
    Spec { key: "stack.hub.births_seat_stop_s", kind: Kind::Count { default: 180, min: 0, max: 86_400 } },
    Spec { key: "stack.hub.births_seat_lead_s", kind: Kind::Count { default: 600, min: 0, max: 86_400 } },
    Spec {
        key: "stack.hub.births_seat_spare",
        kind: Kind::Words {
            default: &[
                "*fleetd*", "*fabd*", "*orca*", "*Orca*", "claude*", "codex*", "node", "agy*", "opencode*",
                "devin*", "cursor*", "gemini*", "pi", "systemd*", "sshd*", "tmux*",
            ],
        },
    },
    // Per-parent births bar inside one seat's cgroup: catches a single spawning loop (19-28/s) under the 100/s
    // whole-seat bar without tripping on normal multi-helper seat work (~20/s total, <=6/s per parent).
    Spec { key: "stack.hub.births_parent_bar_per_s", kind: Kind::Number { default: 12.0, min: 0.0, max: 1_000_000.0 } },
    // Short-window arm beside the 60 s long window: catches a 12-08-class 20 s storm (372 git in 20 s = 18.6/s, 558
    // python3 in 20 s = 27.9/s) that finishes under 60 s without tripping on brief 2-5 s bursts (<100).
    Spec { key: "stack.hub.births_parent_short_bar_per_s", kind: Kind::Number { default: 15.0, min: 0.0, max: 1_000_000.0 } },
    Spec {
        key: "heal.enabled",
        kind: Kind::Bool { default: true },
    },
    Spec {
        key: "heal.window_days",
        kind: Kind::Number {
            default: 7.0,
            min: 0.04,
            max: 90.0,
        },
    },
    Spec { key: "heal.drift_bar.window_days", kind: Kind::Number { default: 7.0, min: 0.04, max: 90.0 } },
    Spec { key: "heal.lead_seat", kind: Kind::Text { default: "" } },
    Spec {
        key: "bones.release.flip_actions",
        kind: Kind::Words {
            default: &["flip-intent", "deploy", "rollback"],
        },
    },
    Spec { key: "stack.look_s", kind: Kind::Count { default: 30, min: 5, max: 3600 } },
    Spec { key: "servicetier.slice_cpu_weight", kind: Kind::TextCount { default: 100, min: 1, max: 10_000 } },
    Spec { key: "stack.hub.resident_units", kind: Kind::Words { default: &["fleet-fleetd-*.service"] } },
    Spec { key: "stack.hub.children_cpu_window_s", kind: Kind::Count { default: 1800, min: 60, max: 86_400 } },
    Spec { key: "stack.hub.children_cpu_bars", kind: Kind::Words { default: &["*=600"] } },
    Spec { key: "stack.hub.resident_read_mbps", kind: Kind::Number { default: 2.0, min: 0.0, max: 100_000.0 } },
    Spec { key: "stack.hub.resident_growth_window_s", kind: Kind::Count { default: 3600, min: 300, max: 604_800 } },
    Spec { key: "stack.hub.resident_growth_floor_s", kind: Kind::Count { default: 300, min: 30, max: 86_400 } },
    Spec { key: "stack.hub.resident_growth_mb_h", kind: Kind::Number { default: 200.0, min: 0.0, max: 1_000_000.0 } },
    Spec { key: "stack.hub.resident_growth_warmup_s", kind: Kind::Count { default: 1800, min: 0, max: 86_400 } },
    Spec { key: "stack.hub.accept_sockets", kind: Kind::Words { default: &["fleetd.sock", "fleetd-seat.sock"] } },
    Spec { key: "stack.hub.accept_trend_s", kind: Kind::Count { default: 30, min: 1, max: 3600 } },
    Spec { key: "front.attempt_age_max_s", kind: Kind::Number { default: 1800.0, min: 1.0, max: 86_400.0 } },
    Spec { key: "bones.cost.family_calls", kind: Kind::Count { default: 5, min: 1, max: 1000 } },
    Spec { key: "bones.cost.share_pct", kind: Kind::Number { default: 5.0, min: 0.1, max: 100.0 } },
    // A window wholly inside this grace after the front starts is the start's cost, read on its own and never broken.
    Spec { key: "stack.hub.front_start_grace_s", kind: Kind::Count { default: 600, min: 0, max: 3600 } },
    Spec { key: "stack.hub.load_per_core", kind: Kind::Number { default: 1.5, min: 0.1, max: 100.0 } },
    Spec { key: "stack.hub.psi_cpu_pct", kind: Kind::Number { default: 40.0, min: 0.0, max: 100.0 } },
    Spec { key: "stack.hub.disk_free_min_pct", kind: Kind::Number { default: 8.0, min: 0.0, max: 100.0 } },
    Spec { key: "stack.hub.inodes_free_min_pct", kind: Kind::Number { default: 10.0, min: 0.0, max: 100.0 } },
    Spec { key: "stack.hub.hook_p99_ms", kind: Kind::Number { default: 1000.0, min: 1.0, max: 600_000.0 } },
    Spec { key: "stack.hub.disk_paths", kind: Kind::Words { default: &["/", "~"] } },
    Spec { key: "stack.hub.hook_start_grace_s", kind: Kind::Number { default: 420.0, min: 0.0, max: 3600.0 } },
    Spec { key: "stack.hub.hook_min_calls", kind: Kind::Count { default: 100, min: 100, max: 512 } },
    Spec { key: "hub.dead_trigger_ignore", kind: Kind::Words { default: &[] } },
    Spec { key: "stack.hub.pass_stale_multiple", kind: Kind::Number { default: 2.0, min: 1.0, max: 100.0 } },
    Spec { key: "stack.hub.page_min_draws", kind: Kind::Count { default: 20, min: 1, max: 256 } },
    Spec { key: "stack.hub.discard_guard_enabled", kind: Kind::Bool { default: true } },
    Spec { key: "stack.hook_recent_window_s", kind: Kind::Count { default: 900, min: 60, max: 7200 } },
    Spec { key: "stack.hook_recent_min_calls", kind: Kind::Count { default: 100, min: 100, max: 100_000 } },
    // Desktop-stall receipt hub readings (`timer-wake p99`, `keystroke echo`; stack_pass/stall.rs).
    Spec { key: "bones.goal.stall_receipt_file", kind: Kind::Text { default: "{global}/staging/desktop-stall-1108-full.json" } },
    Spec { key: "stack.land.p50_max_min", kind: Kind::Number { default: 5.0, min: 1.0, max: 10_080.0 } },
    Spec { key: "stack.land.oldest_wait_max_min", kind: Kind::Number { default: 120.0, min: 1.0, max: 10_080.0 } },
    Spec { key: "stack.routes.max_old", kind: Kind::Count { default: 0, min: 0, max: 100_000 } },
    Spec { key: "stack.fab.capacity_argv", kind: Kind::Words { default: &["fab", "capacity", "--json"] } },
    Spec { key: "stack.andon.readings", kind: Kind::Count { default: 20, min: 1, max: 2880 } },
    Spec { key: "stack.andon.lift_s", kind: Kind::Count { default: 60, min: 1, max: 300 } },
    Spec { key: "stack.andon.rooms", kind: Kind::Words { default: &["seats"] } },
    Spec { key: "stack.andon.exempt_seats", kind: Kind::Words { default: &[] } },
    Spec { key: "seats.integrator_seat", kind: Kind::Text { default: "" } },
    Spec { key: "box_weight.pane_slices", kind: Kind::Words { default: &["orca_ptys_*.slice=1"] } },
    Spec { key: "box_weight.pane_memory_high_gb", kind: Kind::Count { default: 32, min: 0, max: 1024 } },
    Spec { key: "box_weight.pane_watch", kind: Kind::Bool { default: true } },
    Spec { key: "box_weight.pane_pass_s", kind: Kind::Count { default: 5, min: 1, max: 60 } },
    Spec { key: "box_weight.tool_scopes", kind: Kind::Words { default: &["fleet-call-*.scope", "fleet-escape-run-*.scope"] } },
    Spec { key: "box_weight.tool_memory_high_mb", kind: Kind::Count { default: 2048, min: 0, max: 1_048_576 } },
    Spec { key: "box_weight.tool_io_weight", kind: Kind::Count { default: 1, min: 0, max: 10_000 } },
    Spec { key: "box_weight.tool_watch", kind: Kind::Bool { default: true } },
    Spec { key: "box_weight.tool_stall_pct", kind: Kind::Count { default: 20, min: 0, max: 100 } },
    Spec { key: "box_weight.tool_stall_s", kind: Kind::Count { default: 300, min: 0, max: 86_400 } },
    Spec { key: "box_weight.tool_stall_stop_s", kind: Kind::Count { default: 900, min: 0, max: 86_400 } },
    Spec { key: "bones.afteronly.page_seat", kind: Kind::Text { default: "" } },
    Spec { key: "incidents.lead_seat", kind: Kind::Text { default: "" } },
    Spec { key: "bones.pressure.enabled", kind: Kind::Bool { default: true } },
    Spec { key: "bones.pressure.memory_sample_s", kind: Kind::Count { default: 10, min: 1, max: 600 } },
    Spec { key: "bones.pressure.memory_top", kind: Kind::Count { default: 5, min: 0, max: 50 } },
    Spec { key: "pressurewatch.cores_sample_s", kind: Kind::Number { default: 5.0, min: 1.0, max: 30.0 } },
    Spec { key: "sensors.enabled", kind: Kind::Bool { default: true } },
    Spec { key: "sensors.stage_s", kind: Kind::Number { default: 3600.0, min: 0.0, max: 604_800.0 } },
    Spec { key: "sensors.lead_seat", kind: Kind::Text { default: "" } },
    Spec { key: "stack.lead_seat", kind: Kind::Text { default: "" } },
    Spec { key: "stack.tokens.owner", kind: Kind::Text { default: "" } },
    Spec { key: "stack.comms.unanswered_max_s", kind: Kind::Number { default: 5400.0, min: 0.0, max: 604_800.0 } },
    Spec { key: "stack.comms.owner", kind: Kind::Text { default: "" } },
    Spec { key: "stack.memory.owner", kind: Kind::Text { default: "" } },
    Spec { key: "stack.esteem.owner", kind: Kind::Text { default: "" } },
    Spec { key: "stack.fab.probe_cwd", kind: Kind::Text { default: "" } },
    Spec { key: "sensors.log_file", kind: Kind::Text { default: "sensor-guidance.jsonl" } },
    Spec { key: "bones.desktop_wake.enabled", kind: Kind::Bool { default: true } },
    Spec { key: "bones.desktop_wake.sample_s", kind: Kind::Number { default: 2.0, min: 0.1, max: 600.0 } },
    Spec { key: "bones.desktop_wake.echo_samples", kind: Kind::Count { default: 100, min: 1, max: 5000 } },
    Spec { key: "bones.desktop_wake.echo_gap_ms", kind: Kind::Number { default: 50.0, min: 1.0, max: 10_000.0 } },
    Spec { key: "bones.desktop_wake.echo_timeout_s", kind: Kind::Number { default: 2.0, min: 0.1, max: 60.0 } },
    Spec { key: "bones.desktop_wake.echo_ready_s", kind: Kind::Number { default: 60.0, min: 1.0, max: 600.0 } },
    Spec { key: "bones.desktop_wake.orca_runtime_file", kind: Kind::Text { default: "~/.config/orca/orca-runtime.json" } },
    Spec { key: "bones.desktop_wake.pane_folder", kind: Kind::Text { default: "" } },
    Spec { key: "bones.latch.outcome_window", kind: Kind::Count { default: 6, min: 0, max: 20 } },
    Spec { key: "bones.latch.page_seat", kind: Kind::Text { default: "" } },
    Spec { key: "bones.latch.relaunch_again_s", kind: Kind::Count { default: 86_400, min: 3600, max: 2_592_000 } },
    Spec { key: "hookless.row_stale_factor", kind: Kind::Count { default: 3, min: 1, max: 100 } },
    // Bounded LRU file-count and heap-byte caps for the `/trace` incremental transcript Shape cache
    // (`trace.rs:TRACE_SHAPE_CACHE`); setting either to 0 turns the cache off and clears it on the next read. Read at
    // start, as every key here.
    Spec {
        key: "trace.cache_max_files",
        kind: Kind::Count {
            default: DEFAULT_TRACE_CACHE_MAX_FILES as u64,
            min: 0,
            max: 4096,
        },
    },
    Spec {
        key: "trace.cache_max_bytes",
        kind: Kind::Count {
            default: DEFAULT_TRACE_CACHE_MAX_BYTES as u64,
            min: 0,
            max: 268_435_456,
        },
    },
];

fn spec(key: &str) -> Result<&'static Spec, String> {
    SPECS.iter().find(|s| s.key == key).ok_or_else(|| format!("setting {key}: no spec"))
}

/// One key of `values` against its spec: its named default when the file does not name it, else the value, else why
/// it is refused. For a reader that reads its keys at each run, not at start (the stack look).
pub(crate) fn value(values: &Map<String, Value>, key: &str) -> Result<Value, String> {
    checked(spec(key)?, values.get(key))
}

/// As `value`, but honor expiry before GC without letting a timed record hide a malformed override.
pub(crate) fn timed_value(values: &Map<String, Value>, key: &str, now: f64) -> Result<Value, String> {
    let spec = spec(key)?;
    checked(spec, values.get(key))?;
    checked(spec, fleetd_infra::settings_until::over(values, key, now))
}

const FILE_VALUES_CACHE_CAP: usize = 8;

struct CachedFileValues {
    path: std::path::PathBuf,
    stamp: FileStamp,
    values: Map<String, Value>,
}

static FILE_VALUES_CACHE: std::sync::OnceLock<std::sync::Mutex<Vec<CachedFileValues>>> =
    std::sync::OnceLock::new();

/// What every reader of fab says where a person chose none.
pub const NO_FAB: &str = "fab is not set up: forge.fab_cli is empty";

/// Whether `values` (a settings.json object) say this box uses no fab: `forge.fab_cli` is there and empty. Unset is fab.
pub fn fab_off(values: &Map<String, Value>) -> bool {
    values.get("forge.fab_cli").and_then(Value::as_str).is_some_and(|name| name.trim().is_empty())
}

fn file_values_cache() -> &'static std::sync::Mutex<Vec<CachedFileValues>> {
    FILE_VALUES_CACHE.get_or_init(|| {
        fleetd_infra::heap::register(|| {
            use fleetd_infra::heap::Reading;
            let r = Reading::new(
                "bones.settings.file_values",
                "fleetd-bones/src/settings.rs:FILE_VALUES_CACHE",
                "stat-keyed settings.json cache for bones file_values",
            )
            .bound(FILE_VALUES_CACHE_CAP);
            let Some(held) = FILE_VALUES_CACHE.get() else {
                return Some(vec![r.entries(0)]);
            };
            Some(vec![r.read(held, |r, c| r.entries(c.len()))])
        });
        std::sync::Mutex::new(Vec::new())
    })
}

pub(crate) fn now_secs() -> f64 {
    if let Some(ns) = fleetd_infra::time::unix_now_ns() {
        return ns as f64 / 1e9;
    }
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs_f64())
        .unwrap_or(0.0)
}

pub(crate) fn file_values(state_root: &Path) -> Map<String, Value> {
    let path = state_root.join("settings.json");
    let pre_stamp = match std::fs::symlink_metadata(&path) {
        Ok(md) if md.file_type().is_file() => Some(FileStamp::from_meta(&md)),
        _ => None,
    };
    if let Some(stamp) = pre_stamp {
        if let Ok(held) = file_values_cache().lock() {
            if let Some(hit) = held.iter().find(|e| e.path == path && e.stamp == stamp) {
                return hit.values.clone();
            }
        }
    }
    let parsed: Option<Map<String, Value>> = match std::fs::read(&path).map(|b| fleetd_infra::json::decode::<Value>(&b)) {
        Ok(Ok(Value::Object(mut map))) => {
            fleetd_infra::settings_keyed::merge_shipped(&mut map, fleetd_infra::settings_read::shipped_fleet_json());
            Some(map)
        }
        _ => None,
    };
    if let Some(map) = parsed {
        if let Some(stamp) = pre_stamp {
            let still_same = std::fs::symlink_metadata(&path)
                .is_ok_and(|md| md.file_type().is_file() && FileStamp::from_meta(&md) == stamp);
            if still_same {
                if let Ok(mut held) = file_values_cache().lock() {
                    fleetd_infra::filecache::hold_newest(&mut held, FILE_VALUES_CACHE_CAP, CachedFileValues {
                        path,
                        stamp,
                        values: map.clone(),
                    }, |a, b| a.path == b.path);
                }
            }
        }
        return map;
    }
    if let Ok(mut held) = file_values_cache().lock() {
        held.retain(|e| e.path != path);
    }
    Map::new()
}

#[derive(Clone, Debug)]
pub struct Live(Arc<LiveCell>);

#[derive(Debug)]
struct LiveCell {
    root: PathBuf,
    held: Mutex<(Option<FileStamp>, Arc<Settings>)>,
}

impl Live {
    pub(crate) fn new(root: &Path, start: &Settings) -> Live {
        Live(Arc::new(LiveCell { root: root.to_path_buf(), held: Mutex::new((None, Arc::new(start.clone()))) }))
    }

    pub fn now(&self) -> Arc<Settings> {
        let stamp = std::fs::symlink_metadata(self.0.root.join("settings.json"))
            .ok()
            .filter(|md| md.file_type().is_file())
            .map(|md| FileStamp::from_meta(&md));
        let mut held = self.0.held.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        if stamp.is_some() && held.0 == stamp {
            return Arc::clone(&held.1);
        }
        match Settings::load(&self.0.root) {
            Ok(read) => held.1 = Arc::new(read),
            Err(why) => eprintln!("bones settings: the last settings that read stay in force: {why}"),
        }
        held.0 = stamp;
        Arc::clone(&held.1)
    }
}

/// The settings the clock runs under, read once at start.
#[derive(Clone, Debug)]
pub struct Settings {
    pub ring_events: usize,
    pub retain: Duration,
    pub job_budget: Duration,
    /// Wall-time threshold past which a bones-clock pass automatically offloads onto a worker thread (`clock.offload_slow_s`).
    pub offload_slow: Duration,
    /// The most worker threads a held clock's start pass runs at once (`bones.start_pass_workers`); 0 is no cap.
    pub start_pass_workers: usize,
    pub bnw_window: Duration,
    pub heal_enabled: bool,
    pub heal_window: Duration,
    pub release_flip_actions: Vec<String>,
    /// Bounded LRU file-count cap for `/trace` incremental transcript Shape cache (`trace.cache_max_files`).
    pub trace_cache_max_files: usize,
    /// Bounded LRU heap-byte cap for `/trace` incremental transcript Shape cache (`trace.cache_max_bytes`).
    pub trace_cache_max_bytes: usize,
    /// The whole file, for the keys other duties' rows name (a timer's schedule setting).
    pub values: Map<String, Value>,
}

impl Settings {
    pub fn defaults() -> Settings {
        Settings::from_values(Map::new()).expect("the named defaults are within their own bounds")
    }

    /// Read `<state root>/settings.json`.
    pub fn load(state_root: &Path) -> Result<Settings, String> {
        Settings::from_values(file_values(state_root))
    }

    pub fn from_values(values: Map<String, Value>) -> Result<Settings, String> {
        let get = |key: &str| {
            checked(
                SPECS
                    .iter()
                    .find(|s| s.key == key)
                    .expect("a key read has a spec"),
                values.get(key),
            )
        };
        let count = |key: &str| get(key).map(|v| v.as_u64().expect("checked as a count"));
        let num = |key: &str| get(key).map(|v| v.as_f64().expect("checked as a number"));
        let secs = |key: &str| num(key).map(crate::clock::safe_duration_secs);
        // Every heal.* key refuses the start here, though `fleet q heal` and the heal mount read them (heal::HealSettings);
        // so does every key read through `Settings::value` (the sensors, the file watch), which panics on an unchecked one.
        for spec in SPECS.iter().filter(|s| s.key.starts_with("heal.") || s.key.starts_with("sensors.") || s.key == "stack.lead_seat" || s.key == "hookless.row_stale_factor") {
            checked(spec, values.get(spec.key))?;
        }
        Ok(Settings {
            ring_events: RING_EVENTS,
            retain: Duration::from_secs(RETAIN_DAYS * 86_400),
            job_budget: secs("bones.job_budget_s")?,
            offload_slow: secs("clock.offload_slow_s")?,
            start_pass_workers: {
                const START_PASS_WORKERS: usize = 1;
                START_PASS_WORKERS
            },
            bnw_window: Duration::from_secs(count("bones.bnw.live_max_min")? * 60),
            heal_enabled: get("heal.enabled")?.as_bool().expect("checked as a bool"),
            heal_window: secs("heal.window_days")?.mul_f64(86_400.0),
            release_flip_actions: get("bones.release.flip_actions")?
                .as_array()
                .expect("checked as words")
                .iter()
                .filter_map(Value::as_str)
                .map(str::to_owned)
                .collect(),
            trace_cache_max_files: count("trace.cache_max_files")? as usize,
            trace_cache_max_bytes: count("trace.cache_max_bytes")? as usize,
            values,
        })
    }

    /// A key another duty's row names, as the file holds it, or None.
    pub fn raw(&self, key: &str) -> Option<&Value> {
        self.values.get(key)
    }

    /// One of this duty's keys as checked at load: the file's value, else its named default. A key with no spec is a bug.
    pub fn value(&self, key: &str) -> Value {
        let spec = SPECS.iter().find(|s| s.key == key).unwrap_or_else(|| panic!("{key} has no spec in settings.rs"));
        checked(spec, self.values.get(key)).unwrap_or_else(|e| panic!("checked at load: {e}"))
    }

    pub fn num(&self, key: &str) -> f64 {
        self.value(key).as_f64().unwrap_or_default()
    }

    pub fn secs(&self, key: &str) -> Duration {
        fleetd_infra::time::safe_duration_secs(self.num(key).max(0.0))
    }

    pub fn flag(&self, key: &str) -> bool {
        self.value(key).as_bool().unwrap_or_default()
    }

    pub fn text(&self, key: &str) -> String {
        self.value(key).as_str().unwrap_or_default().to_owned()
    }

    pub fn words(&self, key: &str) -> Vec<String> {
        self.value(key).as_array().map(|a| a.iter().filter_map(Value::as_str).map(str::to_owned).collect()).unwrap_or_default()
    }
}

/// A Text key's named default, read from the SPEC rather than copied into a caller. A writer that hardcodes its own
/// copy silently disagrees with the reader's default when the spec changes.
pub fn default_text(key: &str) -> Option<String> {
    SPECS.iter().find(|s| s.key == key).and_then(|s| match &s.kind {
        Kind::Text { default } => Some((*default).to_owned()),
        _ => None,
    })
}

fn checked(spec: &Spec, given: Option<&Value>) -> Result<Value, String> {
    let bad = |want: String| {
        Err(format!(
            "setting {}: {want} (got {})",
            spec.key,
            given.map_or("nothing".into(), |v| v.to_string())
        ))
    };
    match (spec.kind, given) {
        (Kind::Count { default, .. }, None) => Ok(Value::from(default)),
        (Kind::Count { min, max, .. }, Some(v)) => match v.as_u64() {
            Some(n) if (min..=max).contains(&n) => Ok(Value::from(n)),
            _ => bad(format!("a whole number from {min} to {max}")),
        },
        (Kind::Number { default, .. }, None) => Ok(Value::from(default)),
        (Kind::Number { min, max, .. }, Some(v)) => match v.as_f64() {
            Some(x) if x.is_finite() && x >= min && x <= max => Ok(Value::from(x)),
            _ => bad(format!("a number from {min} to {max}")),
        },
        (Kind::Bool { default }, None) => Ok(Value::from(default)),
        (Kind::Bool { .. }, Some(Value::Bool(b))) => Ok(Value::from(*b)),
        (Kind::Bool { .. }, Some(_)) => bad("true or false".into()),
        (Kind::Words { default }, None) => Ok(Value::from(default.to_vec())),
        (Kind::Words { .. }, Some(Value::Array(words))) if words.iter().all(Value::is_string) => {
            Ok(Value::Array(words.clone()))
        }
        (Kind::Words { .. }, Some(_)) => bad("a list of words".into()),
        (Kind::Text { default }, None) => Ok(Value::from(default)),
        (Kind::Text { .. }, Some(Value::String(text))) => Ok(Value::from(text.as_str())),
        (Kind::Text { .. }, Some(_)) => bad("a text".into()),
        (Kind::TextCount { default, .. }, None) => Ok(Value::from(default)),
        (Kind::TextCount { min, max, .. }, Some(Value::String(text))) => match text.trim().parse::<u64>() {
            Ok(n) if (min..=max).contains(&n) => Ok(Value::from(n)),
            _ => bad(format!("a whole number from {min} to {max}")),
        },
        (Kind::TextCount { min, max, .. }, Some(v)) => match v.as_u64() {
            Some(n) if (min..=max).contains(&n) => Ok(Value::from(n)),
            _ => bad(format!("a whole number from {min} to {max}")),
        },
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn defaults_hold_and_a_bad_value_refuses() {
        let s = Settings::defaults();
        assert_eq!(s.ring_events, 2000);
        assert_eq!(s.offload_slow, Duration::from_secs(2));
        assert_eq!(s.start_pass_workers, 1);
        let with = |v: Value| Settings::from_values(v.as_object().unwrap().clone());
        assert_eq!(with(json!({"clock.offload_slow_s": 0})).unwrap().offload_slow, Duration::ZERO);
        assert!(with(json!({"clock.offload_slow_s": -1})).is_err());
        assert!(s.heal_enabled && s.heal_window == Duration::from_secs(7 * 86_400));
        assert_eq!(s.release_flip_actions, ["flip-intent", "deploy", "rollback"]);
        assert!(with(json!({"heal.enabled": "yes"})).is_err());
        assert!(with(json!({"bones.release.flip_actions": ["deploy", 3]})).is_err());
        // A key no door could set is no setting: the file's words for it are ignored, never refused.
        assert!(with(json!({"bones.q_wait_s": 0.5, "other.duty": 1})).is_ok());
    }

    /// Every key a body can still read is a door's: a bones SPECS key the shipped catalog does not name is a setting
    /// no door could ever set — which was never a setting; it belongs as a constant beside its use.
    #[test]
    fn every_spec_key_is_a_shipped_catalog_row() {
        let catalog = fleetd_infra::json::decode::<Value>(
            fleetd_infra::settings_read::shipped_fleet_json().as_bytes(),
        )
        .expect("the shipped fleet catalog parses");
        let keys = catalog["keys"].as_object().expect("the catalog's keys table");
        let missing: Vec<&str> = SPECS
            .iter()
            .map(|s| s.key)
            .filter(|k| !keys.contains_key(*k))
            .collect();
        assert!(
            missing.is_empty(),
            "SPECS keys no catalog row names (a setting no door could set): {missing:?}"
        );
    }

    #[test]
    fn front_attempt_age_max_s_setting_is_declared_with_default_and_override() {
        let empty = Map::new();
        let default_v = value(&empty, "front.attempt_age_max_s")
            .expect("front.attempt_age_max_s must be declared in bones settings");
        assert_eq!(default_v.as_f64(), Some(1800.0), "unexpected default: {default_v}");

        let mut overridden = Map::new();
        overridden.insert("front.attempt_age_max_s".into(), json!(120));
        let got = value(&overridden, "front.attempt_age_max_s")
            .expect("front.attempt_age_max_s override must parse");
        assert_eq!(got.as_f64(), Some(120.0), "unexpected override: {got}");
    }

    #[test]
    fn trace_cache_settings_defaults_overrides_and_bounds() {
        let defaults = Settings::defaults();
        assert_eq!(defaults.trace_cache_max_files, DEFAULT_TRACE_CACHE_MAX_FILES);
        assert_eq!(defaults.trace_cache_max_bytes, DEFAULT_TRACE_CACHE_MAX_BYTES);
        assert_eq!(defaults.trace_cache_max_files, 2048);
        assert_eq!(defaults.trace_cache_max_bytes, 67_108_864);

        let empty = Map::new();
        assert_eq!(
            value(&empty, "trace.cache_max_files")
                .expect("trace.cache_max_files must be declared")
                .as_u64(),
            Some(2048)
        );
        assert_eq!(
            value(&empty, "trace.cache_max_bytes")
                .expect("trace.cache_max_bytes must be declared")
                .as_u64(),
            Some(67_108_864)
        );

        let with = |v: Value| Settings::from_values(v.as_object().unwrap().clone());
        let zero = with(json!({"trace.cache_max_files": 0, "trace.cache_max_bytes": 0})).unwrap();
        assert_eq!(zero.trace_cache_max_files, 0);
        assert_eq!(zero.trace_cache_max_bytes, 0);

        let custom = with(json!({"trace.cache_max_files": 64, "trace.cache_max_bytes": 4_194_304})).unwrap();
        assert_eq!(custom.trace_cache_max_files, 64);
        assert_eq!(custom.trace_cache_max_bytes, 4_194_304);

        let upper = with(json!({"trace.cache_max_files": 4096, "trace.cache_max_bytes": 268_435_456})).unwrap();
        assert_eq!(upper.trace_cache_max_files, 4096);
        assert_eq!(upper.trace_cache_max_bytes, 268_435_456);

        assert!(with(json!({"trace.cache_max_files": -1})).is_err());
        assert!(with(json!({"trace.cache_max_files": 4097})).is_err());
        assert!(with(json!({"trace.cache_max_files": "256"})).is_err());
        assert!(with(json!({"trace.cache_max_bytes": -1})).is_err());
        assert!(with(json!({"trace.cache_max_bytes": 268_435_457})).is_err());
        assert!(with(json!({"trace.cache_max_bytes": true})).is_err());
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn file_values_caches_unchanged_settings_json_and_invalidates_on_change() {
        let dir = std::env::temp_dir().join(format!(
            "bones-settings-cache-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map_or(0, |d| d.as_nanos())
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let pad = "a".repeat(256 * 1024);
        let path = dir.join("settings.json");
        std::fs::write(&path, serde_json::json!({"stack.look_s": 45, "pad": pad}).to_string()).unwrap();

        let rchar = || -> u64 {
            std::fs::read_to_string("/proc/thread-self/io")
                .expect("read /proc/thread-self/io")
                .lines()
                .find_map(|l| l.strip_prefix("rchar:")?.trim().parse::<u64>().ok())
                .unwrap_or(0)
        };

        let c0 = rchar();
        let first = file_values(&dir);
        let cold = rchar().saturating_sub(c0);
        assert_eq!(first.get("stack.look_s").and_then(Value::as_u64), Some(45));
        assert!(cold >= 250_000, "cold read must read settings.json: {cold}");

        let w0 = rchar();
        for _ in 0..5 {
            let v = file_values(&dir);
            assert_eq!(v.get("stack.look_s").and_then(Value::as_u64), Some(45));
        }
        let warm = rchar().saturating_sub(w0);
        assert!(
            warm < 16_384,
            "5 unchanged file_values calls must hit stat cache (< 16 KiB, got {warm} B vs cold {cold} B)"
        );

        // Mutation invalidates immediately.
        std::fs::write(&path, r#"{"stack.look_s": 90}"#).unwrap();
        let updated = file_values(&dir);
        assert_eq!(updated.get("stack.look_s").and_then(Value::as_u64), Some(90));

        // Corrupt file fails open to defaults without returning stale cached values.
        std::fs::write(&path, "{").unwrap();
        assert!(file_values(&dir).is_empty());

        let _ = std::fs::remove_dir_all(&dir);
    }
}
