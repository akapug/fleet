
use crate::node_power::NodePower;
use crate::node_runner::{NodeRunner, SshCallOpts};
use fleetd_infra::time::UtcTimestamp;
use crate::store::{FabStore, JobRecord, JobState, NodeBooking, NodeRecord, StoreSnapshot};
use crate::{now_ms, FabConfig, FabError};
use fleetd_infra::fs::{read_regular, replace_atomic, ReplaceOptions};
use serde_json::{json, Map, Value};
use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex, Weak};
use std::time::Duration;

/// Why a due pass does not run (`gc_skip_why`): a live hold or booking keeps fab off the node.
pub const SKIP_HELD: &str = "held";
/// Why no pass runs (`gc_skip_why`): fabd powered the node off ([`crate::node_power::NodePower::asleep_nodes`]), so it is
/// not dialed and its silence is no failure.
pub const SKIP_ASLEEP: &str = "asleep";

pub const NODE_GC_FILE_NAME: &str = "node-gc.json";
/// `FAB_GC_DRY=1 fab gc HOST` reads it, beside what a pass would take now ([`NodeGcBook::dry_lines`]).
pub const NODE_GC_TAKEN_FILE_NAME: &str = "node-gc-taken.jsonl";
const TAKEN_KEEP_S: i64 = 7 * 86_400;
// The busiest node wrote 600 rows in a day: 2,000 kept about three days of the seven.
const TAKEN_MAX_ROWS: usize = 6_000;

pub const DEFAULT_GC_EVERY_S: u64 = 3600;
pub const DEFAULT_GC_FILL_CHECK_S: u64 = 300;
pub const DEFAULT_GC_FILL_MIN_INTERVAL_S: u64 = 900;
pub const DEFAULT_GC_FILL_PCT: u64 = 85;
pub const DEFAULT_GC_TAIL_LINES: usize = 12;
pub const DEFAULT_GC_STORE_SHARE_MIN: f64 = 0.5;
pub const DEFAULT_GC_TIMEOUT_S: u64 = 1800;
pub const DEFAULT_GC_TARGET_CAP_GB: u64 = 250;
pub const GC_IDLE_S: u64 = 900;
/// A whole warm slot leased or released within this many seconds is not reaped to meet the target cap, and goes to
/// the fill line or a waiting job only after older slots and idle caches; [`GC_IDLE_S`], the floor of it, still
/// holds then.
pub const GC_SLOT_IDLE_S: u64 = 7200;
/// node.gc_waiter_after_s: a job that has waited this long on a node's disk gets a pass that frees what it is short of,
/// cold build units and idle slots first; 0 leaves such a job to the cap and the fill line.
pub const DEFAULT_GC_WAITER_AFTER_S: u64 = 120;
/// A job that has waited this long on a node's disk also gets free slots used within
/// [`GC_IDLE_S`], past [`WAITER_SLOT_IDLE_S`], least recently used first and only as many as it is short of: on a busy node
/// every slot is younger than that, and such a job waited 43 min beside 50 GB of slots nobody held.
const GC_WAITER_PATIENCE_S: u64 = 180;
/// A slot used within this many seconds stays whoever waits: its next job may be on its way.
const WAITER_SLOT_IDLE_S: &str = "60";
/// A job waits this long for memory before idle warm slots kept in memory go for it
/// ([`NodeGcBook::free_ram_slots`]), and a node's next such pass comes this long after its last.
const RAM_SLOTS_WAITER_S: u64 = 30;
/// A job sent to the overflow volume for want of at most this much room gets it made, for the next one, where the
/// hot store is in memory ([`NodeGcBook::overflowed_need_mb`]): about one idle warm slot.
const OVERFLOWED_SHORT_MAX: u64 = 16 << 30;
/// node.hot_tmpfs_evict_for_admission: on a node whose hot store is memory-backed (tmpfs/ramfs, the probe's hot_io_memory),
/// its warm build output is RAM that memory admission counts as taken. A job that has waited node.gc_waiter_after_s there
/// for free RAM alone gets a pass that frees that much of the hot store: cold build units, then idle unleased slots, least
/// recently used first, never a leased or freshly used one. On a node that keeps only warm slots in memory (ci.target_ram), the
/// same goes for those ([`RAM_SLOTS_WAITER_S`]). false leaves such a job to the cap and the fill line.
pub const DEFAULT_HOT_TMPFS_EVICT_FOR_ADMISSION: bool = true;
pub const DEFAULT_GC_TARGET_SWEEP_DAYS: u64 = 3;
pub const DEFAULT_GC_TARGET_CHILD_AGE_S: u64 = 86_400;
pub const DEFAULT_GC_CACHE_CAP_GB: u64 = 40;

/// node.gc_out_fetched_h: the hours a finished job's output stays on its node after its submitter confirmed that it unpacked it
/// whole (job.artifacts_received); 0 keeps it for its days.
pub const GC_OUT_FETCHED_H: &str = "node.gc_out_fetched_h";
pub const DEFAULT_GC_OUT_FETCHED_H: u64 = 24;
/// node.gc_job_room_no_exit_h: hours an orphaned job room (`hot/jobs/att_*`, `fab-spill/att_*`) with no `.exit` record
/// stays before node GC reaps it (0: falls back to `node.gc_keep_days`).
pub const GC_JOB_ROOM_NO_EXIT_H: &str = "node.gc_job_room_no_exit_h";
pub const DEFAULT_GC_JOB_ROOM_NO_EXIT_H: u64 = 6;
/// node.gc_job_room_green_h: hours a job room whose `.exit` reads `0` stays before node GC reaps it (0: `node.gc_keep_days`).
pub const GC_JOB_ROOM_GREEN_H: &str = "node.gc_job_room_green_h";
pub const DEFAULT_GC_JOB_ROOM_GREEN_H: u64 = 4;
/// node.gc_job_room_red_h: hours a job room whose `.exit` reads a non-zero integer stays before node GC reaps it (0: `node.gc_keep_days`).
pub const GC_JOB_ROOM_RED_H: &str = "node.gc_job_room_red_h";
pub const DEFAULT_GC_JOB_ROOM_RED_H: u64 = 48;
/// node.gc_cache_hold: `NAME|HOURS` words, live. A repo's cache folder of that name (<hot>/cache/<repo key>/NAME,
/// in a job FAB_CACHE_HOME/NAME) used within HOURS counts as in use: neither the cache cap nor a disk short of room
/// removes it. Such a disk moves it to the node's overflow volume, a link in its place
/// ([`NodeGcCaps::overflow_keep_mb`]); only when that volume does not take it, and the node has less free than the
/// placement floor, it goes. []: [`GC_IDLE_S`] alone holds a folder no live job's repo names, so what a standing
/// job builds there went 68 minutes after it ended, and the next one built it all again.
pub const GC_CACHE_HOLD: &str = "node.gc_cache_hold";
/// The most hours one word may hold a folder: two days.
const GC_CACHE_HOLD_MAX_H: u64 = 48;

/// The node.gc_cache_hold words as the pass reads them (REMOTE_GC_SH `$30`): `NAME|SECONDS`, a line each.
pub fn parse_cache_hold(v: &Value) -> Result<String, String> {
    let bad = || format!("policy.{GC_CACHE_HOLD} must be a list of NAME|HOURS words: NAME a folder's name (A-Z a-z 0-9 . _ -), once, HOURS a whole number from 1 to {GC_CACHE_HOLD_MAX_H}");
    let mut held = BTreeMap::new();
    for word in v.as_array().ok_or_else(bad)? {
        let (name, hours) = word.as_str().and_then(|w| w.split_once('|')).ok_or_else(bad)?;
        let hours = hours.parse::<u64>().ok().filter(|h| (1..=GC_CACHE_HOLD_MAX_H).contains(h)).ok_or_else(bad)?;
        let plain = !name.is_empty() && !name.starts_with('.') && name.bytes().all(|b| b.is_ascii_alphanumeric() || b"._-".contains(&b));
        if !plain || held.insert(name, hours * 3600).is_some() { return Err(bad()); }
    }
    Ok(held.iter().map(|(name, s)| format!("{name}|{s}\n")).collect())
}

/// node.mirror_gc_s: the seconds a pass may pack one git mirror for (REMOTE_GC_SH mirror_packs, `$34`); 0: no mirror is packed.
pub const MIRROR_GC_S: &str = "node.mirror_gc_s";
const DEFAULT_MIRROR_GC_S: u64 = 300;
/// The rest of `$34`, in the order the script reads it, one size for every mirror and so no setting: the MB of packs or loose
/// objects one step reads; the packs and the MB of loose objects past which a mirror is packed; the MB git may allocate; its
/// threads.
const MIRROR_GC: &str = "4096 50 1024 3072 2";
/// The most the seconds may say: the pass multiplies them in 64-bit shell arithmetic.
pub const MIRROR_GC_MAX: u64 = 1 << 20;

/// The most it may say (ten years of hours): the pass multiplies it in 64-bit shell arithmetic.
pub const GC_OUT_MAX: u64 = 87_600;

/// Does a rule read the receipts, so that a receiver is asked for one?
pub fn out_marks_wanted(config: &FabConfig) -> bool {
    extra_u64(&config.extra, GC_OUT_FETCHED_H, DEFAULT_GC_OUT_FETCHED_H) > 0
}

/// Is `node`'s hot store in memory (tmpfs/ramfs), as its probe read it?
pub(crate) fn memory_backed(node: &NodeRecord) -> bool { node.extra.get("hot_io_memory").and_then(Value::as_bool) == Some(true) }

/// What the free space a waiting job needs is made of, in MiB, as its refusal recorded it (engine.rs build_disk_refusal).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct FreeParts { pub own_mb: u64, pub claimed_mb: u64, pub claimants: u64, pub keep_mb: u64, pub land_mb: u64 }

impl FreeParts {
    /// None when the parts do not make `required_bytes`: a refusal by the placement floor, or one that lacks them.
    fn of(refusal: &Value, required_bytes: u64) -> Option<Self> {
        let bytes = |key: &str| refusal[key].as_u64();
        let (own, claimed, keep) = (bytes("need_bytes")?, bytes("claimed_unpaid_bytes")?, bytes("keep_bytes")?);
        let land = bytes("land_reserve_remaining_bytes").unwrap_or(0);
        let mb = |b: u64| b.div_ceil(1 << 20);
        (own.saturating_add(claimed).saturating_add(keep).saturating_add(land) == required_bytes).then(|| Self {
            own_mb: mb(own), claimed_mb: mb(claimed), claimants: bytes("held").unwrap_or(0), keep_mb: mb(keep), land_mb: mb(land),
        })
    }
}

