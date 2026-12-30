//! `fleetd fab-share-check [--json] [--state PATH] [--post] [--room ROOM] [--owner SEAT]`: one spot check of every fab node and of fabd's own queue.
//!
//! Nodes are fabd's own: every [[node]] row of the inventory.toml beside fabd's database, less one whose status is
//! "decommissioned"; `fab_share.nodes`, when set, names them instead. Per node, two ssh calls at once, every node
//! read at once: the short probe (disk fill, running jobs, load, CPU per cgroup; bound `fab_share.probe_timeout_s`)
//! and the store scan (du of each fab store, each du bound `fab_share.du_s` and `fab_share.target_du_s`, the call
//! `fab_share.du_ssh_timeout_s`). A du past its bound reports "du timed out" for that store and the node's other
//! readings stand.
//!
//! DAY: once a day the last whole day's jobs beside the day before's, by the six numbers the recorded hour is
//! judged by (fleetd-fab tests/placement_day.rs): a line in every report, and a watched flag when one is a quarter
//! worse and past its own step.
//!
//! --post sends the queue flags, an unread node list and a change in the watched flags to the room
//! (`fab_share.room`, or --room) waking the owner (`fab_share.owner`, or --owner); a post carrying a duplicate
//! wakes the seats its jobs serve instead, the owner in cc, as the unit's own enrolled identity. A failed post
//! exits 2 so the unit health check reports the failed unit. --state keeps the last run's JSON; the output then
//! ends CHANGED or UNCHANGED.

// Python's truthiness of an optional value, and the Python's span ("%dh%02dm" past an hour, else "%dm"): the keepers'.
use fleetd_infra::json::{py_str as py, truthy_opt as truthy};
use fleetd_infra::time::age_m_hm;
use crate::fab_alarm::{cut as head, expanduser, fleet_cli, hostname, SystemHost};
use fleetd_fab::sqlite_store::CURRENT_SPEC_KEY as FAB_SPEC_KEY;

pub(crate) fn record_spec_key() -> &'static str {
    FAB_SPEC_KEY
}
use fleetd_store::settings::catalog::Catalog;
use rusqlite::types::ValueRef;
use rusqlite::{Connection, OpenFlags};
use serde_json::{json, Map, Value};
use std::collections::{BTreeMap, BTreeSet};
use std::io::{Read as _, Write as _};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

pub const USAGE: &str = "usage: fleetd fab-share-check [--json] [--state PATH] [--post] [--room ROOM] [--owner SEAT]
  One spot check of every fab node and of fabd's queue (fab-share-check timer): a table and FLAGS on stdout.
  --state PATH keeps the last run's JSON (the output ends CHANGED or UNCHANGED); --post sends the queue flags and a
  change in the watched node-health flags to --room, waking --owner.
  exit 0, or 2 when a post or the state write failed";

/// Boot volume fill alarm threshold in percent (prior default `fab_share.boot_pct`).
pub const BOOT_PCT: i64 = 85;
/// Non-root storage volume fill alarm threshold in percent (prior default `fab_share.storage_pct`).
pub const STORAGE_PCT: i64 = 90;
/// Share of a node's running cores one project may hold while another waits (prior default `fab_share.share_pct`).
pub const SHARE_PCT: i64 = 60;
/// Queued job wait seconds before raising a queue flag (prior default `fab_share.queue_wait_s`).
pub const QUEUE_WAIT_S: i64 = 900;
/// Queued job wait seconds before counting toward node share contention (prior default `fab_share.share_wait_s`).
pub const SHARE_WAIT_S: i64 = 300;
/// Max characters of placement reason shown for a pinned waiter (prior default `fab_share.pin_reason_chars`).
pub const PIN_REASON_CHARS: i64 = 140;
/// Whole fab 0.1 build store GiB threshold when not on its own mount (prior default `fab_share.hot_max_gb`).
pub const HOT_MAX_GB: i64 = 250;
/// Seconds within which a node GC "within cap" verdict excuses between-pass growth (prior default `fab_share.gc_fresh_s`).
pub const GC_FRESH_S: i64 = 7200;
/// Retired legacy fab store GiB threshold (prior default `fab_share.early_max_gb`).
pub const LEGACY_STORE_MAX_GB: i64 = 5;
/// Legacy state-file key name for [`LEGACY_STORE_MAX_GB`].
const LEGACY_STORE_KEY: &str = "EARLY_MAX_GB";
/// Minutes of log silence before flagging a low-CPU running job as stalled (prior default `fab_share.stall_min`).
pub const STALL_MIN: i64 = 120;
/// CPU ms/s ceiling below which a silent running job is flagged as stalled (prior default `fab_share.stall_cpu_ms`).
pub const STALL_CPU_MS: i64 = 50;
/// Wall-time hours above which a job is treated as a declared service (prior default `fab_share.service_wall_h`).
pub const SERVICE_WALL_H: f64 = 12.0;
/// Hub 1-minute load average bar that triggers a fabd load sample (prior default `fab_share.load_bar`).
pub const LOAD_BAR: f64 = 40.0;
/// Sampling window in seconds for the hub fabd load sample (prior default `fab_share.sample_s`).
pub const SAMPLE_S: i64 = 20;
/// Whether to record a hub fabd load sample when load exceeds `LOAD_BAR` (prior default `fab_share.sample`).
pub const SAMPLE: bool = true;
/// Path where hub fabd load samples are appended (prior default `fab_share.sample_file`).
pub const SAMPLE_FILE: &str = "~/.local/state/fabd-load-samples.jsonl";
/// Maximum JSONL lines retained in `SAMPLE_FILE` (prior default `fab_share.sample_keep`).
pub const SAMPLE_KEEP: i64 = 5000;
/// Load5-over-threads percent bar when a node has no PSI (prior default `fab_share.node_load_pct`).
pub const NODE_LOAD_PCT: f64 = 100.0;
/// CPU `some avg60` pressure percent bar per node (prior default `fab_share.node_cpu_pressure_pct`).
pub const NODE_CPU_PRESSURE_PCT: f64 = 40.0;
/// IO `full avg60` pressure percent bar per node (prior default `fab_share.node_io_pressure_pct`).
pub const NODE_IO_PRESSURE_PCT: f64 = 20.0;
pub const NODE_IO_SOME_PCT: f64 = 35.0;
/// The shortest span the drive's counters are judged over; a run nearer to the baseline keeps it.
const DRIVE_SPAN_MIN_S: f64 = 600.0;
/// MB/s of file cache read again from the drive that, beside REFAULT_FREE_GB of free memory, is a fault of the box:
/// a kernel that had the room threw the cache away.
pub const REFAULT_MB_S: f64 = 10.0;
pub const REFAULT_FREE_GB: f64 = 20.0;
/// Idle CPU percent bar while jobs wait that flags CPU throttling/cpuset cap (prior default `fab_share.node_idle_pct`).
pub const NODE_IDLE_PCT: f64 = 40.0;
/// Multiple of a job kind's p90 wall time that flags an overrun (prior default `fab_share.wall_factor`).
pub const WALL_FACTOR: f64 = 3.0;
/// Minimum elapsed seconds before a job can be flagged as an overrun (prior default `fab_share.wall_min_s`).
pub const WALL_MIN_S: i64 = 900;
const CORE_H_BAR: f64 = 5.0;
/// Minimum historical samples required to judge a kind's median wall time (prior default `fab_share.wall_min_n`).
pub const WALL_MIN_N: i64 = 5;
/// Recent finished jobs scanned for per-kind median wall times (prior default `fab_share.wall_history`).
pub const WALL_HISTORY: i64 = 50_000;
/// Unbooked cores threshold for flagging a runaway non-fab cgroup (prior default `fab_share.runaway_cores`).
pub const RUNAWAY_CORES: f64 = 8.0;
/// Cgroup substring identifying fab's own job slice (prior default `fab_share.fab_cgroup`).
pub const FAB_CGROUP: &str = "/fab.slice/";
/// Regex of cgroups ignored by runaway core accounting (prior default `fab_share.runaway_ignore`).
pub const RUNAWAY_IGNORE: &str = "^/$";
/// Timeout in seconds for each node's short health probe over ssh (prior default `fab_share.probe_timeout_s`).
pub const PROBE_TIMEOUT_S: i64 = 60;
/// Timeout in seconds for `du` of a node's whole fab build store (prior default `fab_share.du_s`).
pub const DU_S: i64 = 90;
/// Timeout in seconds for `du` of a node's `target/` directory (prior default `fab_share.target_du_s`).
pub const TARGET_DU_S: i64 = 60;
/// Overall ssh timeout in seconds for a node's store scan (prior default `fab_share.du_ssh_timeout_s`).
pub const DU_SSH_TIMEOUT_S: i64 = 330;
/// Explicit node list override; empty reads fabd's inventory (prior default `fab_share.nodes`).
pub const NODES: &[&str] = &[];
/// Base ssh argv used to run read-only node probes (prior default `fab_share.ssh`).
pub const SSH: &[&str] = &["ssh", "-o", "BatchMode=yes", "-o", "ConnectTimeout=10"];
/// Default chat room for `--post` when `--room` is omitted (prior default `fab_share.room`).
pub const ROOM: &str = "";
/// Default seat woken by `--post` when `--owner` is omitted (prior default `fab_share.owner`).
pub const OWNER: &str = "";
/// Timeout in seconds for posting the check report to chat (prior default `fab_share.post_timeout_s`).
pub const POST_TIMEOUT_S: i64 = 60;

/// Names kept in the state file's `"settings"` object (the Python's SETTINGS dict keys).
const CONST_NAMES: [&str; 40] = [
    "BOOT_PCT", "STORAGE_PCT", "SHARE_PCT", "QUEUE_WAIT_S", "SHARE_WAIT_S", "PIN_REASON_CHARS",
    "HOT_MAX_GB", "GC_FRESH_S", LEGACY_STORE_KEY, "STALL_MIN", "STALL_CPU_MS", "SERVICE_WALL_H",
    "LOAD_BAR", "SAMPLE_S", "SAMPLE", "SAMPLE_FILE", "SAMPLE_KEEP", "NODE_LOAD_PCT",
    "NODE_CPU_PRESSURE_PCT", "NODE_IO_PRESSURE_PCT", "NODE_IO_SOME_PCT", "REFAULT_MB_S", "REFAULT_FREE_GB", "NODE_IDLE_PCT", "WALL_FACTOR", "WALL_MIN_S",
    "WALL_MIN_N", "WALL_HISTORY", "RUNAWAY_CORES", "FAB_CGROUP", "RUNAWAY_IGNORE", "PROBE_TIMEOUT_S",
    "DU_S", "TARGET_DU_S", "DU_SSH_TIMEOUT_S", "NODES", "SSH", "ROOM", "OWNER", "POST_TIMEOUT_S",
];

/// Estate-specific day-idle settings still read live from the fleet catalog.
const DAY_KEYS: [(&str, &str); 3] = [
    ("fab_share.day_fast", "DAY_FAST"),
    ("fab_share.day_older", "DAY_OLDER"),
    ("fab_share.day_history", "DAY_HISTORY"),
];

fn default_map() -> BTreeMap<&'static str, Value> {
    BTreeMap::from([
        ("BOOT_PCT", json!(BOOT_PCT)),
        ("STORAGE_PCT", json!(STORAGE_PCT)),
        ("SHARE_PCT", json!(SHARE_PCT)),
        ("QUEUE_WAIT_S", json!(QUEUE_WAIT_S)),
        ("SHARE_WAIT_S", json!(SHARE_WAIT_S)),
        ("PIN_REASON_CHARS", json!(PIN_REASON_CHARS)),
        ("HOT_MAX_GB", json!(HOT_MAX_GB)),
        ("GC_FRESH_S", json!(GC_FRESH_S)),
        (LEGACY_STORE_KEY, json!(LEGACY_STORE_MAX_GB)),
        ("STALL_MIN", json!(STALL_MIN)),
        ("STALL_CPU_MS", json!(STALL_CPU_MS)),
        ("SERVICE_WALL_H", json!(SERVICE_WALL_H)),
        ("LOAD_BAR", json!(LOAD_BAR)),
        ("SAMPLE_S", json!(SAMPLE_S)),
        ("SAMPLE", json!(SAMPLE)),
        ("SAMPLE_FILE", json!(SAMPLE_FILE)),
        ("SAMPLE_KEEP", json!(SAMPLE_KEEP)),
        ("NODE_LOAD_PCT", json!(NODE_LOAD_PCT)),
        ("NODE_CPU_PRESSURE_PCT", json!(NODE_CPU_PRESSURE_PCT)),
        ("NODE_IO_PRESSURE_PCT", json!(NODE_IO_PRESSURE_PCT)),
        ("NODE_IO_SOME_PCT", json!(NODE_IO_SOME_PCT)),
        ("REFAULT_MB_S", json!(REFAULT_MB_S)),
        ("REFAULT_FREE_GB", json!(REFAULT_FREE_GB)),
        ("NODE_IDLE_PCT", json!(NODE_IDLE_PCT)),
        ("WALL_FACTOR", json!(WALL_FACTOR)),
        ("WALL_MIN_S", json!(WALL_MIN_S)),
        ("WALL_MIN_N", json!(WALL_MIN_N)),
        ("WALL_HISTORY", json!(WALL_HISTORY)),
        ("RUNAWAY_CORES", json!(RUNAWAY_CORES)),
        ("FAB_CGROUP", json!(FAB_CGROUP)),
        ("RUNAWAY_IGNORE", json!(RUNAWAY_IGNORE)),
        ("PROBE_TIMEOUT_S", json!(PROBE_TIMEOUT_S)),
        ("DU_S", json!(DU_S)),
        ("TARGET_DU_S", json!(TARGET_DU_S)),
        ("DU_SSH_TIMEOUT_S", json!(DU_SSH_TIMEOUT_S)),
        ("NODES", json!(NODES)),
        ("SSH", json!(SSH)),
        ("ROOM", json!(ROOM)),
        ("OWNER", json!(OWNER)),
        ("POST_TIMEOUT_S", json!(POST_TIMEOUT_S)),
    ])
}

/// Where fabd runs: fleet's own settings (fleetd-store shipped_fleet.json), read from the same file.
const FABD_KEYS: [&str; 3] = ["fabd_node.front_host", "fabd_node.host", "fabd_node.root"];

const SETTINGS_READ_MAX: u64 = 4 * 1024 * 1024;
const STATE_READ_MAX: u64 = 64 * 1024 * 1024;

/// The key prefix a landing gives its own test jobs: it asks one test on two or three boxes on purpose.
const LAND_KEY: &str = "land-";
/// The key prefix of a cure's proof jobs (fleetd-actuators fire_cure).
const FIRE_KEY: &str = "fire-";

/// The watched flags' kinds, and the flags --post sends every run they stand.
const WATCHED: [&str; 9] = ["cpu ", "fault ", "idle ", "io ", "load ", "overrun ", "duplicate ", "runaway ", "day "];
const QUEUE_FLAG: [&str; 2] = ["queue: ", "fab nodes: UNKNOWN"];

/// The post's heading: a reader that greps "FAB SHARE CHECK" keeps reading it.
const HEAD: &str = "FAB SHARE CHECK (fleetd fab-share-check, hourly):";

// ---------------------------------------------------------------------------------------------------------------
// Settings: each key's shipped default (the catalog is its one source) under the estate's settings.json.

#[derive(Clone, Debug)]
struct Conf(BTreeMap<&'static str, Value>);

impl Conf {
    fn v(&self, k: &str) -> &Value {
        self.0.get(k).unwrap_or(&Value::Null)
    }
    fn i(&self, k: &str) -> i64 {
        let v = self.v(k);
        v.as_i64().or_else(|| v.as_f64().map(|f| f as i64)).unwrap_or(0)
    }
    fn f(&self, k: &str) -> f64 {
        self.v(k).as_f64().unwrap_or(0.0)
    }
    fn t(&self, k: &str) -> String {
        self.v(k).as_str().unwrap_or("").to_owned()
    }
    fn b(&self, k: &str) -> bool {
        self.v(k).as_bool().unwrap_or(false)
    }
    fn w(&self, k: &str) -> Vec<String> {
        self.v(k).as_array().map(|a| a.iter().filter_map(|x| x.as_str().map(str::to_owned)).collect()).unwrap_or_default()
    }
    /// The state file's "settings": each value by the Python's name.
    fn named(&self) -> Value {
        Value::Object(
            CONST_NAMES
                .iter()
                .map(|&n| (n.to_owned(), self.v(n).clone()))
                .chain(DAY_KEYS.iter().map(|(k, n)| ((*n).to_owned(), self.v(k).clone())))
                .collect(),
        )
    }
}

/// A catalog entry (its type, default and bounds) as serde JSON.
fn entry(cat: &Catalog, key: &str) -> Value {
    cat.entry(key).map(fleetd_store::settings::val::to_serde).unwrap_or(Value::Null)
}

/// One value against its entry's type and bounds; None when the law refuses it.
fn lawful(entry: &Value, v: &Value) -> Option<Value> {
    let bounded = |x: f64| {
        entry.get("min").and_then(Value::as_f64).is_none_or(|m| x >= m) && entry.get("max").and_then(Value::as_f64).is_none_or(|m| x <= m)
    };
    match entry.get("type").and_then(Value::as_str) {
        Some("int") => v.as_i64().or_else(|| v.as_f64().filter(|f| f.fract() == 0.0).map(|f| f as i64)).filter(|x| bounded(*x as f64)).map(Value::from),
        Some("number") => v.as_f64().filter(|x| x.is_finite() && bounded(*x)).map(|_| v.clone()),
        Some("bool") => v.is_boolean().then(|| v.clone()),
        Some("text") => v.is_string().then(|| v.clone()),
        Some("words") => {
            if v.as_array().is_some_and(|a| a.iter().all(Value::is_string)) {
                Some(v.clone())
            } else {
                let base: Vec<String> = entry
                    .get("default")
                    .and_then(Value::as_array)
                    .into_iter()
                    .flatten()
                    .filter_map(Value::as_str)
                    .map(str::to_owned)
                    .collect();
                fleetd_infra::settings_keyed::resolve_delta(&base, v)
                    .map(|merged| Value::Array(merged.into_iter().map(Value::String).collect()))
            }
        }
        _ => None,
    }
}

/// str.isdigit() of an ASCII word.
fn digits(s: &str) -> bool {
    !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit())
}

/// The fab_share named constants plus estate-specific `fab_share.day_*` and `fabd_node.*` settings over their shipped
/// defaults; a value its law refuses reads the default, and is said.
fn conf(over: &Map<String, Value>) -> (Conf, Vec<String>) {
    let cat = Catalog::shipped_fleet_arc();
    let mut out = default_map();
    let mut said = Vec::new();
    for key in DAY_KEYS.iter().map(|(k, _)| *k).chain(FABD_KEYS) {
        let e = entry(&cat, key);
        let default = e.get("default").cloned().unwrap_or(Value::Null);
        let value = match over.get(key) {
            None | Some(Value::Null) => default,
            Some(v) => lawful(&e, v).unwrap_or_else(|| {
                said.push(format!("fab-share-check: {key} = {v} is not a lawful value; its default {default} is read"));
                default.clone()
            }),
        };
        out.insert(key, value);
    }
    (Conf(out), said)
}

// ---------------------------------------------------------------------------------------------------------------
// Python's renderings.

fn opt(v: Option<&Value>) -> String {
    py(v.unwrap_or(&Value::Null))
}

/// Python's `"%g" % x`: six significant digits, trailing zeros dropped, an exponent below 1e-4 or from 1e6.
fn g(x: f64) -> String {
    if x == 0.0 {
        return "0".into();
    }
    if !x.is_finite() {
        return if x.is_nan() { "nan".into() } else if x > 0.0 { "inf".into() } else { "-inf".into() };
    }
    let exp = x.abs().log10().floor() as i32;
    let sci = format!("{:.5e}", x);
    let (mantissa, e) = sci.split_once('e').unwrap_or((&sci, "0"));
    let e: i32 = e.parse().unwrap_or(exp);
    if !(-4..6).contains(&e) {
        let m = mantissa.trim_end_matches('0').trim_end_matches('.');
        return format!("{m}e{}{:02}", if e < 0 { '-' } else { '+' }, e.abs());
    }
    let decimals = (5 - e).max(0) as usize;
    let s = format!("{:.*}", decimals, x);
    if s.contains('.') {
        s.trim_end_matches('0').trim_end_matches('.').to_owned()
    } else {
        s
    }
}

/// " ".join(map(str, argv))[:60]: a list's items, a string's characters.
fn argv_text(v: &Value) -> String {
    let joined = match v {
        Value::Array(a) => a.iter().map(py).collect::<Vec<_>>().join(" "),
        Value::String(s) => s.chars().map(String::from).collect::<Vec<_>>().join(" "),
        other => py(other),
    };
    head(&joined, 60)
}

// ---------------------------------------------------------------------------------------------------------------
// The node probes. They run on each node over ssh, read only.

