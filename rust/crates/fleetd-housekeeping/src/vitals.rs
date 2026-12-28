//! Reads `fab nodes` / `fab capacity --json`, probes targets, updates
//! `<state_root>/vitals-cores.json` under `LockGuard` on `<path>.lock`, and
//! publishes the schema-1 vitals document to `vitals.path` unless another living
//! producer (`producer != "fleet"`) wrote it within `vitals.stale_after_s`.

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};

use fleetd_infra::fs::configwrite::expand_path;
use fleetd_infra::fs::{replace_atomic, LockGuard, ReplaceOptions};
use fleetd_infra::time::UtcTimestamp;
use serde::{Deserialize, Serialize};
use serde_json::{json, Map, Value};

use crate::settings::Settings;
use crate::CommandOutput;

pub const SCHEMA: i64 = 1;
pub const PRODUCER: &str = "fleet";
pub const ON_KEY: &str = "vitals.collect";
pub const PATH_KEY: &str = "vitals.path";
pub const STALE_KEY: &str = "vitals.stale_after_s";
pub const DEVICES_KEY: &str = "vitals.devices";
pub const PROBE_TIMEOUT_KEY: &str = "vitals.probe_timeout_s";
pub const SSH_KEY: &str = "vitals.ssh_argv";
pub const FAB_CLI_KEY: &str = "forge.fab_cli";
/// Default pack-claim file path checked by vitals probes.
const VITALS_CLAIM_FILE: &str = "~/.pack-claim";
/// Filesystem types skipped by vitals disk probes.
const VITALS_EXCLUDED_FS_TYPES: [&str; 3] = ["fuse.rclone", "fuse.gvfsd-fuse", "fuse.portal"];
/// Hostname aliases identifying the local hub box in vitals readings.
const VITALS_SELF_ALIASES: [&str; 1] = ["local"];
pub const STATE_FILE: &str = "vitals-cores.json";

pub const IDLE_FRACTION: f64 = 0.25;
pub const IDLE_MIN_S: f64 = 600.0;
pub const KEEP_S: f64 = 3600.0;

pub const USAGE: &str = concat!(
    "usage: fleet vitals collect [--dry] [--json]\n",
    "       one publishing pass of every box's schema-1 vitals; --dry writes nothing and prints the document",
);

const KNOWN_COLLECT_FLAGS: &[&str] = &["--dry", "--json", "--install-timer", "-h", "--help"];
const FAB_COLUMNS: &[&str] = &["NODE", "UP", "CARGO", "LEAN", "FREE-GB", "ACCEPT?", "ROLES"];

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct VitalsSettings {
    pub collect: bool,
    pub path: String,
    pub stale_after_s: i64,
    pub devices: String,
    pub claim_file: String,
    pub probe_timeout_s: i64,
    pub excluded_fs_types: Vec<String>,
    pub ssh_argv: Vec<String>,
    /// Fab node names that are this box (fab calls the node fabd runs beside `local`): read in process, one row.
    pub self_aliases: Vec<String>,
    pub fab_cli: String,
}

impl Default for VitalsSettings {
    fn default() -> Self {
        Self::from_settings(&Settings::default())
    }
}

impl VitalsSettings {
    pub fn from_settings(s: &Settings) -> Self {
        Self {
            collect: s.bool(ON_KEY),
            path: s.text(PATH_KEY),
            stale_after_s: s.int(STALE_KEY),
            devices: s.text(DEVICES_KEY),
            claim_file: VITALS_CLAIM_FILE.to_owned(),
            probe_timeout_s: s.int(PROBE_TIMEOUT_KEY),
            excluded_fs_types: VITALS_EXCLUDED_FS_TYPES.iter().map(|w| (*w).to_owned()).collect(),
            ssh_argv: s.words(SSH_KEY),
            self_aliases: VITALS_SELF_ALIASES.iter().map(|w| (*w).to_owned()).collect(),
            fab_cli: s.text(FAB_CLI_KEY),
        }
    }
}

/// Format Unix epoch seconds as `YYYY-MM-DDTHH:MM:SSZ` via `fleetd_infra::time::UtcTimestamp`.
pub fn epoch_ts(epoch_s: i64) -> String {
    UtcTimestamp::from_unix_parts(epoch_s, 0)
        .map(UtcTimestamp::format_utc_seconds)
        .unwrap_or_else(|| "1970-01-01T00:00:00Z".to_string())
}

/// Compute age in seconds between `now_s` and an ISO-8601 UTC timestamp string.
pub fn timestamp_age_s(text: &str, now_s: f64) -> Option<f64> {
    let ts = UtcTimestamp::parse_iso_utc(text)?;
    Some(now_s - ts.as_unix_f64())
}

#[cfg(target_os = "linux")]
pub fn short_hostname() -> String {
    let raw = fleetd_infra::fs::read_regular(Path::new("/proc/sys/kernel/hostname"))
        .ok()
        .and_then(|b| String::from_utf8(b).ok())
        .unwrap_or_default();
    let host = raw.trim().split('.').next().unwrap_or("");
    if host.is_empty() {
        "localhost".to_string()
    } else {
        host.to_string()
    }
}

#[cfg(not(target_os = "linux"))]
pub fn short_hostname() -> String {
    let raw = std::env::var("HOSTNAME")
        .ok()
        .filter(|s| !s.trim().is_empty())
        .or_else(|| {
            std::process::Command::new("hostname")
                .output()
                .or_else(|_| std::process::Command::new("/bin/hostname").output())
                .ok()
                .filter(|o| o.status.success())
                .and_then(|o| String::from_utf8(o.stdout).ok())
        })
        .unwrap_or_default();
    let host = raw.trim().split('.').next().unwrap_or("");
    if host.is_empty() {
        "localhost".to_string()
    } else {
        host.to_string()
    }
}

pub fn which_bin(name: &str) -> Option<PathBuf> {
    if name.is_empty() {
        return None;
    }
    let candidate = Path::new(name);
    if candidate.components().count() > 1 {
        return candidate.is_file().then(|| candidate.to_path_buf());
    }
    let path_var = std::env::var_os("PATH")?;
    for dir in std::env::split_paths(&path_var) {
        let full = dir.join(name);
        if full.is_file() {
            return Some(full);
        }
    }
    None
}

/// Run a child command with optional stdin and hard wall timeout; returns `(rc, stdout, stderr)`.
pub fn run_bounded(program: &str, args: &[&str], stdin_data: Option<&[u8]>, timeout: Duration) -> (i32, String, String) {
    run_bounded_env(program, args, stdin_data, timeout, None)
}

fn run_bounded_env(program: &str, args: &[&str], stdin_data: Option<&[u8]>, timeout: Duration, fab_home: Option<&Path>) -> (i32, String, String) {
    let mut cmd = Command::new(program);
    cmd.args(args);
    if let Some(fab) = fab_home { cmd.env("FAB_HOME", fab); }
    match fleetd_infra::child::capped(&mut cmd, stdin_data, timeout, 16 << 20) {
        Err(_) => (1, String::new(), String::new()),
        Ok(got) if !got.finished() => (124, String::new(), String::new()),
        Ok(got) => (got.code().unwrap_or(1), got.out_text(), got.err_text()),
    }
}

/// `vitals.py` `fab_capacity`: parse `fab capacity --json` output into `{host: node_record}`.
pub fn parse_fab_capacity(text: &str) -> BTreeMap<String, Map<String, Value>> {
    let Ok(Value::Object(doc)) = serde_json::from_str::<Value>(text) else { return BTreeMap::new(); };
    doc.get("nodes").and_then(Value::as_array).into_iter().flatten()
        .filter_map(|r| r.as_object().and_then(|o| o.get("host").and_then(Value::as_str).filter(|s| !s.is_empty()).map(|h| (h.to_string(), o.clone()))))
        .collect()
}

fn json_obj(v: Value) -> Map<String, Value> {
    match v {
        Value::Object(m) => m,
        _ => Map::new(),
    }
}

/// fab's probe states for a box that answered ssh but not the probe in time: the box is up and stalled. UNREACHABLE
/// (no connect), DOWN and SLEEPING are down.
const STALLED_PROBE_STATES: [&str; 2] = ["NO_ANSWER", "LATE"];

/// A fab node's liveness from fab's own reads: `state` from `fab capacity --json` (UP, LATE, NO_ANSWER, UNREACHABLE,
/// DOWN, SLEEPING, MAINT, EXCLUDED) and `probe_state` from `fab nodes --json`, which a hold or an exclusion does not
/// mask. Returns (up, stalled): stalled is fab's word for why an up node is slow (its probe did not answer in time, or
/// fabd's stall reading), None for a calm or a down node.
pub fn fab_liveness(cap: &Map<String, Value>, probe_state: Option<&str>) -> (bool, Option<String>) {
    let state = cap.get("state").and_then(Value::as_str).unwrap_or("");
    let observed = match state {
        "MAINT" | "EXCLUDED" | "" => probe_state.unwrap_or(state),
        s => s,
    };
    let stall_text = cap.get("stalled").and_then(Value::as_str).filter(|s| !s.trim().is_empty());
    match observed {
        "UP" | "VISITED" => (true, stall_text.map(str::to_owned)),
        s if STALLED_PROBE_STATES.contains(&s) => (true, Some(format!("fab's probe did not answer in time ({s})"))),
        _ => (false, None),
    }
}

/// Synthesize `fab_nodes` rows from `fab capacity --json` when `fab nodes` uses the modern column layout without `CARGO`;
/// `probe_states` is `fab nodes --json`'s probe_state per node (parse_fab_probe_states).
pub fn fab_nodes_from_capacity(
    capacity: &BTreeMap<String, Map<String, Value>>,
    probe_states: &BTreeMap<String, String>,
) -> Vec<Map<String, Value>> {
    capacity.iter().map(|(host, cap)| {
        let held = cap.get("held").and_then(Value::as_bool).unwrap_or(false);
        let excluded = cap.get("excluded").and_then(Value::as_bool).unwrap_or(false);
        let (up, stalled) = fab_liveness(cap, probe_states.get(host).map(String::as_str));
        let roles = cap.get("roles").and_then(Value::as_array).map(|a| a.iter().filter_map(Value::as_str).collect::<Vec<_>>().join(",")).unwrap_or_default();
        let free_gb = cap.get("probe").and_then(|p| p.get("disk_mb")).and_then(Value::as_f64).map(|mb| format!("{:.0}", mb / 1024.0));
        json_obj(json!({
            "host": host,
            "up": (!held).then_some(up),
            "probe_deferred": held,
            "cargo": "?",
            "free_gb": free_gb,
            "accept": if held || excluded || !up { "no" } else { "yes" },
            "roles": (!roles.is_empty()).then_some(roles),
            "state": cap.get("state").cloned().unwrap_or(Value::Null),
            "stalled": stalled,
        }))
    }).collect()
}

/// `fab nodes --json`'s probe_state per node; empty when the text is no JSON array.
pub fn parse_fab_probe_states(text: &str) -> BTreeMap<String, String> {
    let Ok(Value::Array(rows)) = serde_json::from_str::<Value>(text) else { return BTreeMap::new() };
    rows.iter()
        .filter_map(Value::as_object)
        .filter_map(|r| {
            let host = r.get("host").or_else(|| r.get("node")).and_then(Value::as_str).filter(|s| !s.is_empty())?;
            Some((host.to_owned(), r.get("probe_state").and_then(Value::as_str)?.to_owned()))
        })
        .collect()
}

/// The fleet's fab queue from `fab capacity --json`: every job accepted and not yet running. fabd's `placement`
/// counts every project's waiting jobs whoever reads (queued unplaced + pin_waiting + hard_pinned), while its `queued`
/// list holds only the jobs the reader's binding may read, so the list is the answer only when the counts are absent
/// (an older fab), and then says its scope. Empty when the text carries neither.
pub fn parse_fab_queue(text: &str) -> Map<String, Value> {
    let Ok(Value::Object(doc)) = serde_json::from_str::<Value>(text) else { return Map::new() };
    if let Some(p) = doc.get("placement").and_then(Value::as_object).filter(|p| p.get("queued").is_some_and(Value::is_u64)) {
        let n = |k: &str| p.get(k).and_then(Value::as_u64).unwrap_or(0);
        return json_obj(json!({
            "queued": n("queued") + n("pin_waiting") + n("hard_pinned"),
            "unplaced": n("queued"), "pin_waiting": n("pin_waiting"), "hard_pinned": n("hard_pinned"),
            "placed": p.get("placed").cloned().unwrap_or(Value::Null),
            "oldest_wait_s": p.get("oldest_wait_s").cloned().unwrap_or(Value::Null),
            "beside_room_min": p.get("beside_room_min").cloned().unwrap_or(Value::Null), "beside_room_h": p.get("beside_room_h").cloned().unwrap_or(Value::Null),
            "scope": "all",
        }));
    }
    match doc.get("queued").and_then(Value::as_array) {
        Some(rows) => json_obj(json!({
            "queued": rows.len(),
            "scope": doc.get("scope").and_then(Value::as_str).unwrap_or("granted"),
        })),
        None => Map::new(),
    }
}

fn payload_from_capacity(cap: &Map<String, Value>) -> Map<String, Value> {
    let Some(probe) = cap.get("probe").and_then(Value::as_object) else { return Map::new(); };
    let mut specs = Map::new();
    if let Some(cpus) = probe.get("online_cpus").or_else(|| cap.get("online_cpus")).and_then(Value::as_i64) { specs.insert("threads".into(), json!(cpus)); }
    if let Some(mem_mb) = probe.get("mem_mb").and_then(Value::as_f64) {
        specs.insert("ram_gb".into(), json!((mem_mb / 1024.0).round() as i64));
        specs.insert("ram_free".into(), json!(human_bytes(mem_mb * 1_048_576.0)));
    }
    if let Some(load) = probe.get("load").and_then(Value::as_f64) { specs.insert("load".into(), json!(format!("{load:.2}"))); }
    if let Some(disk_mb) = probe.get("disk_mb").and_then(Value::as_f64) { specs.insert("disk_free".into(), json!(human_bytes(disk_mb * 1_048_576.0))); }
    if let Some(gpus) = probe.get("gpus").and_then(Value::as_array) {
        let gpu_text = if gpus.is_empty() { "none".to_string() } else {
            gpus.iter().filter_map(Value::as_object).map(|g| {
                let name = g.get("name").and_then(Value::as_str).unwrap_or("gpu");
                g.get("util_pct").and_then(Value::as_f64).map_or_else(|| name.to_string(), |u| format!("{name} {u:.0}%"))
            }).collect::<Vec<_>>().join("; ")
        };
        specs.insert("gpu".into(), json!(gpu_text));
    }
    if specs.is_empty() { return Map::new(); }
    let mut payload = Map::new();
    payload.insert("live_specs".into(), Value::Object(specs));
    payload
}