/// One node's caps for its gc pass, in GiB (0 is off): its inventory capabilities, else the node.gc_* defaults.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct NodeGcCaps {
    pub target_gb: u64, pub cache_gb: u64,
    /// The warm slots a repo may hold on this node (job.target_slots_max), whose own sizes then make the target cap; 0: the
    /// cap is `target_gb`.
    pub slots: u64,
    /// The MiB this node's unleased warm slots hold, as its last answered probe read them; 0 without `slots`.
    pub idle_mb: u64,
    /// The MiB a job waiting on this node's disk needs free there ([`NodeGcBook::waiting_need_mb`]); 0 when none waits.
    pub free_mb: u64,
    /// What `free_mb` is made of, for the pass's reason; None when its refusal does not say.
    pub free_parts: Option<FreeParts>,
    /// Nobody waits: `free_mb` is what a job on the overflow volume was short of ([`NodeGcBook::overflowed_need_mb`]).
    pub overflowed: bool,
    /// The job `free_mb` is for has waited [`GC_WAITER_PATIENCE_S`].
    pub waited_long: bool,
    /// The MiB of RAM a job waiting on this memory-backed hot store's node is short ([`NodeGcBook::waiting_ram_short_mb`]),
    /// which the pass frees from the hot store; 0 when none waits or the hot store is on disk.
    pub ram_short_mb: u64,
    /// The hot store is in memory ([`memory_backed`]): its cache cap counts what may not be taken too.
    pub hot_in_ram: bool,
    /// The same on a node that keeps warm slots in memory beside a hot store on disk (ci.target_ram): what a pass of their own
    /// takes of the idle ones for such a job ([`NodeGcBook::free_ram_slots`]). 0 when none waits or they hold less than it is short of.
    pub ram_slots_short_mb: u64,
    /// The MiB the node's overflow volume keeps free of the held cache folders a pass moves there; None while it is not
    /// lent (engine::overflow_lent_keep_mb), and then none moves.
    pub overflow_keep_mb: Option<u64>,
    /// This node's own word on node.gc_docker_reclaim, its inventory capabilities.gc_docker_reclaim; None: the policy's.
    pub docker_reclaim: Option<bool>,
}

impl NodeGcCaps {
    /// The most MiB a job may be short of and still get a pass: half of `target_gb`, or what the unleased slots hold
    /// when that is more. None: no bound.
    fn short_max_mb(&self) -> Option<u64> { (self.target_gb > 0).then(|| self.target_gb.saturating_mul(512).max(self.idle_mb)) }
}

pub const RECLAIM_CAPABILITY: &str = "gc_docker_reclaim";
pub const DEFAULT_GC_DOCKER: bool = true;
pub const DEFAULT_GC_DOCKER_GRACE_S: u64 = 900;
pub const DEFAULT_GC_DOCKER_KEEP_DEFAULT_S: u64 = 172_800;
pub const DEFAULT_GC_DOCKER_KEEP_MAX_S: u64 = 604_800;
/// node.gc_claim_start_grace_s: how long a job's claim on a node (<root>/claims/<attempt>) with no payload pid and
/// no running monitor still reads as a live job to node gc (REMOTE_GC_SH att_live, `$25`). Past it the claim is a
/// start that died or a claim whose records are gone, and holds no warm slot, cache entry, docker object or mirror.
/// A start writes its monitor pid at once and its payload pid within about 30 s.
pub const DEFAULT_GC_CLAIM_START_GRACE_S: u64 = 3600;
pub const DEFAULT_GC_DOCKER_RECLAIM: bool = true;
/// node.gc_docker_bind_dirs: whether node gc removes the host directory a finished job's volume was labelled to bind
/// (fab.bind-path), and the loop devices on its files. Off, it names them and leaves them with their volume.
pub const DEFAULT_GC_DOCKER_BIND_DIRS: bool = false;
/// An entry of node.gc_docker_bind_roots, the directories node gc may remove such a directory inside of (REMOTE_GC_SH
/// bind_dir): absolute, normal and one line, never `/` nor a directory that is or holds a home.
pub fn docker_bind_root_ok(root: &str) -> bool {
    let parts: Vec<&str> = root.split('/').skip(1).collect();
    root.starts_with('/') && !root.contains(['\n', '\r', '\0']) && parts.iter().all(|p| !matches!(*p, "" | "." | ".."))
        && !matches!(parts.as_slice(), ["root"] | ["home"] | ["home", _])
}
/// node.gc_docker_reclaim_image: the image that reclaim changes the folders' owner in, pinned by digest (a tag can move under it);
/// a node without it pulls that digest once, when a dead dir first needs it.
pub const DEFAULT_GC_DOCKER_RECLAIM_IMAGE: &str = "alpine@sha256:69447917796609cfd4bc55d0e4989e311549510ca3c5ee4eb768e25dce5f78bc";

/// A node.gc_docker_reclaim_image value: an image pinned by digest, `NAME@sha256:<64 lowercase hex>`, NAME of letters,
/// digits and `. _ - / :` starting with a letter or digit so docker never reads it as a flag. A bare tag is refused.
pub fn reclaim_image_ok(image: &str) -> bool {
    let Some((name, digest)) = image.split_once("@sha256:") else { return false };
    name.len() <= 255
        && name.chars().next().is_some_and(|c| c.is_ascii_alphanumeric())
        && name.chars().all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-' | '/' | ':'))
        && digest.len() == 64
        && digest.bytes().all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

pub const GC_FACTS: &[&str] = &[
    "last_gc_at", "last_gc_rc", "last_gc_reason", "last_gc_tail", "last_gc_target",
    "last_gc_cache", "last_gc_classes", "last_gc_failure", "last_gc_line", "freed_bytes",
    "store_bytes", "disk_used_bytes", "disk_size_bytes", "hot_fill_pct", "hot_fill_at",
    "reachable", "error", "gc_running_at", "gc_cut_at", "gc_skip_at", "gc_skip_why",
];

const GC_KEEP_PREFIXES: &[&str] = &[
    "reaped ", "SKIP ", "FAILED", "fill:", "target-cap:", "overflow-target-cap:", "target-ram-cap:", "target-ram-fill:", "class ", "gc:", "out-volume:", "cold:", "held:",
];

/// disk.cold_mirrors_pct as fabd ships it (src/diskdefaults.json): 0, so no node moves a mirror to its cold tier until its
/// catalog row sets the line (`[node.disk.settings] "disk.cold_mirrors_pct"`).
pub const DEFAULT_COLD_MIRRORS_PCT: u64 = 0;

/// What one node's pass reads of its rendered disk policy (`<state>/disk/nodes/<host>.json`, fabd_node::apply_disk) for its
/// cold mirrors (REMOTE_GC_SH $16-$23). No policy, or one that does not read, is the shipped default: nothing moves.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ColdMirrors {
    pub pct: u64, pub cold: String, pub subdir: String, pub node: String,
    pub keep_free_permille: u64, pub max_move_gb: u64, pub max_moves: u64,
    /// The rendered policy itself, which the pass keeps on the node as `<root>/state/disk.json`: where the node reads its
    /// overflow volume, the `work` role (node_runner `_fab_work_vol`, placement.disk_overflow).
    pub doc: String,
}

impl ColdMirrors {
    fn off(host: &str) -> Self {
        Self { pct: DEFAULT_COLD_MIRRORS_PCT, cold: String::new(), subdir: "fab-disk".into(), node: host.to_owned(),
            keep_free_permille: 100, max_move_gb: 60, max_moves: 4, doc: String::new() }
    }

    /// `host`'s policy as the door rendered it under `state_dir`.
    pub fn read(state_dir: &Path, host: &str) -> Self {
        let off = Self::off(host);
        if host.is_empty() || host.starts_with('.') || host.contains('/') { return off; }
        let Ok(bytes) = read_regular(&state_dir.join(crate::fabd_node::NODE_DISK_DIR).join(format!("{host}.json"))) else { return off };
        let Ok(doc) = serde_json::from_slice::<Value>(&bytes) else { return off };
        if doc.get("schema").and_then(Value::as_str) != Some("fab-disk-policy/2") { return off; }
        let s = &doc["settings"];
        let u = |k: &str, d: u64| s.get(k).and_then(Value::as_u64).unwrap_or(d);
        let frac = s.get("cold_keep_free_frac").and_then(Value::as_f64).filter(|f| f.is_finite()).unwrap_or(0.1).clamp(0.0, 1.0);
        Self {
            pct: u("cold_mirrors_pct", off.pct),
            cold: doc["disks"]["cold"]["path"].as_str().filter(|p| !p.contains('{')).unwrap_or("").to_owned(),
            subdir: s.get("cold_subdir").and_then(Value::as_str).unwrap_or(&off.subdir).to_owned(),
            node: doc.get("node").and_then(Value::as_str).filter(|n| !n.is_empty()).unwrap_or(host).to_owned(),
            keep_free_permille: (frac * 1000.0).round() as u64,
            max_move_gb: u("max_move_gb_per_run", off.max_move_gb),
            max_moves: u("max_moves_per_run", off.max_moves),
            doc: serde_json::to_string(&doc).unwrap_or_default(),
        }
    }
}

pub const HOT_FILL_SH: &str = r#"H=${FAB_HOT_BASE:-$R/hot}; [ -e "$H" ] || H=$R
df -Pk -- "$H" 2>/dev/null | awk 'NR==2 {print $3, $4}'
"#;

/// Bounded remote node GC pass (`$1`: keep_days, `$2`: fill_pct, `$3`: the node's gc_docker_reclaim as 1/0, `$4`: node.gc_docker_reclaim_image, `$5`: the node's target cap in GiB, `$6`: [`GC_IDLE_S`]).
pub const REMOTE_GC_SH: &str = concat!(crate::node_runner::work_volume_sh!(), crate::node_runner::cache_volume_sh!(), crate::node_runner::fab_read_sh!(), include_str!("node_gc_remote.sh"));