/// The short probe. Args: [USER...], the fab logins whose homes hold job logs beside this login's. Lines: DF <mount> <pct>
/// <avail_gb>, then RUN, LOAD, PSI and PROC below.
const NODE_SH: &str = r#"
df -P -BG -x tmpfs -x devtmpfs -x squashfs -x overlay -x efivarfs 2>/dev/null | awk 'NR>1 && $6 !~ /^\/(boot|snap)/ && $1 !~ /^(gdrive|orca)/ {gsub("%","",$5); gsub("G","",$4); print "DF", $6, $5, $4}'
# The CPUs idle over this whole probe, host CPU waiting over that same window, and what shuts them to a cgroup that waits
# for one half of that time or more: its own cpu.max where it throttled meanwhile, its cpuset where that is not the whole
# node. Lines: PSI_NOW cpu <pct>, IDLE <cpus>, SHUT cap <cpus> <cgroup>, SHUT cpuset <list> <cgroup>; a kernel without PSI names none.
waits() { find /sys/fs/cgroup -mindepth 1 -maxdepth 7 \( -name cpu.pressure -o -name cpu.stat \) -exec grep -HE '^(some|nr_throttled) ' {} + 2>/dev/null; }
psi_tot() { awk '$1 == "some" { for (i = 2; i <= NF; i++) if (sub(/^total=/, "", $i)) print $i }' /proc/pressure/cpu 2>/dev/null; }
st0=$(head -n1 /proc/stat) pt0=$(psi_tot) wa0=$(waits) wt0=$(date +%s%N)
# Running fab 0.1 jobs: log silence and CPU over a ~2 s sample of the job's cgroup (all jobs sampled together,
# divided by the measured elapsed time).
# Lines: RUN <unit> <log_silent_s> <cpu_ms_per_s>. A phase file whose cgroup is gone is no running job.
jobs=() u0=() t0=$(date +%s%N)
# The homes to look in: this login's, and each fab login's the arguments name (fabd's inventory login rows).
homes=$HOME; for u in "$@"; do h=$(getent passwd "$u" | cut -d: -f6); [ -n "$h" ] && homes="$homes $h"; done
for d in $(for h in $homes; do for d in "$h"/fabd-rb/home/*/logs; do [ -d "$d" ] && readlink -f "$d"; done; done | sort -u); do
  for ph in "$d"/*.phase; do
    [ "$(cat "$ph" 2>/dev/null)" = RUNNING ] || continue
    b=${ph%.phase}; cg=$(cat "$b.cgroup" 2>/dev/null)
    [ -n "$cg" ] && [ -r "$cg/cpu.stat" ] || continue
    jobs+=("$b"); u0+=("$(awk '/^usage_usec/ {print $2}' "$cg/cpu.stat")")
  done
done
W=${FAB_SHARE_SAMPLE_S:-2}
if [ "${#jobs[@]}" -gt 0 ]; then
  [ "$W" = 0 ] || sleep "$W"; u1=()
  for b in "${jobs[@]}"; do u1+=("$(awk '/^usage_usec/ {print $2}' "$(cat "$b.cgroup")/cpu.stat" 2>/dev/null)"); done
  t1=$(date +%s%N); now=$(date +%s); el_us=$(( (t1 - t0) / 1000 )); [ "$el_us" -gt 0 ] || el_us=1
  for i in "${!jobs[@]}"; do
    b=${jobs[$i]}; seen=$(stat -c %Y "$b.log" 2>/dev/null || stat -c %Y "$b.phase")
    echo "RUN $(basename "$b") $((now - seen)) $(( (${u1[$i]:-${u0[$i]}} - ${u0[$i]}) * 1000 / el_us ))"
  done
fi
# Load over threads. Line: LOAD <load1> <load5> <threads>
echo "LOAD $(cut -d' ' -f1,2 /proc/loadavg) $(nproc --all)"
# Pressure beside it: the share of time some task waited on CPU. Line: PSI cpu <some avg60>; none on a kernel
# without PSI, where the check judges load.
awk '$1 == "some" { for (i = 2; i <= NF; i++) if (sub(/^avg60=/, "", $i)) print "PSI cpu", $i }' /proc/pressure/cpu 2>/dev/null
# The drive, as counters since boot, for the check to take their change since its last run: IO <boot id> <us some task
# waited on it> <us all did> <file cache pages read again after they were thrown out> <free KiB>.
read -r boot < /proc/sys/kernel/random/boot_id
waited=$(awk '{ for (i = 2; i <= NF; i++) if (sub(/^total=/, "", $i)) printf "%s ", $i }' /proc/pressure/io 2>/dev/null)
again=$(awk '$1 == "workingset_refault_file" { print $2 }' /proc/vmstat 2>/dev/null)
free=$(awk '$1 == "MemFree:" { print $2 }' /proc/meminfo 2>/dev/null)
echo "IO $boot $waited$again $free"
# What each process this login can read has had from the drive and sent to it, read either side of the sample below.
io_snap() { grep -H -E '^(read|write)_bytes:' /proc/[0-9]*/io 2>/dev/null; }
# CPU per cgroup over a 2 s sample of every process (utime+stime of /proc/<pid>/stat, before and after); fab's own job
# services sit under fab.slice, a job's docker containers do not: their fab.job label says whose they are. Lines, for a
# cgroup at 1 core or more: PROC <cores> <cgroup> <pid of its busiest process> <that process's comm>; then, for each such
# container, BOX <id> <its fab.job label, or -> (no line: the label could not be read). One docker call a node.
snap() { cat /proc/[0-9]*/stat 2>/dev/null | awk '{
  o = index($0, "("); c = 0; s = $0
  while ((k = index(s, ")")) > 0) { c += k; s = substr(s, k + 1) }
  if (!o || !c) next
  comm = substr($0, o + 1, c - o - 1); gsub(/ /, "_", comm); if (comm == "") comm = "?"
  n = split(substr($0, c + 2), r, " "); if (n < 13) next
  print $1, r[12] + r[13], comm
}'; }
hz=$(getconf CLK_TCK 2>/dev/null); [ -n "$hz" ] || hz=100
ia=$(io_snap); pa=$(snap); p0=$(date +%s%N); [ "$W" = 0 ] || sleep "$W"; pb=$(snap); p1=$(date +%s%N); ib=$(io_snap)
pel=$(( (p1 - p0) / 1000 )); [ "$pel" -gt 0 ] || pel=1
procs=$({ printf '%s\n' "$pa" | sed 's/^/A /'; printf '%s\n' "$pb" | sed 's/^/B /'; } |
awk -v hz="$hz" -v el="$pel" '
  $1 == "A" { a[$2] = $3; next }
  $1 == "B" && ($2 in a) && $3 + 0 > a[$2] + 0 { printf "%s %.6f %s\n", $2, ($3 - a[$2]) / hz / (el / 1000000), $4 }' |
while read -r pid cores comm; do
  cg=; { read -r cg < "/proc/$pid/cgroup"; } 2>/dev/null || continue
  cg=${cg#*::}; [ -n "$cg" ] || cg=/
  case $cg in *" "*) continue;; esac
  echo "$cores $cg $pid $comm"
done |
awk '{ by[$2] += $1; if ($1 + 0 > top[$2] + 0) { top[$2] = $1; pid[$2] = $3; comm[$2] = $4 } }
  END { for (g in by) print by[g], g, pid[g], comm[g] }' |
sort -k1,1nr | head -20 |
awk '$1 >= 1 { printf "PROC %.2f %s %s %s\n", $1, $2, $3, $4 }')
[ -z "$procs" ] || printf '%s\n' "$procs"
# The largest reader and writer over the same sample. Line: IOTOP read|write <MB/s> <pid> <comm> <cgroup's last part>.
{ printf '%s\n' "$ia" | sed 's/^/A:/'; printf '%s\n' "$ib" | sed 's/^/B:/'; } | awk -F: -v el="$pel" '
  NF < 4 { next }
  { split($2, p, "/"); key = p[3] " " $3 }
  $1 == "A" { a[key] = $4; next }
  (key in a) { d = $4 - a[key]; split(key, k, " "); what = k[2]; sub(/_bytes$/, "", what); if (d > top[what]) { top[what] = d; who[what] = k[1] } }
  END { for (w in top) printf "%s %.1f %s\n", w, top[w] / el, who[w] }' |
while read -r what rate pid; do
  comm=; { read -r comm < "/proc/$pid/comm"; } 2>/dev/null; comm=${comm// /_}
  cg=; { read -r cg < "/proc/$pid/cgroup"; } 2>/dev/null; cg=${cg##*/}
  echo "IOTOP $what $rate $pid ${comm:-gone} ${cg:--}"
done
ids=$(printf '%s\n' "$procs" | sed -n 's|^PROC [^ ]* [^ ]*/docker-\([0-9a-f]\{64\}\)\.scope .*|\1|p')
[ -z "$ids" ] || timeout 10 docker ps --no-trunc --format '{{.ID}} {{.Label "fab.job"}}' </dev/null 2>/dev/null |
  awk -v ids="$ids" 'BEGIN { n = split(ids, a, "\n"); for (i = 1; i <= n; i++) want[a[i]] } $1 in want { print "BOX", $1, ($2 == "" ? "-" : $2) }'
pt1=$(psi_tot) wa1=$(waits) wel=$(( ($(date +%s%N) - wt0) / 1000 )); [ "$wel" -gt 0 ] || wel=1
case "$pt0:$pt1" in :*|*:|*[!0-9:]*) ;; *) [ "$pt1" -ge "$pt0" ] && awk -v a="$pt0" -v b="$pt1" -v el="$wel" 'BEGIN { p = (b - a) * 100 / el; if (p > 100) p = 100; printf "PSI_NOW cpu %.2f\n", p }' ;; esac
printf '%s\n%s\n' "$st0" "$(head -n1 /proc/stat)" | awk -v n="$(nproc --all)" '
  { t = 0; for (i = 2; i <= 9; i++) t += $i; id = $5 + $6; if (NR == 1) { t0 = t; i0 = id } }
  END { if (t > t0) printf "IDLE %.1f\n", n * (id - i0) / (t - t0) }'
all=$(cat /sys/fs/cgroup/cpuset.cpus.effective 2>/dev/null)
{ printf '%s\n' "$wa0" | sed 's/^/A /'; printf '%s\n' "$wa1" | sed 's/^/B /'; } | awk -v el="$wel" '
  { i = match($0, /\/cpu\.(pressure|stat):/); if (!i) next
    g = substr($0, 3, i - 3); k = ($0 ~ /:nr_throttled /) ? "t" : "p"; v = $NF; sub(/^total=/, "", v)
    if ($1 == "A") { a[k, g] = v; next }
    if (!((k, g) in a)) next
    if (k == "t") thr[g] = v - a[k, g]; else if ((v - a[k, g]) / el >= 0.5) wait[g] = (v - a[k, g]) / el }
  END { for (g in wait) printf "%.2f %d %s\n", wait[g], thr[g], g }' | sort -rn |
while read -r _ thr g; do
  q=max; per=; { read -r q per < "$g/cpu.max"; } 2>/dev/null
  [ "$thr" = 0 ] || [ "$q" = max ] || [ -z "$per" ] || [ "$per" = 0 ] || echo "SHUT cap $(awk -v q="$q" -v p="$per" 'BEGIN { printf "%g", q / p }') ${g#/sys/fs/cgroup}"
  cpus=$(cat "$g/cpuset.cpus.effective" 2>/dev/null)
  [ -z "$cpus" ] || [ "$cpus" = "$all" ] || echo "SHUT cpuset $cpus ${g#/sys/fs/cgroup}"
done
"#;

/// The store scan, its own ssh beside the short probe: where each fab store lives and how big it is. Args: <du_s>
/// <target_du_s> [USER...], each du's own bound, then the fab logins whose homes are looked in beside this login's (the
/// Python named one fixed home; these are fabd's inventory login rows). sudo is decided once (a sudo du that timed out
/// used to be re-run as a plain du, doubling the bound). A store reached by two logins (e.g. the fab login's and this
/// login's fabd-rb/hot are links to one directory on another partition) is listed once, by its real path.
/// Lines: HOT <gen> <path> <real> <mount> <gb|TIMEOUT|?> <target_gb|TIMEOUT|?>
const DU_SH: &str = r#"
du_s=$1; [ -n "$du_s" ] || du_s=90
tdu_s=$2; [ -n "$tdu_s" ] || tdu_s=60
shift 2 2>/dev/null; logins=$HOME
for u in "$@"; do h=$(getent passwd "$u" | cut -d: -f6); [ -n "$h" ] && logins="$logins $h"; done
if sudo -n true 2>/dev/null; then S="sudo -n"; else S=""; fi
size(){ # size <bound_s> <dir>: whole GB, TIMEOUT when du ran out its bound, ? when it said nothing
  local o rc
  o=$(timeout "$1" $S du -xs -BG "$2" 2>/dev/null); rc=$?
  if [ "$rc" = 124 ]; then echo TIMEOUT; return; fi
  o=$(printf '%s\n' "$o" | cut -f1 | tr -d G); [ -n "$o" ] && echo "$o" || echo '?'
}
seen=" "
for login in $(printf '%s\n' $logins | sort -u); do
  for pair in "0.1 fabd-rb/hot" "early fab"; do set -- $pair
    p=$login/$2; [ -e "$p" ] || $S test -e "$p" 2>/dev/null || continue
    real=$($S readlink -f "$p" 2>/dev/null || readlink -f "$p")
    case "$seen" in *" $real "*) continue;; esac; seen="$seen$real "
    m=$($S df -P "$real" 2>/dev/null | awk 'NR==2 {print $6}')
    gb=$(size "$du_s" "$real")
    if $S test -d "$real/target" 2>/dev/null; then tg=$(size "$tdu_s" "$real/target"); else tg=0; fi
    echo "HOT $1 $p $real $m $gb $tg"
  done
done
"#;

#[derive(Clone, Debug, Default, PartialEq)]
struct Df {
    mount: String,
    pct: i64,
    free_gb: i64,
}

#[derive(Clone, Debug, Default, PartialEq)]
struct Hot {
    gen: String,
    path: String,
    real: String,
    mount: String,
    gb: String,
    target_gb: String,
}

#[derive(Clone, Debug, Default, PartialEq)]
struct RunJob {
    unit: String,
    silent_s: i64,
    cpu_ms_s: i64,
}

#[derive(Clone, Debug, Default, PartialEq)]
struct Load {
    load1: f64,
    load5: f64,
    threads: i64,
}

/// /proc/pressure's cpu "some" percentages: avg60, and the same-window `cpu_now` delta over `[wt0, wa1]` (None: the kernel gave none).
#[derive(Clone, Debug, Default, PartialEq)]
struct Psi {
    cpu_some: Option<f64>,
    cpu_now: Option<f64>,
}

/// The drive's counters since boot, as one probe read them.
#[derive(Clone, Debug, Default, PartialEq)]
struct Io {
    boot: String,
    some_us: u64,
    full_us: u64,
    refaults: u64,
    free_kb: u64,
}

/// The drive over the span since the check's baseline.
#[derive(Clone, Debug, Default, PartialEq)]
struct Drive {
    mins: f64,
    some: f64,
    full: f64,
    refault_mb_s: f64,
}

/// What the node's counters grew by since `prior` (the baseline an earlier run kept), and the baseline to keep now. No
/// span is judged from another boot, a counter that fell or less than DRIVE_SPAN_MIN_S; the last one keeps its baseline.
fn drive_since(prior: Option<&Value>, now: f64, io: Option<&Io>) -> (Option<Drive>, Option<Value>) {
    let Some(io) = io else { return (None, prior.cloned()) };
    let fresh = json!({"at": now, "boot": io.boot, "some_us": io.some_us, "full_us": io.full_us, "refaults": io.refaults});
    let was = |k: &str| prior.and_then(|p| p.get(k)).and_then(Value::as_u64);
    let same_boot = prior.and_then(|p| p.get("boot")).and_then(Value::as_str) == Some(io.boot.as_str());
    let grown = (|| Some((io.some_us.checked_sub(was("some_us")?)?, io.full_us.checked_sub(was("full_us")?)?, io.refaults.checked_sub(was("refaults")?)?)))();
    let span = prior.and_then(|p| p.get("at")).and_then(Value::as_f64).map(|at| now - at);
    match (grown.filter(|_| same_boot), span) {
        (Some((some, full, pages)), Some(s)) if s >= DRIVE_SPAN_MIN_S => {
            let pct = |us: u64| (us as f64 / (s * 1e4)).min(100.0);
            (Some(Drive { mins: s / 60.0, some: pct(some), full: pct(full), refault_mb_s: pages as f64 * 4096.0 / s / 1e6 }), Some(fresh))
        }
        (Some(_), Some(s)) if s >= 0.0 => (None, prior.cloned()),
        _ => (None, Some(fresh)),
    }
}

/// A limit that keeps a waiting cgroup off CPUs: `cap` (its cpu.max, in CPUs) or `cpuset` (the list it may run on).
#[derive(Clone, Debug, Default, PartialEq)]
struct Shut {
    kind: String,
    limit: String,
    cgroup: String,
}

#[derive(Clone, Debug, Default, PartialEq)]
struct Proc {
    cores: f64,
    cgroup: String,
    pid: i64,
    comm: String,
}

/// One node's reading (the Python's row, df in the order df printed it).
#[derive(Clone, Debug, Default, PartialEq)]
struct Node {
    reachable: bool,
    df: Vec<Df>,
    hot: Vec<Hot>,
    du_rc: Option<i64>,
    run: Vec<RunJob>,
    load: Option<Load>,
    psi: Psi,
    io: Option<Io>,
    /// The largest reader and writer in the probe's sample, said as one phrase each.
    reader: Option<String>,
    writer: Option<String>,
    drive: Option<Drive>,
    idle: Option<f64>,
    shut: Vec<Shut>,
    procs: Vec<Proc>,
    /// Each busy container's (id, fab.job label or "-"); a busy container with no row here had no readable label.
    boxes: Vec<(String, String)>,
}

impl Node {
    fn to_json(&self) -> Value {
        let mut m = Map::new();
        m.insert("reachable".into(), json!(self.reachable));
        m.insert("df".into(), Value::Object(self.df.iter().map(|d| (d.mount.clone(), json!({"pct": d.pct, "free_gb": d.free_gb}))).collect()));
        let hot = self.hot.iter().map(|h| json!({"gen": h.gen, "path": h.path, "real": h.real, "mount": h.mount, "gb": h.gb, "target_gb": h.target_gb}));
        m.insert("hot".into(), Value::Array(hot.collect()));
        m.insert("du_rc".into(), self.du_rc.map_or(Value::Null, Value::from));
        if !self.run.is_empty() {
            m.insert("run".into(), Value::Array(self.run.iter().map(|r| json!({"unit": r.unit, "silent_s": r.silent_s, "cpu_ms_s": r.cpu_ms_s})).collect()));
        }
        if let Some(l) = &self.load {
            m.insert("load".into(), json!({"load1": l.load1, "load5": l.load5, "threads": l.threads}));
        }
        if self.psi != Psi::default() {
            let mut p = json!({"cpu_some_avg60": self.psi.cpu_some});
            if let Some(now) = self.psi.cpu_now { p["cpu_some_now"] = json!(now); }
            m.insert("psi".into(), p);
        }
        if let Some(d) = &self.drive {
            m.insert("drive".into(), json!({"mins": d.mins, "some_pct": d.some, "full_pct": d.full, "refault_mb_s": d.refault_mb_s}));
        }
        if let Some(idle) = self.idle {
            m.insert("idle_cpus".into(), json!(idle));
        }
        if !self.shut.is_empty() {
            m.insert("shut".into(), Value::Array(self.shut.iter().map(|s| json!({"kind": s.kind, "limit": s.limit, "cgroup": s.cgroup})).collect()));
        }
        if !self.procs.is_empty() {
            let procs = self.procs.iter().map(|p| json!({"cores": p.cores, "cgroup": p.cgroup, "pid": p.pid, "comm": p.comm}));
            m.insert("procs".into(), Value::Array(procs.collect()));
        }
        if !self.boxes.is_empty() {
            m.insert("boxes".into(), Value::Object(self.boxes.iter().map(|(id, job)| (id.clone(), json!(job))).collect()));
        }
        Value::Object(m)
    }
}

/// The two probes' answers as one node row: reachable when the short probe exited 0 or said anything.
fn parse_node(out: &str, rc: i64, dout: &str, drc: i64) -> Node {
    let mut row = Node { reachable: rc == 0 || !out.is_empty(), du_rc: Some(drc), ..Node::default() };
    for line in out.lines().chain(dout.lines()) {
        let w: Vec<&str> = line.split_whitespace().collect();
        match (w.first().copied(), w.len()) {
            (Some("DF"), 4) => {
                if let (Ok(pct), Ok(free_gb)) = (w[2].parse::<i64>(), w[3].parse::<i64>()) {
                    let d = Df { mount: w[1].to_owned(), pct, free_gb };
                    match row.df.iter_mut().find(|x| x.mount == d.mount) {
                        Some(x) => *x = d,
                        None => row.df.push(d),
                    }
                }
            }
            (Some("RUN"), 4) if digits(w[2]) && digits(w[3].trim_start_matches('-')) => {
                if let (Ok(silent_s), Ok(cpu_ms_s)) = (w[2].parse(), w[3].parse()) {
                    row.run.push(RunJob { unit: w[1].to_owned(), silent_s, cpu_ms_s });
                }
            }
            (Some("LOAD"), 4) if digits(w[3]) => {
                if let (Ok(load1), Ok(load5), Ok(threads)) = (w[1].parse(), w[2].parse(), w[3].parse()) {
                    row.load = Some(Load { load1, load5, threads });
                }
            }
            (Some("PSI"), 3) => {
                let pct = w[2].parse::<f64>().ok().filter(|p| (0.0..=100.0).contains(p));
                if w[1] == "cpu" {
                    row.psi.cpu_some = pct;
                }
            }
            (Some("IO"), 6) => {
                if let (Ok(some_us), Ok(full_us), Ok(refaults), Ok(free_kb)) = (w[2].parse(), w[3].parse(), w[4].parse(), w[5].parse()) {
                    row.io = Some(Io { boot: w[1].to_owned(), some_us, full_us, refaults, free_kb });
                }
            }
            (Some("IOTOP"), 6) => {
                let said = Some(format!("{} (pid {}, {}) {} MB/s", w[4], w[3], w[5], w[2]));
                match w[1] {
                    "read" => row.reader = said,
                    "write" => row.writer = said,
                    _ => {}
                }
            }
            (Some("PSI_NOW"), 3) if w[1] == "cpu" => {
                row.psi.cpu_now = w[2].parse::<f64>().ok().filter(|p| (0.0..=100.0).contains(p));
            }
            (Some("IDLE"), 2) => row.idle = w[1].parse::<f64>().ok().filter(|i| i.is_finite() && *i >= 0.0),
            (Some("SHUT"), 4) => row.shut.push(Shut { kind: w[1].to_owned(), limit: w[2].to_owned(), cgroup: w[3].to_owned() }),
            (Some("PROC"), 5) if digits(w[3]) => {
                if let (Ok(cores), Ok(pid)) = (w[1].parse(), w[3].parse()) {
                    row.procs.push(Proc { cores, cgroup: w[2].to_owned(), pid, comm: w[4].to_owned() });
                }
            }
            (Some("BOX"), 3) => row.boxes.push((w[1].to_owned(), w[2].to_owned())),
            (Some("HOT"), 6 | 7) => row.hot.push(Hot {
                gen: w[1].to_owned(),
                path: w[2].to_owned(),
                real: w[3].to_owned(),
                mount: w[4].to_owned(),
                gb: w[5].to_owned(),
                target_gb: w.get(6).copied().unwrap_or("?").to_owned(),
            }),
            _ => {}
        }
    }
    row
}

// ---------------------------------------------------------------------------------------------------------------
// fabd's own reading: its inventory, node gc's last word and its database, read only, where fabd runs.

/// A column as JSON: what Python's sqlite3 module hands back.
fn col(v: ValueRef<'_>) -> Value {
    match v {
        ValueRef::Null => Value::Null,
        ValueRef::Integer(i) => Value::from(i),
        ValueRef::Real(f) => serde_json::Number::from_f64(f).map_or(Value::Null, Value::Number),
        ValueRef::Text(t) | ValueRef::Blob(t) => Value::String(String::from_utf8_lossy(t).into_owned()),
    }
}

fn num(v: Option<&Value>) -> Option<f64> {
    v.filter(|x| x.is_number()).and_then(Value::as_f64)
}

fn parse_json(v: &Value) -> Option<Value> {
    v.as_str().and_then(|s| serde_json::from_str::<Value>(s).ok())
}

type Rows = Vec<Vec<Value>>;

/// One query's rows, each its columns; an error (a fabd without that table or column) is None.
fn rows(db: &Connection, sql: &str, params: &[&dyn rusqlite::ToSql]) -> Option<Rows> {
    let mut stmt = db.prepare(sql).ok()?;
    let n = stmt.column_count();
    let mapped = stmt.query_map(params, |r| (0..n).map(|i| r.get_ref(i).map(col)).collect::<rusqlite::Result<Vec<Value>>>()).ok()?;
    mapped.collect::<rusqlite::Result<Vec<_>>>().ok()
}

/// The inventory's rows: inv_node per node not decommissioned, cap per node naming target_cap_gb, login per node naming
/// the user fabd reaches it as (a row the Python did not read: it looked in one fixed home on every node).
fn inventory_rows(text: &str, out: &mut Vec<Value>) {
    let Ok(doc) = toml::from_str::<toml::Value>(text) else { return };
    let Some(nodes) = doc.get("node").and_then(toml::Value::as_array) else { return };
    for row in nodes {
        let host = row.get("host").and_then(toml::Value::as_str).filter(|h| !h.is_empty());
        if let Some(h) = host {
            if row.get("status").and_then(toml::Value::as_str) != Some("decommissioned") {
                out.push(json!({"inv_node": h}));
            }
        }
        let gb = match row.get("capabilities").and_then(|c| c.get("target_cap_gb")) {
            Some(toml::Value::Integer(i)) => Some(Value::from(*i)),
            Some(toml::Value::Float(f)) => serde_json::Number::from_f64(*f).map(Value::Number),
            _ => None,
        };
        if let (Some(h), Some(gb)) = (host, gb) {
            out.push(json!({"cap": h, "gb": gb}));
        }
        // The login fabd reaches the node as (fabd_node.node_logins): its home holds fab's store and job logs there.
        let user = row.get("login").and_then(|l| l.get("user")).and_then(toml::Value::as_str);
        if let (Some(h), Some(u)) = (host, user.filter(|u| !u.is_empty() && u.chars().all(|c| c.is_ascii_alphanumeric() || "._-".contains(c)))) {
            out.push(json!({"login": h, "user": u}));
        }
    }
}