/// Fetch `fab nodes` and `fab capacity --json` using `settings.fab_cli` and `settings.probe_timeout_s`.
pub fn fetch_fab_snapshot(settings: &VitalsSettings) -> FabSnapshot {
    let Some(fab) = which_bin(&settings.fab_cli).and_then(|p| p.to_str().map(str::to_owned)) else { return FabSnapshot::default(); };
    let timeout = Duration::from_secs(settings.probe_timeout_s.max(1) as u64);
    // The child `fab` reads the fab home carrying fleet's box client (fleetd_infra::fabhome::client_fab_home).
    let fab_home = fleetd_infra::fabhome::client_fab_home();
    let (nrc, nout, _) = run_bounded_env(&fab, &["nodes", "--json"], None, timeout, fab_home.as_deref());
    let (crc, cout, _) = run_bounded_env(&fab, &["capacity", "--json"], None, timeout, fab_home.as_deref());
    let capacity = if crc == 0 { parse_fab_capacity(&cout) } else { BTreeMap::new() };
    let queue = if crc == 0 { parse_fab_queue(&cout) } else { Map::new() };
    // A fab that answers `nodes --json` names each node's build storage and probe state; an older fab's table is read as
    // before.
    let hot = if nrc == 0 { parse_fab_hot(&nout) } else { None };
    let probe_states = if nrc == 0 { parse_fab_probe_states(&nout) } else { BTreeMap::new() };
    let mut nodes = if nrc == 0 && hot.is_none() { parse_fab_nodes(&nout) } else { Vec::new() };
    if nodes.is_empty() && !capacity.is_empty() { nodes = fab_nodes_from_capacity(&capacity, &probe_states); }
    FabSnapshot { nodes, capacity, hot: hot.unwrap_or_default(), queue }.alias_self(&settings.self_aliases, &short_hostname())
}

/// `vitals.py` `parse_fab_nodes(text)`.
pub fn parse_fab_nodes(text: &str) -> Vec<Map<String, Value>> {
    let mut nodes = Vec::new();
    let mut cols: Option<BTreeMap<&str, usize>> = None;
    for line in text.lines() {
        let parts: Vec<&str> = line.split_whitespace().collect();
        if parts.first() == Some(&"NODE") {
            let mut map = BTreeMap::new();
            for (i, tok) in parts.iter().enumerate().rev() {
                if FAB_COLUMNS.contains(tok) {
                    map.insert(*tok, i);
                }
            }
            cols = Some(map);
            continue;
        }
        let Some(ref map) = cols else {
            continue;
        };
        if parts.is_empty() {
            continue;
        }
        let at = |name: &str| -> Option<&str> {
            let i = *map.get(name)?;
            parts.get(i).copied()
        };
        let (Some(host), Some(up), Some(cargo)) = (at("NODE"), at("UP"), at("CARGO")) else {
            continue;
        };
        if !matches!(up, "yes" | "no" | "held") || !matches!(cargo, "yes" | "no" | "?") {
            continue;
        }
        let roles = map
            .get("ROLES")
            .and_then(|&i| (i < parts.len()).then(|| parts[i..].join(" ")));
        nodes.push(json_obj(json!({
            "host": host,
            "up": (up != "held").then_some(up == "yes"),
            "probe_deferred": up == "held",
            "cargo": cargo,
            "free_gb": at("FREE-GB"),
            "accept": at("ACCEPT?"),
            "roles": roles,
        })));
    }
    nodes
}

/// `vitals.py` `core_rates(queue, previous, capacity)`.
pub fn core_rates(
    queue: &Map<String, Value>,
    previous: &Map<String, Value>,
    capacity: &Map<String, Value>,
    now_s: f64,
) -> (Value, Map<String, Value>, Value) {
    let hz = queue
        .get("hz")
        .and_then(Value::as_f64)
        .filter(|&v| v > 0.0)
        .unwrap_or(100.0);
    let up = queue.get("up").and_then(Value::as_f64).unwrap_or(0.0);
    let prev_up = previous.get("up").and_then(Value::as_f64).unwrap_or(0.0);
    let before: Map<String, Value> = if prev_up < up {
        previous
            .get("jobs")
            .and_then(Value::as_object)
            .cloned()
            .unwrap_or_default()
    } else {
        Map::new()
    };
    let markers: Vec<&Map<String, Value>> = queue
        .get("markers")
        .and_then(Value::as_array)
        .map(|arr| arr.iter().filter_map(Value::as_object).collect())
        .unwrap_or_default();

    let mut jobs: Map<String, Value> = Map::new();
    let mut state: Map<String, Value> = Map::new();

    for m in &markers {
        if m.get("state").and_then(Value::as_str) != Some("RUNNING") {
            continue;
        }
        let Some(id) = m.get("id").and_then(Value::as_str) else {
            continue;
        };
        let m_cores = m.get("cores").and_then(Value::as_f64).unwrap_or(0.0);
        let mut j = json_obj(json!({
            "cores": m.get("cores").cloned().unwrap_or_else(|| json!(0)),
            "cores_used": Value::Null,
            "idle_reservation": false,
        }));

        if !m.get("alive").and_then(Value::as_bool).unwrap_or(false) {
            j.insert(
                "cores_used_note".into(),
                Value::String("its queue marker's process is gone".into()),
            );
            jobs.insert(id.to_string(), Value::Object(j));
            continue;
        }

        let p = before.get(id).and_then(Value::as_object);
        let m_pid = m.get("pid").cloned().unwrap_or(Value::Null);
        let m_birth = m.get("birth").cloned().unwrap_or(Value::Null);
        let m_ticks = m.get("ticks").and_then(Value::as_f64).unwrap_or(0.0);
        let mut low_since: Option<f64> = None;

        let note = match p {
            None => "first reading",
            Some(prev) => {
                let same_proc = prev.get("pid") == Some(&m_pid)
                    && prev.get("birth") == Some(&m_birth);
                if !same_proc {
                    "a new process since the last reading"
                } else if m_ticks < prev.get("ticks").and_then(Value::as_f64).unwrap_or(0.0) {
                    "its CPU counter went down"
                } else {
                    ""
                }
            }
        };

        let used: Option<f64> = if !note.is_empty() {
            let age_s = m.get("age_s").and_then(Value::as_f64).unwrap_or(0.0);
            j.insert("cores_used_basis".into(), Value::String("since start".into()));
            j.insert("cores_used_note".into(), Value::String(note.into()));
            if age_s > 0.0 {
                Some(m_ticks / hz / age_s)
            } else {
                None
            }
        } else {
            let prev = p.expect("checked non-empty note above");
            let prev_ticks = prev.get("ticks").and_then(Value::as_f64).unwrap_or(0.0);
            let prev_up_j = prev.get("up").and_then(Value::as_f64).unwrap_or(0.0);
            let dt = up - prev_up_j;
            let u = if dt > 0.0 {
                (m_ticks - prev_ticks) / hz / dt
            } else {
                0.0
            };
            j.insert("cores_used_basis".into(), Value::String("window".into()));
            j.insert("cores_used_window_s".into(), json!(dt.round() as i64));
            if u < m_cores * IDLE_FRACTION {
                let ls = prev
                    .get("low_since")
                    .and_then(Value::as_f64)
                    .unwrap_or(prev_up_j);
                low_since = Some(ls);
                j.insert("idle_for_s".into(), json!((up - ls).round() as i64));
                j.insert(
                    "idle_reservation".into(),
                    Value::Bool(up - ls >= IDLE_MIN_S),
                );
            }
            Some(u)
        };

        j.insert(
            "cores_used".into(),
            used.map(|u| json!(round2(u))).unwrap_or(Value::Null),
        );
        jobs.insert(id.to_string(), Value::Object(j));
        state.insert(
            id.to_string(),
            json!({
                "pid": m_pid,
                "birth": m_birth,
                "ticks": m.get("ticks").cloned().unwrap_or_else(|| json!(0)),
                "up": up,
                "low_since": low_since,
            }),
        );
    }

    let live: Vec<&Map<String, Value>> = markers
        .iter()
        .copied()
        .filter(|m| m.get("alive").and_then(Value::as_bool).unwrap_or(false))
        .collect();
    let running: Vec<&Map<String, Value>> = live
        .iter()
        .filter(|m| m.get("state").and_then(Value::as_str) == Some("RUNNING"))
        .filter_map(|m| m.get("id").and_then(Value::as_str))
        .filter_map(|id| jobs.get(id).and_then(Value::as_object))
        .collect();
    let queued: Vec<&Map<String, Value>> = live
        .iter()
        .copied()
        .filter(|m| m.get("state").and_then(Value::as_str) == Some("QUEUED-SLOT"))
        .collect();

    let used_vals: Vec<f64> = running
        .iter()
        .filter_map(|j| j.get("cores_used").and_then(Value::as_f64))
        .collect();
    let bases: BTreeSet<String> = running
        .iter()
        .filter(|j| j.get("cores_used").and_then(Value::as_f64).is_some())
        .filter_map(|j| j.get("cores_used_basis").and_then(Value::as_str))
        .map(String::from)
        .collect();
    let budgets: BTreeSet<i64> = live
        .iter()
        .filter_map(|m| m.get("budget").and_then(Value::as_i64))
        .collect();

    let budget: Option<i64> = if budgets.len() == 1 {
        budgets.iter().next().copied()
    } else if budgets.is_empty() {
        capacity.get("budget_cores").and_then(Value::as_i64)
    } else {
        None
    };

    let over = capacity
        .get("overcommit")
        .and_then(Value::as_object);
    let factor = over
        .and_then(|o| o.get("factor"))
        .and_then(Value::as_f64)
        .filter(|&f| f != 0.0)
        .unwrap_or(1.0);

    let reserved: f64 = running
        .iter()
        .filter_map(|j| j.get("cores").and_then(Value::as_f64))
        .sum();
    let queued_cores: f64 = queued
        .iter()
        .filter_map(|m| m.get("cores").and_then(Value::as_f64))
        .sum();

    let used_sum = (!used_vals.is_empty() || running.is_empty()).then(|| round2(used_vals.iter().sum::<f64>()));
    let used_basis = if bases.len() == 1 {
        bases.into_iter().next()
    } else if !bases.is_empty() {
        Some("mixed".into())
    } else {
        None
    };
    let single_budget = (budgets.len() <= 1).then_some(budget).flatten();
    let busy = queue.get("busy_ticks").and_then(Value::as_i64);
    let mut box_busy = Value::Null;
    if let (Some(b), Some(last)) = (busy, previous.get("box").and_then(Value::as_array)) {
        if last.len() == 2 {
            if let (Some(last_up), Some(last_busy)) = (last[0].as_f64(), last[1].as_i64()) {
                if last_up < up && b >= last_busy {
                    box_busy = json!(round2((b - last_busy) as f64 / hz / (up - last_up)));
                }
            }
        }
    }
    let mut cores = json_obj(json!({
        "reserved": reserved,
        "running": running.len(),
        "used": used_sum,
        "used_unread": running.len() - used_vals.len(),
        "used_basis": used_basis,
        "budget": single_budget,
        "effective_budget": single_budget.map(|b| (b as f64) * factor),
        "overcommit_cap": over.and_then(|o| o.get("cap")).cloned().unwrap_or(Value::Null),
        "overcommit_factor": factor,
        "overcommit_why": over.and_then(|o| o.get("why")).and_then(Value::as_str).unwrap_or(""),
        "psi": over.and_then(|o| o.get("psi_some_avg10_avg60")).cloned().unwrap_or(Value::Null),
        "queued": queued.len(),
        "queued_cores": queued_cores,
        "unreadable": queue.get("unreadable").cloned().unwrap_or_else(|| json!(0)),
        "cpus": queue.get("cpus").cloned().unwrap_or(Value::Null),
        "box_busy": box_busy,
    }));
    if budgets.len() > 1 {
        cores.insert("budgets_disagree".into(), json!(budgets));
    }

    let host_state = json!({
        "up": up,
        "at": now_s,
        "box": match busy {
            Some(b) => json!([up, b]),
            None => json!([]),
        },
        "jobs": Value::Object(state),
    });

    (Value::Object(cores), jobs, host_state)
}

fn round2(v: f64) -> f64 {
    (v * 100.0).round() / 100.0
}

pub fn cores_state_path(state_root: &Path) -> PathBuf {
    state_root.join(STATE_FILE)
}