/// A policy list of texts, or None where it is not set.
fn words(extra: &std::collections::BTreeMap<String, Value>, key: &str) -> Option<Vec<String>> {
    Some(extra.get(key)?.as_array()?.iter().filter_map(Value::as_str).map(str::to_owned).collect())
}

#[derive(Debug, Clone)]
pub struct NodeGcPolicy {
    pub gc_every_s: u64,
    pub gc_fill_check_s: u64,
    pub gc_fill_min_interval_s: u64,
    pub gc_fill_pct: u64,
    pub gc_keep_days: u64,
    pub gc_tail_lines: usize,
    pub gc_store_share_min: f64,
    pub gc_timeout_s: u64,
    /// What fab power goes by: a box it may put to sleep keeps no other box's cold outputs.
    pub lifecycle: crate::node_lifecycle::NodeLifecyclePolicy,
    pub gc_docker: bool,
    pub gc_docker_grace_s: u64,
    pub gc_docker_keep_default_s: u64,
    pub gc_docker_keep_max_s: u64,
    pub gc_claim_start_grace_s: u64,
    pub gc_docker_bind_dirs: bool,
    pub gc_docker_bind_roots: Vec<String>,
    pub gc_never: Vec<String>,
    pub gc_docker_reclaim: bool,
    pub gc_docker_reclaim_image: String,
    pub gc_target_cap_gb: u64,
    pub gc_cache_cap_gb: u64,
    pub gc_out_fetched_h: u64,
    pub gc_out_cold_keep_days: u64,
    pub gc_job_room_no_exit_h: u64,
    pub gc_job_room_green_h: u64,
    pub gc_job_room_red_h: u64,
    /// [`MIRROR_GC_S`] and [`MIRROR_GC`] as the script's `$34`.
    pub mirror_gc: String,
    pub slots_max: BTreeMap<String, u32>,
    pub gc_waiter_after_s: u64,
    pub hot_tmpfs_evict_for_admission: bool,
    pub gc_target_sweep_days: u64,
    pub gc_target_child_age_s: u64,
    pub ssh_timeout_s: u64,
    pub placement_floor_mb: u64,
    pub default_executor: Option<String>,
    pub exclude_hosts: BTreeSet<String>,
}

fn extra_u64(extra: &BTreeMap<String, Value>, key: &str, default: u64) -> u64 {
    extra.get(key).and_then(|v| {
        v.as_u64().or_else(|| v.as_f64().filter(|f| f.is_finite() && *f >= 0.0).map(|f| f as u64))
    }).unwrap_or(default)
}

fn extra_f64(extra: &BTreeMap<String, Value>, key: &str, default: f64) -> f64 {
    extra.get(key).and_then(Value::as_f64).filter(|f| f.is_finite() && *f >= 0.0).unwrap_or(default)
}

impl NodeGcPolicy {
    pub fn caps(&self, node: &NodeRecord) -> NodeGcCaps {
        let caps = node.extra.get("capabilities");
        let cap = |key: &str, dflt: u64| caps.and_then(|c| c.get(key))
            .and_then(|v| v.as_u64().or_else(|| v.as_f64().filter(|f| f.is_finite() && *f >= 0.0).map(|f| f.round() as u64)))
            .unwrap_or(dflt);
        let target_gb = cap("target_cap_gb", self.gc_target_cap_gb);
        let from_slots = caps.and_then(|c| c.get("gc_cap_from_slots")).and_then(Value::as_bool) != Some(false);
        NodeGcCaps {
            target_gb,
            idle_mb: 0,
            slots: if from_slots && target_gb > 0 && !memory_backed(node) { crate::node_runner::slots_max_in(&self.slots_max, &node.host) } else { 0 },
            cache_gb: cap("cache_cap_gb", self.gc_cache_cap_gb),
            free_mb: 0,
            free_parts: None,
            waited_long: false,
            overflowed: false,
            ram_short_mb: 0,
            hot_in_ram: memory_backed(node),
            ram_slots_short_mb: 0,
            overflow_keep_mb: None,
            docker_reclaim: caps.and_then(|c| c.get(RECLAIM_CAPABILITY)).and_then(Value::as_bool),
        }
    }