/// node gc's own last word on target/ per node (fabd node-gc.json): "target-cap: 89G within 90G" when it held it.
fn gc_rows(doc: &Value, out: &mut Vec<Value>) {
    let Some(m) = doc.as_object() else { return };
    for (key, rec) in m {
        let Some(rec) = rec.as_object() else { return };
        let tail = rec.get("last_gc_tail").and_then(Value::as_array).cloned().unwrap_or_default();
        if tail.iter().any(|l| !l.is_string()) {
            return;
        }
        let said: Vec<&str> = tail.iter().filter_map(Value::as_str).filter(|l| l.starts_with("target-cap:")).collect();
        let target = match rec.get("last_gc_target") {
            Some(Value::String(s)) => Value::String(s.clone()),
            _ => said.last().map_or(Value::Null, |s| Value::String((*s).to_owned())),
        };
        let kept = target.as_str().is_some_and(|t| t.contains("STILL OVER") && (t.contains("running jobs hold") || t.contains("live jobs hold")))
            || said.iter().any(|l| l.contains("preserved") || l.contains("a job with no exit names it"));
        let node = key.rsplit('/').next().unwrap_or(key);
        out.push(json!({"gc": node, "at": rec.get("last_gc_at").cloned().unwrap_or(Value::Null), "target": target, "kept_live": kept}));
    }
}

const RUN_SQL: &str = "SELECT project_id, selected_node_id, count(*), sum(cpu_millicores) FROM jobs WHERE state IN ('DISPATCHED','RUNNING') GROUP BY 1, 2";
const QUEUE_SQL: &str = "SELECT q.project_id, q.job_id, q.not_before, s.created_at, s.spec, q.last_reason FROM job_queue q JOIN jobs j USING (project_id, job_id) LEFT JOIN job_specs s USING (project_id, job_id) WHERE j.state = 'ACCEPTED'";
const LIVE_SQL: &str = "SELECT a.project_id, a.job_id, a.node_id, CAST(a.executor_report AS TEXT), s.spec FROM attempts a JOIN jobs j USING (project_id, job_id) LEFT JOIN job_specs s USING (project_id, job_id) WHERE a.state = 'LAUNCHED' AND j.state IN ('DISPATCHED','RUNNING')";
const USUAL_SQL: &str = "SELECT kind, actual_ms / 1000.0 FROM current_wall_samples WHERE seq > (SELECT max(seq) FROM current_wall_samples) - ?";
/// fabd stamps in seconds or in milliseconds: a stamp above this (1e11 s is past the year 5000, 1e11 ms is 1973) is ms.
const STAMP_MS_ABOVE: f64 = 1e11;

const DUP_SQL: &str = "SELECT j.project_id, j.job_id, s.spec, j.selected_node_id, s.created_at FROM jobs j JOIN job_specs s USING (project_id, job_id) WHERE j.state IN ('ACCEPTED', 'DISPATCHED', 'RUNNING')";

/// live/usual: each running attempt's kind (its record's kind_id) and start (running_ms), and each such kind's
/// usual wall, the p90 of the newest wall_history walls placement learned. An attempt is live only while its job
/// is: a LAUNCHED row whose job ended without closing it is no running job.
fn live_rows(db: &Connection, hist: i64, name: &dyn Fn(&Value) -> Value, out: &mut Vec<Value>) {
    let Some(attempts) = rows(db, LIVE_SQL, &[]) else { return };
    let mut live: Vec<String> = Vec::new();
    for r in attempts {
        let rep = if r[3].as_str().is_some_and(|s| !s.is_empty()) { parse_json(&r[3]) } else { Some(json!({})) };
        let Some(rep) = rep.filter(Value::is_object) else { continue };
        let spec = if truthy(Some(&r[4])) {
            match parse_json(&r[4]) {
                Some(s) => s,
                None => continue,
            }
        } else {
            Value::Null
        };
        let argv = spec.get("argv").cloned().unwrap_or(Value::Null);
        let record = spec.get(FAB_SPEC_KEY);
        let kind = record.and_then(|g| g.get("kind_id")).and_then(Value::as_str);
        let since = rep.get("running_ms").and_then(Value::as_f64).map(|ms| ms / 1000.0);
        if let (Some(kind), Some(since)) = (kind, since) {
            if !live.iter().any(|k| k == kind) {
                live.push(kind.to_owned());
            }
            let argv = if argv.is_array() { Value::String(argv_text(&argv)) } else { Value::Null };
            let mut live_row = json!({"live": r[1], "project": name(&r[0]), "node": r[2], "kind": kind, "since": since, "argv": argv});
            for (k, key) in [("kind_word", "kind"), ("cores", "allocated_cores")] {
                if let Some(v) = record.and_then(|g| g.get(key)) { live_row[k] = v.clone(); }
            }
            out.push(live_row);
        }
    }
    let mut spans: Vec<(String, Vec<Value>)> = Vec::new();
    if !live.is_empty() && hist > 0 {
        for r in rows(db, USUAL_SQL, &[&hist]).unwrap_or_default() {
            let (Some(k), Some(s)) = (r[0].as_str(), num(Some(&r[1]))) else { continue };
            if s >= 0.0 && live.iter().any(|x| x == k) {
                match spans.iter_mut().find(|(x, _)| x == k) {
                    Some((_, v)) => v.push(r[1].clone()),
                    None => spans.push((k.to_owned(), vec![r[1].clone()])),
                }
            }
        }
    }
    for (k, mut v) in spans {
        v.sort_by(|a, b| num(Some(a)).partial_cmp(&num(Some(b))).unwrap_or(std::cmp::Ordering::Equal));
        out.push(json!({"usual": k, "s": v[(v.len() * 9).div_ceil(10) - 1], "n": v.len()}));
    }
}

/// One job of a duplicate group: its project's name, its id, its strict node pin (null: any node) and who it is: the seat
/// and lane it serves (its spec's serves), the node fabd placed it on and its submission time in seconds, each null when
/// unknown.
type Found = (Value, String, Value, Value);

fn who_of(job: &str, spec: &Value, record: Option<&Value>, node: &Value, created: &Value) -> Value {
    let serves = record.and_then(|g| g.get("serves")).filter(|s| s.is_object()).or_else(|| spec.get("serves"));
    let text = |k: &str| serves.and_then(|s| s.get(k)).filter(|v| v.as_str().is_some_and(|t| !t.trim().is_empty())).cloned().unwrap_or(Value::Null);
    // created_at may be seconds or ms, as the queue's wait reads it; 0 or unreadable is unknown.
    let since = num(Some(created)).filter(|m| *m > 0.0).map_or(Value::Null, |m| json!((if m > STAMP_MS_ABOVE { m / 1000.0 } else { m }).trunc() as i64));
    let node = if node.as_str().is_some_and(|n| !n.is_empty()) { node.clone() } else { Value::Null };
    json!({"job": job, "seat": text("seat"), "lane": text("lane"), "node": node, "since": since})
}

/// The node a spec is strictly pinned to (placement.strict with a host), else None: no other node can run the job.
fn strict_pin(spec: &Value) -> Option<&Value> {
    let place = spec.get("placement").filter(|p| p.is_object() && truthy(p.get("strict")))?;
    place.get("host").filter(|h| h.is_string())
}

/// dup: queued or running jobs with the same project-scoped repo, ref (tip, else tree), argv, env and input, two or more.
fn dup_rows(db: &Connection, name: &dyn Fn(&Value) -> Value, out: &mut Vec<Value>) -> Option<()> {
    let specs = rows(db, DUP_SQL, &[])?;
    // (key, its document, each (project, job) with it), in the order first seen.
    let mut same: Vec<(String, Value, Vec<Found>)> = Vec::new();
    let mut asks: BTreeSet<(String, String)> = BTreeSet::new();
    for r in specs {
        let Some(s) = parse_json(&r[2]).filter(Value::is_object) else { continue };
        let reference = if truthy(s.get("tip")) { s.get("tip") } else { s.get("tree") };
        if !truthy(s.get("argv")) || !truthy(reference) {
            continue;
        }
        let record = s.get(FAB_SPEC_KEY);
        if record.and_then(|r| r.get("idempotency_key")).and_then(Value::as_str).is_some_and(|k| k.starts_with(LAND_KEY)) {
            continue;
        }
        let env = record.and_then(|j| j.get("env"))
            .or_else(|| s.get("env")).and_then(Value::as_object).filter(|e| !e.is_empty());
        let key_doc = json!([s.get("repo_id"), reference, s.get("argv"), env, s.get("input"), r[0]]);
        let key = key_doc.to_string();
        let job = py(&r[1]);
        let who = who_of(&job, &s, record, &r[3], &r[4]);
        let found = (name(&r[0]), job, strict_pin(&s).cloned().unwrap_or(Value::Null), who);
        // A cure's proof asks one run twice on purpose, the second time of a fast box, its key with "-fast": one ask.
        let asked = record.and_then(|r| r.get("idempotency_key")).and_then(Value::as_str).filter(|k| k.starts_with(FIRE_KEY));
        if asked.is_some_and(|k| !asks.insert((key.clone(), k.strip_suffix("-fast").unwrap_or(k).to_owned()))) {
            continue;
        }
        match same.iter_mut().find(|(k, _, _)| *k == key) {
            Some((_, _, v)) => v.push(found),
            None => same.push((key, key_doc, vec![found])),
        }
    }
    for (_, doc, found) in same {
        // A job free to run anywhere repeats each of the others, so one such job keeps the group whole.
        let mut groups: Vec<Vec<Found>> = Vec::new();
        let split = found.iter().all(|f| !f.2.is_null());
        for f in found {
            match groups.iter_mut().find(|g| !split || g[0].2 == f.2) {
                Some(g) => g.push(f),
                None => groups.push(vec![f]),
            }
        }
        for found in groups.into_iter().filter(|g| g.len() > 1) {
            let mut found = found;
            found.sort_by(|a, b| a.1.cmp(&b.1));
            let jobs: Vec<&String> = found.iter().map(|f| &f.1).collect();
            let who: Vec<&Value> = found.iter().map(|f| &f.3).collect();
            out.push(json!({"dup": jobs, "project": found[0].0, "ref": doc[1], "argv": argv_text(&doc[2]), "who": who}));
        }
    }
    Some(())
}

/// fabd's database rows, as the Python's SERVER_PY printed them: running asks per project and node, declared walls, the
/// last hour's finished jobs, every queued job and its wait, live attempts and their kinds' usual walls, duplicate jobs
/// and node holds. None when a table every fabd has is unreadable (the Python's reader stopped there too).
fn db_rows(db: &Connection, now: f64, hist: i64, out: &mut Vec<Value>) -> Option<()> {
    let names: BTreeMap<String, Value> = rows(db, "SELECT project_id, display_name FROM projects", &[])?.into_iter().map(|r| (py(&r[0]), r[1].clone())).collect();
    let name = |p: &Value| names.get(&py(p)).cloned().unwrap_or_else(|| p.clone());
    for r in rows(db, RUN_SQL, &[])? {
        out.push(json!({"run": name(&r[0]), "node": r[1], "jobs": r[2], "cores": num(Some(&r[3])).unwrap_or(0.0) / 1000.0}));
    }
    // Each running job's declared wall, so the stall flag tells a long-running service from a hung build.
    for r in rows(db, "SELECT job_id, wall_ms FROM jobs WHERE state IN ('DISPATCHED','RUNNING') AND wall_ms > 0", &[])? {
        out.push(json!({"wall": r[0], "ms": r[1]}));
    }
    // The most cores each running job may be granted: what its containers, which run beside its cgroup, are judged by.
    for r in rows(db, "SELECT job_id, cpu_millicores FROM jobs WHERE state IN ('DISPATCHED','RUNNING')", &[])? {
        out.push(json!({"granted": r[0], "cores": num(Some(&r[1])).unwrap_or(0.0) / 1000.0}));
    }
    let newest = rows(db, "SELECT max(finished_at) FROM job_results", &[])?.first().and_then(|r| num(r.first())).unwrap_or(0.0);
    let since = (now - 3600.0).trunc() as i64 * if newest > STAMP_MS_ABOVE { 1000 } else { 1 };
    for r in rows(db, "SELECT project_id, count(*) FROM job_results WHERE finished_at > ? GROUP BY 1", &[&since])? {
        out.push(json!({"done": name(&r[0]), "jobs": r[1]}));
    }
    for r in rows(db, QUEUE_SQL, &[])? {
        // created_at may be seconds or ms; an unreadable one is UNKNOWN (no wait claimed), never 0 s.
        let wait = num(Some(&r[3])).filter(|m| *m != 0.0).map(|m| (now - if m > STAMP_MS_ABOVE { m / 1000.0 } else { m }).trunc() as i64);
        // A strict host pin: the job can start on that node only, so no other node's share is what it waits on.
        let spec = parse_json(&r[4]).unwrap_or(Value::Null);
        let pin = strict_pin(&spec).cloned().unwrap_or(Value::Null);
        let why = if r[5].is_string() { r[5].clone() } else { Value::Null };
        out.push(json!({"queued": name(&r[0]), "job": r[1], "wait_s": wait, "pin": pin, "why": why}));
    }
    live_rows(db, hist, &name, out);
    dup_rows(db, &name, out)?;
    // hold: node holds still in force; a fab book booking's cores, else (fab maint, a whole-box booking) the whole node.
    // A node's further bookings have their own table (an older fabd's database has none); a cards-only or yielded one holds 0.
    let at = now.trunc() as i64;
    let ended = at - BOOKING_GRACE_S;
    let mut held = rows(db, "SELECT node_id, reason, book, until FROM node_holds WHERE until > ?", &[&ended])?;
    if !rows(db, "SELECT 1 FROM sqlite_master WHERE name = 'node_more_bookings'", &[])?.is_empty() {
        held.extend(rows(db, "SELECT node_id, reason, book, until FROM node_more_bookings WHERE until > ? AND displaced = 0 ORDER BY node_id, seq", &[&ended])?);
    }
    for r in held {
        let b = parse_json(&r[2]).filter(Value::is_object).unwrap_or_else(|| json!({}));
        let cores = if truthy(b.get("cards_only")) || truthy(b.get("yielded")) { json!(0) }
            else { b.get("cores").filter(|c| c.is_number() && !truthy(b.get("whole"))).cloned().unwrap_or(Value::Null) };
        // A whole booking keeps every other job off its node (fabd's `node_booked`), and is told by holder and end.
        if truthy(Some(&b)) && cores.is_null() {
            let by = b.pointer("/booked_from/seat").or_else(|| b.get("holder"));
            out.push(json!({"booked": r[0], "by": by, "until": r[3]}));
        }
        if r[3].as_f64().is_some_and(|u| u <= now) { continue; }
        out.push(json!({"hold": r[0], "cores": cores, "id": b.get("id"), "holder": b.get("holder"), "why": head(r[1].as_str().unwrap_or(""), 80)}));
    }
    Some(())
}

fn server_rows(state: &Path, now: f64, hist: i64, loadavg: Option<Vec<f64>>) -> Vec<Value> {
    let mut out = Vec::new();
    if let Ok(bytes) = fleetd_infra::fs::read_regular(&state.join("inventory.toml")) {
        inventory_rows(&String::from_utf8_lossy(&bytes), &mut out);
    }
    if let Some(doc) = fleetd_infra::fs::read_regular(&state.join("node-gc.json")).ok().and_then(|b| serde_json::from_slice::<Value>(&b).ok()) {
        gc_rows(&doc, &mut out);
    }
    let db = Connection::open_with_flags(state.join("fabd.sqlite3"), OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX);
    let first_db_row = out.len();
    let failure = match db {
        Ok(db) => {
            let _ = db.busy_timeout(Duration::from_secs(5));
            db_rows(&db, now, hist, &mut out).is_none().then(|| "a required query failed".to_owned())
        }
        Err(e) => Some(format!("could not open read-only: {e}")),
    };
    if let Some(why) = failure {
        out.truncate(first_db_row);
        out.push(json!({"fabd_db_unknown": head(&why, 200)}));
        return out;
    }
    if let Some(l) = loadavg {
        out.push(json!({"loadavg": l.iter().map(|x| round2(*x)).collect::<Vec<_>>()}));
    }
    out
}

/// A day's numbers, and how many jobs ended: what a landing's jobs waited in the middle and in the slowest tenth, the
/// longest wait of a p0, the core-minutes a job held and did not use, and how many of 1,000 jobs ended without a start.
const DAY: [(&str, &str, f64); 6] = [("landing_middle_s", "landing's jobs waited in the middle, s", 10.0), ("landing_tenth_s", "in their slowest tenth, s", 15.0),
    ("p0_longest_s", "longest wait of a p0, s", 300.0), ("unused_core_min", "core-min a job held and did not use", 1.0), ("never_started", "of 1,000 jobs never started", 5.0),
    ("fast_idle_core_h", "core-h older boxes ran while a fast box sat half free", 2.0)];
/// What the sixth number reads, all from settings: the boxes that should not stand idle (fab_share.day_fast), the older ones
/// whose jobs could have run there (day_older), and the file of the holds that kept a box off (day_history).
#[derive(Default)]
struct Beside { fast: Vec<String>, older: Vec<String>, history: String }

/// One job as it ran: its box, seconds, the cores and bytes it had, the fewest cores it takes, and where it could not go.
struct Ran { node: String, start: f64, end: f64, cores: f64, least: f64, bytes: f64, pinned: bool, not_on: Vec<String> }
/// A box kept off from `start` to `end`: whole, or so many of its cores.
struct Held { node: String, start: f64, end: f64, cores: Option<f64> }

/// Core-hours of the day from `from` that older boxes ran while a fast box had at least half of its cores free and was not
/// held, counting what fits there and was not pinned; a job's cores are counted for one fast box only. `fast` is
/// (name, cores for fab, bytes for fab). Returns the total and, beside it, the fast box with the most core-hours and the
/// hours of the day (0 to 23, since midnight PT) that hold at least a tenth of that box's sum.
fn idle_beside(ran: &[Ran], held: &[Held], fast: &[(String, f64, f64)], older: &[String], from: i64) -> (f64, Option<(String, (i64, i64))>) {
    let mut at = vec![Vec::new(); 1440];
    for (i, r) in ran.iter().enumerate() {
        let minute = |t: f64| ((t - from as f64 + 30.0) / 60.0).floor().clamp(0.0, 1440.0) as usize;
        for m in at.iter_mut().take(minute(r.end)).skip(minute(r.start)) { m.push(i); }
    }
    let mut total = 0.0;
    // The fast box with the most core-hours and the hours of the day that hold at least a tenth of its sum.
    let mut best_box: Option<(String, f64)> = None;
    let mut hours_per_box: BTreeMap<String, BTreeMap<i64, f64>> = BTreeMap::new();
    for (m, running) in at.iter().enumerate() {
        let t = from as f64 + m as f64 * 60.0 + 30.0;
        let mut gone: BTreeMap<usize, f64> = BTreeMap::new();
        for (name, cores, bytes) in fast {
            let holds: Vec<&Held> = held.iter().filter(|h| h.node == *name && h.start <= t && t < h.end).collect();
            if holds.iter().any(|h| h.cores.is_none()) { continue; }
            let here = || running.iter().map(|&i| &ran[i]).filter(|r| r.node == *name);
            let free = cores - here().map(|r| r.cores).sum::<f64>() - holds.iter().filter_map(|h| h.cores).sum::<f64>();
            if free < cores / 2.0 { continue; }
            let room = bytes - here().map(|r| r.bytes).sum::<f64>();
            let mut left = free;
            for &i in running {
                let r = &ran[i];
                if !older.contains(&r.node) || r.pinned || r.not_on.contains(name) || r.least > free || r.bytes > room { continue; }
                let take = (r.cores - gone.get(&i).copied().unwrap_or(0.0)).min(left).max(0.0);
                *gone.entry(i).or_default() += take;
                left -= take;
                total += take;
                // Track hours per box: the hour of the day (0-23, since midnight PT) when this minute falls.
                let hour = ((t - from as f64) / 3600.0).floor().clamp(0.0, 23.0) as i64;
                *hours_per_box.entry(name.clone()).or_default().entry(hour).or_default() += take / 60.0;
            }
        }
    }
    // Find the box with the most core-hours.
    for (name, hours) in &hours_per_box {
        let box_total: f64 = hours.values().sum();
        if best_box.as_ref().is_none_or(|(_, best)| box_total > *best) {
            best_box = Some((name.clone(), box_total));
        }
    }
    // Find the hours that hold at least a tenth of the best box's sum.
    let where_str = best_box.as_ref().and_then(|(name, box_total)| {
        let hours = hours_per_box.get(name)?;
        let tenth = box_total / 10.0;
        let qualifying: Vec<i64> = hours.iter().filter(|(_, core_h)| **core_h >= tenth).map(|(h, _)| *h).collect();
        if qualifying.is_empty() {
            None
        } else {
            let (first, last) = (*qualifying.iter().min()?, *qualifying.iter().max()?);
            Some((name.clone(), (first, last)))
        }
    });
    // core-minutes to core-hours
    (total / 60.0, where_str)
}

/// The holds of the day: bookings that have ended, with their cores, and whatever else node-history saw keep a box off.
/// None when node-history cannot be read: then game mode is not known.
fn held_of(db: &Connection, history: &Value, from: i64) -> Option<Vec<Held>> {
    let mut held: Vec<Held> = history.get("holds")?.as_array()?.iter().filter(|h| h[5] != "book")
        .filter_map(|h| Some(Held { node: h[0].as_str()?.to_owned(), start: h[1].as_f64()?, end: h[2].as_f64()?, cores: None })).collect();
    for r in rows(db, "SELECT node_id, ended_at, book FROM node_book_ends WHERE ended_at > ?", &[&from]).unwrap_or_default() {
        let b = parse_json(&r[2]).unwrap_or_default();
        if truthy(b.get("cards_only")) || truthy(b.get("yielded")) { continue; }
        let (Some(node), Some(end), Some(start)) = (r[0].as_str(), r[1].as_f64(), num(b.get("started")).or_else(|| num(b.get("at")))) else { continue };
        let cores = num(b.get("cores")).filter(|c| *c > 0.0 && !truthy(b.get("whole")));
        held.push(Held { node: node.to_owned(), start, end, cores });
    }
    Some(held)
}

/// (name, cores, bytes) fab has on each fast box, from its inventory: what it has less its reserve.
fn fast_room(inventory: &str, fast: &[String]) -> Vec<(String, f64, f64)> {
    let Ok(doc) = toml::from_str::<toml::Value>(inventory) else { return Vec::new() };
    let number = |v: Option<&toml::Value>| v.and_then(|v| v.as_float().or_else(|| v.as_integer().map(|i| i as f64))).unwrap_or(0.0);
    doc.get("node").and_then(toml::Value::as_array).into_iter().flatten().filter_map(|row| {
        let host = row.get("host").and_then(toml::Value::as_str).filter(|h| fast.iter().any(|f| f == h))?;
        let less = |key: &str| number(row.get("capabilities").and_then(|c| c.get(key))) - number(row.get("reserve").and_then(|c| c.get(key)));
        Some((host.to_owned(), less("threads"), less("ram_gb") * f64::from(1 << 30)))
    }).collect()
}
/// How long after a whole booking's end a job it kept off still waits without ringing: the placer's next rounds take it.
const BOOKING_GRACE_S: i64 = 300;
/// The share by which a number may be worse than the day before, beside its own step in `DAY`.
const DAY_WORSE: f64 = 0.25;
/// A day begins at 08:00 UTC, in the estate's quiet hours.
const DAY_START_S: i64 = 28_800;