/// Update `<state_root>/vitals-cores.json` under `LockGuard` on `<path>.lock`.
// writes: fleet's own
pub fn apply_cores(
    fab_nodes: &[Map<String, Value>],
    by_host: &mut BTreeMap<String, Map<String, Value>>,
    payloads: &BTreeMap<String, Map<String, Value>>,
    capacity: &BTreeMap<String, Map<String, Value>>,
    state_root: &Path,
    now_s: f64,
    keep: bool,
) -> bool {
    let path = cores_state_path(state_root);
    if let Some(parent) = path.parent() {
        if fs::create_dir_all(parent).is_err() {
            return false;
        }
    }
    let lock_path = PathBuf::from(format!("{}.lock", path.display()));
    let Ok(_guard) = LockGuard::exclusive_until(
        &lock_path,
        Instant::now() + Duration::from_secs(2),
        Duration::from_millis(20),
    ) else {
        return false;
    };

    let mut hosts: Map<String, Value> = match fleetd_infra::fs::read_regular(&path) {
        Ok(bytes) => {
            let Ok(doc) = serde_json::from_slice::<Value>(&bytes) else {
                return false;
            };
            let Some(m) = doc.get("hosts").and_then(Value::as_object).cloned() else {
                return false;
            };
            m
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Map::new(),
        Err(_) => return false,
    };

    for fab_node in fab_nodes {
        let Some(host) = fab_node.get("host").and_then(Value::as_str) else {
            continue;
        };
        let Some(node) = by_host.get_mut(host) else {
            continue;
        };
        let Some(queue) = payloads
            .get(host)
            .and_then(|p| p.get("fab_queue"))
            .and_then(Value::as_object)
        else {
            continue;
        };
        let kept = hosts
            .get(host)
            .and_then(Value::as_object)
            .cloned()
            .unwrap_or_default();
        let cap = capacity.get(host).cloned().unwrap_or_default();
        let (cores, per_job, next_state) = core_rates(queue, &kept, &cap, now_s);
        node.insert("fab_cores".into(), cores);
        if let Some(Value::Array(job_rows)) = node.get_mut("fab_build_jobs") {
            for job in job_rows.iter_mut() {
                if let Some(jobj) = job.as_object_mut() {
                    if let Some(jid) = jobj.get("id").and_then(Value::as_str).map(String::from) {
                        if let Some(Value::Object(extra)) = per_job.get(&jid) {
                            for (k, v) in extra {
                                jobj.insert(k.clone(), v.clone());
                            }
                        }
                    }
                }
            }
        }
        hosts.insert(host.to_string(), next_state);
    }

    if keep {
        let mut pruned = Map::new();
        for (h, v) in hosts {
            let at = v
                .as_object()
                .and_then(|o| o.get("at"))
                .and_then(Value::as_f64)
                .unwrap_or(0.0);
            if now_s - at < KEEP_S {
                pruned.insert(h, v);
            }
        }
        let doc = json!({ "v": 1, "hosts": Value::Object(pruned) });
        if let Ok(text) = serde_json::to_string(&doc) {
            let _ = replace_atomic(&path, text.as_bytes(), ReplaceOptions { mode: 0o600 });
        }
    }
    true
}

/// `vitals.py` `holder(path, setting, now)` — yields if another living producer wrote the file.
pub fn holder(path: &Path, stale_after_s: i64, now_s: f64) -> Option<String> {
    let bytes = fleetd_infra::fs::read_regular(path).ok()?;
    let raw = String::from_utf8(bytes).ok()?;
    let Value::Object(doc) = serde_json::from_str::<Value>(&raw).ok()? else {
        return None;
    };
    if doc.get("producer").and_then(Value::as_str) == Some(PRODUCER) {
        return None;
    }
    let generated = doc.get("generated").and_then(Value::as_str)?;
    let age = timestamp_age_s(generated, now_s)?;
    if age < 0.0 || age > stale_after_s as f64 {
        return None;
    }
    Some(format!(
        "{} is another publisher's, {}s old",
        path.display(),
        age as i64
    ))
}

/// `vitals.py` `load_maintenance(now, fab_home)`.
pub fn load_maintenance(now_s: i64, fab_home: &Path) -> BTreeMap<String, Value> {
    let env_dir = std::env::var("FAB_MAINT_DIR").ok();
    load_maintenance_with_override(now_s, fab_home, env_dir.as_deref())
}

/// [`load_maintenance`] with an explicit `FAB_MAINT_DIR` override instead of reading process env.
pub fn load_maintenance_with_override(
    now_s: i64,
    fab_home: &Path,
    maint_dir_override: Option<&str>,
) -> BTreeMap<String, Value> {
    let root = match maint_dir_override {
        Some(v) if !v.is_empty() => PathBuf::from(v),
        _ => fab_home.join("fab-maint"),
    };
    let mut out = BTreeMap::new();
    let Ok(entries) = fs::read_dir(&root) else {
        return out;
    };
    for entry in entries.flatten() {
        let Ok(name) = entry.file_name().into_string() else {
            continue;
        };
        let Ok((buf, _)) = fleetd_infra::fs::read_no_follow(&entry.path(), 4096, false) else {
            continue;
        };
        let text = String::from_utf8_lossy(&buf);
        let trimmed = text.trim();
        let (until_str, reason_str) = match trimmed.split_once(' ') {
            Some((u, r)) => (u, r.trim()),
            None => (trimmed, ""),
        };
        if !until_str.is_empty() && until_str.bytes().all(|b| b.is_ascii_digit()) {
            if let Ok(until) = until_str.parse::<i64>() {
                if until > now_s {
                    let reason = if reason_str.is_empty() {
                        "(none)"
                    } else {
                        reason_str
                    };
                    out.insert(
                        name,
                        json!({
                            "active": true,
                            "reason": reason,
                            "expires_epoch": until,
                            "expires_at": epoch_ts(until),
                        }),
                    );
                }
            }
        }
    }
    out
}

pub fn empty_node(host: &str, role: &str, reachable: Option<bool>) -> Map<String, Value> {
    json_obj(json!({
        "host": host, "role": role, "threads": 0, "ram_gb": 0, "gpu_cap": "",
        "load": "?", "ram_free": "?", "gpu": "?", "disk_free": "?",
        "claim": "inventory", "reachable": reachable,
        "disks": [], "fab_build_jobs": [], "fab_build_processes": [], "workloads": [],
    }))
}

pub fn apply_payload(node: &mut Map<String, Value>, payload: &Map<String, Value>) {
    if let Some(def) = payload.get("probe_deferred").filter(|v| !v.is_null()) {
        node.insert("probe_deferred".into(), def.clone());
        node.insert("reachable".into(), Value::Null);
        for k in ["load", "ram_free", "gpu", "disk_free"] {
            node.insert(k.into(), Value::String("?".into()));
        }
        return;
    }
    if let Some(ts) = payload.get("probe_timeout_s").and_then(Value::as_i64) {
        node.insert("probe_slow".into(), Value::String(format!("probe slow (timed out after {ts} s)")));
        return;
    }
    if let Some(why) = payload.get("probe_error").and_then(Value::as_str) {
        node.insert("probe_error".into(), Value::String(why.to_string()));
        return;
    }
    if payload.is_empty() {
        return;
    }
    node.insert("reachable".into(), Value::Bool(true));
    for (dst, src, fallback) in [
        ("fab_build_jobs", "jobs", Value::Array(Vec::new())),
        ("disks", "disks", Value::Array(Vec::new())),
        ("fab_hot_base", "hot_base", Value::String(String::new())),
    ] {
        let val = payload.get(src).filter(|v| !v.is_null()).cloned().unwrap_or(fallback);
        node.insert(dst.into(), val);
    }
    if let Some(claim) = payload.get("claim").and_then(Value::as_str).filter(|s| !s.is_empty()) {
        node.insert("claim".into(), Value::String(claim.to_string()));
    }
    if let Some(Value::Object(specs)) = payload.get("live_specs") {
        for (k, v) in specs {
            if !v.is_null() && v.as_str() != Some("") {
                node.insert(k.clone(), v.clone());
            }
        }
    }
}



/// vitals_probe.py PSEUDO_FS: filesystem types that are no disk.
const PSEUDO_FS: [&str; 15] = [
    "tmpfs", "devtmpfs", "overlay", "squashfs", "proc", "sysfs", "cgroup", "cgroup2", "efivarfs", "securityfs", "debugfs",
    "tracefs", "fusectl", "pstore", "bpf",
];
/// vitals_probe.py FUSE_PREFIX: every `fuse.*` type is excluded whatever the setting says (a stat waits on its daemon).
const FUSE_PREFIX: &str = "fuse.";
/// vitals_probe.py READ_BYTES: one small file's read bound (the mount table reads four of them).
const PROBE_READ_BYTES: usize = 65_536;

fn read_bounded(path: &Path, limit: usize) -> String {
    let Ok(buf) = fleetd_infra::fs::read_head(path, limit as u64) else {
        return String::new();
    };
    String::from_utf8_lossy(&buf).into_owned()
}

/// vitals_probe.py `human_bytes`.
pub fn human_bytes(value: f64) -> String {
    let mut n = value;
    for unit in ["B", "K", "M", "G", "T", "P"] {
        if n < 1024.0 || unit == "P" {
            if unit == "B" {
                return format!("{}B", n as i64);
            }
            return format!("{n:.1}{unit}").replace(".0", "");
        }
        n /= 1024.0;
    }
    "?".to_string()
}

/// vitals_probe.py `mount_table`: [(mountpoint, fstype, source, options)] from /proc/mounts, longest mountpoint first.
pub fn mount_table(text: &str) -> Vec<(String, String, String, String)> {
    let mut rows: Vec<(String, String, String, String)> = text
        .lines()
        .filter_map(|line| {
            let parts: Vec<&str> = line.split_whitespace().collect();
            (parts.len() >= 3).then(|| {
                (parts[1].replace("\\040", " "), parts[2].to_string(), parts[0].to_string(), parts.get(3).unwrap_or(&"").to_string())
            })
        })
        .collect();
    rows.sort_by_key(|r| std::cmp::Reverse(r.0.chars().count()));
    rows
}

/// vitals_probe.py `excluded_types`: the setting's types, lowered and deduplicated, then every `fuse.*` type the table carries.
pub fn excluded_types(named: &[String], table: &[(String, String, String, String)]) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    for word in named {
        let low = word.trim().to_lowercase();
        if !low.is_empty() && !out.contains(&low) {
            out.push(low);
        }
    }
    for (_, fstype, _, _) in table {
        let low = fstype.to_lowercase();
        if low.starts_with(FUSE_PREFIX) && !out.contains(&low) {
            out.push(low);
        }
    }
    out
}

fn skipping(types: &[String], fstype: &str) -> bool {
    let low = fstype.to_lowercase();
    types.contains(&low) || low.starts_with(FUSE_PREFIX)
}

/// vitals_probe.py `disks`: every real filesystem from ONE `df` (the root first), plus each excluded mount named but not measured.
pub fn disks(hot_base: &str, types: &[String], table: &[(String, String, String, String)], df_out: &str) -> Vec<Value> {
    let mut out: Vec<Map<String, Value>> = Vec::new();
    let mut seen: BTreeSet<(String, String)> = BTreeSet::new();
    for line in df_out.lines().skip(1) {
        let parts = split_max(line, 6);
        if parts.len() != 7 || PSEUDO_FS.contains(&parts[1]) || skipping(types, parts[1]) {
            continue;
        }
        let (source, fstype, size, used, avail, pct, target) = (parts[0], parts[1], parts[2], parts[3], parts[4], parts[5], parts[6]);
        if !(source.starts_with("/dev/") || target == "/" || target.starts_with("/mnt/"))
            || !seen.insert((source.to_string(), target.to_string()))
        {
            continue;
        }
        let digits = |s: &str| !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit());
        if !(digits(size) && digits(used) && digits(avail)) {
            continue;
        }
        let avail_n: u64 = avail.parse().unwrap_or(0);
        let fab_hot = holds_hot(hot_base, target);
        let mut row = json_obj(json!({
            "source": source,
            "fstype": fstype,
            "mount": target,
            "size": human_bytes(size.parse::<f64>().unwrap_or(0.0)),
            "used": human_bytes(used.parse::<f64>().unwrap_or(0.0)),
            "free": human_bytes(avail_n as f64),
            "free_gb": avail_n / (1u64 << 30),
            "used_pct": pct,
            "fab_hot": fab_hot,
        }));
        if let Some((_, _, _, opts)) = table.iter().find(|r| r.0 == target) {
            row.insert("ro".into(), json!(opts.split(',').any(|o| o == "ro")));
        }
        out.push(row);
    }
    let measured: BTreeSet<String> = out.iter().filter_map(|d| d.get("mount").and_then(Value::as_str).map(str::to_owned)).collect();
    for (point, fstype, source, _) in table {
        if !measured.contains(point) && skipping(types, fstype) {
            out.push(json_obj(json!({ "source": source, "fstype": fstype, "mount": point, "excluded": true })));
        }
    }
    let key = |d: &Map<String, Value>| {
        let m = d.get("mount").and_then(Value::as_str).unwrap_or("").to_string();
        (m != "/", m)
    };
    out.sort_by_key(key);
    out.into_iter().map(Value::Object).collect()
}

/// The drives the box holds, from `lsblk -b -d -n -P` (DRIVES_ARGV): `[{name, kind, bytes, model}]`, NVMe first, then by
/// name. `kind` is `nvme` (on the NVMe bus itself, never an adapter that hides one), `ssd`, `spinning` or `usb`. Loop
/// images, RAM disks, optical and empty readers are no drives.
pub fn drives(lsblk_out: &str) -> Vec<Value> {
    let field = |line: &str, key: &str| -> String {
        let at = format!("{key}=\"");
        line.strip_prefix(&at).or_else(|| line.split_once(&format!(" {at}")).map(|(_, r)| r))
            .and_then(|r| r.split_once('"')).map(|(v, _)| v.trim().to_owned()).unwrap_or_default()
    };
    let mut out: Vec<Value> = lsblk_out.lines().filter_map(|line| {
        let (name, bytes) = (field(line, "NAME"), field(line, "SIZE").parse::<u64>().unwrap_or(0));
        let no_drive = ["loop", "zram", "ram", "nbd", "sr", "fd"].iter().any(|p| name.starts_with(p));
        if field(line, "TYPE") != "disk" || name.is_empty() || bytes == 0 || no_drive { return None; }
        let kind = match field(line, "TRAN").as_str() {
            "nvme" => "nvme",
            "usb" => "usb",
            _ if field(line, "ROTA") == "1" => "spinning",
            _ => "ssd",
        };
        Some(json!({ "name": name, "kind": kind, "bytes": bytes, "model": field(line, "MODEL") }))
    }).collect();
    out.sort_by_key(|d| (d["kind"] != "nvme", d["name"].as_str().unwrap_or("").to_owned()));
    out
}

/// Whether the filesystem mounted at `target` holds the build storage `hot_base` (vitals_probe.py's mark): the mount
/// itself, or a mount under which it lies, the root only when it is the root itself.
fn holds_hot(hot_base: &str, target: &str) -> bool {
    !hot_base.is_empty()
        && (hot_base == target || (target != "/" && hot_base.starts_with(&format!("{}/", target.trim_end_matches('/')))))
}

/// Python's `str.split(None, max)`: runs of whitespace separate, at most `max` splits, the rest kept whole.
fn split_max(line: &str, max: usize) -> Vec<&str> {
    let mut out = Vec::new();
    let mut rest = line.trim_start();
    while !rest.is_empty() {
        if out.len() == max {
            out.push(rest);
            break;
        }
        match rest.find(char::is_whitespace) {
            Some(at) => {
                out.push(&rest[..at]);
                rest = rest[at..].trim_start();
            }
            None => {
                out.push(rest);
                break;
            }
        }
    }
    out
}