    pub fn from_config(cfg: &FabConfig) -> Self {
        // Fab keeps nothing on a visited computer (crate::visit), so there is nothing to clean.
        let mut exclude_hosts: BTreeSet<String> = crate::visit::rows(cfg).0.into_keys().collect();
        let mut first_remote_exec = None;
        if let Some(executors) = cfg.extra.get("executors").and_then(Value::as_object) {
            for (name, spec) in executors {
                if first_remote_exec.is_none() && spec.get("driver").and_then(Value::as_str) == Some("node-runner") {
                    first_remote_exec = Some(name.clone());
                }
                if let Some(arr) = spec.get("exclude_hosts").and_then(Value::as_array) {
                    exclude_hosts.extend(arr.iter().filter_map(Value::as_str).filter(|h| !h.is_empty()).map(str::to_owned));
                }
            }
        }
        let default_executor = cfg.extra.get("default_executor").and_then(Value::as_str)
            .filter(|s| !s.is_empty() && *s != "local").map(str::to_owned).or(first_remote_exec);
        let u = |k, d| extra_u64(&cfg.extra, k, d);
        Self {
            gc_every_s: u("node.gc_every_s", DEFAULT_GC_EVERY_S),
            gc_fill_check_s: u("node.gc_fill_check_s", DEFAULT_GC_FILL_CHECK_S),
            gc_fill_min_interval_s: u("node.gc_fill_min_interval_s", DEFAULT_GC_FILL_MIN_INTERVAL_S),
            gc_fill_pct: u("node.gc_fill_pct", DEFAULT_GC_FILL_PCT),
            gc_keep_days: u("node.gc_keep_days", cfg.gc_keep_days),
            gc_tail_lines: usize::try_from(u("node.gc_tail_lines", DEFAULT_GC_TAIL_LINES as u64)).unwrap_or(DEFAULT_GC_TAIL_LINES),
            gc_store_share_min: extra_f64(&cfg.extra, "node.gc_store_share_min", DEFAULT_GC_STORE_SHARE_MIN),
            gc_timeout_s: u("node.gc_timeout_s", DEFAULT_GC_TIMEOUT_S).max(1),
            lifecycle: cfg.node_lifecycle.clone(),
            gc_docker: cfg.extra.get("node.gc_docker").and_then(Value::as_bool).unwrap_or(DEFAULT_GC_DOCKER),
            gc_docker_grace_s: u("node.gc_docker_grace_s", DEFAULT_GC_DOCKER_GRACE_S),
            gc_docker_keep_default_s: u("node.gc_docker_keep_default_s", DEFAULT_GC_DOCKER_KEEP_DEFAULT_S),
            gc_docker_keep_max_s: u("node.gc_docker_keep_max_s", DEFAULT_GC_DOCKER_KEEP_MAX_S),
            gc_claim_start_grace_s: u("node.gc_claim_start_grace_s", DEFAULT_GC_CLAIM_START_GRACE_S),
            gc_docker_bind_dirs: cfg.extra.get("node.gc_docker_bind_dirs").and_then(Value::as_bool).unwrap_or(DEFAULT_GC_DOCKER_BIND_DIRS),
            gc_docker_bind_roots: words(&cfg.extra, "node.gc_docker_bind_roots").unwrap_or_default(),
            gc_never: words(&cfg.extra, "node.gc_never").filter(|w| !w.is_empty()).unwrap_or_else(|| crate::node_gc_classes::DEFAULT_NEVER.map(str::to_owned).to_vec()),
            gc_docker_reclaim: cfg.extra.get("node.gc_docker_reclaim").and_then(Value::as_bool).unwrap_or(DEFAULT_GC_DOCKER_RECLAIM),
            gc_docker_reclaim_image: cfg.extra.get("node.gc_docker_reclaim_image").and_then(Value::as_str)
                .filter(|s| reclaim_image_ok(s)).unwrap_or(DEFAULT_GC_DOCKER_RECLAIM_IMAGE).to_owned(),
            gc_target_cap_gb: u("node.gc_target_cap_gb", DEFAULT_GC_TARGET_CAP_GB),
            gc_cache_cap_gb: u("node.gc_cache_cap_gb", DEFAULT_GC_CACHE_CAP_GB),
            gc_out_fetched_h: u(GC_OUT_FETCHED_H, DEFAULT_GC_OUT_FETCHED_H),
            gc_out_cold_keep_days: u(crate::cold_outputs::GC_OUT_COLD_KEEP_DAYS, crate::cold_outputs::DEFAULT_GC_OUT_COLD_KEEP_DAYS),
            gc_job_room_no_exit_h: u(GC_JOB_ROOM_NO_EXIT_H, DEFAULT_GC_JOB_ROOM_NO_EXIT_H).min(GC_OUT_MAX),
            gc_job_room_green_h: u(GC_JOB_ROOM_GREEN_H, DEFAULT_GC_JOB_ROOM_GREEN_H).min(GC_OUT_MAX),
            gc_job_room_red_h: u(GC_JOB_ROOM_RED_H, DEFAULT_GC_JOB_ROOM_RED_H).min(GC_OUT_MAX),
            mirror_gc: format!("{} {MIRROR_GC}", u(MIRROR_GC_S, DEFAULT_MIRROR_GC_S).min(MIRROR_GC_MAX)),
            slots_max: crate::node_runner::slots_max_words(cfg),
            gc_waiter_after_s: u("node.gc_waiter_after_s", DEFAULT_GC_WAITER_AFTER_S),
            hot_tmpfs_evict_for_admission: cfg.extra.get("node.hot_tmpfs_evict_for_admission").and_then(Value::as_bool)
                .unwrap_or(DEFAULT_HOT_TMPFS_EVICT_FOR_ADMISSION),
            gc_target_sweep_days: u("node.gc_target_sweep_days", DEFAULT_GC_TARGET_SWEEP_DAYS),
            gc_target_child_age_s: u("node.gc_target_child_age_s", DEFAULT_GC_TARGET_CHILD_AGE_S),
            ssh_timeout_s: cfg.node_lifecycle.ssh_timeout_s.max(1),
            placement_floor_mb: cfg.node_min_free_gb.saturating_add(cfg.disk_policy.expected_disk_gb).saturating_mul(1024),
            default_executor,
            exclude_hosts,
        }
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct GcSums {
    pub freed_bytes: Option<u64>,
    pub store_bytes: Option<u64>,
    pub disk_used_bytes: Option<u64>,
    pub disk_size_bytes: Option<u64>,
}

fn interval_i64(secs: u64) -> i64 {
    i64::try_from(secs).unwrap_or(i64::MAX)
}

fn truncate_chars(text: &str, max_chars: usize) -> String { text.chars().take(max_chars).collect() }

fn last_prefixed(report: &str, prefix: &str) -> Option<String> {
    report.lines().map(str::trim).rfind(|l| l.starts_with(prefix)).map(str::to_owned)
}

fn map_of<const N: usize>(pairs: [(&str, Value); N]) -> Map<String, Value> {
    pairs.into_iter().map(|(k, v)| (k.to_owned(), v)).collect()
}

pub fn gc_report(report: &str, keep: usize) -> (Vec<String>, GcSums) {
    let lines: Vec<&str> = report.lines().map(str::trim).filter(|l| !l.is_empty()).collect();
    let mut sums = GcSums::default();
    for rest in lines.iter().filter_map(|l| l.strip_prefix("gc-sum:")) {
        for (name, val) in rest.split_whitespace().filter_map(|w| w.split_once('=')) {
            if let Ok(parsed) = val.parse::<i64>() {
                if parsed >= 0 {
                    let n = Some(parsed as u64);
                    match name {
                        "freed_bytes" => sums.freed_bytes = n,
                        "store_bytes" => sums.store_bytes = n,
                        "disk_used_bytes" => sums.disk_used_bytes = n,
                        "disk_size_bytes" => sums.disk_size_bytes = n,
                        _ => {}
                    }
                }
            }
        }
    }
    if keep == 0 {
        return (Vec::new(), sums);
    }
    let kept: Vec<String> = lines.into_iter()
        .filter(|l| !l.starts_with("gc-sum:") && GC_KEEP_PREFIXES.iter().any(|&p| l.starts_with(p)))
        .map(str::to_owned).collect();
    let start = kept.len().saturating_sub(keep);
    (kept.into_iter().skip(start).collect(), sums)
}

pub fn gc_classes(report: &str) -> BTreeMap<String, [u64; 2]> {
    let mut found = BTreeMap::new();
    for rest in report.lines().filter_map(|raw| raw.trim().strip_prefix("class ")) {
        let Some((name, after_name)) = rest.split_once(": freed ") else { continue };
        if name.is_empty() || name.chars().any(char::is_whitespace) { continue; }
        let Some((bytes_s, after_bytes)) = after_name.split_once(" bytes in ") else { continue };
        let Some(trees_s) = after_bytes.strip_suffix(" tree(s)") else { continue };
        if let (Ok(bytes), Ok(trees)) = (bytes_s.parse::<u64>(), trees_s.parse::<u64>()) {
            found.insert(name.to_owned(), [bytes, trees]);
        }
    }
    found
}

pub fn gc_target(report: &str) -> Option<String> { last_prefixed(report, "target-cap:") }

pub fn gc_cache(report: &str) -> Option<String> { last_prefixed(report, "cache-cap:") }

pub fn gc_failure(report: &str, code: i32) -> Option<String> {
    if code == 0 { return None; }
    let lines: Vec<&str> = report.lines().map(str::trim).filter(|l| !l.is_empty()).collect();
    for line in lines.iter().rev() {
        if let Some((digits, msg)) = line.strip_prefix("gc: ").and_then(|r| r.split_once(" reap(s) FAILED: ")) {
            if !digits.is_empty() && digits.bytes().all(|b| b.is_ascii_digit()) && !msg.is_empty() {
                return Some(truncate_chars(msg, 300));
            }
        }
    }
    if let Some(&err_line) = lines.iter().rev().find(|l| l.starts_with("gc stderr: ")) {
        return Some(truncate_chars(err_line, 300));
    }
    let ending = lines.last().map(|&l| truncate_chars(l, 240)).unwrap_or_else(|| "(empty)".to_owned());
    Some(format!("no step named its failure; the report ends: {ending}"))
}

pub fn gc_line(reason: &str, code: i32, sums: &GcSums, share_min: f64, failure: Option<&str>) -> String {
    let gib = |v: Option<u64>| v.map_or_else(|| "?".to_owned(), |b| format!("{:.1}G", b as f64 / (1u64 << 30) as f64));
    let fail_part = failure.filter(|f| !f.is_empty()).map_or_else(String::new, |f| format!("{f}; "));
    let store_part = sums.store_bytes.map_or_else(String::new, |b| format!("fab store {} of ", gib(Some(b))));
    let mut line = format!(
        "gc ({reason}): rc {code}: {fail_part}freed {}; {store_part}{} used on its disk ({})",
        gib(sums.freed_bytes), gib(sums.disk_used_bytes), gib(sums.disk_size_bytes),
    );
    if let (Some(store_b), Some(used_b)) = (sums.store_bytes, sums.disk_used_bytes) {
        if used_b > 0 && (store_b as f64) < share_min * (used_b as f64) {
            line.push_str(": GC could not help much, the disk is full of something else");
        }
    }
    line
}

pub fn parse_hot_fill(stdout: &str) -> Option<(u64, u64)> {
    let mut parts = stdout.split_whitespace();
    let (used_s, free_s) = (parts.next()?, parts.next()?);
    if parts.next().is_some() { return None; }
    let (used, free): (u64, u64) = (used_s.parse().ok()?, free_s.parse().ok()?);
    let total = used.checked_add(free).filter(|&t| t > 0)?;
    let pct = used.saturating_mul(100).saturating_add(total - 1).checked_div(total)?;
    Some((pct, free / 1024))
}

struct BusyGuard {
    book: Arc<NodeGcBook>,
    key: (String, String),
}

impl Drop for BusyGuard {
    fn drop(&mut self) {
        if let Ok(mut busy) = self.book.busy.lock() { busy.remove(&self.key); }
    }
}

/// Durable `<state_root>/node-gc.json` book and periodic `fabd-node-gc` controller.
pub struct NodeGcBook {
    path: PathBuf,
    file_mode: u32,
    policy: NodeGcPolicy,
    /// node.gc_cache_hold in force, as [`parse_cache_hold`] gives it: fabd's policy, then the live setting of each round.
    cache_hold: Mutex<String>,
    /// Live `(no_exit_h, green_h, red_h)` job room retention hours (config.set over fabd.json policy).
    job_room_ages: Mutex<(u64, u64, u64)>,
    /// Newline-separated live attempt IDs per host according to fabd's store snapshot (passed to REMOTE_GC_SH `$40`).
    live_attempts: Mutex<BTreeMap<String, String>>,
    /// fabd's own placement.* words, under the live ones ([`Self::overflow_keep_mb`]), and how old a node reading may be.
    placement: (BTreeMap<String, Value>, u64),
    /// Held while [`NODE_GC_TAKEN_FILE_NAME`] is read and written again.
    taken: Mutex<()>,
    entries: Mutex<Option<BTreeMap<String, Map<String, Value>>>>,
    busy: Mutex<BTreeSet<(String, String)>>,
    stopped: AtomicBool,
    wake: (Mutex<bool>, Condvar),
}

impl NodeGcBook {
    pub fn new(config: &FabConfig) -> Self {
        let policy = NodeGcPolicy::from_config(config);
        // The scheduler does not spawn the loop when disabled. Explain that once at
        // construction, not once per node or tick. Manual GC has its own entry point.
        if policy.gc_every_s == 0 {
            eprintln!("fabd: periodic node GC is off: node.gc_every_s is 0; no nodes scanned, no report written");
        }
        let job_room_ages = (policy.gc_job_room_no_exit_h, policy.gc_job_room_green_h, policy.gc_job_room_red_h);
        Self {
            path: config.data_dir.join(NODE_GC_FILE_NAME),
            file_mode: config.state_file_mode,
            policy,
            cache_hold: Mutex::new(config.extra.get(GC_CACHE_HOLD).and_then(|v| parse_cache_hold(v).ok()).unwrap_or_default()),
            job_room_ages: Mutex::new(job_room_ages),
            live_attempts: Mutex::new(BTreeMap::new()),
            placement: (config.extra.iter().filter(|(k, _)| k.starts_with("placement.")).map(|(k, v)| (k.clone(), v.clone())).collect(), config.reading_max_age_ms),
            taken: Mutex::new(()),
            entries: Mutex::new(None),
            busy: Mutex::new(BTreeSet::new()),
            stopped: AtomicBool::new(false),
            wake: (Mutex::new(false), Condvar::new()),
        }
    }

    pub fn policy(&self) -> &NodeGcPolicy { &self.policy }

    /// Refresh live-readable GC settings (`node.gc_cache_hold`, `node.gc_job_room_*_h`) from `snap.settings`.
    pub fn sync_live_settings(&self, snap: &StoreSnapshot) {
        if let Some(words) = snap.settings.get(GC_CACHE_HOLD).and_then(|v| parse_cache_hold(v).ok()) {
            if let Ok(mut hold) = self.cache_hold.lock() { *hold = words; }
        }
        let live_h = |k: &str, d: u64| snap.settings.get(k).and_then(Value::as_u64).filter(|n| *n <= GC_OUT_MAX).unwrap_or(d);
        if let Ok(mut ages) = self.job_room_ages.lock() {
            *ages = (
                live_h(GC_JOB_ROOM_NO_EXIT_H, self.policy.gc_job_room_no_exit_h),
                live_h(GC_JOB_ROOM_GREEN_H, self.policy.gc_job_room_green_h),
                live_h(GC_JOB_ROOM_RED_H, self.policy.gc_job_room_red_h),
            );
        }
    }

    /// Refresh live settings and fabd's live attempts list for `host` from `snap`.
    pub fn sync_live_host(&self, snap: &StoreSnapshot, host: &str) {
        self.sync_live_settings(snap);
        let atts: String = snap.attempts.values()
            .filter(|a| a.host == host && a.state.is_live())
            .map(|a| format!("{}\n", a.attempt_id))
            .collect();
        if let Ok(mut map) = self.live_attempts.lock() {
            map.insert(host.to_owned(), atts);
        }
    }
    /// [`NodeGcCaps::overflow_keep_mb`] of `node` now.
    pub fn overflow_keep_mb(&self, snap: &StoreSnapshot, node: &NodeRecord, now_ms_val: u64) -> Option<u64> {
        crate::engine::overflow_lent_keep_mb(&self.placement.0, self.placement.1, snap, node, now_ms_val)
    }
    pub fn is_stopped(&self) -> bool { self.stopped.load(Ordering::SeqCst) }

    pub fn stop(&self) {
        self.stopped.store(true, Ordering::SeqCst);
        if let Ok(mut woke) = self.wake.0.lock() {
            *woke = true;
            self.wake.1.notify_all();
        }
    }

    fn ensure_loaded<'a>(
        &self,
        slot: &'a mut Option<BTreeMap<String, Map<String, Value>>>,
    ) -> &'a mut BTreeMap<String, Map<String, Value>> {
        if slot.is_none() {
            let mut loaded = BTreeMap::new();
            if let Ok(bytes) = read_regular(&self.path) {
                if let Ok(Value::Object(root)) = serde_json::from_slice::<Value>(&bytes) {
                    for (key, val) in root {
                        if let Value::Object(mut entry) = val {
                            if let Some(began) = entry.remove("gc_running_at").filter(|v| !v.is_null()) {
                                entry.insert("gc_cut_at".to_owned(), began);
                            }
                            loaded.insert(key, entry);
                        }
                    }
                }
            }
            *slot = Some(loaded);
        }
        slot.as_mut().expect("node-gc entries initialized")
    }