fn day_of(db: &Connection, from: i64, fast: &[(String, f64, f64)], older: &[String], history: &Value) -> Option<Value> {
    // Jobs that ran in the day and ended up to six hours after it count for the idle cores only.
    let mut stmt = db.prepare("SELECT s.spec, f.stamp < ?2 FROM finished_jobs f CROSS JOIN job_specs s ON s.project_id = f.project_id AND s.job_id = f.job_id WHERE f.stamp >= ?1 AND f.stamp < ?2 + 21600").ok()?;
    let mut found = stmt.query([from, from + 86_400]).ok()?;
    let mut ran: Vec<Ran> = Vec::new();
    let mut dearest: Option<(f64, Value)> = None;
    let (mut landing, mut p0, mut unused, mut never, mut jobs) = (Vec::new(), 0.0_f64, 0.0, 0, 0);
    while let Some(row) = found.next().ok()? {
        let bytes = match row.get_ref(0).ok()? { ValueRef::Blob(b) | ValueRef::Text(b) => b, _ => continue };
        let Some(spec) = serde_json::from_slice::<Value>(bytes).ok().and_then(|v| v.get(FAB_SPEC_KEY).cloned()) else { continue };
        let used = |k: &str| num(spec.get("kind_use").and_then(|u| u.get(k)));
        if let (Some(node), Some(wall), Some(end)) = (spec.get("assigned_host").and_then(Value::as_str), used("wall_s"), num(spec.get("finished_ms"))) {
            let n = |k: &str| num(spec.get(k)).unwrap_or(0.0);
            ran.push(Ran {
                node: node.to_owned(), start: end / 1000.0 - wall, end: end / 1000.0, cores: n("allocated_cores"),
                least: num(spec.get("min_cores")).unwrap_or_else(|| n("allocated_cores")), bytes: n("memory_need_bytes"),
                pinned: truthy(spec.get("pin_host")) || truthy(spec.get("strict")),
                not_on: spec.get("exclude_hosts").and_then(Value::as_array).into_iter().flatten().filter_map(|h| h.as_str().map(str::to_owned)).collect(),
            });
        }
        if row.get::<_, i64>(1).ok()? == 0 { continue; }
        jobs += 1;
        let spent = num(spec.get("cpu_s")).unwrap_or(0.0);
        if spent > dearest.as_ref().map_or(0.0, |(most, _)| *most) { dearest = Some((spent, spec.clone())); }
        let Some(wall) = used("wall_s") else { never += 1; continue };
        unused += (used("held_core_s").unwrap_or(0.0) - used("used_core_s").or(used("held_core_s")).unwrap_or(0.0)).max(0.0) / 3600.0;
        // Only time in the line. `wall` is the last run's: after a requeue the line began again at `queued_ms`, the waits
        // before it stand in `waited_before_ms`, and the lost run and the outage that ended it are no wait.
        let again = num(spec.get("requeue_count")).is_some_and(|n| n > 0.0);
        let (Some(sent), Some(ended)) = (num(spec.get(if again { "queued_ms" } else { "created_ms" })), num(spec.get("finished_ms"))) else { continue };
        let before = if again { num(spec.get("waited_before_ms")).unwrap_or(0.0) } else { 0.0 };
        let waited = ((ended - sent + before) / 1000.0 - wall).max(0.0);
        if spec.get("priority").and_then(Value::as_str) == Some("p0") { p0 = p0.max(waited); }
        if spec.get("idempotency_key").and_then(Value::as_str).is_some_and(|k| k.starts_with(LAND_KEY)) { landing.push(waited); }
    }
    landing.sort_by(f64::total_cmp);
    let at = |tenths: usize| landing.get(landing.len().saturating_sub(1) * tenths / 10).copied().unwrap_or(0.0).round();
    let idle_result = held_of(db, history, from).filter(|_| !fast.is_empty()).map(|held| idle_beside(&ran, &held, fast, older, from));
    let idle = idle_result.as_ref().map(|(total, _)| total.round());
    let fast_idle_where = idle_result.as_ref().and_then(|(_, where_opt)| {
        where_opt.as_ref().map(|(name, (first, last))| {
            // Format as "name, X AM to Y AM PT" or "name, X PM to Y PM PT"
            // The range is [first, last), so the end is (last + 1) % 24.
            let fmt_hour = |h: i64| {
                let hour_12 = if h % 12 == 0 { 12 } else { h % 12 };
                let am_pm = if h < 12 { "AM" } else { "PM" };
                format!("{hour_12} {am_pm}")
            };
            format!("{name}, {} to {} PT", fmt_hour(*first), fmt_hour((*last + 1) % 24))
        })
    });
    let dearest = dearest.map(|(_, spec)| dearest_job(db, &spec));
    if jobs == 0 { return None; }
    let mut result = json!({"dearest": dearest, "fast_idle_core_h": idle, "landing_middle_s": at(5), "landing_tenth_s": at(9), "p0_longest_s": p0.round(), "unused_core_min": (unused * 60.0 / f64::from(jobs)).round(), "never_started": (f64::from(never) * 1000.0 / f64::from(jobs)).round(), "jobs": jobs});
    if let Some(where_str) = fast_idle_where {
        result.as_object_mut().unwrap().insert("fast_idle_where".to_string(), json!(where_str));
    }
    Some(result)
}

/// The day's job with the most core-hours: what it ran in five words, its project and seat (else who sent it), box, hours.
fn dearest_job(db: &Connection, spec: &Value) -> String {
    let text = |v: Option<&Value>| v.and_then(Value::as_str).filter(|s| !s.is_empty()).map(str::to_owned);
    let name = |sql: &str, id: Option<&Value>| text(id).and_then(|id| rows(db, sql, &[&id])?.first().and_then(|r| r[0].as_str().map(str::to_owned)));
    // A leading `env NAME=VALUE` says nothing of the work; a script given inline is named, not printed.
    let what: Vec<String> = spec.get("command").and_then(Value::as_array).into_iter().flatten().filter_map(Value::as_str)
        .skip_while(|w| *w == "env" || w.split_once('=').is_some_and(|(k, _)| !k.is_empty() && k.chars().all(|c| c.is_ascii_uppercase() || c == '_')))
        .map(|w| if w.contains('\n') { "(inline script)".to_owned() } else { head(w, 24) })
        .take(5).collect();
    let project = name("SELECT display_name FROM projects WHERE project_id = ?", spec.get("project"));
    let seat = text(spec.get("serves").and_then(|s| s.get("seat"))).or_else(|| name("SELECT display_name FROM principals WHERE principal_id = ?", spec.get("submitted_by")));
    let used = |v: Option<&Value>| num(v).unwrap_or(0.0) / 3600.0;
    format!("{} {:.1} core-h in {:.1} h on {}, project {}, seat {}: {}", text(spec.get("job_id")).unwrap_or_default(), used(spec.get("cpu_s")),
        used(spec.get("kind_use").and_then(|u| u.get("wall_s"))), text(spec.get("assigned_host")).unwrap_or_else(|| "?".into()),
        project.unwrap_or_else(|| "unknown".into()), seat.unwrap_or_else(|| "unknown".into()), what.join(" "))
}

/// The day's line, and as a flag when one of its numbers is worse than the day before's.
fn day_line(days: &Value, name: &str) -> Option<(String, bool)> {
    let (day, before) = (days.get("day")?, days.get("before")?);
    let mut worse = false;
    let words: Vec<String> = DAY.iter().map(|(key, says, step)| {
        // A number one of the two days could not read is said to be unknown, never zero.
        if [day, before].iter().any(|d| d.get(*key).is_some_and(Value::is_null)) { return format!("{says} unknown"); }
        let (a, b) = (num(day.get(*key)).unwrap_or(0.0), num(before.get(*key)).unwrap_or(0.0));
        let bad = a > b * (1.0 + DAY_WORSE) && a - b >= *step;
        worse |= bad;
        format!("{says} {a:.0} ({b:.0}{})", if bad { ", WORSE" } else { "" })
    }).collect();
    let dearest = day.get("dearest").and_then(Value::as_str).map(|d| format!("; dearest job: {d}")).unwrap_or_default();
    // Append the fast-idle box and hours after the sixth number, if present.
    let fast_idle_where = day.get("fast_idle_where").and_then(Value::as_str).map(|where_str| format!(", most on {where_str}")).unwrap_or_default();
    let sixth_idx = 5; // The sixth number (fast_idle_core_h) is at index 5 in the words vector.
    let mut line_words = words;
    if !fast_idle_where.is_empty() && line_words.len() > sixth_idx {
        // Append to the sixth number's word.
        line_words[sixth_idx] = format!("{}{fast_idle_where}", line_words[sixth_idx]);
    }
    Some((format!("day {name}: {} jobs ({}), the day before in brackets: {}{dearest}", opt(day.get("jobs")), opt(before.get("jobs")), line_words.join("; ")), worse))
}

/// Identity admission needs *all* registered hosts, not just live inventory rows.
/// Never fall back to a partial probe or silently discard an unparseable node.
pub(crate) fn registered_worker_names(global: &Path, settings: &Map<String, Value>, limit: usize, timeout: Duration) -> Option<BTreeSet<String>> {
    worker_register(global, std::env::var_os("HOME").map(PathBuf::from).as_deref(), settings, limit, timeout)
}

fn worker_register(global: &Path, home: Option<&Path>, settings: &Map<String, Value>, limit: usize, timeout: Duration) -> Option<BTreeSet<String>> {
    let (c, refused) = conf(settings);
    if !refused.is_empty() { return None; }
    // A Fleet whose settings say nothing of fabd has the one `fab init-local` made, in this user's home. One that says
    // anything, an empty word or null too, is asked for the fabd it names and for no other.
    let state = if ["fabd_node.front_host", "fabd_node.host", "fabd_node.root"].iter().all(|key| !settings.contains_key(*key)) {
        home?.join(".fab/fabd")
    } else {
        fabd_here(&c, &hostname(), Some(global)).ok()?.1
    };
    let db = Connection::open_with_flags(state.join("fabd.sqlite3"), OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX).ok()?;
    db.busy_timeout(timeout).ok()?;
    worker_names(&db, limit)
}

fn worker_names(db: &Connection, limit: usize) -> Option<BTreeSet<String>> {
    let mut query = db.prepare("SELECT executor_id, node_id FROM nodes LIMIT ?1").ok()?;
    let mut rows = query.query([i64::try_from(limit.checked_add(1)?).ok()?]).ok()?;
    let mut names = BTreeSet::new();
    let mut count = 0;
    while let Some(row) = rows.next().ok()? {
        count += 1;
        if count > limit { return None; }
        let executor: String = row.get(0).ok()?;
        let name: String = row.get(1).ok()?;
        if executor.is_empty() || name.trim().is_empty() { return None; }
        // A machine lent for a time is on no tailnet, or fabd would have asked for its device first (its executor is `lent`).
        if (executor != "local" || name != "local") && executor != "lent" { names.insert(name); }
    }
    (count != 0).then_some(names)
}

/// danger: login: no phone signs in on a fresh install, or one signs in with no list of the workers
#[test]
fn owner_device_worker_register_of_a_fresh_install_is_the_one_init_local_made() {
    let home = std::env::temp_dir().join(format!("own-fabd-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&home);
    let read = |settings: Value| worker_register(&home, Some(&home), settings.as_object().unwrap(), 8, Duration::from_secs(1));
    assert!(read(serde_json::json!({})).is_none(), "no fabd, no list: nobody signs in");
    std::fs::create_dir_all(home.join(".fab/fabd")).unwrap();
    Connection::open(home.join(".fab/fabd/fabd.sqlite3")).unwrap()
        .execute_batch("CREATE TABLE nodes(executor_id TEXT, node_id TEXT); INSERT INTO nodes VALUES ('local','local'), ('remote','spare')").unwrap();
    assert_eq!(read(serde_json::json!({})), Some(BTreeSet::from(["spare".into()])));
    for said in [serde_json::json!({"fabd_node.host": "another-box", "fabd_node.root": "/srv/fabd"}), serde_json::json!({"fabd_node.root": "/srv/fabd"}),
                 serde_json::json!({"fabd_node.host": null}), serde_json::json!({"fabd_node.front_host": ""})] {
        assert!(read(said.clone()).is_none(), "a fabd the settings speak of is the only one asked: {said}");
    }
    let _ = std::fs::remove_dir_all(&home);
}

#[test]
fn owner_device_worker_register_includes_offline_and_rejects_partial_reads() {
    let db = Connection::open_in_memory().unwrap();
    assert!(worker_names(&db, 3).is_none());
    db.execute_batch("CREATE TABLE nodes(executor_id TEXT, node_id TEXT, online INT);
        INSERT INTO nodes VALUES ('local','local',1), ('remote','alias',0), ('local','other',1);").unwrap();
    assert_eq!(worker_names(&db, 3), Some(BTreeSet::from(["alias".into(), "other".into()])));
    assert!(worker_names(&db, 2).is_none());
    db.execute_batch("INSERT INTO nodes VALUES ('lent','rented',1)").unwrap();
    assert_eq!(worker_names(&db, 4), Some(BTreeSet::from(["alias".into(), "other".into()])));
    db.execute_batch("DELETE FROM nodes WHERE executor_id='lent'").unwrap();
    // fabd's node.remove deletes the row: its box asks no worker entry from the next read on.
    db.execute_batch("DELETE FROM nodes WHERE node_id='alias'").unwrap();
    assert_eq!(worker_names(&db, 3), Some(BTreeSet::from(["other".into()])));
    db.execute_batch("INSERT INTO nodes VALUES ('remote','alias',0)").unwrap();
    db.execute_batch("INSERT INTO nodes VALUES ('remote',NULL,0)").unwrap();
    assert!(worker_names(&db, 4).is_none());
}

/// /proc/loadavg's three numbers.
fn loadavg() -> Option<Vec<f64>> {
    let text = read_small(Path::new("/proc/loadavg"))?;
    let v: Vec<f64> = text.split_whitespace().take(3).filter_map(|w| w.parse().ok()).collect();
    (v.len() == 3).then_some(v)
}

/// Where fabd runs: (host, its state directory) when it runs here; Err the words of the UNKNOWN row. fabd_node.root
/// resolves under `global` as fabd_node.rs renders the unit's --state-root (expand_fleet_path: `{global}/fabd`, the
/// shipped default, names the same directory here).
fn fabd_here(c: &Conf, here: &str, global: Option<&Path>) -> Result<(String, PathBuf), String> {
    let front = c.t("fabd_node.front_host");
    let host = if front.is_empty() { c.t("fabd_node.host") } else { front.clone() };
    let raw = c.t("fabd_node.root");
    let root = global.map_or_else(|| raw.clone(), |g| fleetd_fab::fabd_node::expand_fleet_path(&raw, g));
    if host.is_empty() || !root.starts_with('/') {
        return Err(format!(
            "fleet names no fabd host and absolute root (fabd_node.front_host={front:?}, fabd_node.host={:?}, fabd_node.root={raw:?})",
            c.t("fabd_node.host")
        ));
    }
    if host != here {
        return Err(format!("fabd runs on {host}, not on {here}; fleetd fab-share-check reads fabd's database where fabd runs"));
    }
    Ok((host, Path::new(&root).join("state")))
}

// ---------------------------------------------------------------------------------------------------------------
// The judgement: the Python's flags_of, watched_flags, table and posted_flags.

fn rows_with<'a>(server: &'a [Value], key: &'a str) -> impl Iterator<Item = &'a Value> + 'a {
    server.iter().filter(move |r| r.get(key).is_some())
}

fn database_readable(server: &[Value]) -> bool {
    !server.iter().any(|r| r.get("fabd_unknown").is_some() || r.get("fabd_db_unknown").is_some())
}

/// A leading `<snake_case>: ` rule key (e.g. `land_disk_reserve: `, `disk_blocked: `): (the key, the text after it).
pub(crate) fn rule_prefix(s: &str) -> Option<(&str, &str)> {
    s.split_once(": ").filter(|(lead, _)| {
        lead.contains('_')
            && lead.starts_with(|c: char| c.is_ascii_lowercase())
            && lead.bytes().all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_')
    })
}

/// Strip a leading `<snake_case>: ` rule key (`rule_prefix`).
fn strip_rule_prefix(s: &str) -> &str {
    rule_prefix(s).map_or(s, |(_, rest)| rest)
}

/// The placer's own clause about the pinned node, from the queue row's last reason; UNKNOWN when it has none.
fn pin_reason(pin: &str, why: Option<&str>, chars: usize) -> String {
    for clause in why.unwrap_or("").split("; ") {
        let clause = clause.split(" (judged ").next().unwrap_or("").trim();
        let clause = clause.strip_prefix("placement: ").unwrap_or(clause);
        let clause = strip_rule_prefix(clause);
        if clause.starts_with(&format!("{pin} ")) && !clause.contains("is not the pinned host") {
            return head(clause, chars);
        }
    }
    "reason UNKNOWN".into()
}

/// Each node's disk, store and stalled-job flags.
fn node_flags(host: &str, row: &Node, server: &[Value], c: &Conf, now: f64, flags: &mut Vec<String>) {
    let caps: BTreeMap<String, f64> = rows_with(server, "cap").filter_map(|r| Some((opt(r.get("cap")), num(r.get("gb"))?))).collect();
    let gc: BTreeMap<String, &Value> = rows_with(server, "gc").map(|r| (opt(r.get("gc")), r)).collect();
    let walls = walls_of(server);
    for d in &row.df {
        let bar = if d.mount == "/" { c.i("BOOT_PCT") } else { c.i("STORAGE_PCT") };
        if d.pct >= bar {
            flags.push(format!("{host}: {} at {}% ({}G free; bar {bar}%)", d.mount, d.pct, d.free_gb));
        }
    }
    // The build store belongs on the fast drive, which on most nodes is the boot drive, so a store on / is no flag by
    // itself; target_cap_gb caps its target/ (node gc LRU-reaps idle targets past it), and the whole store is judged
    // only against hot_max_gb. Builds grow target/ between hourly gc passes, so a reading over the cap is the sawtooth
    // while gc's own last pass (inside gc_fresh_s) says it held it ("within").
    let empty = json!({});
    let last = gc.get(host).copied().unwrap_or(&empty);
    // "STILL OVER ... used within 900 s ... without them within" is not a success.
    // Only the two actual cap verdicts, before or after a sweep, excuse between-pass growth.
    let held = last.get("target").and_then(Value::as_str).and_then(|s| s.strip_prefix("target-cap: ")).is_some_and(|s| {
        let verdict = s.strip_prefix("now ").unwrap_or(s);
        verdict.split_once("G within ").is_some_and(|(used, cap)| digits(used) && cap.strip_suffix('G').is_some_and(digits))
    }) && num(last.get("at")).is_some_and(|at| now - at < c.f("GC_FRESH_S"));
    for h in &row.hot {
        if let Some(cap) = caps.get(host) {
            if h.gen == "0.1" && digits(&h.target_gb) && h.target_gb.parse::<f64>().unwrap_or(0.0) > *cap && !held {
                let why = if truthy(last.get("kept_live")) {
                    "node gc's last pass kept targets that live jobs hold, so the cap is below the working set"
                } else {
                    "node gc is not holding it"
                };
                flags.push(format!("{host}: fab 0.1 target/ is {}G, over its cap {}G (target_cap_gb): {why}", h.target_gb, g(*cap)));
            }
        }
        let own_volume = h.mount == h.path || h.mount == h.real;
        let gb = if digits(&h.gb) { h.gb.parse::<i64>().ok() } else { None };
        if h.gen == "0.1" && !own_volume && gb.is_some_and(|gb| gb > c.i("HOT_MAX_GB")) {
            flags.push(format!("{host}: fab 0.1 build store {} is {}G (bar {}G)", h.path, h.gb, c.i("HOT_MAX_GB")));
        }
        if h.gen == "early" && gb.is_some_and(|gb| gb > c.i(LEGACY_STORE_KEY)) {
            flags.push(format!("{host}: retired legacy fab store {} grew back to {}G", h.path, h.gb));
        }
    }
    // The store scan's own word: a du past its bound is a size UNKNOWN this run, never a node lost.
    for h in &row.hot {
        if h.gb == "TIMEOUT" {
            flags.push(format!("{host}: du of {} timed out after {}s: its size is UNKNOWN this run", h.path, c.i("DU_S")));
        }
        if h.target_gb == "TIMEOUT" {
            let bound = c.i("TARGET_DU_S");
            flags.push(format!("{host}: du of {}/target timed out after {bound}s: its size is UNKNOWN this run", h.path));
        }
    }
    match row.du_rc {
        Some(124) => flags.push(format!(
            "{host}: the store scan did not finish within {}s: stores it did not reach are UNKNOWN this run",
            c.i("DU_SSH_TIMEOUT_S")
        )),
        Some(rc) if rc != 0 && row.hot.is_empty() => flags.push(format!("{host}: the store scan failed (ssh rc {rc}): stores UNKNOWN this run")),
        _ => {}
    }
    // A job that holds its grant with a silent log and no CPU. A flag, never a kill: the CPU sample covers the job's
    // whole cgroup.
    for j in &row.run {
        let job = format!("job_{}", j.unit.rsplit('-').next().unwrap_or(&j.unit));
        if walls.get(&job).copied().unwrap_or(0.0) >= c.f("SERVICE_WALL_H") * 3_600_000.0 {
            continue;
        }
        if j.silent_s >= c.i("STALL_MIN") * 60 && j.cpu_ms_s < c.i("STALL_CPU_MS") {
            flags.push(format!("{host}: job {} log silent {}m at {} ms CPU/s: stalled? (fab job get {job})", j.unit, j.silent_s.div_euclid(60), j.cpu_ms_s));
        }
    }
}

fn walls_of(server: &[Value]) -> BTreeMap<String, f64> {
    rows_with(server, "wall").map(|r| (opt(r.get("wall")), num(r.get("ms")).unwrap_or(0.0))).collect()
}

/// Per waiting project, the nodes its waiters can start on: None = any node, else the strict pins. Each queue flag goes
/// to `flags` as it is read.
type Waiting = BTreeMap<String, Option<BTreeSet<String>>>;

fn queue_flags(server: &[Value], c: &Conf, flags: &mut Vec<String>) -> Waiting {
    // The rule `node_booked` in the placer's last reason: a whole booking keeps the job off node `pin`, bare for a pinned
    // job or named with the node.
    let waits_booked = |pin: &str, why: Option<&str>| why.unwrap_or("").split("; ").any(|clause| {
        let clause = clause.split(" (judged ").next().unwrap_or("").trim();
        let clause = clause.strip_prefix("placement: ").unwrap_or(clause);
        clause == "node_booked" || clause.strip_prefix(pin).is_some_and(|rest| rest == ": node_booked")
    });
    let mut waiting = Waiting::new();
    let (queue_wait, share_wait) = (c.i("QUEUE_WAIT_S"), c.i("SHARE_WAIT_S"));
    for r in rows_with(server, "queued") {
        let project = opt(r.get("queued"));
        let w = r.get("wait_s").and_then(Value::as_i64);
        // Such a job waits as asked: printed with who and until when, under a word --post does not send, until that
        // booking has been over for BOOKING_GRACE_S (then its row is not read and the job rings).
        let pinned = r.get("pin").and_then(Value::as_str).filter(|p| !p.is_empty());
        let booked = pinned.filter(|p| waits_booked(p, r.get("why").and_then(Value::as_str)));
        let booking = booked.and_then(|p| rows_with(server, "booked").filter(|b| b["booked"] == *p).max_by_key(|b| b["until"].as_i64()));
        if let (Some(pin), Some(b)) = (booked, booking) {
            if w.is_some_and(|w| w >= share_wait) {
                let until = b["until"].as_i64().map_or_else(|| "?".to_owned(), fleetd_infra::time::epoch_ts);
                flags.push(format!("booked: {project} job {} waits for {pin}, booked by {} until {until}", opt(r.get("job")), opt(b.get("by"))));
            }
            continue;
        }
        if let Some(w) = w.filter(|w| *w >= queue_wait) {
            flags.push(format!("queue: {project} job {} has waited {}m (bar {}m)", opt(r.get("job")), w.div_euclid(60), queue_wait.div_euclid(60)));
        }
        // Only a job that has waited share_wait_s counts as waiting on a share.
        if w.is_none_or(|w| w < share_wait) {
            continue;
        }
        let Some(pin) = r.get("pin").and_then(Value::as_str).filter(|p| !p.is_empty()) else {
            waiting.insert(project, None);
            continue;
        };
        if let Some(pins) = waiting.entry(project.clone()).or_insert_with(|| Some(BTreeSet::new())) {
            pins.insert(pin.to_owned());
        }
        // A pinned waiter waits on its one node, whoever holds the cores elsewhere.
        let reason = if booked.is_some() { "node_booked, and no booking of it reads".to_owned() }
            else { pin_reason(pin, r.get("why").and_then(Value::as_str), c.i("PIN_REASON_CHARS").max(0) as usize) };
        flags.push(format!("queue: {project} job {} waits {}m+ pinned to {pin}: {reason}", opt(r.get("job")), share_wait.div_euclid(60)));
    }
    waiting
}

fn flags_of(nodes: &[(String, Node)], server: &[Value], c: &Conf, now: f64) -> Vec<String> {
    let mut flags: Vec<String> =
        rows_with(server, "fabd_unknown").map(|r| format!("fabd: where it runs is UNKNOWN ({}); no server reading", opt(r.get("fabd_unknown")))).collect();
    flags.extend(rows_with(server, "fabd_db_unknown").map(|r| format!("fabd: database is UNKNOWN ({}); keeping earlier database-backed alerts", opt(r.get("fabd_db_unknown")))));
    for (host, row) in nodes {
        if row.reachable {
            node_flags(host, row, server, c, now, &mut flags);
        } else {
            flags.push(format!("{host}: UNREACHABLE"));
        }
    }
    let waiting = queue_flags(server, c, &mut flags);
    let mut by_node: Vec<(String, Vec<(String, f64)>)> = Vec::new();
    for r in rows_with(server, "run") {
        let (node, project, cores) = (opt(r.get("node")), opt(r.get("run")), num(r.get("cores")).unwrap_or(0.0));
        let at = by_node.iter().position(|(n, _)| *n == node).unwrap_or_else(|| {
            by_node.push((node, Vec::new()));
            by_node.len() - 1
        });
        let projects = &mut by_node[at].1;
        match projects.iter_mut().find(|(p, _)| *p == project) {
            Some((_, c)) => *c += cores,
            None => projects.push((project, cores)),
        }
    }
    let share_wait = c.i("SHARE_WAIT_S");
    for (node, projects) in &by_node {
        let total: f64 = projects.iter().map(|(_, c)| c).sum();
        for (project, cores) in projects {
            let others: Vec<&str> =
                waiting.iter().filter(|(p, pins)| *p != project && pins.as_ref().is_none_or(|s| s.contains(node))).map(|(p, _)| p.as_str()).collect();
            if total != 0.0 && cores * 100.0 / total >= c.f("SHARE_PCT") && !others.is_empty() {
                let others = others.join(", ");
                flags.push(format!("{node}: {project} asks {cores:.0} of {total:.0} running cores while {others} waits {}m+", share_wait.div_euclid(60)));
            }
        }
    }
    flags.extend(watched_flags(nodes, server, c, now));
    flags
}

/// What shuts a node's CPUs to its waiting cgroups: each limit once, with the first cgroup under it and how many more.
fn shut_by(shut: &[Shut]) -> String {
    let mut by: Vec<(&Shut, usize)> = Vec::new();
    for s in shut {
        match by.iter_mut().find(|(x, _)| x.kind == s.kind && x.limit == s.limit) {
            Some((_, n)) => *n += 1,
            None => by.push((s, 1)),
        }
    }
    let said: Vec<String> = by.iter().take(4).map(|(s, n)| {
        let name = s.cgroup.rsplit('/').next().unwrap_or(&s.cgroup);
        let more = if *n > 1 { format!(" and {} more", n - 1) } else { String::new() };
        if s.kind == "cap" { format!("cpu.max of {} CPUs on {name}{more}", s.limit) } else { format!("a cpuset of CPUs {} on {name}{more}", s.limit) }
    }).collect();
    match said.len() {
        0 => "UNKNOWN (no cpu.max and no cpuset on what waits: a pinned process, a lock or a gate)".to_owned(),
        n if n < by.len() => format!("{}, and {} other limits", said.join(", "), by.len() - n),
        _ => said.join(", "),
    }
}

/// A node's cpu and io flags: each pressure over its bar names its resource, load5 over threads the context. Load
/// alone pages only where the kernel gives no cpu pressure.
fn pressure_flags(host: &str, row: &Node, c: &Conf, flags: &mut Vec<String>) {
    let load = row.load.as_ref().filter(|l| l.threads > 0).map(|l| (l, l.load5 * 100.0 / l.threads as f64));
    let context = load.map_or_else(|| "load UNKNOWN".to_owned(), |(l, pct)| format!("load5 {:.1} on {} threads is {pct:.0}%", l.load5, l.threads));
    let bar = c.f("NODE_CPU_PRESSURE_PCT");
    match row.psi.cpu_some {
        Some(cpu) if cpu > bar => {
            let waiting_now = row.psi.cpu_now.is_some_and(|p| p > bar) || !row.shut.is_empty();
            let idle = row.idle.zip(load)
                .filter(|_| waiting_now)
                .filter(|(idle, (l, _))| idle * 100.0 >= c.f("NODE_IDLE_PCT") * l.threads as f64);
            if let Some((idle, (l, _))) = idle {
                flags.push(format!(
                    "idle {host}: {idle:.0} of {} CPUs idle while jobs wait (bar {}%), so not busy: shut by {}; pressure some avg60 {cpu:.1}%; {context}",
                    l.threads,
                    g(c.f("NODE_IDLE_PCT")),
                    shut_by(&row.shut)
                ));
            } else { flags.push(format!("cpu {host}: pressure some avg60 {cpu:.1}% (bar {}%); {context}", g(bar))); }
        }
        Some(_) => {}
        None => {
            if let Some((l, pct)) = load.filter(|(_, pct)| *pct > c.f("NODE_LOAD_PCT")) {
                flags.push(format!(
                    "load {host}: load5 {:.1} (load1 {:.1}) on {} threads is {pct:.0}% (bar {}%); no PSI on this node, judged by load",
                    l.load5,
                    l.load1,
                    l.threads,
                    g(c.f("NODE_LOAD_PCT"))
                ));
            }
        }
    }
    let Some(d) = &row.drive else { return };
    let who = format!("largest reader {}; largest writer {}", row.reader.as_deref().unwrap_or("none seen"), row.writer.as_deref().unwrap_or("none seen"));
    let (some_bar, full_bar) = (c.f("NODE_IO_SOME_PCT"), c.f("NODE_IO_PRESSURE_PCT"));
    if d.some > some_bar || d.full > full_bar {
        flags.push(format!(
            "io {host}: something waited on the drive {:.1}% of the last {:.0} min, everything {:.1}% (bars {}% and {}%); {who}; {context}",
            d.some, d.mins, d.full, g(some_bar), g(full_bar)
        ));
    }
    let free_gb = row.io.as_ref().map_or(0.0, |io| io.free_kb as f64 * 1024.0 / 1e9);
    if d.refault_mb_s > c.f("REFAULT_MB_S") && free_gb > c.f("REFAULT_FREE_GB") {
        flags.push(format!(
            "fault {host}: file cache read again from the drive at {:.0} MB/s over the last {:.0} min with {free_gb:.0} GB free (bar {} MB/s over {} GB): a fault of the box; {who}",
            d.refault_mb_s, d.mins, g(c.f("REFAULT_MB_S")), g(c.f("REFAULT_FREE_GB"))
        ));
    }
}

/// The hourly node-health flags. Each reads "<kind> <subject>: <reading>"; the text before ": " is its key.
fn watched_flags(nodes: &[(String, Node)], server: &[Value], c: &Conf, now: f64) -> Vec<String> {
    let mut flags = Vec::new();
    let ignore = Some(c.t("RUNAWAY_IGNORE")).filter(|p| !p.is_empty()).and_then(|p| regex_lite::Regex::new(&p).ok());
    let fab_cgroup = c.t("FAB_CGROUP");
    let db_readable = database_readable(server);
    for (host, row) in nodes {
        pressure_flags(host, row, c, &mut flags);
        if !db_readable { continue; } // a missing booking read is not proof the node is unbooked
        let holds: Vec<&Value> = rows_with(server, "hold").filter(|r| r.get("hold").and_then(Value::as_str) == Some(host.as_str())).collect();
        let whole = holds.iter().any(|h| h.get("cores").is_none_or(Value::is_null));
        let booked: f64 = holds.iter().filter_map(|h| num(h.get("cores"))).sum();
        // A busy container's fab.job: Some(None) is a container whose label could not be read, None no container.
        let job_of = |cgroup: &str| -> Option<Option<&str>> {
            let id = cgroup.rsplit('/').next()?.strip_prefix("docker-")?.strip_suffix(".scope")?;
            Some(row.boxes.iter().find(|(b, _)| b == id).map(|(_, job)| job.as_str()))
        };
        for p in &row.procs {
            if !fab_cgroup.is_empty() && format!("{}/", p.cgroup).contains(&fab_cgroup) {
                continue;
            }
            if ignore.as_ref().is_some_and(|re| re.is_match(&p.cgroup)) || whole {
                continue;
            }
            let bar = c.f("RUNAWAY_CORES");
            let label = job_of(&p.cgroup);
            let job = label.flatten().filter(|j| *j != "-");
            let granted = job.and_then(|j| rows_with(server, "granted").find(|r| r.get("granted").and_then(Value::as_str) == Some(j)));
            let name = p.cgroup.trim_end_matches('/').rsplit('/').next().filter(|n| !n.is_empty()).unwrap_or("/");
            // A running job's containers are its own work until together they pass the most it may be granted by the bar.
            if let (Some(job), Some(granted)) = (job, granted) {
                let ceiling = num(granted.get("cores")).unwrap_or(0.0);
                let used: f64 = row.procs.iter().filter(|q| job_of(&q.cgroup).flatten() == Some(job)).map(|q| q.cores).sum();
                if used - ceiling >= bar {
                    flags.push(format!(
                        "runaway {host} {name}: {:.1} cores (busiest pid {} {}); fab job {job}'s containers use {used:.1} cores, {} or more over the {} it may be granted",
                        p.cores, p.pid, p.comm, g(bar), g(ceiling)
                    ));
                }
                continue;
            }
            if p.cores - booked < bar {
                continue;
            }
            let why = match (label, job) {
                (_, Some(job)) => format!("; its fab job {job} was not running when this pass read fabd"),
                (Some(None), None) => "; its fab.job label could not be read".to_owned(),
                _ => String::new(),
            };
            flags.push(format!(
                "runaway {host} {name}: {:.1} cores outside fab (busiest pid {} {}); fab bookings on {host} hold {} cores (bar {} unbooked){why}",
                p.cores,
                p.pid,
                p.comm,
                g(booked),
                g(bar)
            ));
        }
    }
    let walls = walls_of(server);
    let usual: BTreeMap<String, &Value> = rows_with(server, "usual").map(|r| (opt(r.get("usual")), r)).collect();
    for r in rows_with(server, "live") {
        if walls.get(&opt(r.get("live"))).copied().unwrap_or(0.0) >= c.f("SERVICE_WALL_H") * 3_600_000.0 {
            continue; // a declared service runs as long as its wall
        }
        let ran = now - num(r.get("since")).unwrap_or(now);
        let argv = r.get("argv").filter(|a| truthy(Some(a))).map_or_else(|| "argv UNKNOWN".to_owned(), py);
        let grant = num(r.get("cores")).unwrap_or(0.0);
        let over_walls = usual.get(&opt(r.get("kind"))).is_some_and(|u| {
            let (us, un) = (num(u.get("s")).unwrap_or(0.0), u.get("n").and_then(Value::as_i64).unwrap_or(0));
            un >= c.i("WALL_MIN_N") && ran >= c.f("WALL_MIN_S") && ran > c.f("WALL_FACTOR") * us
        });
        if !over_walls && opt(r.get("kind_word")) == "TEST" && grant > 0.0 && grant * ran / 3600.0 > CORE_H_BAR {
            flags.push(format!(
                "overrun {}: {} job on {} has run {}, holding {} of its {} cores: {} core-hours (bar {}); {argv}",
                opt(r.get("live")),
                opt(r.get("project")),
                opt(r.get("node")),
                age_m_hm(ran),
                grant,
                g(grant),
                (grant * ran / 3600.0 * 10.0).round() / 10.0,
                g(CORE_H_BAR)
            ));
        }
        let Some(u) = usual.get(&opt(r.get("kind"))) else { continue };
        let (us, un) = (num(u.get("s")).unwrap_or(0.0), u.get("n").and_then(Value::as_i64).unwrap_or(0));
        if un < c.i("WALL_MIN_N") || ran < c.f("WALL_MIN_S") || ran <= c.f("WALL_FACTOR") * us {
            continue;
        }
        flags.push(format!(
            "overrun {}: {} job on {} has run {}, {:.1}x its kind's usual {} (p90 of {un}; bar {}x): {argv}",
            opt(r.get("live")),
            opt(r.get("project")),
            opt(r.get("node")),
            age_m_hm(ran),
            ran / us.max(1.0),
            age_m_hm(us),
            g(c.f("WALL_FACTOR"))
        ));
    }
    for r in rows_with(server, "dup") {
        let jobs: Vec<String> = r.get("dup").and_then(Value::as_array).map(|a| a.iter().map(py).collect()).unwrap_or_default();
        // Who each job is: the key, the text before ": ", stays the job ids, so a standing duplicate is not posted again
        // for the added words.
        let who: Vec<String> = jobs.iter().map(|j| who_text(j, dup_who(r, j), now)).collect();
        flags.push(format!(
            "duplicate {}: {} has {} identical jobs queued or running (ref {}; {}): {}",
            jobs.join(","),
            opt(r.get("project")),
            jobs.len(),
            head(&opt(r.get("ref")), 12),
            who.join("; "),
            opt(r.get("argv"))
        ));
    }
    flags
}

/// A duplicate row's who for one of its jobs.
fn dup_who<'a>(r: &'a Value, job: &str) -> Option<&'a Value> {
    r.get("who").and_then(Value::as_array)?.iter().find(|w| w.get("job").and_then(Value::as_str) == Some(job))
}