/// vitals_probe.py `gpu_number`: a card's numeric field, None where nvidia-smi has no reading.
fn gpu_number(text: &str) -> Option<Value> {
    let v: f64 = text.trim().parse().ok()?;
    if !v.is_finite() {
        return None;
    }
    Some(if v.fract() == 0.0 { json!(v as i64) } else { json!((v * 100.0).round() / 100.0) })
}

/// the source implementation `collect_nvidia`: (one line per card, one card row per card) from ONE nvidia-smi call.
/// A card name may hold a comma, so the six numbers are read from the right (parts[-5:]). A card nvidia-smi does not
/// answer for is skipped, never a row with a guessed reading.
pub fn nvidia_reading(smi_out: &str) -> (Vec<String>, Vec<Value>) {
    let mut lines: Vec<String> = Vec::new();
    let mut cards: Vec<Value> = Vec::new();
    for row in smi_out.lines() {
        let parts: Vec<String> = row.split(',').map(|p| p.trim().to_string()).collect();
        if parts.len() < 6 {
            continue;
        }
        let name = parts[..parts.len() - 5].join(", ");
        let (util, used, total, temp, power) = (&parts[parts.len() - 5], &parts[parts.len() - 4], &parts[parts.len() - 3], &parts[parts.len() - 2], &parts[parts.len() - 1]);
        lines.push(format!("{name} {}% {}/{}MB", util.trim_end_matches('%'), used, total));
        cards.push(json!({
            "vendor": "nvidia", "name": name,
            "busy_pct": gpu_number(util), "mem_used_mb": gpu_number(used), "mem_total_mb": gpu_number(total),
            "temp_c": gpu_number(temp), "power_w": gpu_number(power),
        }));
    }
    (lines, cards)
}

fn fmt_gpu_num(v: &Value) -> String {
    v.as_f64()
        .filter(|f| f.is_finite())
        .map_or_else(|| "?".to_string(), |f| if f == 0.0 { "0".to_string() } else { format!("{f}") })
}

fn gpu_summary(smi_out: &str, amdgpu_cards: &[Value]) -> (String, Option<Value>, Option<Value>, Vec<Value>) {
    let (mut lines, mut cards) = nvidia_reading(smi_out);
    lines.extend(amdgpu_cards.iter().map(|c| format!(
        "{} {}% {}/{}MB",
        c["name"].as_str().unwrap_or("?"),
        fmt_gpu_num(&c["busy_pct"]),
        fmt_gpu_num(&c["mem_used_mb"]),
        fmt_gpu_num(&c["mem_total_mb"]),
    )));
    cards.extend(amdgpu_cards.iter().cloned());
    let temps: Vec<f64> = cards.iter().filter_map(|c| c["temp_c"].as_f64()).collect();
    let powers: Vec<f64> = cards.iter().filter_map(|c| c["power_w"].as_f64()).collect();
    let temp = temps.iter().fold(None, |acc, &v| Some(if acc.is_none_or(|a| v > a) { v } else { acc.unwrap() }));
    let power = (!powers.is_empty()).then(|| (powers.iter().sum::<f64>() * 100.0).round() / 100.0);
    // temp is int when whole and float when fractional; power is a summed wattage (f64).
    (lines.join(" \u{b7} "), temp.map(|t| if t.fract() == 0.0 { json!(t as i64) } else { json!(t) }), power.map(|p| json!(p)), cards)
}

/// the source implementation `collect_gpu`: (one line per card of any vendor, the hottest card's deg C, the summed
/// watts) from ONE nvidia-smi call plus every amdgpu card the driver's sysfs gives. Several cards: temp is the
/// HOTTEST card and power_w the SUM over the cards that report one. A box with no card reading gets no number at all.
/// `drm_root` and `dev_dri` stand in for /sys/class/drm and /dev/dri in tests.
pub fn gpu_reading(smi_out: &str, drm_root: &Path, dev_dri: &Path) -> (String, Option<Value>, Option<Value>, Vec<Value>) {
    let amd = collect_amdgpu(drm_root, dev_dri);
    gpu_summary(smi_out, &amd)
}

/// the source implementation `sysfs_number`: one sysfs number scaled, or None where the card gives no reading. A
/// value the card does not report is None, never 0 (some card sensors give none for some fields).
fn sysfs_number_text(text: &str, scale: f64) -> Option<Value> {
    let trimmed = text.trim();
    if trimmed.is_empty() {
        return None;
    }
    let v = gpu_number(trimmed)?;
    let f = v.as_f64()? / scale;
    Some(if f.fract() == 0.0 { json!(f as i64) } else { json!((f * 10.0).round() / 10.0) })
}

/// The GPU sysfs roots the card read walks: `FLEET_VITALS_DRM_ROOT` (default /sys/class/drm) and
/// `FLEET_VITALS_DEV_DRI` (default /dev/dri). A test points these at a fixture tree (the source implementation reads
/// PACK_VITALS_DRM_ROOT / PACK_VITALS_DEV_DRI the same way, docs/29-vitals-json-contract.md); an empty override is the
/// default, never a read of the empty string.
fn gpu_sysfs_roots() -> (std::path::PathBuf, std::path::PathBuf) {
    let drm = std::env::var_os("FLEET_VITALS_DRM_ROOT")
        .filter(|v| !v.is_empty())
        .map_or_else(|| Path::new("/sys/class/drm").to_path_buf(), PathBuf::from);
    let dri = std::env::var_os("FLEET_VITALS_DEV_DRI")
        .filter(|v| !v.is_empty())
        .map_or_else(|| Path::new("/dev/dri").to_path_buf(), PathBuf::from);
    (drm, dri)
}

/// The pci.ids files the card name is read from when the driver gives none: `FLEET_VITALS_PCI_IDS`, a colon-separated
/// list (default /usr/share/misc/pci.ids:/usr/share/hwdata/pci.ids, as the source implementation reads it). An empty
/// entry is skipped, as the source's `[p for p in ... if p]` does.
fn pci_ids_files() -> Vec<std::path::PathBuf> {
    std::env::var_os("FLEET_VITALS_PCI_IDS")
        .filter(|v| !v.is_empty())
        .map_or_else(
            || vec!["/usr/share/misc/pci.ids".into(), "/usr/share/hwdata/pci.ids".into()],
            |v| v.to_string_lossy().split(':').filter(|p| !p.is_empty()).map(PathBuf::from).collect(),
        )
}

const PCI_NAME_CACHE_CAP: usize = 128;

struct CachedPciName {
    tick: u64,
    stamps: Vec<Option<fleetd_infra::filecache::FileStamp>>,
    name: Option<String>,
}

#[derive(Default)]
struct PciNameCache {
    tick: u64,
    entries: BTreeMap<(Vec<PathBuf>, String), CachedPciName>,
}

impl PciNameCache {
    fn insert(&mut self, key: (Vec<PathBuf>, String), mut entry: CachedPciName) {
        self.entries.remove(&key);
        while self.entries.len() >= PCI_NAME_CACHE_CAP {
            let Some(oldest) = self
                .entries
                .iter()
                .min_by_key(|(_, e)| e.tick)
                .map(|(k, _)| k.clone())
            else {
                break;
            };
            self.entries.remove(&oldest);
        }
        self.tick = self.tick.wrapping_add(1);
        entry.tick = self.tick;
        self.entries.insert(key, entry);
    }
}

static PCI_NAME_CACHE: OnceLock<Mutex<PciNameCache>> = OnceLock::new();

fn pci_name_cache() -> &'static Mutex<PciNameCache> {
    PCI_NAME_CACHE.get_or_init(|| {
        fleetd_infra::heap::register(|| {
            let r = fleetd_infra::heap::Reading::new(
                "housekeeping.vitals.pci_name_cache",
                "vitals.rs:PCI_NAME_CACHE",
                "stat-keyed pci.ids vendor:device lookup cache for vitals-probe",
            )
            .bound(PCI_NAME_CACHE_CAP);
            let Some(cache) = PCI_NAME_CACHE.get() else {
                return Some(vec![r.entries(0)]);
            };
            Some(vec![r.read(cache, |r, c| r.entries(c.entries.len()))])
        });
        Mutex::new(PciNameCache::default())
    })
}

fn pci_ids_stamps(files: &[PathBuf]) -> (Vec<Option<fleetd_infra::filecache::FileStamp>>, bool) {
    let mut stamps = Vec::with_capacity(files.len());
    let mut all_settled = true;
    for path in files {
        match std::fs::metadata(path) {
            Ok(meta) if meta.is_file() => {
                let (stamp, settled) = fleetd_infra::filecache::meta_stamp(&meta);
                all_settled &= settled;
                stamps.push(Some(stamp));
            }
            _ => stamps.push(None),
        }
    }
    (stamps, all_settled)
}

/// the source implementation `pci_name`: '1002:6860' -> its pci.ids device name, None when unlisted.
fn pci_name(pci_id: &str) -> Option<String> {
    pci_name_in(pci_id, &pci_ids_files())
}

fn pci_name_in(pci_id: &str, files: &[PathBuf]) -> Option<String> {
    let binding = pci_id.to_lowercase();
    let (vendor, device) = binding.split_once(':')?;
    let key = (files.to_vec(), binding.clone());
    let (pre_stamps, settled) = pci_ids_stamps(files);
    if settled {
        if let Ok(mut guard) = pci_name_cache().lock() {
            if let Some(entry) = guard.entries.get(&key) {
                if entry.stamps == pre_stamps {
                    let hit = entry.name.clone();
                    guard.tick = guard.tick.wrapping_add(1);
                    let tick = guard.tick;
                    if let Some(entry_mut) = guard.entries.get_mut(&key) {
                        entry_mut.tick = tick;
                    }
                    return hit;
                }
            }
        }
    }
    let mut found = None;
    'files: for path in files {
        let text = read_bounded(path, 8 << 20);
        if text.is_empty() {
            continue;
        }
        let mut inside = false;
        for line in text.lines() {
            if line.is_empty() || line.starts_with('#') {
                continue;
            }
            if !line.starts_with('\t') {
                if inside {
                    break;
                }
                inside = line.starts_with(&format!("{vendor}  "));
            } else if inside && line.starts_with(&format!("\t{device}  ")) {
                found = Some(line[device.len() + 3..].trim().to_string());
                break 'files;
            }
        }
    }
    let (post_stamps, _) = pci_ids_stamps(files);
    if post_stamps == pre_stamps {
        if let Ok(mut guard) = pci_name_cache().lock() {
            guard.insert(key, CachedPciName { tick: 0, stamps: post_stamps, name: found.clone() });
        }
    }
    found
}

/// Parse merged `fuser` output (`path: pid ...`) against `paths`, resolving each PID's process name via `comm_for_pid`.
fn parse_fuser_output(
    out: &str,
    paths: &[String],
    comm_for_pid: impl Fn(&str) -> Option<String>,
) -> BTreeMap<String, Vec<String>> {
    let mut by_path: BTreeMap<String, Vec<String>> = BTreeMap::new();
    for line in out.lines() {
        let Some((path, rest)) = paths
            .iter()
            .find_map(|p| line.strip_prefix(p.as_str()).and_then(|r| r.strip_prefix(':')).map(|r| (p, r)))
        else {
            continue;
        };
        let entry = by_path.entry(path.clone()).or_default();
        for word in rest.split_whitespace() {
            let pid: String = word.chars().filter(char::is_ascii_digit).collect();
            if pid.is_empty() {
                continue;
            }
            let name = comm_for_pid(&pid)
                .filter(|s| !s.is_empty())
                .unwrap_or_else(|| "?".to_string());
            let label = format!("{name}[{pid}]");
            if !entry.contains(&label) {
                entry.push(label);
            }
        }
    }
    by_path
}

/// the source implementation `render_users`: {render node path: [process]} from ONE fuser call over every amdgpu
/// render node. fuser sees the processes of the probe's own user (root sees all); None when fuser is missing or failed.
fn render_users(paths: &[String]) -> Option<BTreeMap<String, Vec<String>>> {
    if paths.is_empty() {
        return Some(BTreeMap::new());
    }
    let fuser = which_bin("fuser")?;
    let fuser_str = fuser.to_string_lossy();
    // psmisc fuser writes `path:` headers to stderr and PIDs to stdout (flushing between each path); merge stderr into
    // stdout so each line pairs the render node path with its holder PIDs.
    let mut args: Vec<&str> = Vec::with_capacity(paths.len() + 4);
    args.extend(["-c", "f=$1; shift; exec \"$f\" \"$@\" 2>&1", "_", &fuser_str]);
    args.extend(paths.iter().map(String::as_str));
    let (rc, out, _) = run_bounded("sh", &args, None, Duration::from_secs(5));
    if rc != 0 && rc != 1 {
        return None;
    }
    Some(parse_fuser_output(&out, paths, |pid| {
        fleetd_infra::fs::read_no_follow(&Path::new("/proc").join(pid).join("comm"), 256, false)
            .ok()
            .map(|(buf, _)| String::from_utf8_lossy(&buf).trim().to_string())
    }))
}

#[derive(Default)]
struct RawAmdgpuCard {
    dir_name: String,
    slot: String,
    pci_id: String,
    product_name: String,
    gpu_busy_percent: String,
    mem_busy_percent: String,
    mem_info_vram_used: String,
    mem_info_vram_total: String,
    temps: [(String, String); 3],
    power1_average: String,
    power1_input: String,
    fan1_input: String,
    pwm1: String,
    pwm1_max: String,
    render: Vec<String>,
}