    /// Return the stored GC entry for `(executor_id, host)`, or an empty map if absent.
    pub fn state_for(&self, executor_id: &str, host: &str) -> Map<String, Value> {
        let Ok(mut guard) = self.entries.lock() else { return Map::new() };
        self.ensure_loaded(&mut guard).get(&format!("{executor_id}/{host}")).cloned().unwrap_or_default()
    }

    /// Project a node's GC facts for `capacity.read` (`Value::Null` for `local` or when absent).
    pub fn project_for_node(&self, executor_id: &str, host: &str) -> Value {
        if executor_id == "local" { return Value::Null; }
        let Ok(mut guard) = self.entries.lock() else { return Value::Null };
        let map = self.ensure_loaded(&mut guard);
        let found = map.get(&format!("{executor_id}/{host}"))
            .or_else(|| {
                self.policy.default_executor.as_deref()
                    .filter(|d| *d != "local" && *d != executor_id)
                    .and_then(|d| map.get(&format!("{d}/{host}")))
            })
            .or_else(|| {
                let suffix = format!("/{host}");
                let mut matches = map.iter().filter(|(k, _)| !k.starts_with("local/") && k.ends_with(&suffix));
                let first = matches.next();
                matches.next().is_none().then(|| first.map(|(_, v)| v)).flatten()
            });
        let Some(entry) = found.filter(|m| !m.is_empty()) else { return Value::Null };
        Value::Object(GC_FACTS.iter().map(|&f| (f.to_owned(), entry.get(f).cloned().unwrap_or(Value::Null))).collect())
    }

    /// Fold `found` into `<executor_id>/<host>` and atomically persist `<state_root>/node-gc.json`.
    // writes: fleet's own
    pub fn note(
        &self,
        executor_id: &str,
        host: &str,
        found: Map<String, Value>,
        said: Option<&str>,
    ) -> Result<(), FabError> {
        let mut guard = self.entries.lock().map_err(|_| FabError::internal("node-gc lock poisoned"))?;
        let map = self.ensure_loaded(&mut guard);
        let entry = map.entry(format!("{executor_id}/{host}")).or_default();
        entry.extend(found);
        if let Some(msg) = said {
            entry.insert("said".to_owned(), json!(msg));
        }
        if let Some(parent) = self.path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        let encoded = serde_json::to_vec(map)?;
        replace_atomic(&self.path, &encoded, ReplaceOptions { mode: self.file_mode })
            .map_err(|e| FabError::internal(format!("node-gc write: {e}")))?;
        Ok(())
    }

    /// Keep what a pass on `host` took (its `gc-took:` lines, REMOTE_GC_SH) in [`NODE_GC_TAKEN_FILE_NAME`].
    // writes: fleet's own
    fn note_taken(&self, host: &str, moment_s: i64, reason: &str, report: &str) -> Result<(), FabError> {
        let fresh: Vec<Value> = report.lines().filter_map(|l| l.trim_start().strip_prefix("gc-took: ")).filter_map(|l| {
            let mut words = l.splitn(5, '\t');
            // A cut pass's lines come with the next pass, by the node's own clock.
            let at = words.next()?.parse::<i64>().ok()?.min(moment_s.saturating_add(TAKEN_KEEP_S));
            let (step, bytes, name, why) = (words.next()?, words.next()?.parse::<u64>().ok()?, words.next()?, words.next()?);
            Some(json!({"at": at, "host": host, "step": step, "bytes": bytes, "name": name, "why": why, "pass": reason}))
        }).collect();
        if fresh.is_empty() { return Ok(()); }
        let _held = self.taken.lock().map_err(|_| FabError::internal("node-gc taken lock poisoned"))?;
        let mut rows: Vec<Value> = self.read_taken().into_iter().filter(|r| r["at"].as_i64().is_some_and(|at| at >= moment_s - TAKEN_KEEP_S)).collect();
        rows.extend(fresh);
        let mut over = rows.iter().filter(|r| r["host"] == host).count().saturating_sub(TAKEN_MAX_ROWS);
        rows.retain(|r| { let goes = over > 0 && r["host"] == host; if goes { over -= 1; } !goes });
        let text: String = rows.iter().map(|r| format!("{r}\n")).collect();
        let path = self.path.with_file_name(NODE_GC_TAKEN_FILE_NAME);
        if let Some(parent) = path.parent() { std::fs::create_dir_all(parent)?; }
        replace_atomic(&path, text.as_bytes(), ReplaceOptions { mode: self.file_mode }).map_err(|e| FabError::internal(format!("node-gc taken write: {e}")))
    }

    /// The record of what every pass took, a JSON row each.
    pub fn taken_path(&self) -> std::path::PathBuf { self.path.with_file_name(NODE_GC_TAKEN_FILE_NAME) }

    fn read_taken(&self) -> Vec<Value> {
        let bytes = read_regular(&self.taken_path()).unwrap_or_default();
        String::from_utf8_lossy(&bytes).lines().filter_map(|l| serde_json::from_str(l).ok()).collect()
    }

    /// What the passes on `host` took in the last seven days, a line each, oldest first.
    pub fn taken_lines(&self, host: &str, now_s: i64) -> Vec<String> {
        self.read_taken().iter().filter(|r| r["host"] == host && r["at"].as_i64().is_some_and(|at| at >= now_s - TAKEN_KEEP_S)).map(|r| {
            let word = |k: &str| r[k].as_str().unwrap_or("?").to_owned();
            let at = r["at"].as_i64().and_then(|s| UtcTimestamp::from_unix_parts(s, 0)).map_or_else(|| "?".to_owned(), UtcTimestamp::format_utc_seconds);
            format!("{at} {}: {} ({:.1} MiB): {}; pass: {}", word("step"), word("name"), r["bytes"].as_u64().unwrap_or(0) as f64 / 1_048_576.0, word("why"), word("pass"))
        }).collect()
    }

    #[allow(clippy::too_many_arguments)]
    pub fn record_gc_pass(
        &self,
        executor_id: &str,
        host: &str,
        moment_s: i64,
        reason: &str,
        report: &str,
        exit_code: i32,
        hot_fill_pct: Option<u64>,
    ) -> Result<(), FabError> {
        if let Err(e) = self.note_taken(host, moment_s, reason, report) { eprintln!("fabd: what node gc took on {host} is not recorded: {}", e.message); }
        let (tail, sums) = gc_report(report, self.policy.gc_tail_lines);
        let failure = gc_failure(report, exit_code);
        let line = gc_line(reason, exit_code, &sums, self.policy.gc_store_share_min, failure.as_deref());
        let mut found = map_of([
            ("reachable", json!(true)),
            ("error", Value::Null),
            ("last_gc_at", json!(moment_s)),
            ("last_gc_rc", json!(exit_code)),
            ("last_gc_reason", json!(reason)),
            ("last_gc_tail", json!(tail)),
            ("last_gc_classes", json!(gc_classes(report))),
            ("last_gc_target", json!(gc_target(report))),
            ("last_gc_cache", json!(gc_cache(report))),
            ("last_gc_failure", json!(failure)),
            ("last_gc_line", json!(line)),
            ("freed_bytes", json!(sums.freed_bytes)),
            ("store_bytes", json!(sums.store_bytes)),
            ("disk_used_bytes", json!(sums.disk_used_bytes)),
            ("disk_size_bytes", json!(sums.disk_size_bytes)),
            ("gc_cut_at", Value::Null),
            ("gc_running_at", Value::Null),
            ("gc_skip_at", Value::Null),
            ("gc_skip_why", Value::Null),
        ]);
        if let Some(pct) = hot_fill_pct {
            found.insert("hot_fill_pct".to_owned(), json!(pct));
            found.insert("hot_fill_at".to_owned(), json!(moment_s));
        }
        self.note(executor_id, host, found, Some(&line))
    }

    fn read_hot_fill(&self, runner: &NodeRunner, host: &str) -> Result<(u64, u64), String> {
        let opts = SshCallOpts { timeout: Some(Duration::from_secs(self.policy.ssh_timeout_s)), ..SshCallOpts::default() };
        let out = runner.ssh(host, HOT_FILL_SH, &[], opts).map_err(|e| e.message)?;
        let missing = || format!("{host} gave no hot fill reading (rc {})", out.rc);
        if out.rc != 0 { return Err(missing()); }
        parse_hot_fill(&out.stdout).ok_or_else(missing)
    }