/// "<job> seat <seat>[ lane <lane>] on <node>|not placed age <age>": an unknown seat reads "seat unknown", never a guess.
fn who_text(job: &str, who: Option<&Value>, now: f64) -> String {
    let Some(who) = who else { return format!("{job} seat unknown") };
    let text = |k: &str| who.get(k).and_then(Value::as_str).map(str::to_owned);
    let mut s = format!("{job} seat {}", text("seat").unwrap_or_else(|| "unknown".into()));
    if let Some(lane) = text("lane") {
        s.push_str(&format!(" lane {lane}"));
    }
    s.push_str(&text("node").map_or_else(|| " not placed".to_owned(), |n| format!(" on {n}")));
    match num(who.get("since")) {
        Some(t) => s.push_str(&format!(" age {}", age_m_hm((now - t).max(0.0)))),
        None => s.push_str(" age UNKNOWN"),
    }
    s
}

/// The seats a post wakes for its duplicate lines: each posted duplicate's jobs' seats, in order, once each. Only a seat
/// written as one address (letters, digits, "._/-") is woken; any other still reads in its line.
fn dup_seats(server: &[Value], lines: &[String]) -> Vec<String> {
    let mut seats: Vec<String> = Vec::new();
    for r in rows_with(server, "dup") {
        let ids: Vec<String> = r.get("dup").and_then(Value::as_array).map(|a| a.iter().map(py).collect()).unwrap_or_default();
        let key = format!("duplicate {}: ", ids.join(","));
        if !lines.iter().any(|l| l.starts_with(&key)) {
            continue;
        }
        for w in r.get("who").and_then(Value::as_array).into_iter().flatten() {
            let Some(seat) = w.get("seat").and_then(Value::as_str) else { continue };
            let address = !seat.is_empty() && seat.chars().all(|c| c.is_ascii_alphanumeric() || "._/-".contains(c));
            if address && !seats.iter().any(|s| s == seat) {
                seats.push(seat.to_owned());
            }
        }
    }
    seats
}

/// The post's first line: the seats that own its duplicates, the configured owner in cc unless one of them; with no such
/// seat, the owner alone.
fn addressed(owner: &str, seats: &[String]) -> String {
    if seats.is_empty() {
        return format!("@{owner} {HEAD}");
    }
    let to = seats.iter().map(|s| format!("@{s}")).collect::<Vec<_>>().join(" ");
    if seats.iter().any(|s| s.eq_ignore_ascii_case(owner)) {
        format!("{to} {HEAD}")
    } else {
        format!("{to} {HEAD} (cc @{owner})")
    }
}

fn table(nodes: &[(String, Node)], server: &[Value]) -> Vec<String> {
    let mut lines = Vec::new();
    for (host, row) in nodes {
        let mut df: Vec<&Df> = row.df.iter().collect();
        df.sort_by(|a, b| a.mount.cmp(&b.mount));
        let disks = df.iter().map(|d| format!("{} {}%/{}G", d.mount, d.pct, d.free_gb)).collect::<Vec<_>>().join("  ");
        let hot = row
            .hot
            .iter()
            .map(|h| {
                let label = if h.gen == "0.1" { h.path.rsplit('/').nth(1).unwrap_or(&h.path).to_owned() } else { "~/fab".to_owned() };
                let size = if digits(&h.gb) { format!("{}G", h.gb) } else if h.gb == "TIMEOUT" { "du timed out".to_owned() } else { h.gb.clone() };
                format!("{} {label}@{} {size}", h.gen, h.mount)
            })
            .collect::<Vec<_>>()
            .join("  ");
        lines.push(format!("{host:<7} disks: {}", if disks.is_empty() { "UNREACHABLE" } else { &disks }));
        lines.push(format!("{:<7} stores: {}", "", if hot.is_empty() { "-" } else { &hot }));
    }
    if !database_readable(server) {
        lines.push("last hour finished: UNKNOWN".to_owned());
        lines.push("queued now: UNKNOWN".to_owned());
        return lines;
    }
    let mut running: BTreeMap<String, Vec<String>> = BTreeMap::new();
    for r in rows_with(server, "run") {
        let jobs = r.get("jobs").and_then(Value::as_i64).unwrap_or(0);
        running.entry(opt(r.get("node"))).or_default().push(format!("{} {jobs} jobs/{:.0} cores", opt(r.get("run")), num(r.get("cores")).unwrap_or(0.0)));
    }
    for (node, mut jobs) in running {
        jobs.sort();
        lines.push(format!("{node:<7} running: {}", jobs.join("; ")));
    }
    let mut done: Vec<&Value> = rows_with(server, "done").collect();
    done.sort_by_key(|r| std::cmp::Reverse(r.get("jobs").and_then(Value::as_i64).unwrap_or(0)));
    let done = done.iter().map(|r| format!("{} {}", opt(r.get("done")), r.get("jobs").and_then(Value::as_i64).unwrap_or(0))).collect::<Vec<_>>().join(", ");
    lines.push(format!("last hour finished: {}", if done.is_empty() { "none" } else { &done }));
    let queued: Vec<String> = rows_with(server, "queued").map(|r| opt(r.get("queued"))).collect();
    let distinct: BTreeSet<&String> = queued.iter().collect();
    let counted = distinct.iter().map(|p| format!("{p} x{}", queued.iter().filter(|q| q == p).count())).collect::<Vec<_>>().join(", ");
    lines.push(format!("queued now: {}", if counted.is_empty() { "none" } else { &counted }));
    lines
}

fn watched(f: &str) -> bool {
    WATCHED.iter().any(|w| f.starts_with(w))
}

fn key_of(f: &str) -> String {
    f.split(": ").next().unwrap_or(f).to_owned()
}

/// The now-observed watch keys plus any earlier alerts that an unavailable database cannot clear.
fn watch_keys(flags: &[String], before: &[String], db_readable: bool) -> BTreeSet<String> {
    let mut keys: BTreeSet<String> = flags.iter().filter(|f| watched(f)).map(|f| key_of(f)).collect();
    if !db_readable {
        keys.extend(before.iter().filter(|k| k.starts_with("duplicate ") || k.starts_with("overrun ") || k.starts_with("runaway ")).cloned());
    }
    keys
}

/// The flags --post sends: the queue's and an unread node list each run they stand, and the watched flags only when their
/// key set differs from `before` (the keys the last successful post left): each new one, and "cleared: <key>" for each
/// gone. Share, disk and store flags stay in the journal and the state file.
fn posted_flags(flags: &[String], before: &[String], now: &BTreeSet<String>) -> Vec<String> {
    let mut lines: Vec<String> = flags.iter().filter(|f| QUEUE_FLAG.iter().any(|q| f.starts_with(q))).cloned().collect();
    let before: BTreeSet<String> = before.iter().cloned().collect();
    if now != &before {
        lines.extend(flags.iter().filter(|f| watched(f) && !before.contains(&key_of(f))).cloned());
        lines.extend(before.difference(now).map(|k| format!("cleared: {k}")));
    }
    lines
}

/// The nodes to read: fab_share.nodes when set, else fabd's inventory (inv_node rows), in its order.
fn nodes_of(server: &[Value], c: &Conf) -> Vec<String> {
    let named = c.w("NODES");
    if !named.is_empty() {
        return named;
    }
    let mut seen: Vec<String> = Vec::new();
    for h in rows_with(server, "inv_node").filter_map(|r| r.get("inv_node").and_then(Value::as_str)) {
        if !seen.iter().any(|s| s == h) {
            seen.push(h.to_owned());
        }
    }
    seen
}


fn read_small(p: &Path) -> Option<String> {
    fleetd_infra::fs::read_regular(p).ok().map(|b| String::from_utf8_lossy(&b).into_owned())
}

fn proc_cmdlines() -> Vec<(u32, String)> {
    let Ok(dir) = std::fs::read_dir("/proc") else { return Vec::new() };
    dir.flatten()
        .filter_map(|e| {
            let pid = e.file_name().to_str()?.parse::<u32>().ok()?;
            Some((pid, read_small(&e.path().join("cmdline"))?.replace('\0', " ")))
        })
        .collect()
}

/// The `bin/fabd ... serve` process, by its command line (never a fixed pid).
fn serve_pid() -> Option<u32> {
    proc_cmdlines().into_iter().find(|(_, cl)| cl.contains("bin/fabd") && cl.trim_end().ends_with(" serve")).map(|(p, _)| p)
}

/// tid -> (comm, utime+stime ticks) of each of the process's threads.
fn thread_ticks(pid: u32) -> BTreeMap<u32, (String, u64)> {
    let mut out = BTreeMap::new();
    let Ok(dir) = std::fs::read_dir(format!("/proc/{pid}/task")) else { return out };
    for e in dir.flatten() {
        let Some(tid) = e.file_name().to_str().and_then(|s| s.parse::<u32>().ok()) else { continue };
        let (Some(raw), Some(comm)) = (read_small(&e.path().join("stat")), read_small(&e.path().join("comm"))) else { continue };
        let Some(rest) = raw.rfind(')').map(|i| &raw[i + 1..]) else { continue };
        let f: Vec<&str> = rest.split_whitespace().collect();
        if let (Some(u), Some(s)) = (f.get(11).and_then(|x| x.parse::<u64>().ok()), f.get(12).and_then(|x| x.parse::<u64>().ok())) {
            out.insert(tid, (comm.trim().to_owned(), u + s));
        }
    }
    out
}

fn helper_counts() -> Value {
    let (mut mux, mut nodejobs, mut bwrap) = (0, 0, 0);
    for (_, cl) in proc_cmdlines().iter().filter(|(_, cl)| !cl.is_empty()) {
        if cl.contains("nodejob.py") {
            nodejobs += 1;
        } else if cl.starts_with("bwrap") {
            bwrap += 1;
        } else if cl.contains("ssh ") && (cl.contains("[mux]") || cl.contains("/run/ssh/") || cl.contains("state/run/ssh")) {
            mux += 1;
        }
    }
    json!({"ssh_mux": mux, "nodejob": nodejobs, "bwrap": bwrap})
}

fn round2(x: f64) -> f64 {
    (x * 100.0).round() / 100.0
}