/// Turn raw amdgpu sysfs readings (from local sysfs or the remote SSH probe) into schema card objects: sorted by
/// card directory name, deduplicated by PCI slot, with hwmon scaling and render-node holders resolved once.
fn build_amdgpu_cards(
    mut raw_cards: Vec<RawAmdgpuCard>,
    resolve_users: impl FnOnce(&[String]) -> Option<BTreeMap<String, Vec<String>>>,
) -> Vec<Value> {
    if raw_cards.is_empty() {
        return Vec::new();
    }
    // Sort so the slot-dedup keeps the lowest card dir deterministically.
    raw_cards.sort_by(|a, b| a.dir_name.cmp(&b.dir_name));
    let mut seen_slots: BTreeSet<String> = BTreeSet::new();
    raw_cards.retain(|c| seen_slots.insert(c.slot.clone()));

    let mut all_render: Vec<String> = Vec::new();
    for raw in &raw_cards {
        for r in &raw.render {
            if !all_render.contains(r) {
                all_render.push(r.clone());
            }
        }
    }
    let users = resolve_users(&all_render);

    let mut cards: Vec<Value> = Vec::with_capacity(raw_cards.len());
    for raw in raw_cards {
        let mut temps: Map<String, Value> = Map::new();
        let mut temp_c: Option<Value> = None;
        for (idx, (input, label_raw)) in raw.temps.iter().enumerate() {
            if let Some(t) = sysfs_number_text(input, 1000.0) {
                let l = label_raw.trim();
                let label = if l.is_empty() { format!("temp{}", idx + 1) } else { l.to_string() };
                temps.insert(label, t.clone());
                let t_f = t.as_f64().unwrap_or(0.0);
                if temp_c.as_ref().and_then(Value::as_f64).is_none_or(|cur_f| t_f > cur_f) {
                    temp_c = Some(t);
                }
            }
        }
        let power_w = sysfs_number_text(&raw.power1_average, 1_000_000.0)
            .or_else(|| sysfs_number_text(&raw.power1_input, 1_000_000.0));
        let fan_rpm = sysfs_number_text(&raw.fan1_input, 1.0);
        let fan_pct = (|| {
            let pwm = sysfs_number_text(&raw.pwm1, 1.0)?;
            let max = sysfs_number_text(&raw.pwm1_max, 1.0)?;
            let (a, m) = (pwm.as_f64()?, max.as_f64()?);
            (m > 0.0).then(|| json!((100.0 * a / m).round() as i64))
        })();
        let p = raw.product_name.trim();
        let name_text = if !p.is_empty() {
            p.to_string()
        } else {
            pci_name(&raw.pci_id).unwrap_or_else(|| format!("AMD {}", raw.pci_id))
        };
        let procs = match users.as_ref() {
            Some(m) => Value::Array(
                raw.render
                    .iter()
                    .flat_map(|r| m.get(r).into_iter().flatten().cloned())
                    .map(Value::String)
                    .collect(),
            ),
            None => Value::Null,
        };
        cards.push(json!({
            "vendor": "amdgpu",
            "name": name_text,
            "slot": raw.slot,
            "pci_id": raw.pci_id,
            "busy_pct": sysfs_number_text(&raw.gpu_busy_percent, 1.0),
            "mem_busy_pct": sysfs_number_text(&raw.mem_busy_percent, 1.0),
            "mem_used_mb": sysfs_number_text(&raw.mem_info_vram_used, 1_048_576.0),
            "mem_total_mb": sysfs_number_text(&raw.mem_info_vram_total, 1_048_576.0),
            "temp_c": temp_c,
            "temps": Value::Object(temps),
            "power_w": power_w,
            "fan_rpm": fan_rpm,
            "fan_pct": fan_pct,
            "procs": procs,
        }));
    }
    cards
}

/// the source implementation `collect_amdgpu`: one card row per amdgpu card, read from the driver's own sysfs files
/// (no rocm-smi). A reading the card does not give is None, never a 0. `drm_root` and `dev_dri` stand in for
/// /sys/class/drm and /dev/dri in tests; `pci_ids` names the pci.ids files to name a card the driver gives no name.
pub fn collect_amdgpu(drm_root: &Path, dev_dri: &Path) -> Vec<Value> {
    let mut names: Vec<String> = match fs::read_dir(drm_root) {
        Ok(entries) => entries
            .flatten()
            .map(|e| e.file_name().to_string_lossy().into_owned())
            .filter(|n| n.starts_with("card") && n[4..].bytes().all(|b| b.is_ascii_digit()) && !n[4..].is_empty())
            .collect(),
        Err(_) => return Vec::new(),
    };
    names.sort();
    let mut seen_slots: BTreeSet<String> = BTreeSet::new();
    let mut raw_cards: Vec<RawAmdgpuCard> = Vec::new();
    for name in names {
        let dev = drm_root.join(&name).join("device");
        let uevent = read_bounded(&dev.join("uevent"), 4096);
        let mut driver = String::new();
        let mut pci_slot = String::new();
        let mut pci_id = String::new();
        for line in uevent.lines() {
            if let Some((k, v)) = line.split_once('=') {
                match k {
                    "DRIVER" => driver = v.to_string(),
                    "PCI_SLOT_NAME" => pci_slot = v.to_string(),
                    "PCI_ID" => pci_id = v.to_string(),
                    _ => {}
                }
            }
        }
        if driver != "amdgpu" || !seen_slots.insert(pci_slot.clone()) {
            continue;
        }
        let hwmon = fs::read_dir(dev.join("hwmon")).ok().and_then(|entries| {
            entries.flatten().map(|e| e.path()).find(|p| p.is_dir())
        });
        let read_hw = |file: &str| hwmon.as_ref().map_or_else(String::new, |hw| read_bounded(&hw.join(file), 64));
        let render: Vec<String> = fs::read_dir(dev.join("drm")).ok().map(|entries| {
            entries
                .flatten()
                .map(|e| e.file_name().to_string_lossy().into_owned())
                .filter(|n| n.starts_with("renderD"))
                .map(|n| dev_dri.join(n).to_string_lossy().into_owned())
                .collect()
        }).unwrap_or_default();
        raw_cards.push(RawAmdgpuCard {
            dir_name: name,
            slot: pci_slot,
            pci_id,
            product_name: read_bounded(&dev.join("product_name"), 256),
            gpu_busy_percent: read_bounded(&dev.join("gpu_busy_percent"), 64),
            mem_busy_percent: read_bounded(&dev.join("mem_busy_percent"), 64),
            mem_info_vram_used: read_bounded(&dev.join("mem_info_vram_used"), 64),
            mem_info_vram_total: read_bounded(&dev.join("mem_info_vram_total"), 64),
            temps: [
                (read_hw("temp1_input"), read_hw("temp1_label")),
                (read_hw("temp2_input"), read_hw("temp2_label")),
                (read_hw("temp3_input"), read_hw("temp3_label")),
            ],
            power1_average: read_hw("power1_average"),
            power1_input: read_hw("power1_input"),
            fan1_input: read_hw("fan1_input"),
            pwm1: read_hw("pwm1"),
            pwm1_max: read_hw("pwm1_max"),
            render,
        });
    }
    build_amdgpu_cards(raw_cards, render_users)
}

/// Parse the `@@vitals:amdgpu` section emitted by [`remote_probe_script`] into the same card rows [`collect_amdgpu`] produces.
pub fn parse_remote_amdgpu(section: &str) -> Vec<Value> {
    let mut raw_cards: Vec<RawAmdgpuCard> = Vec::new();
    let mut fuser_rc: Option<i32> = None;
    let mut fuser_out = String::new();
    let mut comms: BTreeMap<String, String> = BTreeMap::new();
    for raw_line in section.lines() {
        let line = raw_line.trim_end_matches('\r');
        let Some((tag, rest)) = line.split_once('\t') else { continue };
        match tag {
            "card" => {
                raw_cards.push(RawAmdgpuCard { dir_name: rest.trim().to_string(), ..Default::default() });
            }
            "f" => {
                let Some(card) = raw_cards.last_mut() else { continue };
                let Some((k, v)) = rest.split_once('\t') else { continue };
                let val = v.trim().to_string();
                match k {
                    "slot" => card.slot = val,
                    "pci_id" => card.pci_id = val,
                    "product_name" => card.product_name = val,
                    "gpu_busy_percent" => card.gpu_busy_percent = val,
                    "mem_busy_percent" => card.mem_busy_percent = val,
                    "mem_info_vram_used" => card.mem_info_vram_used = val,
                    "mem_info_vram_total" => card.mem_info_vram_total = val,
                    "temp1_input" => card.temps[0].0 = val,
                    "temp1_label" => card.temps[0].1 = val,
                    "temp2_input" => card.temps[1].0 = val,
                    "temp2_label" => card.temps[1].1 = val,
                    "temp3_input" => card.temps[2].0 = val,
                    "temp3_label" => card.temps[2].1 = val,
                    "power1_average" => card.power1_average = val,
                    "power1_input" => card.power1_input = val,
                    "fan1_input" => card.fan1_input = val,
                    "pwm1" => card.pwm1 = val,
                    "pwm1_max" => card.pwm1_max = val,
                    _ => {}
                }
            }
            "r" => {
                if let Some(card) = raw_cards.last_mut() {
                    let path = rest.trim();
                    if !path.is_empty() && !card.render.iter().any(|p| p == path) {
                        card.render.push(path.to_string());
                    }
                }
            }
            "fuser_rc" => {
                fuser_rc = rest.trim().parse::<i32>().ok();
            }
            "u" => {
                fuser_out.push_str(rest);
                fuser_out.push('\n');
            }
            "c" => {
                if let Some((pid, comm)) = rest.split_once('\t') {
                    let pid = pid.trim();
                    let comm = comm.trim();
                    if !pid.is_empty() && !comm.is_empty() {
                        comms.insert(pid.to_string(), comm.to_string());
                    }
                }
            }
            _ => {}
        }
    }
    build_amdgpu_cards(raw_cards, |paths| {
        if paths.is_empty() {
            return Some(BTreeMap::new());
        }
        if !matches!(fuser_rc, Some(0 | 1)) {
            return None;
        }
        Some(parse_fuser_output(&fuser_out, paths, |pid| comms.get(pid).cloned()))
    })
}

/// the source implementation `age_hm`: left_s as "2h16m" / "45m" — age_m_hm's own rule (no seconds word).
fn age_hm(left_s: i64) -> String {
    fleetd_infra::time::age_m_hm(left_s as f64)
}

/// the source implementation `load_card_bookings`: the fab booking on each host whose purpose declares cards
/// (`fab book HOST ... --purpose "cards=mi25 ..."`), read once per run from `fab book list`. A failed read gives
/// none, never a guess. Returns {host: {id, holder, state, left_s, left, started, yielded, purpose, cards}}, the host's first
/// card booking, with each further one in its `also` list (one node may have a booking for each of its cards).
pub fn load_card_bookings(fab_cli: &str, cwd: Option<&Path>) -> BTreeMap<String, Value> {
    let mut out = BTreeMap::new();
    let Some(fab) = which_bin(fab_cli) else { return out };
    let mut cmd = Command::new(&fab);
    cmd.args(["book", "list"]);
    if let Some(dir) = cwd {
        cmd.current_dir(dir);
    }
    let got = match fleetd_infra::child::capped(&mut cmd, None, Duration::from_secs(10), 1 << 20) {
        Ok(got) if got.finished() && got.code().unwrap_or(1) == 0 => got,
        _ => return out,
    };
    let text = got.out_text();
    for line in text.lines() {
        let Some(rest) = line.strip_prefix("BOOKED ") else { continue };
        let (head, purpose) = match rest.split_once("  purpose: ") {
            Some((h, p)) => (h, p.to_string()),
            None => (rest, String::new()),
        };
        let mut it = head.split_whitespace();
        let host = it.next().unwrap_or("");
        let state = it.next().unwrap_or("");
        let mut holder = String::new();
        let mut left_s: Option<i64> = None;
        let mut id = String::new();
        let mut started = false;
        let mut yielded = false;
        let mut prev = "";
        for word in it {
            if let Some(h) = word.strip_prefix("holder=") {
                holder = h.to_string();
            } else if let Some(i) = word.strip_prefix("book=") {
                id = i.to_string();
            } else if word == "started" {
                started = true;
            } else if word == "yielded" {
                yielded = true;
            } else if prev == "(in" {
                if let Some(hm) = word.strip_suffix(')') {
                    // fab book list's "(in %dh%02dm)" (go hoursLeft): the token is "2h16m)" after "(in ".
                    if let Some((h, rest_m)) = hm.split_once('h') {
                        if let Some((m, _)) = rest_m.split_once('m') {
                            if let (Ok(hh), Ok(mm)) = (h.parse::<i64>(), m.parse::<i64>()) {
                                left_s = Some(hh * 3600 + mm * 60);
                            }
                        }
                    } else if let Some((m, _)) = hm.split_once('m') {
                        if let Ok(mm) = m.parse::<i64>() {
                            left_s = Some(mm * 60);
                        }
                    }
                }
            }
            prev = word;
        }
        let cards: Vec<String> = purpose
            .split_whitespace()
            .find_map(|w| w.strip_prefix("cards="))
            .map(|c| c.split(',').filter(|s| !s.is_empty()).map(str::to_string).collect())
            .unwrap_or_default();
        if host.is_empty() || cards.is_empty() {
            continue;
        }
        let booking = json!({
            "id": id, "holder": holder, "state": state, "left_s": left_s,
            "left": left_s.map(age_hm), "started": started, "yielded": yielded,
            "purpose": purpose, "cards": cards,
        });
        match out.get_mut(host) {
            None => { out.insert(host.to_string(), booking); }
            Some(first) => match first.get_mut("also").and_then(Value::as_array_mut) {
                Some(also) => also.push(booking),
                None => first["also"] = json!([booking]),
            },
        }
    }
    out
}

/// One bounded child's stdout, None when it could not answer (vitals_probe.py `child`).
fn probe_child(argv: &[impl AsRef<std::ffi::OsStr>], timeout_s: i64) -> Option<String> {
    let mut cmd = Command::new(&argv[0]);
    cmd.args(&argv[1..]);
    let got = fleetd_infra::child::bounded(&mut cmd, None, Duration::from_secs(timeout_s.max(1) as u64)).ok()?;
    got.ok().then(|| got.out_text())
}

/// The online CPU count (os.sysconf("SC_NPROCESSORS_ONLN")) from the kernel's online list, `0-7,16-23` style.
fn online_cpus(list: &str) -> i64 {
    list.trim()
        .split(',')
        .filter(|r| !r.is_empty())
        .map(|r| match r.split_once('-') {
            Some((a, b)) => b.parse::<i64>().unwrap_or(0) - a.parse::<i64>().unwrap_or(0) + 1,
            None => i64::from(r.parse::<i64>().is_ok()),
        })
        .sum()
}