    /// What a pass on `host` would take now, a line each: the same script with its dry switch ($32), so it walks the steps a
    /// real pass walks. Nothing is taken there and nothing recorded here.
    pub fn dry_lines(&self, runner: &NodeRunner, host: &str, days: u64, caps: NodeGcCaps) -> Result<Vec<String>, String> {
        let (report, rc) = self.exec_remote_gc(runner, host, days, caps, true)??;
        let (mut out, mut n) = (Vec::new(), 0u64);
        for line in report.lines().map(str::trim) {
            if let Some(row) = line.strip_prefix("would-take: ") {
                let mut cols = row.splitn(4, '\t');
                if let (Some(step), Some(bytes), Some(name), Some(why)) = (cols.next(), cols.next(), cols.next(), cols.next()) {
                    out.push(format!("would {} {name} ({bytes} bytes): {why}", if step == "moved" { "move" } else { "take" }));
                    n += 1;
                }
            } else if line.starts_with("class docker: would remove ") || line.starts_with("dry: ") || line.starts_with("gc: ") && line.contains("FAILED") || line.contains("UNKNOWN") || line.starts_with("gc stderr: ") {
                out.push(line.to_owned());
            }
        }
        if rc != 0 && n == 0 { return Err(format!("the dry pass ended with exit {rc}: {}", out.join("; "))); }
        out.push(format!("{n} thing(s) to take"));
        Ok(out)
    }

    fn exec_remote_gc(&self, runner: &NodeRunner, host: &str, days: u64, caps: NodeGcCaps, dry: bool) -> Result<Result<(String, i32), String>, String> {
        let pol = &self.policy;
        let (days_s, fill_s) = (days.to_string(), pol.gc_fill_pct.to_string());
        let (cap_s, idle_s, sweep_s) = (caps.target_gb.to_string(), GC_IDLE_S.to_string(), pol.gc_target_sweep_days.to_string());
        // A waiter asks for exact free space, not a tighter rounded fill percentage.
        let (child_s, cache_s, floor_s) = (pol.gc_target_child_age_s.to_string(), caps.cache_gb.to_string(), pol.placement_floor_mb.to_string());
        let (waiter_s, ram_s, claim_grace_s) = (caps.free_mb.to_string(), if caps.ram_slots_short_mb > 0 { format!("r{}", caps.ram_slots_short_mb) } else { caps.ram_short_mb.to_string() }, pol.gc_claim_start_grace_s.to_string());
        let (slot_idle_s, slots_s) = (GC_SLOT_IDLE_S.to_string(), caps.slots.to_string());
        let fetched_s = pol.gc_out_fetched_h.to_string();
        let reclaim_s = if caps.docker_reclaim.unwrap_or(pol.gc_docker_reclaim) { "1" } else { "0" };
        let docker_s = if pol.gc_docker { "1" } else { "0" };
        let bind_s = if pol.gc_docker_bind_dirs { "1" } else { "0" };
        let (bind_roots, never) = (pol.gc_docker_bind_roots.join("\n"), pol.gc_never.join("\n"));
        let (grace_s, keep_s, keep_max_s) = (pol.gc_docker_grace_s.to_string(), pol.gc_docker_keep_default_s.to_string(), pol.gc_docker_keep_max_s.to_string());
        let hold = self.cache_hold.lock().map(|h| h.clone()).unwrap_or_default();
        let (no_exit_h, green_h, red_h) = self.job_room_ages.lock().map(|a| *a).unwrap_or((pol.gc_job_room_no_exit_h, pol.gc_job_room_green_h, pol.gc_job_room_red_h));
        let room_ages_s = format!("{no_exit_h} {green_h} {red_h}");
        let fabd_live_s = self.live_attempts.lock().ok().and_then(|m| m.get(host).cloned()).unwrap_or_default();
        let keep_free_s = caps.overflow_keep_mb.map(|mb| mb.to_string()).unwrap_or_default();
        let opts = SshCallOpts { timeout: Some(Duration::from_secs(self.policy.gc_timeout_s)), own: true, ..SshCallOpts::default() };
        let cold = self.path.parent().map_or_else(|| ColdMirrors::off(host), |dir| ColdMirrors::read(dir, host));
        let (cpct, cpm, cgb, cn) = (cold.pct.to_string(), cold.keep_free_permille.to_string(), cold.max_move_gb.to_string(), cold.max_moves.to_string());
        let out = runner.ssh(host, REMOTE_GC_SH, &[&days_s, &fill_s, reclaim_s, &pol.gc_docker_reclaim_image, &cap_s, &idle_s, &sweep_s, &child_s, &cache_s, &floor_s, &waiter_s, docker_s, &grace_s, &keep_s, &keep_max_s,
            &cpct, &cold.cold, &cold.subdir, &cold.node, &cpm, &cgb, &cn, &cold.doc, &ram_s, &claim_grace_s, &slot_idle_s, &slots_s, "1", &fetched_s, &hold, &keep_free_s, if dry { "1" } else { "0" }, if caps.waited_long { WAITER_SLOT_IDLE_S } else { "" }, &pol.mirror_gc, &bind_roots, &never, bind_s, if caps.hot_in_ram { "1" } else { "0" }, &room_ages_s, &fabd_live_s], opts).map_err(|e| e.message)?;
        if out.rc == 75 && out.stdout.starts_with("gc: busy: ") {
            return Ok(Err(out.stdout.lines().next().unwrap_or("gc: busy: busy").to_owned()));
        }
        let mut report = out.stdout;
        if out.rc != 0 && !out.stderr.trim().is_empty() {
            let err_lines: Vec<&str> = out.stderr.trim().lines().map(str::trim).filter(|l| !l.is_empty()).collect();
            let skip = err_lines.len().saturating_sub(3);
            for line in err_lines.into_iter().skip(skip) {
                report.push_str("gc stderr: ");
                report.push_str(&truncate_chars(line, 300));
                report.push('\n');
            }
        }
        Ok(Ok((report, out.rc)))
    }

    #[allow(clippy::too_many_arguments)]
    fn execute_and_record(
        &self,
        runner: &NodeRunner,
        executor_id: &str,
        host: &str,
        moment_s: i64,
        days: u64,
        caps: NodeGcCaps,
        reason: &str,
        honor_stop: bool,
    ) -> Result<(String, i32), FabError> {
        let mut starting = map_of([("gc_running_at", json!(moment_s))]);
        if caps.free_mb > 0 || caps.ram_short_mb > 0 { starting.insert("gc_waiter_at".to_owned(), json!(moment_s)); starting.insert("gc_waited_long".to_owned(), json!(caps.waited_long)); }
        let again = self.state_for(executor_id, host).get("gc_cut_at").and_then(Value::as_i64).is_some();
        let _ = self.note(executor_id, host, starting, None);
        let cut = |why: &str| {
            let line = format!("gc ({reason}): cut{why}");
            let found = map_of([("gc_cut_at", json!(moment_s)), ("gc_running_at", Value::Null), ("last_gc_line", json!(line))]);
            let _ = self.note(executor_id, host, found, Some(&line));
            Err(FabError::internal(line))
        };
        match self.exec_remote_gc(runner, host, days, caps, false) {
            Ok(Ok((_, 255))) | Err(_) if honor_stop && self.is_stopped() => cut(" by fabd's restart"),
            // A connection that ended with no line of the pass names no step: once it is a cut, due at the next turn;
            // the pass after it says whether the node fails.
            Ok(Ok((report, 255))) if !again && report.lines().all(|l| l.starts_with("gc stderr: ")) => cut(": the connection ended with no report"),
            Ok(Ok((report, rc))) => {
                let post_fill = self.read_hot_fill(runner, host).ok().map(|(pct, _)| pct);
                let _ = self.record_gc_pass(executor_id, host, moment_s, reason, &report, rc, post_fill);
                Ok((report, rc))
            }
            Ok(Err(busy_msg)) => {
                let skip = map_of([
                    ("gc_running_at", Value::Null),
                    ("gc_skip_at", json!(moment_s)),
                    ("gc_skip_why", json!("busy: a pass already runs there")),
                ]);
                let _ = self.note(executor_id, host, skip, None);
                Err(FabError::new(crate::ErrorCode::Conflict, busy_msg))
            }
            Err(err) => {
                let fail = map_of([
                    ("reachable", json!(false)),
                    ("error", json!(truncate_chars(&err, 200))),
                    ("gc_running_at", Value::Null),
                    ("gc_skip_at", json!(moment_s)),
                    ("gc_skip_why", json!("unreachable")),
                ]);
                let _ = self.note(executor_id, host, fail, Some("skipped: unreachable"));
                Err(FabError::internal(err))
            }
        }
    }

    /// Execute a manual `fab gc HOST` pass over SSH and persist its outcome into `node-gc.json`. `caps` are the node's
    /// ([`NodeGcPolicy::caps`]).
    pub fn run_manual_gc(
        &self,
        runner: &NodeRunner,
        executor_id: &str,
        host: &str,
        days: u64,
        caps: NodeGcCaps,
    ) -> Result<(String, i32), FabError> {
        let moment_s = i64::try_from(now_ms() / 1000).unwrap_or(0);
        self.execute_and_record(runner, executor_id, host, moment_s, days, caps, "manual", false)
    }

    /// Whether fabd holds `node` asleep: `asleep` names it, or the last turn before a restart (which empties that set)
    /// skipped it as asleep and no probe has found it up since.
    pub fn is_asleep(&self, executor_id: &str, node: &NodeRecord, asleep: &BTreeSet<String>) -> bool {
        if asleep.contains(&node.host) { return true; }
        let state = self.state_for(executor_id, &node.host);
        state.get("gc_skip_why").and_then(Value::as_str) == Some(SKIP_ASLEEP)
            && node.extra.get("sampled_at").and_then(Value::as_i64) <= state.get("gc_skip_at").and_then(Value::as_i64)
    }

    /// Take idle warm slots kept in memory (ci.target_ram) for a job that waits for `host`'s memory alone: a pass of nothing else
    /// (REMOTE_GC_SH `$24`), so the periodic one keeps its hour.
    fn free_ram_slots(&self, runner: &NodeRunner, executor_id: &str, host: &str, caps: NodeGcCaps, moment_s: i64) {
        let mut found = map_of([("ram_slots_at", json!(moment_s))]);
        let mut said = None;
        if let Ok(Ok((report, rc))) = self.exec_remote_gc(runner, host, self.policy.gc_keep_days, caps, false) {
            let line = format!("a waiting job is {} MB short of free RAM: {}", caps.ram_slots_short_mb, report.lines().rfind(|l| l.starts_with("class target_ram:")).unwrap_or("no idle warm slot in memory"));
            found.insert("ram_slots_line".to_owned(), json!(if rc == 0 { line.clone() } else { format!("{line} (rc {rc})") }));
            said = Some(line);
        }
        let _ = self.note(executor_id, host, found, said.as_deref());
    }