/// One window of the serve process: per-thread CPU, thread counts, wait channels (readable without ptrace: futex_do_wait
/// a lock or condvar, poll_schedule_timeout an idle poller, 0 a running thread) and helper counts. A host with no serve
/// process still gets a doc, pid null: a down fabd or a matcher that no longer sees it, never a quiet reading.
fn sample(window: f64, now: f64) -> Value {
    let clk = 100.0; // USER_HZ, the tick /proc counts in on every Linux this runs on
    let pid = serve_pid();
    let mut doc = json!({"at": now, "loadavg": loadavg().unwrap_or_default().into_iter().map(round2).collect::<Vec<_>>(), "pid": pid});
    let Some(pid) = pid else { return doc };
    let (s1, c1) = (thread_ticks(pid), helper_counts());
    std::thread::sleep(fleetd_infra::time::safe_duration_secs(window.max(0.0)));
    let (s2, c2) = (thread_ticks(pid), helper_counts());
    let mut hist: BTreeMap<String, u64> = BTreeMap::new();
    let mut wchan: BTreeMap<u32, String> = BTreeMap::new();
    for e in std::fs::read_dir(format!("/proc/{pid}/task")).into_iter().flatten().flatten() {
        let Some(tid) = e.file_name().to_str().and_then(|s| s.parse::<u32>().ok()) else { continue };
        let Some(name) = read_small(&e.path().join("wchan")) else { continue };
        let name = if name.trim().is_empty() { "0".to_owned() } else { name.trim().to_owned() };
        *hist.entry(name.clone()).or_default() += 1;
        wchan.insert(tid, name);
    }
    let mut rows: Vec<(f64, Value)> = Vec::new();
    let mut total = 0.0;
    let window = window.max(0.001);
    for (tid, (comm, j2)) in &s2 {
        let cpu_s = j2.saturating_sub(s1.get(tid).map_or(0, |x| x.1)) as f64 / clk;
        total += cpu_s;
        let w = wchan.get(tid).cloned().unwrap_or_else(|| "?".into());
        rows.push((cpu_s, json!({"tid": tid, "comm": comm, "cpu_s": round2(cpu_s), "cpu_pct": round2(cpu_s / window * 100.0), "wchan": w})));
    }
    rows.sort_by(|a, b| b.0.partial_cmp(&a.0).unwrap_or(std::cmp::Ordering::Equal));
    if let Some(m) = doc.as_object_mut() {
        m.insert("window_s".into(), json!(window));
        m.insert("threads_start".into(), json!(s1.len()));
        m.insert("threads_end".into(), json!(s2.len()));
        m.insert("proc_cpu_s".into(), json!(round2(total)));
        m.insert("proc_cpu_pct".into(), json!(round2(total / window * 100.0)));
        m.insert("counts_start".into(), c1);
        m.insert("counts_end".into(), c2);
        m.insert("waits".into(), json!(hist));
        m.insert("top".into(), Value::Array(rows.into_iter().take(25).map(|(_, r)| r).collect()));
    }
    doc
}

fn with_suffix(path: &Path, add: &str) -> PathBuf {
    let mut name = path.as_os_str().to_owned();
    name.push(add);
    PathBuf::from(name)
}

/// Append one line under the sample file's lock, then, past keep plus a 5% slack, rewrite it to its newest keep lines.
// writes: fleet's own
fn append_capped(path: &Path, line: &str, keep: usize) -> std::io::Result<()> {
    if let Some(parent) = path.parent().filter(|p| !p.as_os_str().is_empty()) {
        std::fs::create_dir_all(parent)?;
    }
    let deadline = Instant::now() + Duration::from_secs(60);
    let _lock = fleetd_infra::fs::LockGuard::exclusive_until(&with_suffix(path, ".lock"), deadline, Duration::from_millis(100))?;
    let mut f = fleetd_infra::fs::open_no_follow(path, std::fs::OpenOptions::new().create(true).append(true), false)?;
    f.write_all(format!("{}\n", line.trim_end_matches('\n')).as_bytes())?;
    drop(f);
    let text = String::from_utf8_lossy(&fleetd_infra::fs::read_regular(path)?).into_owned();
    let lines: Vec<&str> = text.lines().collect();
    if lines.len() > keep + (keep / 20).max(1) {
        let tmp = with_suffix(path, ".tmp");
        std::fs::write(&tmp, lines[lines.len() - keep..].iter().map(|l| format!("{l}\n")).collect::<String>())?;
        std::fs::rename(&tmp, path)?;
    }
    Ok(())
}

// ---------------------------------------------------------------------------------------------------------------
// The world a pass touches. `System` is the real one; the tests answer each from a fixture.

/// One node probe: its ssh argv, the script it reads on stdin, its bound.
type Probe = (Vec<String>, &'static str, Duration);

trait World {
    fn now(&mut self) -> f64;
    fn hostname(&mut self) -> String;
    /// The estate's settings.json, read through each key's --until deadline.
    fn settings(&mut self, now: f64) -> Map<String, Value>;
    /// The estate's global directory, under which fabd_node.root's `{global}` resolves.
    fn global(&mut self) -> Option<PathBuf>;
    fn server(&mut self, state: &Path, now: f64, hist: i64) -> Vec<Value>;
    /// Every probe (an ssh argv, the script it reads on stdin, its bound) at once -> (rc, stdout) each, in order; past
    /// its bound a probe's rc is 124 and its stdout what came first.
    fn probes(&mut self, jobs: &[Probe]) -> Vec<(i64, String)>;
    fn load_sample(&mut self, c: &Conf) -> Option<Value>;
    /// The numbers of the day of jobs that ended `from` to a day later (day_of).
    fn day(&mut self, _state: &Path, _from: i64, _beside: &Beside) -> Option<Value> { None }
    /// One chat post of `text` to `room`; true when fleet chat took it.
    fn post(&mut self, room: &str, text: &str, timeout: Duration) -> bool;
}

struct System;

/// Run `argv` with `stdin` fed, in its own process group, bounded: (rc, stdout). Past the bound the group is killed, rc is
/// 124 and stdout is what came before the kill, so the lines a probe finished still count.
fn run_bounded(argv: &[String], stdin: &str, timeout: Duration) -> (i64, String) {
    use std::os::unix::process::{CommandExt as _, ExitStatusExt as _};
    let Some((prog, rest)) = argv.split_first() else { return (1, String::new()) };
    let mut cmd = Command::new(prog);
    cmd.args(rest).stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::null()).process_group(0);
    let Ok(mut child) = cmd.spawn() else { return (1, String::new()) };
    let input = stdin.as_bytes().to_vec();
    let feed = child.stdin.take().and_then(|mut s| std::thread::Builder::new().name("fab-share-feed".into()).spawn(move || drop(s.write_all(&input))).ok());
    let reader = child.stdout.take().and_then(|mut s| {
        std::thread::Builder::new()
            .name("fab-share-read".into())
            .spawn(move || {
                let mut buf = Vec::new();
                fleetd_infra::dutyio::fold("fab-share-read", || { let _ = s.read_to_end(&mut buf); });
                buf
            })
            .ok()
    });
    let deadline = Instant::now() + timeout;
    let rc = loop {
        match child.try_wait() {
            Ok(Some(st)) => break i64::from(st.code().unwrap_or_else(|| -st.signal().unwrap_or(0))),
            Ok(None) if Instant::now() < deadline => std::thread::sleep(Duration::from_millis(50)),
            _ => {
                let _ = fleetd_infra::isolation::kill_process_group(child.id());
                let _ = child.kill();
                let _ = child.wait();
                break 124;
            }
        }
    };
    // Whatever the probe left holding its pipe must not hold the read open.
    let _ = fleetd_infra::isolation::kill_process_group(child.id());
    if let Some(f) = feed {
        let _ = f.join();
    }
    let out = reader.and_then(|r| r.join().ok()).unwrap_or_default();
    (rc, String::from_utf8_lossy(&out).into_owned())
}

impl World for System {
    fn now(&mut self) -> f64 {
        fleetd_infra::time::now_epoch()
    }

    fn hostname(&mut self) -> String {
        hostname()
    }

    fn settings(&mut self, now: f64) -> Map<String, Value> {
        let Ok(global) = crate::listen::global_dir_from_env() else { return Map::new() };
        let path = global.join(crate::settings::SETTINGS_FILE);
        match fleetd_infra::fs::read_no_follow(&path, SETTINGS_READ_MAX, false).ok().and_then(|(b, _)| serde_json::from_slice::<Value>(&b).ok()) {
            Some(Value::Object(m)) => crate::settings::until_view(&m, now),
            _ => Map::new(),
        }
    }

    fn global(&mut self) -> Option<PathBuf> {
        crate::listen::global_dir_from_env().ok()
    }

    fn server(&mut self, state: &Path, now: f64, hist: i64) -> Vec<Value> {
        server_rows(state, now, hist, loadavg())
    }

    fn day(&mut self, state: &Path, from: i64, beside: &Beside) -> Option<Value> {
        let db = Connection::open_with_flags(state.join("fabd.sqlite3"), OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX).ok()?;
        let _ = db.busy_timeout(Duration::from_secs(5));
        let inventory = fleetd_infra::fs::read_regular(&state.join("inventory.toml")).unwrap_or_default();
        let history = fleetd_infra::fs::read_regular(&expanduser(&beside.history)).ok().and_then(|b| serde_json::from_slice(&b).ok()).unwrap_or_default();
        day_of(&db, from, &fast_room(&String::from_utf8_lossy(&inventory), &beside.fast), &beside.older, &history)
    }

    fn probes(&mut self, jobs: &[Probe]) -> Vec<(i64, String)> {
        // Every node at once, its two probes at once: one slow or dark node no longer delays the rest past the unit's bound.
        std::thread::scope(|s| {
            let running: Vec<_> = jobs.iter().map(|(argv, script, t)| s.spawn(move || fleetd_infra::dutyio::fold("fab-share-probe", move || run_bounded(argv, script, *t)))).collect();
            running.into_iter().map(|h| h.join().unwrap_or((1, String::new()))).collect()
        })
    }

    fn load_sample(&mut self, c: &Conf) -> Option<Value> {
        // The bar again, now: the server row's load1 was the start of this pass.
        if loadavg()?.first().copied()? < c.f("LOAD_BAR") {
            return None;
        }
        let now = self.now();
        let doc = sample(c.f("SAMPLE_S"), now);
        let file = expanduser(&c.t("SAMPLE_FILE"));
        if let Err(e) = append_capped(&file, &doc.to_string(), c.i("SAMPLE_KEEP").max(1) as usize) {
            eprintln!("fab-share-check: cannot write {}: {e}", file.display());
        }
        if doc.get("pid").is_none_or(Value::is_null) {
            eprintln!("fab-share-check: no `bin/fabd ... serve` process found; the load sample is recorded with pid null");
        }
        Some(doc)
    }

    fn post(&mut self, room: &str, text: &str, timeout: Duration) -> bool {
        let Ok(cli) = fleet_cli(&SystemHost) else { return false };
        let mut cmd = Command::new(cli);
        cmd.args(["chat", "post", "--room", room, "--stdin"]);
        fleetd_infra::child::bounded(&mut cmd, Some(text.as_bytes()), timeout).is_ok_and(|d| d.ok())
    }
}

// ---------------------------------------------------------------------------------------------------------------
// One pass.

#[derive(Default)]
struct Args {
    json: bool,
    state: Option<PathBuf>,
    post: bool,
    room: Option<String>,
    owner: Option<String>,
}

fn parse_args(args: &[String]) -> Result<Option<Args>, String> {
    let mut a = Args::default();
    let mut words = args.iter();
    while let Some(w) = words.next() {
        match w.as_str() {
            "--json" => a.json = true,
            "--post" => a.post = true,
            "--state" => a.state = Some(expanduser(words.next().ok_or("--state needs a path")?)),
            "--room" => a.room = Some(words.next().ok_or("--room needs a room")?.clone()),
            "--owner" => a.owner = Some(words.next().ok_or("--owner needs a seat")?.clone()),
            "--help" | "-h" => return Ok(None),
            other => return Err(format!("unknown argument {other:?}")),
        }
    }
    Ok(Some(a))
}

struct Outcome {
    code: i32,
    stdout: String,
    stderr: String,
}

/// Each node's two probes: the short probe and the store scan, each told the fab logins (inventory login rows) of its node.
fn probe_jobs(hosts: &[String], server: &[Value], c: &Conf) -> Vec<Probe> {
    let ssh = c.w("SSH");
    let bound = |k: &str| fleetd_infra::time::safe_duration_secs(c.f(k).max(0.0));
    let mut jobs = Vec::new();
    for h in hosts {
        let users: Vec<String> = rows_with(server, "login").filter(|r| r.get("login").and_then(Value::as_str) == Some(h.as_str())).map(|r| opt(r.get("user"))).collect();
        let mut fast = ssh.clone();
        fast.extend([h.clone(), "bash -s".into()]);
        let mut du = fast.clone();
        du.extend([c.i("DU_S").to_string(), c.i("TARGET_DU_S").to_string()]);
        du.extend(users.iter().cloned());
        fast.extend(users);
        jobs.push((fast, NODE_SH, bound("PROBE_TIMEOUT_S")));
        jobs.push((du, DU_SH, bound("DU_SSH_TIMEOUT_S")));
    }
    jobs
}

/// The run's text: the table, the FLAGS list, what was posted and the load sample's line.
fn report(nodes: &[(String, Node)], server: &[Value], flags: &[String], posted: Option<(&str, usize, bool)>, sample: Option<(&str, &Value, &str)>) -> String {
    let mut out: String = table(nodes, server).iter().map(|l| format!("{l}\n")).collect();
    out.push_str(&format!("FLAGS: {}\n", if flags.is_empty() { "none" } else { "" }));
    for f in flags {
        out.push_str(&format!("  - {f}\n"));
    }
    if let Some((room, n, failed)) = posted {
        out.push_str(&format!("POSTED to #{room}: {n} flag(s){}\n", if failed { "; POST FAILED" } else { "" }));
    }
    if let Some((host, s, file)) = sample {
        let top = s.get("top").and_then(Value::as_array).and_then(|a| a.first()).cloned().unwrap_or_else(|| json!({}));
        let load1 = s.get("loadavg").and_then(Value::as_array).and_then(|a| a.first()).map_or_else(|| "?".to_owned(), py);
        out.push_str(&format!(
            "LOAD-SAMPLE {host} load1 {load1}: serve pid {}, {} threads, top {} {}% cpu -> {host}:{file}\n",
            opt(s.get("pid")),
            opt(s.get("threads_end")),
            opt(top.get("comm")),
            opt(top.get("cpu_pct"))
        ));
    }
    out
}

// writes: fleet's own
fn pass(args: &Args, world: &mut dyn World) -> Outcome {
    let now = world.now();
    let (c, said) = conf(&world.settings(now));
    let mut stderr: String = said.iter().map(|s| format!("{s}\n")).collect();
    let prior = args
        .state
        .as_ref()
        .and_then(|p| fleetd_infra::fs::read_no_follow(p, STATE_READ_MAX, false).ok())
        .and_then(|(b, _)| serde_json::from_slice::<Value>(&b).ok())
        .filter(Value::is_object)
        .unwrap_or_else(|| json!({}));
    let here = world.hostname();
    let global = world.global();
    let fabd = fabd_here(&c, &here, global.as_deref());
    let server = match &fabd {
        Ok((_, state)) => world.server(state, now, c.i("WALL_HISTORY")),
        Err(why) => vec![json!({"fabd_unknown": head(why, 200)})],
    };
    let hosts = nodes_of(&server, &c);
    let answers = world.probes(&probe_jobs(&hosts, &server, &c));
    let mut baselines = Map::new();
    let mut nodes: Vec<(String, Node)> = hosts
        .iter()
        .enumerate()
        .map(|(i, h)| {
            let none = (1, String::new());
            let ((rc, out), (drc, dout)) = (answers.get(2 * i).unwrap_or(&none), answers.get(2 * i + 1).unwrap_or(&none));
            (h.clone(), parse_node(out, *rc, dout, *drc))
        })
        .collect();
    for (host, row) in &mut nodes {
        let (drive, keep) = drive_since(prior.get("io").and_then(|m| m.get(host.as_str())), now, row.io.as_ref());
        row.drive = drive;
        if let Some(keep) = keep { baselines.insert(host.clone(), keep); }
    }
    let load1 = rows_with(&server, "loadavg").find_map(|r| r.get("loadavg").and_then(Value::as_array).and_then(|a| num(a.first())));
    let due = c.b("SAMPLE") && fabd.is_ok() && load1.is_some_and(|l| l >= c.f("LOAD_BAR"));
    let sample = if due { world.load_sample(&c) } else { None };
    let mut flags = flags_of(&nodes, &server, &c, now);
    if hosts.is_empty() && rows_with(&server, "fabd_unknown").next().is_none() {
        flags.insert(0, "fab nodes: UNKNOWN, fabd's inventory named none; no node read".into());
    }
    // The last whole day beside the one before it, read once a day.
    let from = (now.trunc() as i64 - DAY_START_S).div_euclid(86_400) * 86_400 + DAY_START_S - 86_400;
    let kept = prior.get("days").filter(|d| d.get("from").and_then(Value::as_i64) == Some(from)).cloned();
    let beside = Beside { fast: c.w("fab_share.day_fast"), older: c.w("fab_share.day_older"), history: c.t("fab_share.day_history") };
    let days = kept.or_else(|| fabd.as_ref().ok().and_then(|(_, state)| Some(json!({"from": from, "day": world.day(state, from, &beside)?, "before": world.day(state, from - 86_400, &beside)?}))));
    let day = days.as_ref().and_then(|d| day_line(d, &fleetd_infra::time::epoch_ts(from)[..10]));
    if let Some((line, true)) = &day { flags.push(line.clone()); }
    let mut doc = Map::new();
    if let Some(days) = days { doc.insert("days".into(), days); }
    doc.insert("at".into(), json!(now.trunc() as i64));
    doc.insert("settings".into(), c.named());
    doc.insert("nodes".into(), Value::Object(nodes.iter().map(|(h, n)| (h.clone(), n.to_json())).collect()));
    doc.insert("server".into(), Value::Array(server.clone()));
    doc.insert("io".into(), Value::Object(baselines));
    doc.insert("flags".into(), json!(flags));
    doc.insert("load_sample".into(), sample.clone().unwrap_or(Value::Null));
    let keys: Vec<String> = prior.get("watch_keys").and_then(Value::as_array).map(|a| a.iter().filter_map(|k| k.as_str().map(str::to_owned)).collect()).unwrap_or_default();
    doc.insert("watch_keys".into(), json!(keys));
    let room = args.room.clone().unwrap_or_else(|| c.t("ROOM"));
    let owner = args.owner.clone().unwrap_or_else(|| c.t("OWNER"));
    let mut code = 0;
    let mut posted = None;
    if args.post {
        let next_keys = watch_keys(&flags, &keys, database_readable(&server));
        let lines = posted_flags(&flags, &keys, &next_keys);
        let mut delivered = false;
        if !lines.is_empty() {
            if room.is_empty() || owner.is_empty() {
                stderr.push_str("fab-share-check: --post needs --room and --owner\n");
            } else {
                let text = format!("{}\n{}", addressed(&owner, &dup_seats(&server, &lines)), lines.iter().map(|f| format!("- {f}")).collect::<Vec<_>>().join("\n"));
                delivered = world.post(&room, &text, fleetd_infra::time::safe_duration_secs(c.f("POST_TIMEOUT_S").max(1.0)));
            }
        }
        doc.insert("posted".into(), if delivered { json!(lines) } else { json!([]) });
        if !lines.is_empty() && !delivered {
            doc.insert("post_failed".into(), json!(true));
            code = 2;
        } else {
            // Posted, or nothing to say: the set now stands as told.
            doc.insert("watch_keys".into(), json!(next_keys));
        }
        posted = Some((room.as_str(), if delivered { lines.len() } else { 0 }, code != 0));
    }
    let host = fabd.as_ref().map(|(h, _)| h.clone()).unwrap_or_default();
    let file = c.t("SAMPLE_FILE");
    let mut out = if args.json {
        format!("{}\n", serde_json::to_string_pretty(&Value::Object(doc.clone())).unwrap_or_default())
    } else {
        report(&nodes, &server, &flags, posted, sample.as_ref().map(|s| (host.as_str(), s, file.as_str())))
    };
    if let Some((line, _)) = day.filter(|_| !args.json) { out.push_str(&format!("{line}\n")); }
    if let Some(path) = &args.state {
        out.push_str(if prior.get("flags") != Some(&json!(flags)) { "CHANGED\n" } else { "UNCHANGED\n" });
        let tmp = with_suffix(path, ".tmp");
        let written = path
            .parent()
            .map_or(Ok(()), std::fs::create_dir_all)
            .and_then(|_| std::fs::write(&tmp, Value::Object(doc).to_string()))
            .and_then(|_| std::fs::rename(&tmp, path));
        if let Err(e) = written {
            stderr.push_str(&format!("fab-share-check: cannot write {}: {e}\n", path.display()));
            code = 2;
        }
    }
    Outcome { code, stdout: out, stderr }
}