/// What one box said about itself, before it becomes a payload: the same reads whether this process made them
/// (probe_local_box) or the box made them and sent them back over ssh (probe_remote_box_with).
#[derive(Debug, Clone, Default)]
pub struct BoxReading {
    /// `FAB_HOT_BASE`, else `$HOME/fab`: the build storage its disks mark.
    pub hot_base: String,
    /// /proc/mounts.
    pub mounts: String,
    /// `df -B1 -T -P -x TYPE...`'s stdout, empty when df could not answer.
    pub df: String,
    /// `lsblk`'s rows of whole drives (DRIVES_ARGV), empty when it could not answer.
    pub drives: String,
    /// /proc/meminfo.
    pub meminfo: String,
    /// /proc/loadavg.
    pub loadavg: String,
    /// /sys/devices/system/cpu/online.
    pub cpus_online: String,
    /// nvidia-smi's csv rows, empty on a box with no NVIDIA card.
    pub smi: String,
    /// The remote probe's amdgpu sysfs section (`@@vitals:amdgpu`), empty on a box with no amdgpu card or for local reads.
    pub amdgpu: String,
    /// The claim file's text, empty when there is none.
    pub claim: String,
    /// The box's $HOME, against which fab's relative hot path (`fabd-rb/hot`) is read.
    pub home: String,
    /// Local sysfs roots for amdgpu cards: Some((drm_root, dev_dri)) for probe_local_box, None for remote ssh readings.
    pub gpu_roots: Option<(PathBuf, PathBuf)>,
}

/// The df argv for `types`: `df -x` takes one fixed type name per flag, so every excluded type is passed by name; the
/// type check in disks() is a second gate, so a df that ignores a flag still cannot put a FUSE mount in the document.
fn df_argv(types: &[String]) -> Vec<&str> {
    let mut df: Vec<&str> = vec!["df", "-B1", "-T", "-P"];
    for t in types {
        df.push("-x");
        df.push(t);
    }
    df
}

/// One box's whole payload (vitals_probe.py `payload`) from its reading: disks from its df under the mount table's
/// exclusions, live specs from meminfo, loadavg, the online CPU list and nvidia-smi, and its claim.
pub fn payload_from_reading(settings: &VitalsSettings, r: &BoxReading) -> Map<String, Value> {
    let table = mount_table(&r.mounts);
    let types = excluded_types(&settings.excluded_fs_types, &table);
    let filesystems = disks(&r.hot_base, &types, &table, &r.df);
    let mut mem: BTreeMap<String, u64> = BTreeMap::new();
    for line in r.meminfo.lines() {
        if let Some((key, rest)) = line.split_once(':') {
            if let Some(Ok(n)) = rest.split_whitespace().next().map(str::parse::<u64>) {
                mem.insert(key.to_string(), n * 1024);
            }
        }
    }
    let (total, free) = (mem.get("MemTotal").copied().unwrap_or(0), mem.get("MemAvailable").copied().unwrap_or(0));
    let (display, temp, power_w, cards) = match &r.gpu_roots {
        Some((drm_root, dev_dri)) => gpu_reading(&r.smi, drm_root, dev_dri),
        None => {
            let amd = parse_remote_amdgpu(&r.amdgpu);
            gpu_summary(&r.smi, &amd)
        }
    };
    let load: f64 = r.loadavg.split_whitespace().next().and_then(|s| s.parse().ok()).unwrap_or(0.0);
    let root_free = filesystems.iter().find(|d| d["mount"] == "/").and_then(|d| d["free"].as_str()).unwrap_or("?").to_string();
    let mut specs = json_obj(json!({
        "threads": online_cpus(&r.cpus_online),
        "ram_gb": if total > 0 { (total as f64 / (1u64 << 30) as f64).round_ties_even() as i64 } else { 0 },
        "ram_free": if free > 0 { human_bytes(free as f64) } else { "?".to_string() },
        "load": format!("{load:.2}"),
        "gpu": display,
        "disk_free": root_free,
    }));
    if let Some(t) = temp { specs.insert("temp".into(), t); }
    if let Some(w) = power_w { specs.insert("power_w".into(), json!(w)); }
    if !cards.is_empty() { specs.insert("gpu_cards".into(), Value::Array(cards)); }
    let claim = r.claim.trim();
    let held = drives(&r.drives);
    if !held.is_empty() { specs.insert("drives".into(), Value::Array(held)); }
    json_obj(json!({
        "jobs": [],
        "disks": filesystems,
        "hot_base": r.hot_base,
        "home": r.home,
        "live_specs": Value::Object(specs),
        "claim": if claim.is_empty() { "free" } else { claim },
    }))
}

const SMI_QUERY: [&str; 3] =
    ["nvidia-smi", "--query-gpu=name,utilization.gpu,memory.used,memory.total,temperature.gpu,power.draw", "--format=csv,noheader,nounits"];

const DRIVES_ARGV: [&str; 7] = ["lsblk", "-b", "-d", "-n", "-P", "-o", "NAME,TYPE,SIZE,ROTA,TRAN,MODEL"];

/// The nvidia-smi argv the local probe runs: `FLEET_VITALS_SMI_BIN` names the binary (default nvidia-smi). A test points
/// it at a path that cannot answer so the box reads no NVIDIA card (the source implementation reads the binary off PATH,
/// so a test sandbox has none); the flags stay the source's six fields.
fn smi_argv() -> Vec<String> {
    let bin = std::env::var_os("FLEET_VITALS_SMI_BIN")
        .filter(|v| !v.is_empty())
        .unwrap_or_else(|| std::ffi::OsString::from("nvidia-smi"));
    let mut argv = vec![bin.to_string_lossy().into_owned()];
    argv.extend(SMI_QUERY[1..].iter().map(|s| s.to_string()));
    argv
}

/// This box's whole reading, read in process: `FAB_HOT_BASE` (else `$HOME/fab`) names the build storage its disks
/// mark, `vitals.claim_file` its claim, `vitals.excluded_fs_types` the types never stat'd.
pub fn probe_local_box(settings: &VitalsSettings) -> Map<String, Value> {
    let home = std::env::var("HOME").unwrap_or_default();
    let hot_base = std::env::var("FAB_HOT_BASE").ok().filter(|s| !s.is_empty()).unwrap_or_else(|| format!("{home}/fab"));
    let mounts = read_bounded(Path::new("/proc/self/mounts"), PROBE_READ_BYTES * 4);
    let types = excluded_types(&settings.excluded_fs_types, &mount_table(&mounts));
    let reading = BoxReading {
        hot_base,
        home,
        df: probe_child(&df_argv(&types), settings.probe_timeout_s).unwrap_or_default(),
        drives: probe_child(&DRIVES_ARGV, settings.probe_timeout_s).unwrap_or_default(),
        mounts,
        meminfo: read_bounded(Path::new("/proc/meminfo"), PROBE_READ_BYTES),
        loadavg: read_bounded(Path::new("/proc/loadavg"), 256),
        cpus_online: read_bounded(Path::new("/sys/devices/system/cpu/online"), 4096),
        smi: probe_child(&smi_argv(), settings.probe_timeout_s).unwrap_or_default(),
        amdgpu: String::new(),
        claim: if settings.claim_file.is_empty() {
            String::new()
        } else {
            read_bounded(&expand_path(&settings.claim_file, None), 256)
        },
        gpu_roots: Some(gpu_sysfs_roots()),
    };
    payload_from_reading(settings, &reading)
}

/// The marker that opens each section of the remote probe's answer (`@@vitals:df`, ...); `@@vitals:end` closes it, so a
/// cut answer is told from a whole one.
const SECTION: &str = "@@vitals:";

/// One shell word, single-quoted (`'` itself as `'\''`): the probe's settings reach the box inside the script on its
/// stdin, never through ssh's command line.
fn sh_quote(word: &str) -> String {
    format!("'{}'", word.replace('\'', "'\\''"))
}

pub fn remote_probe_script(settings: &VitalsSettings) -> String {
    let child_s = (settings.probe_timeout_s / 3).max(1);
    let fuser_s = ((settings.probe_timeout_s - 2 * child_s) / 2).max(1);
    let named: Vec<String> = settings
        .excluded_fs_types
        .iter()
        .map(|t| t.trim().to_lowercase())
        .filter(|t| !t.is_empty())
        .map(|t| format!("-x {}", sh_quote(&t)))
        .collect();
    let claim = match settings.claim_file.as_str() {
        "" => String::new(),
        "~" => "\"$HOME\"".to_string(),
        c if c.starts_with("~/") => format!("\"$HOME\"/{}", sh_quote(&c[2..])),
        c => sh_quote(c),
    };
    let smi = SMI_QUERY.iter().map(|w| sh_quote(w)).collect::<Vec<_>>().join(" ");
    format!(
        "T=; TF=; command -v timeout >/dev/null 2>&1 && T='timeout {child_s}' && TF='timeout {fuser_s}'\n\
         echo '{SECTION}hot_base'; printf '%s\\n' \"${{FAB_HOT_BASE:-$HOME/fab}}\"\n\
         echo '{SECTION}home'; printf '%s\\n' \"$HOME\"\n\
         echo '{SECTION}mounts'; cat /proc/mounts 2>/dev/null\n\
         set -- -B1 -T -P {named}\n\
         for t in $(awk '$3 ~ /^fuse\\./ {{print $3}}' /proc/mounts 2>/dev/null | sort -u); do set -- \"$@\" -x \"$t\"; done\n\
         echo '{SECTION}df'; $T df \"$@\" 2>/dev/null\n\
         echo '{SECTION}drives'; $T {drives} 2>/dev/null\n\
         echo '{SECTION}meminfo'; cat /proc/meminfo 2>/dev/null\n\
         echo '{SECTION}loadavg'; cat /proc/loadavg 2>/dev/null\n\
         echo '{SECTION}cpus_online'; cat /sys/devices/system/cpu/online 2>/dev/null\n\
         echo '{SECTION}smi'; command -v nvidia-smi >/dev/null 2>&1 && $T {smi} 2>/dev/null\n\
         echo '{SECTION}amdgpu'\n\
         drm=${{FLEET_VITALS_DRM_ROOT:-/sys/class/drm}}; dri=${{FLEET_VITALS_DEV_DRI:-/dev/dri}}; set --\n\
         for c in \"$drm\"/card*; do\n\
           [ -d \"$c/device\" ] || continue\n\
           b=${{c##*/}}; n=${{b#card}}; case \"$n\" in ''|*[!0-9]*) continue ;; esac\n\
           d=$c/device; [ -r \"$d/uevent\" ] || continue\n\
           drv=; slot=; pci=\n\
           while IFS='=' read -r k v || [ -n \"$k\" ]; do\n\
             case \"$k\" in DRIVER) drv=$v ;; PCI_SLOT_NAME) slot=$v ;; PCI_ID) pci=$v ;; esac\n\
           done < \"$d/uevent\"\n\
           [ \"$drv\" = amdgpu ] || continue\n\
           printf 'card\\t%s\\n' \"$b\"; printf 'f\\tslot\\t%s\\n' \"$slot\"; printf 'f\\tpci_id\\t%s\\n' \"$pci\"\n\
           for k in product_name gpu_busy_percent mem_busy_percent mem_info_vram_used mem_info_vram_total; do\n\
             if [ -r \"$d/$k\" ]; then v=; IFS= read -r v < \"$d/$k\" 2>/dev/null || :; [ -n \"$v\" ] && printf 'f\\t%s\\t%s\\n' \"$k\" \"$v\"; fi\n\
           done\n\
           hw=; for h in \"$d\"/hwmon/*; do if [ -d \"$h\" ]; then hw=$h; break; fi; done\n\
           if [ -n \"$hw\" ]; then\n\
             for k in temp1_input temp1_label temp2_input temp2_label temp3_input temp3_label power1_average power1_input fan1_input pwm1 pwm1_max; do\n\
               if [ -r \"$hw/$k\" ]; then v=; IFS= read -r v < \"$hw/$k\" 2>/dev/null || :; [ -n \"$v\" ] && printf 'f\\t%s\\t%s\\n' \"$k\" \"$v\"; fi\n\
             done\n\
           fi\n\
           for rn in \"$d\"/drm/renderD*; do\n\
             [ -e \"$rn\" ] || continue\n\
             rp=$dri/${{rn##*/}}; printf 'r\\t%s\\n' \"$rp\"; set -- \"$@\" \"$rp\"\n\
           done\n\
         done\n\
         if [ \"$#\" -gt 0 ] && command -v fuser >/dev/null 2>&1; then\n\
           fo=$($TF fuser \"$@\" 2>&1); frc=$?\n\
           printf 'fuser_rc\\t%s\\n' \"$frc\"\n\
           if [ \"$frc\" -eq 0 ] || [ \"$frc\" -eq 1 ]; then\n\
             printf '%s\\n' \"$fo\" | while IFS= read -r fl; do [ -n \"$fl\" ] && printf 'u\\t%s\\n' \"$fl\"; done\n\
             pids=$(printf '%s\\n' \"$fo\" | awk 'index($0,\":\")>0{{sub(/^.*:/,\"\");for(i=1;i<=NF;i++){{p=$i;gsub(/[^0-9]/,\"\",p);if(p!=\"\")print p}}}}' | sort -u)\n\
             for p in $pids; do\n\
               if [ -r \"/proc/$p/comm\" ]; then cm=; IFS= read -r cm < \"/proc/$p/comm\" 2>/dev/null || :; [ -n \"$cm\" ] && printf 'c\\t%s\\t%s\\n' \"$p\" \"$cm\"; fi\n\
             done\n\
           fi\n\
         fi\n\
         echo '{SECTION}claim'; c={claim}; [ -n \"$c\" ] && head -c 256 \"$c\" 2>/dev/null\n\
         echo '{SECTION}end'\n\
         exit 0\n",
        named = named.join(" "),
        drives = DRIVES_ARGV.join(" "),
    )
}

/// The remote probe's answer split back into a reading, or None when it was cut before its end marker.
pub fn parse_remote_reading(out: &str) -> Option<BoxReading> {
    let mut r = BoxReading::default();
    let mut current: Option<&mut String> = None;
    let mut ended = false;
    for line in out.split_inclusive('\n') {
        if let Some(name) = line.strip_prefix(SECTION) {
            current = match name.trim_end() {
                "hot_base" => Some(&mut r.hot_base),
                "home" => Some(&mut r.home),
                "mounts" => Some(&mut r.mounts),
                "df" => Some(&mut r.df),
                "drives" => Some(&mut r.drives),
                "meminfo" => Some(&mut r.meminfo),
                "loadavg" => Some(&mut r.loadavg),
                "cpus_online" => Some(&mut r.cpus_online),
                "smi" => Some(&mut r.smi),
                "amdgpu" => Some(&mut r.amdgpu),
                "claim" => Some(&mut r.claim),
                "end" => {
                    ended = true;
                    None
                }
                _ => None,
            };
            continue;
        }
        if let Some(buf) = current.as_deref_mut() {
            buf.push_str(line);
        }
    }
    r.hot_base = r.hot_base.trim().to_string();
    r.home = r.home.trim().to_string();
    ended.then_some(r)
}