    pub fn run_node_turn(&self, runner: &NodeRunner, executor_id: &str, host: &str, caps: NodeGcCaps, moment_s: i64, skip: Option<&str>) -> bool {
        let pol = &self.policy;
        if pol.gc_every_s == 0 { return false; }
        let state = self.state_for(executor_id, host);
        // Said once as the sleep begins, and dropped with it: the word is never left on a node that is up.
        let said_asleep = state.get("gc_skip_why").and_then(Value::as_str) == Some(SKIP_ASLEEP);
        if skip == Some(SKIP_ASLEEP) {
            if !said_asleep {
                let found = map_of([("gc_skip_at", json!(moment_s)), ("gc_skip_why", json!(SKIP_ASLEEP))]);
                let _ = self.note(executor_id, host, found, Some("skipped: asleep"));
            }
            return false;
        }
        if said_asleep {
            let _ = self.note(executor_id, host, map_of([("gc_skip_at", Value::Null), ("gc_skip_why", Value::Null)]), None);
        }
        if skip.is_none() && caps.ram_slots_short_mb > 0 && moment_s.saturating_sub(state.get("ram_slots_at").and_then(Value::as_i64).unwrap_or(0)) >= interval_i64(RAM_SLOTS_WAITER_S) {
            self.free_ram_slots(runner, executor_id, host, caps, moment_s);
        }
        let caps = NodeGcCaps { ram_slots_short_mb: 0, ..caps };
        let last = state.get("last_gc_at").and_then(Value::as_i64);
        let mut reason = match last {
            Some(ts) if moment_s.saturating_sub(ts) < interval_i64(pol.gc_every_s) => None,
            _ => Some(format!("every {}s", pol.gc_every_s)),
        };
        let hot_fill_at = state.get("hot_fill_at").and_then(Value::as_i64).unwrap_or(0);
        if reason.is_none()
            && pol.gc_fill_check_s > 0
            && pol.gc_fill_pct > 0
            && moment_s.saturating_sub(hot_fill_at) >= interval_i64(pol.gc_fill_check_s)
        {
            match self.read_hot_fill(runner, host) {
                Err(exc) => {
                    if self.is_stopped() {
                        let _ = self.note(executor_id, host, Map::new(), Some("cut by stop"));
                    } else {
                        let fail = map_of([("reachable", json!(false)), ("error", json!(truncate_chars(&exc, 200)))]);
                        let _ = self.note(executor_id, host, fail, Some("skipped: unreachable"));
                    }
                    return false;
                }
                Ok((pct, free_mb)) => {
                    let back = state.get("reachable").and_then(Value::as_bool) == Some(false);
                    let ok_map = map_of([
                        ("reachable", json!(true)),
                        ("error", Value::Null),
                        ("hot_fill_pct", json!(pct)),
                        ("hot_fill_at", json!(moment_s)),
                    ]);
                    let said = back.then(|| format!("answers again: hot fill {pct}%"));
                    let _ = self.note(executor_id, host, ok_map, said.as_deref());
                    // Recheck the refusal against this reading. An empty waiter pass (e.g. all slots leased)
                    // falls back to the ordinary pressure interval, not a full store scan at every fill check.
                    let elapsed = moment_s.saturating_sub(last.unwrap_or(0));
                    let pressure_due = elapsed >= interval_i64(pol.gc_fill_min_interval_s);
                    // One that found nothing before the job had waited long is no word on the pass that may take more.
                    let same = !caps.waited_long || state.get("gc_waited_long").and_then(Value::as_bool) == Some(true);
                    let empty = same && state.get("gc_waiter_at").and_then(Value::as_i64) == last
                        && state.get("freed_bytes").and_then(Value::as_u64).unwrap_or(0) == 0;
                    let gap = caps.free_mb.saturating_sub(free_mb);
                    let waiter_due = gap > 0 && caps.short_max_mb().is_none_or(|m| gap <= m)
                        && elapsed >= interval_i64(pol.gc_fill_check_s) && (!empty || pressure_due);
                    let ram_due = caps.ram_short_mb > 0 && elapsed >= interval_i64(pol.gc_fill_check_s) && (!empty || pressure_due);
                    if pressure_due && pct >= pol.gc_fill_pct {
                        reason = Some(format!("fill {pct}% >= {}%", pol.gc_fill_pct));
                    } else if pressure_due && free_mb < pol.placement_floor_mb {
                        reason = Some(format!("free {free_mb} MB under the placement floor {} MB", pol.placement_floor_mb));
                    } else if waiter_due {
                        let parts = caps.free_parts.map(|p| {
                            let land = if p.land_mb > 0 { format!(" + {} held for land work", p.land_mb) } else { String::new() };
                            format!(" (its own {} + {} still owed to {} running jobs + {} kept free{land})", p.own_mb, p.claimed_mb, p.claimants, p.keep_mb)
                        }).unwrap_or_default();
                        let who = if caps.overflowed { "job sent to the overflow volume" } else { "waiting job" };
                        reason = Some(format!("a {who} is {gap} MB short of free disk: {free_mb} MB free, {} needed{parts}", caps.free_mb));
                    } else if ram_due {
                        reason = Some(format!("a waiting job is {} MB short of free RAM beside a memory-backed hot store", caps.ram_short_mb));
                    }
                }
            }
        }
        if reason.is_none() {
            if let Some(cut) = state.get("gc_cut_at").and_then(Value::as_i64) {
                if last.is_none_or(|l| l < cut) {
                    reason = Some("the last pass was cut".to_owned());
                }
            }
        }
        let Some(reason) = reason else { return false };
        if let Some(why) = skip {
            let found = map_of([("gc_skip_at", json!(moment_s)), ("gc_skip_why", json!(why))]);
            let first_word = reason.split_whitespace().next().unwrap_or("gc");
            let _ = self.note(executor_id, host, found, Some(&format!("skipped: {why} ({first_word} due)")));
            return false;
        }
        let _ = self.execute_and_record(runner, executor_id, host, moment_s, pol.gc_keep_days, caps, &reason, true);
        true
    }

    pub(crate) fn node_excluded(policy: &NodeGcPolicy, node: &NodeRecord) -> bool {
        let exec = node.executor.as_deref().or(policy.default_executor.as_deref()).unwrap_or("nodes");
        node.host == "local"
            || exec == "local"
            || node.extra.get("excluded").and_then(Value::as_bool).unwrap_or(false)
            || policy.exclude_hosts.contains(&node.host)
    }

    pub(crate) fn node_held(snap: &StoreSnapshot, node: &NodeRecord, now_ms_val: u64) -> bool {
        snap.node_holds.get(&node.host).is_some_and(|h| h.expires_ms.is_none_or(|e| e > now_ms_val))
            || snap.bookings.holding(&node.host, now_ms_val).any(NodeBooking::is_whole)
            || snap.bookings.holding(&node.host, now_ms_val).filter_map(NodeBooking::booked_cores).reduce(|a, b| a + b)
                .is_some_and(|c| c >= u64::from(node.total_cores))
    }

    /// Every node this loop may clean, as (executor, host, why it is skipped, caps).
    pub fn collect_candidates(&self, snap: &StoreSnapshot, asleep: &BTreeSet<String>, now_ms_val: u64) -> Vec<(String, String, Option<&'static str>, NodeGcCaps)> {
        if self.policy.gc_every_s == 0 { return Vec::new(); }
        // A config.set lands in the store's settings; what fabd started with stands until one does.
        self.sync_live_settings(snap);
        let mut out = Vec::new();
        for node in snap.nodes.values() {
            if Self::node_excluded(&self.policy, node) {
                continue;
            }
            self.sync_live_host(snap, &node.host);
            let exec = node.executor.as_deref().or(self.policy.default_executor.as_deref()).unwrap_or("nodes");
            let held = Self::node_held(snap, node, now_ms_val);
            let skip = if self.is_asleep(exec, node, asleep) { Some(SKIP_ASLEEP) } else { held.then_some(SKIP_HELD) };
            let mut caps = self.policy.caps(node);
            if caps.slots > 0 {
                caps.idle_mb = crate::probe::SlotNow::of(node).and_then(|s| s.idle).map_or(0, |i| i.values().sum::<u64>() >> 20);
            }
            (caps.free_mb, caps.free_parts, caps.waited_long) = self.waiting_need_mb(snap, &node.host, caps.short_max_mb(), now_ms_val);
            if memory_backed(node) && caps.free_mb == 0 {
                caps.free_mb = self.overflowed_need_mb(snap, &node.host, now_ms_val);
                caps.overflowed = caps.free_mb > 0;
            }
            if memory_backed(node) && self.policy.hot_tmpfs_evict_for_admission {
                caps.ram_short_mb = self.waiting_ram_short_mb(snap, &node.host, caps.target_gb, self.policy.gc_waiter_after_s, now_ms_val);
            } else if let Some(idle) = node.extra.get(crate::probe::RAM_SLOTS_IDLE_KEY).and_then(Value::as_u64).filter(|_| self.policy.hot_tmpfs_evict_for_admission) {
                let short = self.waiting_ram_short_mb(snap, &node.host, caps.target_gb, self.policy.gc_waiter_after_s.min(RAM_SLOTS_WAITER_S), now_ms_val);
                caps.ram_slots_short_mb = if short <= idle >> 20 { short } else { 0 };
            }
            caps.overflow_keep_mb = self.overflow_keep_mb(snap, node, now_ms_val);
            out.push((exec.to_owned(), node.host.clone(), skip, caps));
        }
        out
    }