/// `fleetd fab-share-check ...` entry point.
pub fn cli(args: &[String]) -> i32 {
    let a = match parse_args(args) {
        Ok(Some(a)) => a,
        Ok(None) => {
            println!("{USAGE}");
            return 0;
        }
        Err(why) => {
            eprintln!("fleetd fab-share-check: {why}\n{USAGE}");
            return 2;
        }
    };
    let out = pass(&a, &mut System);
    let _ = std::io::stderr().write_all(out.stderr.as_bytes());
    let mut stdout = std::io::stdout().lock();
    if let Err(e) = stdout.write_all(out.stdout.as_bytes()).and_then(|()| stdout.flush()) {
        let _ = writeln!(std::io::stderr(), "fab-share-check: cannot write report: {e}");
        return out.code.max(1);
    }
    out.code
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 109 core-hours of one standing check were named by nobody until counted by hand.
    #[test]
    fn the_days_dearest_job_is_named_with_who_ran_it_and_where() {
        let db = Connection::open_in_memory().unwrap();
        db.execute_batch("CREATE TABLE finished_jobs(project_id TEXT, job_id TEXT, stamp INT); CREATE TABLE job_specs(project_id TEXT, job_id TEXT, spec TEXT);
            CREATE TABLE projects(project_id TEXT, display_name TEXT); INSERT INTO projects VALUES ('p','scratch');").unwrap();
        for (job, cpu) in [("job_small", 60.0), ("job_big", 394_664.0)] {
            let spec = json!({FAB_SPEC_KEY: {"job_id": job, "project": "p", "cpu_s": cpu, "assigned_host": "box-a", "serves": {"seat": "a-seat"},
                "command": ["env", "CARGO_BUILD_JOBS=12", "python3", "-c", "import os\nprint(1)"], "kind_use": {"wall_s": 61_775.0}}});
            db.execute("INSERT INTO finished_jobs VALUES ('p', ?1, 10)", [job]).unwrap();
            db.execute("INSERT INTO job_specs VALUES ('p', ?1, ?2)", [job, &spec.to_string()]).unwrap();
        }
        let day = day_of(&db, 0, &[], &[], &Value::Null).unwrap();
        let (line, _) = day_line(&json!({"day": day, "before": day}), "d").unwrap();
        assert!(line.ends_with("; dearest job: job_big 109.6 core-h in 17.2 h on box-a, project scratch, seat a-seat: python3 -c (inline script)"), "{line}");
    }

    /// Only time in the line is a wait.
    #[test]
    fn a_requeued_jobs_lost_run_is_no_wait() {
        let db = Connection::open_in_memory().unwrap();
        db.execute_batch("CREATE TABLE finished_jobs(project_id TEXT, job_id TEXT, stamp INT); CREATE TABLE job_specs(project_id TEXT, job_id TEXT, spec TEXT);").unwrap();
        let longest = |job: &str, spec: Value| {
            db.execute("INSERT INTO finished_jobs VALUES ('p', ?1, 10)", [job]).unwrap();
            db.execute("INSERT INTO job_specs VALUES ('p', ?1, ?2)", [job, &json!({FAB_SPEC_KEY: spec}).to_string()]).unwrap();
            day_of(&db, 0, &[], &[], &Value::Null).unwrap()["p0_longest_s"].as_f64().unwrap()
        };
        // job_01dca404aaef9579cae5b29f as it stood: it waited 1 s, then 3 s after fabd was back.
        assert_eq!(longest("job_again", json!({"priority": "p0", "created_ms": 1_798_400_946_008_u64, "queued_ms": 1_798_418_802_420_u64,
            "finished_ms": 1_798_419_415_207_u64, "requeue_count": 1, "waited_before_ms": 1078, "kind_use": {"wall_s": 610.1}})), 4.0);
        assert_eq!(longest("job_plain", json!({"priority": "p0", "created_ms": 1000, "queued_ms": 1000, "finished_ms": 101_000,
            "requeue_count": 0, "kind_use": {"wall_s": 60.0}})), 40.0);
    }

    #[test]
    fn cores_of_older_boxes_beside_a_free_fast_box_are_counted_once_and_not_while_it_is_held_or_pinned() {
        let job = |node: &str, cores: f64, pinned: bool| Ran { node: node.into(), start: 0.0, end: 3600.0, cores, least: 1.0, bytes: 1.0, pinned, not_on: Vec::new() };
        let fast = [("new-a".to_owned(), 30.0, 100.0), ("new-b".to_owned(), 7.0, 100.0)];
        let older = ["old-a".to_owned(), "old-b".to_owned()];
        // 10 free-to-move cores for an hour, though both fast boxes have room; the pinned job stays where it is.
        let ran = [job("old-a", 10.0, false), job("old-b", 8.0, true)];
        assert_eq!(idle_beside(&ran, &[], &fast, &older, 0).0.round(), 10.0);
        let held = |node: &str| Held { node: node.into(), start: 0.0, end: 1800.0, cores: None };
        assert_eq!(idle_beside(&ran, &[held("new-a"), held("new-b")], &fast, &older, 0).0.round(), 5.0);
        // Fast boxes more than half busy stand idle no longer.
        let busy = [job("old-a", 10.0, false), job("new-a", 20.0, false), job("new-b", 5.0, false)];
        assert_eq!(idle_beside(&busy, &[], &fast, &older, 0).0.round(), 0.0);
    }


    const SCENARIOS: &str = include_str!("../tests/fixtures/fab_share/scenarios.json");
    const EXPECTED: &str = include_str!("../tests/fixtures/fab_share/expected.json");

    /// A fixture node: df as [mount, pct, free_gb] rows, in df's order (a JSON object would lose it).
    fn node(v: &Value) -> Node {
        let s = |x: &Value, k: &str| x.get(k).map(py).unwrap_or_default();
        let list = |k: &str| v.get(k).and_then(Value::as_array).cloned().unwrap_or_default();
        Node {
            reachable: v.get("reachable").and_then(Value::as_bool).unwrap_or(false),
            df: list("df").iter().map(|d| Df { mount: py(&d[0]), pct: d[1].as_i64().unwrap_or(0), free_gb: d[2].as_i64().unwrap_or(0) }).collect(),
            hot: list("hot")
                .iter()
                .map(|h| Hot { gen: s(h, "gen"), path: s(h, "path"), real: s(h, "real"), mount: s(h, "mount"), gb: s(h, "gb"), target_gb: s(h, "target_gb") })
                .collect(),
            du_rc: v.get("du_rc").and_then(Value::as_i64),
            run: list("run").iter().map(|r| RunJob { unit: s(r, "unit"), silent_s: r["silent_s"].as_i64().unwrap_or(0), cpu_ms_s: r["cpu_ms_s"].as_i64().unwrap_or(0) }).collect(),
            load: v.get("load").filter(|l| l.is_object()).map(|l| Load {
                load1: l["load1"].as_f64().unwrap_or(0.0),
                load5: l["load5"].as_f64().unwrap_or(0.0),
                threads: l["threads"].as_i64().unwrap_or(0),
            }),
            psi: v.get("psi").map_or_else(Psi::default, |p| Psi { cpu_some: p["cpu_some_avg60"].as_f64(), cpu_now: p["cpu_some_now"].as_f64() }),
            procs: list("procs")
                .iter()
                .map(|p| Proc { cores: p["cores"].as_f64().unwrap_or(0.0), cgroup: s(p, "cgroup"), pid: p["pid"].as_i64().unwrap_or(0), comm: s(p, "comm") })
                .collect(),
            ..Node::default()
        }
    }

    fn fixture_of(n: &Node) -> Value {
        let mut v = n.to_json();
        v["df"] = Value::Array(n.df.iter().map(|d| json!([d.mount, d.pct, d.free_gb])).collect());
        if let Some(m) = v.as_object_mut() {
            m.entry("run").or_insert_with(|| json!([]));
            m.entry("procs").or_insert_with(|| json!([]));
            m.entry("load").or_insert(Value::Null);
        }
        v
    }

    fn over(v: &Value) -> Map<String, Value> {
        v.as_object().cloned().unwrap_or_default()
    }

    /// Test-only helper: overlay `fab_share.<lower>` fixture keys onto `Conf` so scenario tests can vary thresholds.
    fn conf_test(m: &Map<String, Value>) -> Conf {
        let (mut c, _) = conf(m);
        for &name in &CONST_NAMES {
            let key = format!("fab_share.{}", name.to_ascii_lowercase());
            if let Some(v) = m.get(&key) {
                c.0.insert(name, v.clone());
            }
        }
        c
    }

    fn strings(v: &Value) -> Vec<String> {
        v.as_array().map(|a| a.iter().map(py).collect()).unwrap_or_default()
    }

    #[test]
    fn a_cap_held_over_only_by_live_jobs_reads_as_kept_live() {
        let doc = json!({
            "fab-nodes/build1": {"last_gc_at": 1, "last_gc_tail": ["  SKIP /t/k (a job holds its lease)"],
                "last_gc_target": "target-cap: now 52G STILL OVER 40G: live jobs hold 30G (leased or used within 900 s), without them within"},
            "fab-nodes/warm": {"last_gc_at": 1, "last_gc_tail": [],
                "last_gc_target": "target-cap: now 52G STILL OVER 40G: running jobs hold 0G (leased within 900 s), warm folders used within 7200 s hold 30G, without them within"},
            "fab-nodes/build2": {"last_gc_at": 1, "last_gc_tail": [], "last_gc_target": "target-cap: now 52G STILL OVER 40G"},
            "fab-nodes/build3": {"last_gc_at": 1, "last_gc_tail": [], "last_gc_target": "target-cap: now 40G within 60G"},
        });
        let mut rows = Vec::new();
        gc_rows(&doc, &mut rows);
        let kept = |n: &str| rows.iter().find(|r| r["gc"] == n).map(|r| r["kept_live"].clone());
        assert_eq!(kept("build1"), Some(json!(true)), "{rows:?}");
        assert_eq!(kept("warm"), Some(json!(true)), "{rows:?}");
        assert_eq!(kept("build2"), Some(json!(false)), "over for no live reason is gc not holding it: {rows:?}");
        assert_eq!(kept("build3"), Some(json!(false)), "{rows:?}");

        // Exercise the alarm too. A fresh "without them within" is still an over-cap verdict.
        let c = conf_test(&over(&json!({"fab_share.gc_fresh_s": 60})));
        let probe = node(&json!({"reachable": true, "hot": [{"gen": "0.1", "target_gb": "70"}]}));
        for (host, cap, expected) in [("build1", 40, Some("below the working set")),
                                     ("build2", 40, Some("not holding it")), ("build3", 60, None)] {
            rows.push(json!({"cap": host, "gb": cap}));
            let mut flags = Vec::new();
            node_flags(host, &probe, &rows, &c, 2.0, &mut flags);
            let target = flags.iter().find(|s| s.contains("target_cap_gb"));
            match expected {
                Some(reason) => assert!(target.is_some_and(|s| s.contains(reason)), "{host}: {flags:?}"),
                None => assert!(target.is_none(), "{host}: {flags:?}"),
            }
        }
    }

    #[test]
    fn judges_as_the_python_did() {
        let scen: Value = serde_json::from_str(SCENARIOS).unwrap();
        let exp: Value = serde_json::from_str(EXPECTED).unwrap();
        let judged = scen["judge"].as_array().unwrap();
        assert!(!judged.is_empty());
        for (s, e) in judged.iter().zip(exp["judge"].as_array().unwrap()) {
            let name = s["name"].as_str().unwrap();
            let c = conf_test(&over(&s["settings"]));
            let nodes: Vec<(String, Node)> = s["nodes"].as_array().unwrap().iter().map(|n| (py(&n["host"]), node(n))).collect();
            let server = s["server"].as_array().unwrap().clone();
            let now = s["now"].as_f64().unwrap();
            let flags = flags_of(&nodes, &server, &c, now);
            assert_eq!(flags, strings(&e["flags"]), "{name}: flags");
            assert_eq!(table(&nodes, &server), strings(&e["table"]), "{name}: table");
            let before = strings(&e["before"]);
            let now = watch_keys(&flags, &before, database_readable(&server));
            assert_eq!(now.iter().cloned().collect::<Vec<_>>(), strings(&e["watch_keys"]), "{name}: watch keys");
            assert_eq!(posted_flags(&flags, &before, &now), strings(&e["posted"]), "{name}: posted");
        }
    }

    #[test]
    fn reads_the_probes_as_the_python_did() {
        let scen: Value = serde_json::from_str(SCENARIOS).unwrap();
        let exp: Value = serde_json::from_str(EXPECTED).unwrap();
        for (p, e) in scen["probe"].as_array().unwrap().iter().zip(exp["probe"].as_array().unwrap()) {
            let n = parse_node(p["out"].as_str().unwrap(), p["rc"].as_i64().unwrap(), p["dout"].as_str().unwrap(), p["drc"].as_i64().unwrap());
            assert_eq!(fixture_of(&n), e["node"], "{}", p["name"]);
        }
    }

    fn sorted(rows: Vec<Value>) -> Vec<String> {
        let mut v: Vec<String> = rows.iter().map(Value::to_string).collect();
        v.sort();
        v
    }

    #[test]
    fn reads_fabds_database_as_the_python_did() {
        let scen: Value = serde_json::from_str(SCENARIOS).unwrap();
        let exp: Value = serde_json::from_str(EXPECTED).unwrap();
        let d = &scen["db"];
        let dir = std::env::temp_dir().join(format!("fab-share-db-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        Connection::open(dir.join("fabd.sqlite3")).unwrap().execute_batch(d["sql"].as_str().unwrap()).unwrap();
        std::fs::write(dir.join("inventory.toml"), d["inventory"].as_str().unwrap()).unwrap();
        std::fs::write(dir.join("node-gc.json"), d["node_gc"].to_string()).unwrap();
        let load: Vec<f64> = d["loadavg"].as_array().unwrap().iter().filter_map(Value::as_f64).collect();
        let rows = server_rows(&dir, d["now"].as_f64().unwrap(), d["hist"].as_i64().unwrap(), Some(load));
        let _ = std::fs::remove_dir_all(&dir);
        // The login and granted rows are the port's own (the Python looked in one fixed home on every node, and read no
        // container's job).
        let (logins, rows): (Vec<Value>, Vec<Value>) = rows.into_iter().partition(|r| r.get("login").is_some());
        let (granted, rows): (Vec<Value>, Vec<Value>) = rows.into_iter().partition(|r| r.get("granted").is_some());
        assert!(!granted.is_empty() && granted.iter().all(|r| r["cores"].as_f64().is_some_and(|c| c > 0.0)), "{granted:?}");
        assert_eq!(logins, vec![json!({"login": "node-b", "user": "fab"})]);
        // So are the whole bookings, told beside the hold each one also is.
        let (booked, rows): (Vec<Value>, Vec<Value>) = rows.into_iter().partition(|r| r.get("booked").is_some());
        assert!(booked.iter().all(|r| r["until"].as_i64().is_some()), "{booked:?}");
        assert_eq!(sorted(rows), sorted(exp["db"]["rows"].as_array().unwrap().clone()));
    }

    /// Every booking of a node counts, the further ones from their own table; a cards-only or yielded one holds no core, and
    /// never reads as the whole node.
    #[test]
    fn a_nodes_further_bookings_are_hold_rows_too() {
        let d: Value = serde_json::from_str::<Value>(SCENARIOS).unwrap()["db"].clone();
        let db = Connection::open_in_memory().unwrap();
        db.execute_batch(d["sql"].as_str().unwrap()).unwrap();
        db.execute_batch(r#"DELETE FROM node_holds;
            CREATE TABLE node_more_bookings (executor_id TEXT, node_id TEXT, seq INTEGER, displaced INTEGER, until INTEGER, reason TEXT, book TEXT);
            INSERT INTO node_holds VALUES ('node-a','book','{"id":"b1","cards_only":true}',1796999999);
            INSERT INTO node_more_bookings VALUES ('nodes','node-a',0,0,1796999999,'book','{"id":"b2","cores":4}'),
                ('nodes','node-a',1,0,1796999999,'book','{"id":"b3","yielded":{"cores":6}}'), ('nodes','node-a',2,1,1796999999,'book','{"id":"b4","cores":8}'),
                ('nodes','node-a',3,0,1796000000,'book','{"id":"b5","cores":2}');"#).unwrap();
        let mut out = Vec::new();
        db_rows(&db, d["now"].as_f64().unwrap(), d["hist"].as_i64().unwrap(), &mut out).unwrap();
        let held: Vec<(&Value, &Value)> = out.iter().filter(|r| r.get("hold").is_some()).map(|r| (&r["id"], &r["cores"])).collect();
        assert_eq!(held, [(&json!("b1"), &json!(0)), (&json!("b2"), &json!(4)), (&json!("b3"), &json!(0))]);
        for broken in ["ALTER TABLE node_more_bookings RENAME COLUMN book TO b", "ALTER TABLE node_holds RENAME COLUMN book TO b", "ALTER TABLE jobs RENAME COLUMN wall_ms TO w"] {
            let db = Connection::open_in_memory().unwrap();
            db.execute_batch(d["sql"].as_str().unwrap()).unwrap();
            db.execute_batch("CREATE TABLE IF NOT EXISTS node_more_bookings (node_id TEXT, seq INTEGER, displaced INTEGER, until INTEGER, reason TEXT, book TEXT);").unwrap();
            db.execute_batch(broken).unwrap();
            assert!(db_rows(&db, d["now"].as_f64().unwrap(), 5, &mut Vec::new()).is_none(), "{broken}");
        }
    }

    #[test]
    fn jobs_with_one_argv_and_tip_but_different_inputs_are_not_duplicates() {
        let db = Connection::open_in_memory().unwrap();
        db.execute_batch(
            "CREATE TABLE jobs (project_id TEXT, job_id TEXT, state TEXT, selected_node_id TEXT);
             CREATE TABLE job_specs (project_id TEXT, job_id TEXT, spec TEXT, created_at INTEGER);",
        )
        .unwrap();
        let spec = |input: &str| json!({"repo_id": "rep_1", "tip": "01b48211fe7d", "argv": ["sh", "-c", "score"], "input": input}).to_string();
        for (job, input) in [("job_1138a4c7", "a07c74f5"), ("job_bf53d1c2", "e89464b7")] {
            db.execute("INSERT INTO jobs (project_id, job_id, state) VALUES ('prj_1', ?1, 'RUNNING')", [job]).unwrap();
            db.execute("INSERT INTO job_specs (project_id, job_id, spec) VALUES ('prj_1', ?1, ?2)", [job, &spec(input)]).unwrap();
        }
        let name = |p: &Value| p.clone();
        let mut out = Vec::new();
        dup_rows(&db, &name, &mut out).unwrap();
        assert!(out.is_empty(), "different inputs are different jobs: {out:?}");
        // The same input a second time is a duplicate.
        db.execute("INSERT INTO jobs (project_id, job_id, state) VALUES ('prj_1', 'job_third', 'ACCEPTED')", []).unwrap();
        db.execute("INSERT INTO job_specs (project_id, job_id, spec) VALUES ('prj_1', 'job_third', ?1)", [&spec("a07c74f5")]).unwrap();
        dup_rows(&db, &name, &mut out).unwrap();
        assert_eq!(out, vec![json!({"dup": ["job_1138a4c7", "job_third"], "project": "prj_1", "ref": "01b48211fe7d", "argv": "sh -c score",
            "who": [{"job": "job_1138a4c7", "seat": null, "lane": null, "node": null, "since": null}, {"job": "job_third", "seat": null, "lane": null, "node": null, "since": null}]})]);
    }

    #[test]
    fn one_job_pinned_to_each_of_two_nodes_is_not_a_duplicate() {
        let db = Connection::open_in_memory().unwrap();
        db.execute_batch(
            "CREATE TABLE jobs (project_id TEXT, job_id TEXT, state TEXT, selected_node_id TEXT);
             CREATE TABLE job_specs (project_id TEXT, job_id TEXT, spec TEXT, created_at INTEGER);",
        )
        .unwrap();
        let add = |job: &str, placement: Value| {
            let spec = json!({"repo_id": "rep_1", "tip": "tip", "argv": ["time"], "input": "same", "placement": placement}).to_string();
            db.execute("INSERT INTO jobs (project_id, job_id, state) VALUES ('prj_1', ?1, 'RUNNING')", [job]).unwrap();
            db.execute("INSERT INTO job_specs (project_id, job_id, spec) VALUES ('prj_1', ?1, ?2)", [job, &spec]).unwrap();
        };
        add("on-a", json!({"host": "node-a", "strict": "timing split per node"}));
        add("on-b", json!({"host": "node-b", "strict": "timing split per node"}));
        let mut out = Vec::new();
        dup_rows(&db, &Value::clone, &mut out).unwrap();
        assert!(out.is_empty(), "one run per node is two measurements: {out:?}");
        // A second run on the same node is a duplicate.
        add("on-a-again", json!({"host": "node-a", "strict": true}));
        dup_rows(&db, &Value::clone, &mut out).unwrap();
        assert_eq!(out.drain(..).map(|r| r["dup"].clone()).collect::<Vec<_>>(), [json!(["on-a", "on-a-again"])]);
        // A host that is only a wish leaves the job free to run anywhere: it repeats every one of them.
        add("wish", json!({"host": "node-c"}));
        dup_rows(&db, &Value::clone, &mut out).unwrap();
        assert_eq!(out.iter().map(|r| r["dup"].clone()).collect::<Vec<_>>(), [json!(["on-a", "on-a-again", "on-b", "wish"])]);
    }

    #[test]
    fn duplicate_identity_uses_the_project_and_effective_environment() {
        let db = Connection::open_in_memory().unwrap();
        db.execute_batch(
            "CREATE TABLE jobs (project_id TEXT, job_id TEXT, state TEXT, selected_node_id TEXT);
             CREATE TABLE job_specs (project_id TEXT, job_id TEXT, spec BLOB, created_at INTEGER);",
        ).unwrap();
        let add = |project: &str, job: &str, variant: Value| {
            let mut spec = json!({"repo_id": "rep_1", "tip": "tip", "argv": ["score"], "input": "same-input"});
            spec.as_object_mut().unwrap().extend(variant.as_object().unwrap().clone());
            db.execute("INSERT INTO jobs (project_id, job_id, state) VALUES (?1, ?2, 'RUNNING')", [project, job]).unwrap();
            db.execute("INSERT INTO job_specs (project_id, job_id, spec) VALUES (?1, ?2, ?3)", (project, job, serde_json::to_vec(&spec).unwrap())).unwrap();
        };
        let native = |record: Value| {
            let mut m = Map::new();
            m.insert(FAB_SPEC_KEY.to_owned(), record);
            Value::Object(m)
        };
        // serves is not identity: it reads from the record, else from the spec's top level.
        add("prj_1", "legacy-a", json!({"env": {"MODEL": "a"}, "serves": {"seat": "seat-l", "lane": "lane/l"}}));
        add("prj_1", "native-a", native(json!({"env": {"MODEL": "a"}, "serves": {"seat": "seat-n"}})));
        add("prj_1", "native-b", native(json!({"env": {"MODEL": "b"}})));
        add("prj_2", "other-project", native(json!({"env": {"MODEL": "a"}})));

        let mut out = Vec::new();
        dup_rows(&db, &Value::clone, &mut out).unwrap();
        assert_eq!(out, vec![json!({"dup": ["legacy-a", "native-a"], "project": "prj_1", "ref": "tip", "argv": "score",
            "who": [{"job": "legacy-a", "seat": "seat-l", "lane": "lane/l", "node": null, "since": null}, {"job": "native-a", "seat": "seat-n", "lane": null, "node": null, "since": null}]})]);
    }

    /// Each job names its seat (lane when set), node and age; the post wakes the seats that own the jobs, the
    /// configured owner in cc; a job serving no seat reads "seat unknown", never a guess.
    #[test]
    fn a_duplicate_names_each_jobs_seat_and_wakes_it() {
        let db = Connection::open_in_memory().unwrap();
        db.execute_batch(
            "CREATE TABLE jobs (project_id TEXT, job_id TEXT, state TEXT, selected_node_id TEXT);
             CREATE TABLE job_specs (project_id TEXT, job_id TEXT, spec TEXT, created_at INTEGER);",
        )
        .unwrap();
        let mut w = fake(true);
        let now = w.now();
        let add = |job: &str, state: &str, node: Option<&str>, age_s: f64, serves: Value| {
            let spec = json!({"repo_id": "rep_1", "tip": "00ccf854fca5", "argv": ["bash", "scripts/test"], "serves": serves});
            db.execute("INSERT INTO jobs VALUES ('prj_1', ?1, ?2, ?3)", (job, state, node)).unwrap();
            db.execute("INSERT INTO job_specs VALUES ('prj_1', ?1, ?2, ?3)", (job, spec.to_string(), (now - age_s) as i64)).unwrap();
        };
        add("job_a", "RUNNING", Some("node-a"), 1200.0, json!({"seat": "seat-s", "lane": "lane/x", "session": "s1"}));
        add("job_b", "RUNNING", Some("node-b"), 300.0, json!({"seat": "seat-s"}));
        add("job_c", "ACCEPTED", None, 60.0, Value::Null);
        let mut dup = Vec::new();
        dup_rows(&db, &Value::clone, &mut dup).unwrap();
        let (c, _) = conf(&Map::new());
        let flags = watched_flags(&[], &dup, &c, now);
        assert_eq!(
            flags,
            ["duplicate job_a,job_b,job_c: prj_1 has 3 identical jobs queued or running (ref 00ccf854fca5; job_a seat seat-s lane lane/x on node-a age 20m; job_b seat seat-s on node-b age 5m; job_c seat unknown not placed age 1m): bash scripts/test"]
        );

        // The landing engine's own search asks one test on two or three boxes on purpose: its key begins "land-",
        // so dup_rows leaves those jobs out; two equal jobs of a seat are still named (job_a,job_b,job_c above).
        let add_land = |job: &str| {
            let spec = json!({"repo_id": "rep_1", "tip": "00ccf854fca5", "argv": ["bash", "scripts/test"], "serves": Value::Null,
                FAB_SPEC_KEY: {"idempotency_key": format!("land-{job}")}});
            db.execute("INSERT INTO jobs VALUES ('prj_1', ?1, 'RUNNING', NULL)", (job,)).unwrap();
            db.execute("INSERT INTO job_specs VALUES ('prj_1', ?1, ?2, ?3)", (job, spec.to_string(), (now - 30.0) as i64)).unwrap();
        };
        add_land("job_d");
        add_land("job_e");
        let mut dup2 = Vec::new();
        dup_rows(&db, &Value::clone, &mut dup2).unwrap();
        assert_eq!(dup2, dup, "the same three jobs, no landing job beside them");

        // A cure's proof asks one run twice, of any box and of a fast one. The pair is no duplicate; two asks are.
        let add_fire = |job: &str, tip: &str, key: &str| {
            let spec = json!({"repo_id": "rep_1", "tip": tip, "argv": ["bash", "-c", "check"], FAB_SPEC_KEY: {"idempotency_key": key}});
            db.execute("INSERT INTO jobs VALUES ('prj_1', ?1, 'RUNNING', NULL)", (job,)).unwrap();
            db.execute("INSERT INTO job_specs VALUES ('prj_1', ?1, ?2, ?3)", (job, spec.to_string(), (now - 30.0) as i64)).unwrap();
        };
        add_fire("job_74af", "ef42709d3514", "fire-land-2de91cd9c69b382b-cure-ef42709d3514-28cd67f0");
        add_fire("job_70ef", "ef42709d3514", "fire-land-2de91cd9c69b382b-cure-ef42709d3514-28cd67f0-fast");
        add_fire("job_one", "b031fa759fd3", "fire-land-3aa022ff33f891d8-cure-b031fa759fd3-73a0ab78");
        add_fire("job_other", "b031fa759fd3", "fire-land-9999999999999999-cure-b031fa759fd3-73a0ab78-fast");
        let mut dup3 = Vec::new();
        dup_rows(&db, &Value::clone, &mut dup3).unwrap();
        assert_eq!(dup3.iter().map(|r| r["dup"].clone()).collect::<Vec<_>>(), [dup[0]["dup"].clone(), json!(["job_one", "job_other"])]);

        // The post wakes the seat that owns them, the configured owner in cc.
        w.server.extend(dup.iter().cloned());
        let mut args = Args { post: true, room: Some("ops".into()), owner: Some("lead".into()), ..Args::default() };
        assert_eq!(pass(&args, &mut w).code, 0);
        let text = &w.posts[0].1;
        assert!(text.starts_with(&format!("@seat-s {HEAD} (cc @lead)\n")), "{text}");
        assert!(text.contains(&format!("- {}", flags[0])), "{text}");
        // The owner is the seat: no cc. No seat known: the owner alone, as before.
        args.owner = Some("seat-s".into());
        pass(&args, &mut w);
        assert!(w.posts[1].1.starts_with(&format!("@seat-s {HEAD}\n")), "{}", w.posts[1].1);
        args.owner = Some("lead".into());
        w.server.retain(|r| r.get("dup").is_none());
        pass(&args, &mut w);
        assert!(w.posts[2].1.starts_with(&format!("@lead {HEAD}\n")), "{}", w.posts[2].1);
    }

    #[test]
    fn defaults_match_the_pythons_named_constants() {
        let (c, said) = conf(&Map::new());
        assert!(said.is_empty());
        assert_eq!(c.i("BOOT_PCT"), 85);
        assert_eq!(c.i("STORAGE_PCT"), 90);
        assert_eq!(c.i("SHARE_PCT"), 60);
        assert_eq!(c.i("QUEUE_WAIT_S"), 900);
        assert_eq!(c.i("SHARE_WAIT_S"), 300);
        assert_eq!(c.i("PIN_REASON_CHARS"), 140);
        assert_eq!(c.i("HOT_MAX_GB"), 250);
        assert_eq!(c.i("GC_FRESH_S"), 7200);
        assert_eq!(c.i(LEGACY_STORE_KEY), 5);
        assert_eq!(c.i("STALL_MIN"), 120);
        assert_eq!(c.i("STALL_CPU_MS"), 50);
        assert_eq!(c.f("SERVICE_WALL_H"), 12.0);
        assert_eq!(c.f("LOAD_BAR"), 40.0);
        assert_eq!(c.i("SAMPLE_S"), 20);
        assert!(c.b("SAMPLE"));
        assert_eq!(c.t("SAMPLE_FILE"), "~/.local/state/fabd-load-samples.jsonl");
        assert_eq!(c.i("SAMPLE_KEEP"), 5000);
        assert_eq!(c.f("NODE_LOAD_PCT"), 100.0);
        assert_eq!(c.f("NODE_CPU_PRESSURE_PCT"), 40.0);
        assert_eq!(c.f("NODE_IO_PRESSURE_PCT"), 20.0);
        assert_eq!(c.f("NODE_IDLE_PCT"), 40.0);
        assert_eq!(c.f("WALL_FACTOR"), 3.0);
        assert_eq!(c.i("WALL_MIN_S"), 900);
        assert_eq!(c.i("WALL_MIN_N"), 5);
        assert_eq!(c.i("WALL_HISTORY"), 50_000);
        assert_eq!(c.f("RUNAWAY_CORES"), 8.0);
        assert_eq!(c.t("FAB_CGROUP"), "/fab.slice/");
        assert_eq!(c.t("RUNAWAY_IGNORE"), "^/$");
        assert_eq!(c.i("PROBE_TIMEOUT_S"), 60);
        assert_eq!(c.i("DU_S"), 90);
        assert_eq!(c.i("TARGET_DU_S"), 60);
        assert_eq!(c.i("DU_SSH_TIMEOUT_S"), 330);
        assert!(c.w("NODES").is_empty());
        assert_eq!(c.w("SSH"), ["ssh", "-o", "BatchMode=yes", "-o", "ConnectTimeout=10"]);
        assert_eq!(c.t("ROOM"), "");
        assert_eq!(c.t("OWNER"), "");
        assert_eq!(c.i("POST_TIMEOUT_S"), 60);
        assert_eq!(CONST_NAMES.len(), 40);
        // Unlawful fabd_node.* override still warns and falls back to catalog default.
        let (_, said) = conf(&over(&json!({"fabd_node.host": 12345})));
        assert_eq!(said.len(), 1, "{said:?}");
    }

    /// A world answered from memory: the probes' answers in order, the post's verdict, and what it was handed.
    struct Fake {
        settings: Map<String, Value>,
        server: Vec<Value>,
        answers: Vec<(i64, String)>,
        post_ok: bool,
        posts: Vec<(String, String)>,
        probes: Vec<Vec<String>>,
    }

    impl World for Fake {
        fn now(&mut self) -> f64 {
            1_796_990_000.0
        }
        fn hostname(&mut self) -> String {
            "hub".into()
        }
        fn settings(&mut self, _now: f64) -> Map<String, Value> {
            self.settings.clone()
        }
        fn global(&mut self) -> Option<PathBuf> {
            Some(PathBuf::from("/fleet/_global"))
        }
        fn server(&mut self, _state: &Path, _now: f64, _hist: i64) -> Vec<Value> {
            self.server.clone()
        }
        fn probes(&mut self, jobs: &[Probe]) -> Vec<(i64, String)> {
            self.probes.extend(jobs.iter().map(|j| j.0.clone()));
            self.answers.clone()
        }
        fn load_sample(&mut self, _c: &Conf) -> Option<Value> {
            Some(json!({"pid": 7, "loadavg": [50.0], "threads_end": 9, "top": [{"comm": "fabd-conn", "cpu_pct": 12.5}]}))
        }
        fn post(&mut self, room: &str, text: &str, _timeout: Duration) -> bool {
            self.posts.push((room.into(), text.into()));
            self.post_ok
        }
    }

    fn fake(post_ok: bool) -> Fake {
        Fake {
            settings: over(&json!({"fabd_node.front_host": "hub", "fabd_node.root": "/srv/fabd"})),
            server: vec![
                json!({"inv_node": "node-a"}),
                json!({"login": "node-a", "user": "fab"}),
                json!({"queued": "proj-b", "job": "job_q1", "wait_s": 1800, "pin": null, "why": null}),
                json!({"loadavg": [50.0, 40.0, 30.0]}),
            ],
            answers: vec![(0, "DF / 50 100\nLOAD 70.9 70.9 32\nPSI cpu 49.00\n".into()), (0, String::new())],
            post_ok,
            posts: Vec::new(),
            probes: Vec::new(),
        }
    }

    #[test]
    fn the_default_fabd_root_resolves_where_the_unit_runs_fabd() {
        let (c, _) = conf(&over(&json!({"fabd_node.front_host": "hub", "fabd_node.root": "{global}/fabd"})));
        let global = Path::new("/home/x/.fleet/_global");
        let (_, state) = fabd_here(&c, "hub", Some(global)).expect("the default root resolves");
        assert_eq!(state, Path::new("/home/x/.fleet/_global/fabd/state"));
        assert_eq!(state, Path::new(&fleetd_fab::fabd_node::expand_fleet_path("{global}/fabd", global)).join("state"));
        assert!(fabd_here(&c, "hub", None).is_err(), "with no global directory the template is refused, never read as a path");
    }

    #[test]
    fn a_pass_posts_keeps_its_state_and_fails_on_an_undelivered_post() {
        let dir = std::env::temp_dir().join(format!("fab-share-pass-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let state = dir.join("state.json");
        let args = Args { state: Some(state.clone()), post: true, room: Some("ops".into()), owner: Some("lead".into()), ..Args::default() };
        let mut w = fake(true);
        let out = pass(&args, &mut w);
        assert_eq!(out.code, 0, "{}", out.stderr);
        assert_eq!(w.probes[0], ["ssh", "-o", "BatchMode=yes", "-o", "ConnectTimeout=10", "node-a", "bash -s", "fab"]);
        assert_eq!(w.probes[1], ["ssh", "-o", "BatchMode=yes", "-o", "ConnectTimeout=10", "node-a", "bash -s", "90", "60", "fab"]);
        let flags = ["queue: proj-b job job_q1 has waited 30m (bar 15m)", "cpu node-a: pressure some avg60 49.0% (bar 40%); load5 70.9 on 32 threads is 222%"];
        assert_eq!(w.posts, vec![("ops".to_owned(), format!("@lead {HEAD}\n- {}\n- {}", flags[0], flags[1]))]);
        assert!(out.stdout.contains("POSTED to #ops: 2 flag(s)\n"), "{}", out.stdout);
        assert!(out.stdout.contains("LOAD-SAMPLE hub load1 50.0: serve pid 7, 9 threads, top fabd-conn 12.5% cpu -> hub:~/.local/state/fabd-load-samples.jsonl\n"), "{}", out.stdout);
        assert!(out.stdout.ends_with("CHANGED\n"));
        let doc: Value = serde_json::from_slice(&std::fs::read(&state).unwrap()).unwrap();
        assert_eq!(doc["watch_keys"], json!(["cpu node-a"]));
        assert_eq!(doc["flags"], json!(flags));
        assert_eq!(doc["settings"]["BOOT_PCT"], json!(85));

        // The same reading again: the watched set stands, so only the queue flag goes, and the flags read UNCHANGED.
        let mut w = fake(false);
        let out = pass(&args, &mut w);
        assert_eq!(out.code, 2);
        assert_eq!(w.posts.len(), 1);
        assert!(out.stdout.contains("POSTED to #ops: 0 flag(s); POST FAILED\n") && out.stdout.ends_with("UNCHANGED\n"), "{}", out.stdout);
        let doc: Value = serde_json::from_slice(&std::fs::read(&state).unwrap()).unwrap();
        assert_eq!((doc["post_failed"].clone(), doc["watch_keys"].clone()), (json!(true), json!(["cpu node-a"])));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn an_unreadable_database_does_not_clear_a_standing_duplicate() {
        let dir = std::env::temp_dir().join(format!("fab-share-db-unknown-{}", std::process::id()));
        std::fs::create_dir(&dir).unwrap();
        let state = dir.join("report.json");
        let duplicate = "duplicate old-a,old-b";
        std::fs::write(&state, json!({"watch_keys": [duplicate]}).to_string()).unwrap();
        let args = Args { state: Some(state.clone()), post: true, room: Some("ops".into()), owner: Some("lead".into()), ..Args::default() };
        let mut w = fake(true);
        let keys = || serde_json::from_slice::<Value>(&std::fs::read(&state).unwrap()).unwrap()["watch_keys"].clone();
        let clear = format!("cleared: {duplicate}");
        for unreadable in [dir.join("missing"), dir.join("wrong-schema")] {
            if unreadable.ends_with("wrong-schema") {
                std::fs::create_dir(&unreadable).unwrap();
                Connection::open(unreadable.join("fabd.sqlite3")).unwrap();
            }
            w.server = server_rows(&unreadable, w.now(), 0, None);
            w.server.push(json!({"inv_node": "node-a"}));
            let out = pass(&args, &mut w);
            assert!(!w.posts.iter().any(|(_, text)| text.contains(&clear)), "a missing read is not a clear: {:?}", w.posts);
            assert!(out.stdout.contains("fabd: database is UNKNOWN") && out.stdout.contains("queued now: UNKNOWN"), "{}", out.stdout);
            assert!(keys().as_array().unwrap().contains(&json!(duplicate)));
        }

        let scen: Value = serde_json::from_str(SCENARIOS).unwrap();
        Connection::open(dir.join("fabd.sqlite3")).unwrap().execute_batch(scen["db"]["sql"].as_str().unwrap()).unwrap();
        w.server = server_rows(&dir, w.now(), 0, None);
        pass(&args, &mut w);
        assert!(w.posts.iter().any(|(_, text)| text.contains(&clear)), "a good read can clear the duplicate");
        assert!(!keys().as_array().unwrap().contains(&json!(duplicate)));
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn a_fabd_elsewhere_reads_unknown_and_no_node_list_is_posted() {
        let mut w = fake(true);
        w.settings = over(&json!({"fabd_node.front_host": "", "fabd_node.host": "other", "fabd_node.root": "/srv/fabd"}));
        let post_args = Args { post: true, room: Some("ops".into()), owner: Some("lead".into()), ..Args::default() };
        let out = pass(&post_args, &mut w);
        assert!(out.stdout.contains("  - fabd: where it runs is UNKNOWN (fabd runs on other, not on hub; fleetd fab-share-check reads fabd's database where fabd runs); no server reading\n"), "{}", out.stdout);
        assert!(w.probes.is_empty() && w.posts.is_empty());
        let mut w = fake(true);
        w.server = vec![];
        let out = pass(&post_args, &mut w);
        assert_eq!(w.posts.len(), 1);
        assert!(w.posts[0].1.ends_with("- fab nodes: UNKNOWN, fabd's inventory named none; no node read"), "{:?}", w.posts);
        assert_eq!(out.code, 0);
        let mut w = fake(true);
        w.server = vec![];
        let out = pass(&Args { post: true, ..Args::default() }, &mut w);
        assert!(w.posts.is_empty() && out.stderr.contains("--post needs --room and --owner"), "{}", out.stderr);
    }

    /// The probes' own shell, run here as a node runs it (bash, coreutils, awk, /proc): every line it prints parses.
    #[test]
    fn the_node_probes_run_and_parse() {
        let bash = vec!["env".to_owned(), "FAB_SHARE_SAMPLE_S=0".to_owned(), "bash".to_owned(), "-s".to_owned()];
        let (rc, out) = run_bounded(&bash, NODE_SH, Duration::from_secs(60));
        assert_eq!(rc, 0, "{out}");
        let n = parse_node(&out, rc, "", 0);
        assert!(n.load.as_ref().is_some_and(|l| l.threads > 0), "{out}");
        if std::fs::read_to_string("/proc/pressure/cpu").is_ok_and(|t| t.contains("avg60=")) {
            assert!(n.psi.cpu_some.is_some() && n.psi.cpu_now.is_some() && n.io.as_ref().is_some_and(|io| io.some_us > 0 && io.free_kb > 0), "a kernel with PSI reads all three: {out}");
        }
        assert_eq!(out.lines().filter(|l| l.starts_with("PROC ")).count(), n.procs.len(), "{out}");
        assert!(n.idle.is_some_and(|i| i <= n.load.as_ref().unwrap().threads as f64), "{out}");
        assert!(!n.df.is_empty(), "{out}");
        let home = std::env::temp_dir().join(format!("fab-share-home-{}", std::process::id()));
        std::fs::create_dir_all(home.join("fabd-rb/hot/target")).unwrap();
        std::fs::create_dir_all(home.join("fab")).unwrap();
        let mut cmd = vec!["env".to_owned(), format!("HOME={}", home.display()), "bash".into(), "-s".into(), "30".into(), "30".into()];
        let (rc, dout) = run_bounded(&cmd, DU_SH, Duration::from_secs(60));
        cmd.clear();
        let _ = std::fs::remove_dir_all(&home);
        assert_eq!(rc, 0, "{dout}");
        let n = parse_node("", 0, &dout, rc);
        let gens: Vec<&str> = n.hot.iter().map(|h| h.gen.as_str()).collect();
        assert_eq!(gens, ["0.1", "early"], "{dout}");
        assert!(n.hot.iter().all(|h| digits(&h.gb)), "{dout}");
    }

    /// Load average counts runnable and D-state tasks, so alone it named the wrong resource: a starvation test pinning
    /// 64 busy loops to one CPU read 952% on 8 threads while cpu pressure was not saturated, and a node bound on its
    /// disk read 221% as "load". Pressure names the resource; load is the context, and the rule only where PSI is
    /// absent.
    #[test]
    fn pressure_names_the_resource_and_load_alone_never_pages() {
        let (c, _) = conf(&Map::new());
        let judge = |probe: &str| watched_flags(&[("node-a".to_owned(), parse_node(probe, 0, "", 0))], &[], &c, 0.0);
        assert_eq!(judge("LOAD 76 76 8\nPSI cpu 30.00\n"), Vec::<String>::new(), "pinned busy loops: no cpu page");
        assert_eq!(
            judge("LOAD 40 40 32\nPSI cpu 60.00\n"),
            ["cpu node-a: pressure some avg60 60.0% (bar 40%); load5 40.0 on 32 threads is 125%"],
            "a saturated cpu pages cpu"
        );
        assert_eq!(
            judge("LOAD 204 170.7 128\nPSI cpu 76.60\nIDLE 82.3\nSHUT cpuset 0-15,64-79 /u/fab.slice/a.scope\nSHUT cpuset 0-15,64-79 /u/fab.slice/b.scope\nSHUT cap 25 /u/fab.slice/c.scope\n"),
            ["idle node-a: 82 of 128 CPUs idle while jobs wait (bar 40%), so not busy: shut by a cpuset of CPUs 0-15,64-79 on a.scope and 1 more, cpu.max of 25 CPUs on c.scope; pressure some avg60 76.6%; load5 170.7 on 128 threads is 133%"],
            "idle CPUs beside waiting jobs never read as a busy node"
        );
        assert!(judge("LOAD 5 5 32\nPSI cpu 94.60\nPSI_NOW cpu 90.00\nIDLE 20\n")[0].starts_with("idle node-a: 20 of 32 CPUs idle while jobs wait (bar 40%), so not busy: shut by UNKNOWN ("));
        assert!(judge("LOAD 5 5 32\nPSI cpu 94.60\nPSI_NOW cpu 2.00\nIDLE 20\n")[0].starts_with("cpu node-a: "), "decayed avg60 after a finished burst never fires idle shut by UNKNOWN");
        assert!(judge("LOAD 40 40 32\nPSI cpu 60.00\nIDLE 4\n")[0].starts_with("cpu node-a: "), "few idle CPUs: busy");
        assert_eq!(
            judge("LOAD 76 76 8\n"),
            ["load node-a: load5 76.0 (load1 76.0) on 8 threads is 950% (bar 100%); no PSI on this node, judged by load"],
            "a kernel without PSI keeps the load rule and says so"
        );
    }

    #[test]
    fn the_drive_is_judged_over_the_span_since_the_last_run() {
        let (c, _) = conf(&Map::new());
        // One hour later: tasks waited 46 % of it, all of them 12 %, and 88,000,000 pages (100 MB/s) were read again.
        let probe = "LOAD 30 30 32\nPSI cpu 9.00\nIO boot-a 1656000000 432000000 88000000 104000000\nIOTOP read 54.0 7 rustc a.scope\n";
        let kept = json!({"at": 0.0, "boot": "boot-a", "some_us": 0, "full_us": 0, "refaults": 0});
        let judge = |prior: &Value, now: f64| {
            let mut row = parse_node(probe, 0, "", 0);
            let (drive, keep) = drive_since(Some(prior), now, row.io.as_ref());
            row.drive = drive;
            (watched_flags(&[("node-a".to_owned(), row)], &[], &c, 0.0), keep.expect("a baseline is kept"))
        };
        let (flags, keep) = judge(&kept, 3600.0);
        assert_eq!(
            flags,
            [
                "io node-a: something waited on the drive 46.0% of the last 60 min, everything 12.0% (bars 35% and 20%); largest reader rustc (pid 7, a.scope) 54.0 MB/s; largest writer none seen; load5 30.0 on 32 threads is 94%",
                "fault node-a: file cache read again from the drive at 100 MB/s over the last 60 min with 106 GB free (bar 10 MB/s over 20 GB): a fault of the box; largest reader rustc (pid 7, a.scope) 54.0 MB/s; largest writer none seen"
            ]
        );
        assert_eq!(keep["at"], json!(3600.0));
        assert_eq!(judge(&kept, 599.0), (Vec::new(), kept.clone()), "under 10 minutes judges nothing and keeps its baseline");
        let other = json!({"at": 0.0, "boot": "boot-b", "some_us": 0, "full_us": 0, "refaults": 0});
        assert_eq!(judge(&other, 3600.0).0, Vec::<String>::new(), "another boot's counters are no baseline");
    }

    #[test]
    fn a_running_jobs_container_is_no_runaway() {
        let (c, _) = conf(&Map::new());
        let (a, b) = ("a".repeat(64), "b".repeat(64));
        let proc = |id: &str, cores: u32| format!("PROC {cores}.00 /system.slice/docker-{id}.scope 7 mksquashfs\n");
        let judge = |probe: String, server: &[Value]| watched_flags(&[("node-a".to_owned(), parse_node(&probe, 0, "", 0))], server, &c, 0.0);
        let running = [json!({"granted": "job_a", "cores": 14.0})];
        let one = proc(&a, 9) + &format!("BOX {a} job_a\n");
        assert_eq!(judge(one.clone(), &running), Vec::<String>::new(), "its running job's own work");
        let two = proc(&a, 15) + &proc(&b, 7) + &format!("BOX {a} job_a\nBOX {b} job_a\n");
        let over = judge(two, &running);
        assert!(over.len() == 2 && over.iter().all(|f| f.contains("job_a's containers use 22.0 cores, 8 or more over the 14 it may be granted")), "{over:?}");
        let ended = judge(one, &[]);
        assert!(ended.len() == 1 && ended[0].contains("; its fab job job_a was not running when this pass read fabd"), "{ended:?}");
        let unread = judge(proc(&a, 9), &running);
        assert!(unread.len() == 1 && unread[0].ends_with("; its fab.job label could not be read"), "{unread:?}");
        let other = judge(proc(&a, 9) + &format!("BOX {a} -\n"), &running);
        assert!(other.len() == 1 && other[0].ends_with("(bar 8 unbooked)"), "a container of no fab job reads as before: {other:?}");
    }

    #[test]
    fn a_probe_past_its_bound_keeps_what_it_said() {
        let argv = vec!["bash".to_owned(), "-c".to_owned(), "echo LOAD 1 2 4; sleep 30".to_owned()];
        let started = Instant::now();
        let (rc, out) = run_bounded(&argv, "", Duration::from_millis(500));
        assert_eq!((rc, out.as_str()), (124, "LOAD 1 2 4\n"));
        assert!(started.elapsed() < Duration::from_secs(25), "waited for the 30 s child");
    }

    #[test]
    fn pin_reason_strips_rule_key_prefixes_for_pinned_waiters() {
        let reserve_why = "land_disk_reserve: box-a has 90 GiB free against 94 required (5 need + 35 claimed + 26 keep + 28 of 48 GiB land reserve remaining after 20 claimed); claimed on 2 ask";
        assert_eq!(
            pin_reason("box-a", Some(reserve_why), 140),
            "box-a has 90 GiB free against 94 required (5 need + 35 claimed + 26 keep + 28 of 48 GiB land reserve remaining after 20 claimed)"
        );
        assert_eq!(pin_reason("box-b", Some(reserve_why), 140), "reason UNKNOWN");
        assert_eq!(
            pin_reason("box-a", Some("disk_blocked: box-a has 10240 MB free on its hot disk, under floor"), 140),
            "box-a has 10240 MB free on its hot disk, under floor"
        );
        assert_eq!(
            pin_reason("box-a", Some("placement: land_disk_reserve: box-a has 90 GiB free against 94 required (judged 2026-12-14T12:00:00Z)"), 140),
            "box-a has 90 GiB free against 94 required"
        );
        let (c, _) = conf(&Map::new());
        let server = vec![json!({"queued": "fleet", "job": "job_pin1", "wait_s": 600, "pin": "box-a", "why": reserve_why})];
        let flags = flags_of(&[], &server, &c, 1_796_990_000.0);
        assert!(
            flags.iter().any(|f| f.contains("pinned to box-a: box-a has 90 GiB free against 94 required") && !f.contains("reason UNKNOWN")),
            "expected formatted land_disk_reserve reason in pinned flag, got: {flags:?}"
        );
    }

    #[test]
    fn fabd_node_host_override_still_resolves() {
        let (c, said) = conf(&over(&json!({"fabd_node.host": "box-a"})));
        assert!(said.is_empty(), "{said:?}");
        assert_eq!(c.t("fabd_node.host"), "box-a");
    }
}