/// One run of the remote probe: (rc, stdout, stderr) of `argv` with `stdin` fed and `timeout` as its whole bound; rc
/// 124 when it missed the bound, as run_bounded reports it.
pub type RemoteRun<'a> = &'a (dyn Fn(&[String], &[u8], Duration) -> (i32, String, String) + Sync);

/// The ssh runner the collect pass uses: one bounded child; a child that could not start says why on its stderr.
pub fn ssh_run(argv: &[String], stdin: &[u8], timeout: Duration) -> (i32, String, String) {
    let Some((program, args)) = argv.split_first() else { return (127, String::new(), "empty vitals.ssh_argv".into()) };
    let mut cmd = Command::new(program);
    cmd.args(args);
    match fleetd_infra::child::capped(&mut cmd, Some(stdin), timeout, 16 << 20) {
        Err(e) => (127, String::new(), format!("{program} could not start: {e}")),
        Ok(got) if !got.finished() => (124, String::new(), String::new()),
        Ok(got) => (got.code().unwrap_or(1), got.out_text(), got.err_text()),
    }
}

fn probe_error(why: String) -> Map<String, Value> {
    json_obj(json!({ "probe_error": why }))
}

pub fn probe_remote_box_with(settings: &VitalsSettings, host: &str, run: RemoteRun) -> Map<String, Value> {
    if host.is_empty() || host.starts_with('-') || host.chars().any(|c| c.is_whitespace() || c.is_control()) {
        return probe_error(format!("not probed: {host:?} is no ssh host name"));
    }
    if settings.ssh_argv.is_empty() {
        return probe_error(format!("not probed: {SSH_KEY} is empty"));
    }
    let mut argv = settings.ssh_argv.clone();
    argv.extend([host.to_string(), "sh".into(), "-s".into()]);
    let script = remote_probe_script(settings);
    let (rc, out, err) = run(&argv, script.as_bytes(), Duration::from_secs(settings.probe_timeout_s.max(1) as u64));
    if rc == 124 {
        return json_obj(json!({ "probe_timeout_s": settings.probe_timeout_s }));
    }
    let said = err.lines().rev().find(|l| !l.trim().is_empty()).unwrap_or("").trim();
    if rc != 0 {
        return probe_error(format!("{} {host} exited {rc}: {}", argv[0], if said.is_empty() { "no stderr" } else { said }));
    }
    match parse_remote_reading(&out) {
        Some(reading) => payload_from_reading(settings, &reading),
        None => probe_error(format!("{} {host} answered without the probe's end marker ({} bytes)", argv[0], out.len())),
    }
}

/// One box's reading: this box in process, any other over ssh.
pub fn probe_box(settings: &VitalsSettings, host: &str) -> Map<String, Value> {
    if host == short_hostname() {
        probe_local_box(settings)
    } else {
        probe_remote_box_with(settings, host, &ssh_run)
    }
}

/// Fab cluster inventory snapshot passed into vitals collection.
#[derive(Debug, Clone, Default)]
pub struct FabSnapshot {
    pub nodes: Vec<Map<String, Value>>,
    pub capacity: BTreeMap<String, Map<String, Value>>,
    /// Each node's build storage as `fab nodes --json` names it (`hot.path`, else `hot_dir`, else `node_root`): absolute,
    /// or relative to the box's $HOME (`fabd-rb/hot`). A box fab names none for keeps FAB_HOT_BASE, else $HOME/fab.
    pub hot: BTreeMap<String, String>,
    /// The fleet's fab queue (parse_fab_queue); the document's `fab_queue`.
    pub queue: Map<String, Value>,
}

impl FabSnapshot {
    /// Read the fab nodes named in `aliases` (fab's `local`) as this box `me`: their node row, capacity and hot path
    /// move onto `me`, so the document carries one row for this box, probed in process, and nothing ssh's to an alias.
    /// Where `me` already has a fab row of its own, the alias's row goes and `me`'s stands.
    pub fn alias_self(mut self, aliases: &[String], me: &str) -> FabSnapshot {
        let is_alias = |h: &str| h != me && aliases.iter().any(|a| a == h);
        let mut have_me = self.nodes.iter().any(|n| n.get("host").and_then(Value::as_str) == Some(me));
        self.nodes.retain_mut(|n| {
            if !n.get("host").and_then(Value::as_str).is_some_and(is_alias) {
                return true;
            }
            if have_me {
                return false;
            }
            n.insert("host".into(), Value::String(me.to_string()));
            have_me = true;
            true
        });
        for alias in aliases.iter().filter(|a| is_alias(a)) {
            if let Some(cap) = self.capacity.remove(alias) {
                self.capacity.entry(me.to_string()).or_insert(cap);
            }
            if let Some(hot) = self.hot.remove(alias) {
                self.hot.entry(me.to_string()).or_insert(hot);
            }
        }
        self
    }
}

/// `fab nodes --json`'s build storage per node (FabSnapshot::hot); None when the text is no JSON array (an older fab's
/// table).
pub fn parse_fab_hot(text: &str) -> Option<BTreeMap<String, String>> {
    let Ok(Value::Array(rows)) = serde_json::from_str::<Value>(text) else { return None };
    let text_of = |v: Option<&Value>| v.and_then(Value::as_str).map(str::trim).filter(|s| !s.is_empty()).map(str::to_owned);
    Some(
        rows.iter()
            .filter_map(Value::as_object)
            .filter_map(|r| {
                let host = text_of(r.get("host"))?;
                let hot = text_of(r.get("hot").and_then(|h| h.get("path")))
                    .or_else(|| text_of(r.get("hot_dir")))
                    .or_else(|| text_of(r.get("node_root")))?;
                Some((host, hot))
            })
            .collect(),
    )
}

/// Mark the payload's build storage from fab's own listing: `hot` (relative to the box's $HOME when it is not
/// absolute) becomes the payload's hot_base and each disk's fab_hot is judged against it.
fn mark_fab_hot(payload: &mut Map<String, Value>, hot: &str) {
    let home = payload.get("home").and_then(Value::as_str).unwrap_or("").trim_end_matches('/').to_string();
    let hot_base = if hot.starts_with('/') {
        match hot.trim_end_matches('/') {
            "" => "/".to_string(),
            trimmed => trimmed.to_string(),
        }
    } else if home.is_empty() {
        return;
    } else {
        format!("{home}/{}", hot.trim_end_matches('/'))
    };
    if let Some(Value::Array(disks)) = payload.get_mut("disks") {
        for d in disks.iter_mut().filter_map(Value::as_object_mut) {
            if d.contains_key("fab_hot") {
                let on = d.get("mount").and_then(Value::as_str).is_some_and(|m| holds_hot(&hot_base, m));
                d.insert("fab_hot".into(), Value::Bool(on));
            }
        }
    }
    payload.insert("hot_base".into(), Value::String(hot_base));
}

/// Collect the schema-1 vitals document using an injectable local/remote prober. `bookings` is the fab booking per host
/// whose purpose declares cards (`fab book list` read once per run); it attaches to the node as `card_booking`.
pub fn collect_with<P>(
    state_root: &Path,
    fab_home: &Path,
    now_s: i64,
    keep: bool,
    fab: FabSnapshot,
    probe: P,
    bookings: BTreeMap<String, Value>,
) -> Value
where
    P: Fn(&str) -> Map<String, Value> + Sync,
{
    let FabSnapshot {
        nodes: fab_nodes,
        capacity,
        hot,
        queue,
    } = fab;
    let me = short_hostname();
    let fab_hosts: BTreeSet<String> = fab_nodes
        .iter()
        .filter_map(|n| n.get("host").and_then(Value::as_str).map(String::from))
        .collect();

    let mut payloads: BTreeMap<String, Map<String, Value>> = BTreeMap::new();
    let mut targets: Vec<String> = Vec::new();
    for row in &fab_nodes {
        let Some(host) = row.get("host").and_then(Value::as_str) else {
            continue;
        };
        if row
            .get("probe_deferred")
            .and_then(Value::as_bool)
            .unwrap_or(false)
        {
            let mut m = Map::new();
            m.insert(
                "probe_deferred".into(),
                Value::String("held; fab node not probed".into()),
            );
            payloads.insert(host.to_string(), m);
        } else if row.get("up").and_then(Value::as_bool).unwrap_or(false) {
            targets.push(host.to_string());
        }
    }
    if !fab_hosts.contains(&me) {
        targets.push(me.clone());
    }
    let probe = &probe;
    let answers: Vec<(String, Map<String, Value>)> = std::thread::scope(|scope| {
        let running: Vec<_> = targets.into_iter().map(|host| { let h = host.clone(); (host, scope.spawn(move || fleetd_infra::dutyio::fold("vitals-probe", || probe(&h)))) }).collect();
        running
            .into_iter()
            .map(|(host, h)| {
                let payload = h.join().unwrap_or_else(|_| json_obj(json!({ "probe_error": "the probe of this box panicked" })));
                (host, payload)
            })
            .collect()
    });
    payloads.extend(answers);
    for (host, path) in &hot {
        if let Some(p) = payloads.get_mut(host).filter(|p| p.contains_key("disks")) {
            mark_fab_hot(p, path);
        }
    }

    let mut by_host: BTreeMap<String, Map<String, Value>> = BTreeMap::new();
    let mut fab_nodes_out = fab_nodes;
    for row in &mut fab_nodes_out {
        let Some(host) = row.get("host").and_then(Value::as_str).map(String::from) else { continue; };
        let roles = row.get("roles").and_then(Value::as_str).unwrap_or("").to_string();
        let node = by_host.entry(host.clone()).or_insert_with(|| empty_node(&host, &roles, None));
        node.insert("fab_node".into(), Value::Bool(true));
        node.insert("fab_roles".into(), Value::String(roles.clone()));
        node.insert("fab_accept".into(), json!(row.get("accept").and_then(Value::as_str).unwrap_or("?")));
        node.insert("fab_free_gb".into(), json!(row.get("free_gb").and_then(Value::as_str).unwrap_or("?")));
        node.insert("reachable".into(), row.get("up").cloned().unwrap_or(Value::Bool(false)));
        node.insert("fab_stalled".into(), row.get("stalled").cloned().unwrap_or(Value::Null));
        if node.get("role").and_then(Value::as_str).unwrap_or("").is_empty() { node.insert("role".into(), Value::String(roles)); }
        if let Some(p) = payloads.get(&host) {
            row.insert("disks".into(), p.get("disks").cloned().unwrap_or_else(|| Value::Array(Vec::new())));
            row.insert("hot_base".into(), p.get("hot_base").cloned().unwrap_or_else(|| Value::String(String::new())));
        }
    }

    for host in payloads.keys() { by_host.entry(host.clone()).or_insert_with(|| empty_node(host, "inventory", None)); }
    for (host, payload) in &payloads {
        if let Some(node) = by_host.get_mut(host) {
            // A box that did not answer (no payload, a probe_error, a timeout) reads what fab capacity measured, and the
            // node says why its disks are missing.
            if payload.is_empty() || payload.contains_key("probe_error") || payload.contains_key("probe_timeout_s") {
                if let Some(cap) = capacity.get(host) { apply_payload(node, &payload_from_capacity(cap)); }
            }
            apply_payload(node, payload);
        }
    }

    let cores_err = (!fab_nodes_out.is_empty() && !apply_cores(&fab_nodes_out, &mut by_host, &payloads, &capacity, state_root, now_s as f64, keep))
        .then(|| "the cores state lock could not be had; no node carries a core rate".to_string());

    let maintenance = load_maintenance(now_s, fab_home);
    for (host, node) in &mut by_host {
        if let Some(mrec) = maintenance.get(host) { node.insert("maintenance".into(), mrec.clone()); }
        // the source implementation: the fab booking whose purpose declares cards= names who holds this box's card.
        if let Some(bk) = bookings.get(host) { node.insert("card_booking".into(), bk.clone()); }
        if !node.get("useful_for").and_then(Value::as_str).is_some_and(|s| !s.is_empty()) {
            let useful = node.get("fab_roles").and_then(Value::as_str).filter(|s| !s.is_empty())
                .or_else(|| node.get("role").and_then(Value::as_str).filter(|s| !s.is_empty()))
                .unwrap_or("inventory").to_string();
            node.insert("useful_for".into(), Value::String(useful.clone()));
            if !node.contains_key("projects") { node.insert("projects".into(), Value::String(useful)); }
        }
        if node.get("reachable").is_none_or(Value::is_null) && !node.contains_key("probe_deferred") {
            node.insert("reachable".into(), Value::Bool(false));
        }
    }

    let fab_order: BTreeMap<String, usize> = fab_nodes_out.iter().enumerate()
        .filter_map(|(i, r)| r.get("host").and_then(Value::as_str).map(|h| (h.to_string(), i))).collect();
    let mut nodes: Vec<Map<String, Value>> = by_host.into_values().collect();
    nodes.sort_by_key(|n| {
        let host = n.get("host").and_then(Value::as_str).unwrap_or("").to_string();
        let up = n.get("reachable") != Some(&Value::Bool(false));
        let is_fab = n.get("fab_node").and_then(Value::as_bool).unwrap_or(false);
        let accept = n.get("fab_accept").and_then(Value::as_str).unwrap_or("?");
        if is_fab && up && accept != "no" { (0usize, *fab_order.get(&host).unwrap_or(&999), host) }
        else { (if up { 1 } else { 2 }, n.get("inventory_order").and_then(Value::as_u64).unwrap_or(999) as usize, host) }
    });

    let mut doc = json_obj(json!({
        "schema": SCHEMA,
        "producer": PRODUCER,
        "generated": epoch_ts(now_s),
        "nodes": nodes.into_iter().map(Value::Object).collect::<Vec<_>>(),
        "fab_nodes": fab_nodes_out.iter().cloned().map(Value::Object).collect::<Vec<_>>(),
        "devices_registry": "",
        "devices_count": 0,
    }));
    if !queue.is_empty() {
        doc.insert("fab_queue".into(), Value::Object(queue));
    }
    if !fab_nodes_out.is_empty() {
        doc.insert("fab_generated".into(), Value::String(epoch_ts(now_s)));
        if let Some(err) = cores_err { doc.insert("fab_cores_error".into(), Value::String(err)); }
    }
    Value::Object(doc)
}