    /// The most MiB free a job waiting `node.gc_waiter_after_s` on `host`'s disk needs there (its last refusal's
    /// `placement_disk`), what that is made of, and whether it has waited [`GC_WAITER_PATIENCE_S`]; or 0. Jobs that have
    /// come first, so a newcomer with a larger need never sends an older one back to waiting. A job short of more than `most` MiB
    /// ([`NodeGcCaps::short_max_mb`]) is left to the queue: a pass would empty the node's warm slots and most likely still not let it in.
    fn waiting_need_mb(&self, snap: &StoreSnapshot, host: &str, most: Option<u64>, now_ms_val: u64) -> (u64, Option<FreeParts>, bool) {
        let after_ms = self.policy.gc_waiter_after_s.saturating_mul(1000);
        let long_ms = GC_WAITER_PATIENCE_S * 1000;
        if after_ms == 0 { return (0, None, false); }
        snap.jobs.values().filter(|j| j.state == JobState::Accepted)
            .map(|j| (now_ms_val.saturating_sub(if j.queued_ms > 0 { j.queued_ms } else { j.created_ms }), j))
            .filter(|(waited, _)| *waited >= after_ms)
            .filter_map(|(waited, j)| Some((waited >= long_ms, j.extra.get("placement_disk")?.as_array()?.iter().find(|r| r["host"].as_str() == Some(host))?)))
            .filter_map(|(long, r)| Some((long, r["required_bytes"].as_u64()?, r["free_bytes"].as_u64()?, r)))
            .filter(|(_, need, free, _)| need > free && most.is_none_or(|m| need - free <= m << 20))
            .max_by_key(|(long, need, _, _)| (*long, *need))
            .map_or((0, None, false), |(long, need, _, r)| (need.div_ceil(1 << 20), FreeParts::of(r, need), long))
    }

    /// The most MiB free that a job now running on `host`'s overflow volume would have needed on the hot store, when it was short of
    /// at most [`OVERFLOWED_SHORT_MAX`] there; or 0. One short of more is where it belongs: on the drive.
    fn overflowed_need_mb(&self, snap: &StoreSnapshot, host: &str, now_ms_val: u64) -> u64 {
        if self.policy.gc_waiter_after_s == 0 { return 0; }
        let recent = |j: &JobRecord| j.state.is_live() || j.finished_ms.is_some_and(|f| now_ms_val.saturating_sub(f) <= GC_IDLE_S * 1000);
        snap.jobs.values().filter(|j| j.assigned_host.as_deref() == Some(host) && recent(j))
            .filter_map(|j| {
                let r = j.extra.get(crate::engine::SCRATCH_VOLUME_KEY)?.get("refused")?;
                let b = |k: &str| r[k].as_u64();
                let need = [b("need_bytes")?, b("claimed_bytes")?, b("reserve_bytes")?, b("keep_bytes")?].into_iter().fold(0, u64::saturating_add);
                (need > b("free_bytes")? && need - b("free_bytes")? <= OVERFLOWED_SHORT_MAX).then(|| need.div_ceil(1 << 20))
            }).max().unwrap_or(0)
    }

    /// The most MiB of free RAM a job waiting `after_s` on `host`'s memory alone is short there (its last
    /// refusal's `placement_memory`, engine.rs QueueBlocker::memory_refusal), or 0; read only where warm slots are kept in
    /// memory, whose bytes are that RAM. As for disk, a job short of more than half of what the warm slots may hold is left to the queue.
    fn waiting_ram_short_mb(&self, snap: &StoreSnapshot, host: &str, target_gb: u64, after_s: u64, now_ms_val: u64) -> u64 {
        let after_ms = after_s.saturating_mul(1000);
        if after_ms == 0 { return 0; }
        snap.jobs.values()
            .filter(|j| j.state == JobState::Accepted && now_ms_val.saturating_sub(if j.queued_ms > 0 { j.queued_ms } else { j.created_ms }) >= after_ms)
            .filter_map(|j| j.extra.get(crate::engine::PLACEMENT_MEMORY_KEY)?.as_array()?.iter().find(|r| r["host"].as_str() == Some(host)))
            .filter_map(|r| Some(r["required_bytes"].as_u64()?.saturating_sub(r["free_bytes"].as_u64()?)))
            .filter(|short| *short > 0 && (target_gb == 0 || *short <= target_gb.saturating_mul(crate::BYTES_PER_GIB) / 2))
            .map(|short| short.div_ceil(1 << 20)).max().unwrap_or(0)
    }

    fn wait_delay(&self, delay_s: u64) -> bool {
        let Ok(mut woke) = self.wake.0.lock() else { return false };
        if self.is_stopped() { return false; }
        *woke = false;
        let _ = self.wake.1.wait_timeout_while(woke, Duration::from_secs(delay_s.max(1)), |w| !*w && !self.is_stopped());
        !self.is_stopped()
    }

    /// Spawn the background `fabd-node-gc` loop thread, fabd's one gc duty off the request path: with `nodes`, each node's
    /// turn; and the state root's own `retention` round when it is due. `power` knows the nodes fabd powered off. Stops
    /// promptly when `stop()` is called or the `Arc` drops.
    pub fn spawn_loop(
        this: &Arc<Self>,
        store: Arc<Mutex<Box<dyn FabStore>>>,
        runner: Arc<NodeRunner>,
        power: Option<Weak<NodePower>>,
        nodes: bool,
        retention: Arc<crate::retention::Retention>,
    ) -> std::io::Result<std::thread::JoinHandle<()>> {
        let weak: Weak<Self> = Arc::downgrade(this);
        std::thread::Builder::new().name("fabd-node-gc".to_owned()).spawn(move || loop {
            let Some(book) = weak.upgrade() else { return };
            if book.is_stopped() { return; }
            let now = now_ms();
            let moment_s = i64::try_from(now / 1000).unwrap_or(0);
            // Before the store lock: the power round holds its own lock while it takes the store's.
            let asleep = power.as_ref().and_then(Weak::upgrade).map(|p| p.asleep_nodes()).unwrap_or_default();
            let candidates = if !nodes || !runner.is_remote_enabled() { Vec::new() } else {
                store.lock().map_or_else(|_| Vec::new(), |g| book.collect_candidates(g.snapshot(), &asleep, now))
            };
            for (executor_id, host, skip, caps) in candidates {
                if book.is_stopped() { return; }
                let key = (executor_id.clone(), host.clone());
                if !book.busy.lock().is_ok_and(|mut b| b.insert(key.clone())) { continue; }
                let (book_w, runner_w, store_w, asleep_w, fallback_key) = (Arc::clone(&book), Arc::clone(&runner), Arc::clone(&store), asleep.clone(), key.clone());
                let spawned = std::thread::Builder::new().name(format!("fabd-node-gc-{host}")).spawn(move || {
                    let _guard = BusyGuard { book: Arc::clone(&book_w), key };
                    let ran = book_w.run_node_turn(&runner_w, &executor_id, &host, caps, moment_s, skip);
                    if ran && skip.is_none() && !book_w.is_stopped() {
                        let offload = crate::cold_outputs::offload_node_outputs(&runner_w, &store_w, &host, &book_w.policy, &asleep_w, 1024 * 1024 * 1024);
                        let cold_reap = store_w.lock().ok().and_then(|g| g.snapshot().nodes.get(&host).cloned())
                            .map(|node| crate::cold_outputs::reap_node_cold_outputs(&runner_w, &node, &book_w.policy));
                        let mut errs = offload.errors;
                        if let Some(ref cr) = cold_reap {
                            errs.extend(cr.errors.iter().cloned());
                        }
                        if !errs.is_empty() {
                            let msg = truncate_chars(&errs.join("; "), 200);
                            eprintln!("fabd: node gc cold outputs on {host}: {msg}");
                            let _ = book_w.note(&executor_id, &host, map_of([("cold_error", json!(msg))]), Some(&format!("cold outputs error: {msg}")));
                        } else if offload.retired > 0 || cold_reap.as_ref().is_some_and(|c| c.reaped > 0) {
                            let reaped = cold_reap.as_ref().map_or(0, |c| c.reaped);
                            let _ = book_w.note(&executor_id, &host, map_of([("cold_error", Value::Null)]), Some(&format!("cold outputs: retired {}, reaped {reaped}, {} wait", offload.retired, offload.waiting)));
                        }
                    }
                });
                if spawned.is_err() {
                    if let Ok(mut b) = book.busy.lock() { b.remove(&fallback_key); }
                }
            }
            retention.turn(&|| book.is_stopped());
            let mut delay_s = if !nodes { u64::MAX } else if book.policy.gc_fill_check_s > 0 {
                book.policy.gc_every_s.min(book.policy.gc_fill_check_s).min(RAM_SLOTS_WAITER_S)
            } else {
                book.policy.gc_every_s
            };
            delay_s = delay_s.min(retention.due_in_s(now_ms()));
            if !book.wait_delay(delay_s) { return; }
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::node_runner::NodeRunnerConfig;

    #[test]
    fn huge_u64_gc_intervals_saturate_instead_of_wrapping_negative() {
        assert_eq!(interval_i64(0), 0);
        assert_eq!(interval_i64(3600), 3600);
        assert_eq!(interval_i64(i64::MAX as u64), i64::MAX);
        assert_eq!(interval_i64(i64::MAX as u64 + 1), i64::MAX);
        assert_eq!(interval_i64(u64::MAX), i64::MAX);

        let dir = std::env::temp_dir().join(format!("g5-node-gc-wrap-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let mut cfg = FabConfig { data_dir: dir.clone(), ..FabConfig::default() };
        cfg.extra.insert("node.gc_every_s".to_owned(), json!(u64::MAX));
        cfg.extra.insert("node.gc_fill_check_s".to_owned(), json!(u64::MAX));
        cfg.extra.insert("node.gc_fill_min_interval_s".to_owned(), json!(u64::MAX));

        let book = NodeGcBook::new(&cfg);
        let seed = map_of([
            ("last_gc_at", json!(1_700_000_000i64)),
            ("hot_fill_at", json!(1_700_000_000i64)),
        ]);
        book.note("nodes", "box1", seed, None).unwrap();

        let runner = NodeRunner::new(NodeRunnerConfig::from_fab_config(&cfg));
        book.run_node_turn(&runner, "nodes", "box1", NodeGcCaps::default(), 1_700_000_010, Some(SKIP_HELD));
        let state = book.state_for("nodes", "box1");
        assert!(
            state.get("gc_skip_why").is_none() && state.get("error").is_none(),
            "u64::MAX intervals must saturate to i64::MAX, not wrap negative and trigger GC or hot-fill: {state:?}"
        );

        let _ = std::fs::remove_dir_all(&dir);
    }
}