/// The most of the vitals.devices TOML one pass reads; one cut there does not parse, and the page says so.
const DECLARED_MAX_BYTES: u64 = 4 << 20;

/// The `[[device]]` rows of the vitals.devices TOML that say what drives a box holds: (host, said).
fn declared_drives(devices: &str) -> Result<Vec<(String, String)>, String> {
    if devices.trim().is_empty() { return Ok(Vec::new()); }
    let path = expand_path(devices, None);
    let bytes = fleetd_infra::fs::read_head(&path, DECLARED_MAX_BYTES).map_err(|e| format!("{}: {e}", path.display()))?;
    let doc: toml::Table = toml::from_str(&String::from_utf8_lossy(&bytes)).map_err(|e| format!("{}: {}", path.display(), e.message()))?;
    let word = |row: &toml::Value, key: &str| row.get(key).and_then(toml::Value::as_str).unwrap_or("").trim().to_owned();
    Ok(doc.get("device").and_then(toml::Value::as_array).into_iter().flatten()
        .map(|row| (word(row, "host"), word(row, "drives"))).filter(|(h, d)| !h.is_empty() && !d.is_empty()).collect())
}

/// The drives of the boxes this pass could not read. A box read before keeps that reading with its time
/// (`drives_read`), from the document it replaces; one never read says what its vitals.devices row says
/// (`drives_said`), until a reading stands in its place. Rows of boxes the document has no node for go to `declared`.
fn add_known_drives(doc: &mut Value, before: Option<&Value>, declared: Result<Vec<(String, String)>, String>) {
    let now = doc["generated"].clone();
    for node in doc["nodes"].as_array_mut().into_iter().flatten().filter_map(Value::as_object_mut) {
        if node.contains_key("drives") { node.insert("drives_read".into(), now.clone()); continue; }
        let old = before.and_then(|b| b["nodes"].as_array()?.iter().find(|o| o["host"] == node["host"] && o["drives"].is_array()));
        if let Some(old) = old {
            node.insert("drives".into(), old["drives"].clone());
            node.insert("drives_read".into(), old["drives_read"].clone());
        }
    }
    let said = match declared {
        Ok(said) => said,
        Err(why) => { doc["devices_error"] = Value::String(why); return; }
    };
    doc["devices_count"] = json!(said.len());
    let mut other = Vec::new();
    for (host, said) in said {
        match doc["nodes"].as_array_mut().into_iter().flatten().find(|n| n["host"] == host.as_str()) {
            Some(node) => if !node["drives"].is_array() { node["drives_said"] = Value::String(said); },
            None => other.push(json!({ "host": host, "drives_said": said })),
        }
    }
    if !other.is_empty() { doc["declared"] = Value::Array(other); }
}

/// Publish the vitals document: returns `(state, detail)` where `state` is `"off"`, `"yielded"`, or `"published"`.
// writes: fleet's own
pub fn publish_with<P>(
    settings: &VitalsSettings,
    state_root: &Path,
    fab_home: &Path,
    now_s: i64,
    keep: bool,
    fab: FabSnapshot,
    probe: P,
) -> Result<(String, String), String>
where
    P: Fn(&str) -> Map<String, Value> + Sync,
{
    if !settings.collect {
        return Ok((
            "off".to_string(),
            format!("{ON_KEY} is off; nothing probed, nothing written"),
        ));
    }
    let path = expand_path(&settings.path, None);
    if let Some(why) = holder(&path, settings.stale_after_s, now_s as f64) {
        return Ok(("yielded".to_string(), format!("{why}; nothing written")));
    }
    let bookings = load_card_bookings(&settings.fab_cli, Some(fab_home));
    let mut doc = collect_with(state_root, fab_home, now_s, keep, fab, probe, bookings);
    // fail-open-allow: with no document to replace, a box this pass could not read shows its declared drives or none
    let before = fleetd_infra::fs::read_head(&path, 16 << 20).ok().and_then(|b| serde_json::from_slice::<Value>(&b).ok());
    add_known_drives(&mut doc, before.as_ref(), declared_drives(&settings.devices));
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).map_err(|e| e.to_string())?;
    }
    let body = format!(
        "{}\n",
        serde_json::to_string(&doc).map_err(|e| e.to_string())?
    );
    replace_atomic(&path, body.as_bytes(), ReplaceOptions { mode: 0o644 })
        .map_err(|e| e.to_string())?;
    let node_count = doc
        .get("nodes")
        .and_then(Value::as_array)
        .map(Vec::len)
        .unwrap_or(0);
    Ok((
        "published".to_string(),
        format!("{}: {node_count} nodes", path.display()),
    ))
}

pub fn serve_cli<P>(
    settings: &VitalsSettings,
    state_root: &Path,
    fab_home: &Path,
    args: &[&str],
    now_s: i64,
    probe: P,
) -> CommandOutput
where
    P: Fn(&str) -> Map<String, Value> + Sync,
{
    let usage_out = |rc: i32| {
        if rc == 0 { CommandOutput::ok(USAGE, json!({ "usage": USAGE })) }
        else { CommandOutput::err(rc, USAGE, json!({ "usage": USAGE })) }
    };
    let Some((&first, rest)) = args.split_first() else {
        return usage_out(0);
    };
    if first != "collect" {
        return usage_out(if matches!(first, "-h" | "--help" | "help") { 0 } else { 2 });
    }
    if let Some(&bad) = rest.iter().find(|w| !KNOWN_COLLECT_FLAGS.contains(w)) {
        let msg = format!("fleet vitals collect: unknown flag '{bad}'\n{USAGE}");
        return CommandOutput::err(2, msg, json!({ "error": "unknown_flag", "flag": bad }));
    }
    if rest.iter().any(|w| *w == "-h" || *w == "--help") {
        return usage_out(0);
    }
    let as_json = rest.contains(&"--json");
    let emit_state = |state: &str, detail: &str| {
        let payload = json!({ "state": state, "detail": detail });
        let out = if as_json {
            serde_json::to_string(&payload).unwrap_or_default()
        } else {
            format!("fleet vitals collect: {state}: {detail}")
        };
        CommandOutput::ok(out, payload)
    };
    if rest.contains(&"--install-timer") {
        let why = "fleet vitals collect --install-timer: the door renders fleet-vitals-collect from routes.json timers.vitals_collect; nothing is installed here";
        return CommandOutput::err(2, why.to_string(), json!({ "error": "install_timer" }));
    }
    if !settings.collect {
        if rest.contains(&"--dry") {
            let line = format!("{ON_KEY} is off; nothing probed");
            return CommandOutput::ok(line.clone(), json!({ "state": "off", "detail": line }));
        }
        return emit_state("off", &format!("{ON_KEY} is off; nothing probed, nothing written"));
    }
    if rest.contains(&"--dry") {
        let fab = fetch_fab_snapshot(settings);
        let bookings = load_card_bookings(&settings.fab_cli, Some(fab_home));
        let mut doc = collect_with(state_root, fab_home, now_s, false, fab, probe, bookings);
        add_known_drives(&mut doc, None, declared_drives(&settings.devices));
        let text = serde_json::to_string_pretty(&doc).unwrap_or_default();
        return CommandOutput::ok(text, doc);
    }
    let fab = if holder(&expand_path(&settings.path, None), settings.stale_after_s, now_s as f64).is_some() {
        FabSnapshot::default()
    } else {
        fetch_fab_snapshot(settings)
    };
    match publish_with(settings, state_root, fab_home, now_s, true, fab, probe) {
        Ok((state, detail)) => emit_state(&state, &detail),
        Err(e) => CommandOutput::err(1, e, json!({ "error": "vitals_publish" })),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A person had to say twice which drives he had put in his boxes. What a box says itself comes first, an earlier
    /// reading stands while it does not answer, and what he said stands only for a box never read.
    #[test]
    fn a_boxs_drives_are_its_own_reading_then_the_last_one_then_what_was_said() {
        let lsblk = "NAME=\"sda\" TYPE=\"disk\" SIZE=\"4000787030016\" ROTA=\"1\" TRAN=\"sata\" MODEL=\"HDD 4T\"\n\
                     NAME=\"loop3\" TYPE=\"loop\" SIZE=\"4096\" ROTA=\"0\" TRAN=\"\" MODEL=\"\"\n\
                     NAME=\"sr0\" TYPE=\"rom\" SIZE=\"1073741312\" ROTA=\"0\" TRAN=\"sata\" MODEL=\"DVD\"\n\
                     NAME=\"nvme0n1\" TYPE=\"disk\" SIZE=\"256060514304\" ROTA=\"0\" TRAN=\"nvme\" MODEL=\"FAST 256\"\n";
        let read = Value::Array(drives(lsblk));
        assert_eq!(read, json!([{"name": "nvme0n1", "kind": "nvme", "bytes": 256060514304u64, "model": "FAST 256"},
                                {"name": "sda", "kind": "spinning", "bytes": 4000787030016u64, "model": "HDD 4T"}]));
        let mut first = json!({"generated": "T1", "nodes": [{"host": "a", "drives": read}, {"host": "b"}]});
        let said = || Ok(vec![("a".to_owned(), "wrong".to_owned()), ("b".to_owned(), "one SSD".to_owned()), ("c".to_owned(), "two".to_owned())]);
        add_known_drives(&mut first, None, said());
        assert!(first["nodes"][0]["drives_said"].is_null(), "{first}");
        assert_eq!(first["nodes"][1]["drives_said"], "one SSD");
        assert_eq!(first["declared"], json!([{"host": "c", "drives_said": "two"}]));
        let mut second = json!({"generated": "T2", "nodes": [{"host": "a"}, {"host": "b"}]});
        add_known_drives(&mut second, Some(&first), said());
        assert_eq!((&second["nodes"][0]["drives"], &second["nodes"][0]["drives_read"]), (&read, &json!("T1")));
        assert!(second["nodes"][0]["drives_said"].is_null(), "{second}");
    }

    #[test]
    fn load_maintenance_refuses_a_symlink() {
        let suffix = fleetd_infra::crypto::hex_encode(&fleetd_infra::crypto::random_bytes::<8>().unwrap());
        let dir = std::env::temp_dir().join(format!("fleetd-hk-vitals-sym-{suffix}"));
        let maint = dir.join("fab-maint");
        fs::create_dir_all(&maint).unwrap();
        let outside = dir.join("outside-maint");
        fs::write(&outside, "9999999999 planned work\n").unwrap();
        fs::write(maint.join("real-node"), "9999999999 real maint\n").unwrap();
        std::os::unix::fs::symlink(&outside, maint.join("sym-node")).unwrap();

        let loaded = load_maintenance(1000, &dir);
        assert!(loaded.contains_key("real-node"));
        assert!(!loaded.contains_key("sym-node"), "load_maintenance must refuse symlink");

        let _ = fs::remove_dir_all(&dir);
    }
}

#[cfg(test)]
mod audit18_fail_open_state_tests {
    use super::*;

    #[test]
    fn audit18_apply_cores_refuses_corrupt_state_overwrite() {
        let dir = std::env::temp_dir().join(format!("fleetd-audit18-vitals-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let path = cores_state_path(&dir);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(&path, "{corrupt-cores").unwrap();

        let fab_node: Map<String, Value> = serde_json::from_value(json!({"host": "node-a"})).unwrap();
        let mut by_host = BTreeMap::from([("node-a".to_string(), Map::new())]);
        let payload: Map<String, Value> = serde_json::from_value(json!({"fab_queue": {"running": []}})).unwrap();
        let payloads = BTreeMap::from([("node-a".to_string(), payload)]);

        let ok = apply_cores(&[fab_node], &mut by_host, &payloads, &BTreeMap::new(), &dir, 1_735_689_600.0, true);
        let after = std::fs::read_to_string(&path).unwrap();
        let _ = std::fs::remove_dir_all(&dir);

        assert!(!ok, "apply_cores must return false when fab-cores.json is corrupt");
        assert_eq!(after, "{corrupt-cores", "apply_cores must not overwrite corrupt fab-cores.json");
    }

    /// danger: stuck: vitals-probe re-reads the 1.6 MB /usr/share/misc/pci.ids from disk uncached on every AMDGPU
    /// card every 60s tick (6.42 MB/min = 0.107 MB/s resident read rate).
    #[cfg(target_os = "linux")]
    #[test]
    fn pci_name_caches_settled_pci_ids_and_invalidates_on_change() {
        let nanos = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_nanos();
        let dir = std::env::temp_dir().join(format!("fleetd-vitals-pci-cache-{}-{nanos}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let ids_path = dir.join("pci.ids");
        let mut body = String::with_capacity(1_600_000);
        for v in 0x2000..0x4800u32 {
            body.push_str(&format!("{v:04x}  Vendor {v}\n\t0001  Device {v} Padding Text For Size Realism\n"));
        }
        body.push_str("1002  Advanced Micro Devices, Inc. [AMD/ATI]\n\t744c  Navi 31 [Radeon RX 7900 XT/XTX]\n");
        std::fs::write(&ids_path, &body).unwrap();
        let _clock = fleetd_infra::time::advance_test_clock(Duration::from_secs(3));

        let files = vec![ids_path.clone()];
        assert_eq!(pci_name_in("1002:744c", &files).as_deref(), Some("Navi 31 [Radeon RX 7900 XT/XTX]"));

        let b = fleetd_infra::proc::thread_read_bytes().expect("rchar");
        for _ in 0..8 {
            assert_eq!(pci_name_in("1002:744c", &files).as_deref(), Some("Navi 31 [Radeon RX 7900 XT/XTX]"));
        }
        let d = fleetd_infra::proc::thread_read_bytes().expect("rchar").saturating_sub(b);
        assert!(
            d < 16 * 1024,
            "8 repeat pci_name() calls on settled pci.ids must hit cache (< 16 KiB, got {d} B)"
        );

        // Editing pci.ids must invalidate immediately.
        body.push_str("\t744d  Navi 31 Revised\n");
        std::fs::write(&ids_path, &body).unwrap();
        assert_eq!(pci_name_in("1002:744d", &files).as_deref(), Some("Navi 31 Revised"));

        let _ = std::fs::remove_dir_all(&dir);
    }
}
