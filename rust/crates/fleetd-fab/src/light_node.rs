//!   job_cores_max      the most cores one job is granted there (DEFAULT_JOB_CORES_MAX); every job's scope there holds
//!   CPUQuota at its grant, so none bursts over the owner's idle threads;
//!   job_memory_gb_max  the most memory one job may hold there: every job runs under it as MemoryMax, a job whose
//!   known need passes it is refused, and a job whose need is unknown is charged it to start
//!   (DEFAULT_JOB_MEMORY_GB_MAX);
//!   memory_floor_gb    MemAvailable kept for the interactive user: nothing starts that would leave less once it holds
//!   its charge (its own known need, else job_memory_gb_max: see charge), and running work stops when
//!   the node reads under it (DEFAULT_MEMORY_FLOOR_GB);
//!   ac_only            nothing starts, and running work stops, while the node runs on battery (DEFAULT_AC_ONLY);
//!   kinds              the job kinds it takes (DEFAULT_KINDS).
//!
//! Its threads are its interactive user's reserve (crate::reserves Kind::Interactive, a game hold's case with a standing
//! owner): it lends their idle part, at most the interactive record's lend_share, to the work its profile admits, and the
//! yield round stops that work when the owner's load rises, its free memory falls under the floor or it leaves AC. Work
//! there is a borrower by the node's terms: it is stopped and requeued with no attempt charged. A gate, land work, a p0 or
//! quiet ask, an unsandboxed ask and a Rust job on a node whose probe found no Rust toolchain never start there. An
//! unread or stale memory or AC reading refuses and takes back, never admits.
//!
//! Fit tier: a small job (its ask at most `placement.fit_tier.small_cores_max`, its known memory need at most
//! `placement.fit_tier.small_memory_gb_max`, its learned wall on the light node at most
//! `placement.fit_tier.small_wall_s_max` and within its own wall) goes to a light node that can start it while
//! bigger work waits in the queue, so the big nodes stay free for it. With no bigger work waiting it runs where it
//! finishes soonest, as any job.

use crate::store::NodeRecord;
use serde_json::Value;
use std::collections::BTreeMap;

/// The catalog key of a node's profile, under its `capabilities`.
pub const PROFILE_KEY: &str = "light";
/// What the node probe last read of its mains power: true on AC, false on battery; absent, unread.
pub const POWER_AC_KEY: &str = "power_ac";
/// When the node probe last read its MemAvailable (ms): the memory floor holds only on a fresh read.
pub const MEMORY_READ_KEY: &str = "memory_read_ms";

/// A light node's shipped profile, for a field its catalog leaves out: a light check (a test, a lint) on a laptop.
pub const DEFAULT_JOB_CORES_MAX: u32 = 4;
pub const DEFAULT_JOB_MEMORY_GB_MAX: f64 = 1.0;
pub const DEFAULT_MEMORY_FLOOR_GB: f64 = 3.0;
pub const DEFAULT_AC_ONLY: bool = true;
pub const DEFAULT_KINDS: &[&str] = &["TEST"];

/// The fit tier's settings, read live.
pub const FIT_TIER_KEY: &str = "placement.fit_tier.enabled";
pub const SMALL_CORES_KEY: &str = "placement.fit_tier.small_cores_max";
pub const SMALL_MEMORY_KEY: &str = "placement.fit_tier.small_memory_gb_max";
pub const SMALL_WALL_KEY: &str = "placement.fit_tier.small_wall_s_max";
pub const DEFAULT_SMALL_CORES: u32 = 4;
pub const DEFAULT_SMALL_MEMORY_GB: f64 = 2.0;
pub const DEFAULT_SMALL_WALL_S: u64 = 900;

pub const CLASS_PREFERS_KEY: &str = "placement.node_class_prefers";
pub const CLASS_RUNS_MIN_KEY: &str = "placement.node_class_runs_min";
pub const CLASS_MEMORY_KEY: &str = "placement.node_class_memory_guard";
pub const CLASS_WIDTH_EDGES_KEY: &str = "placement.node_class_width_edges";
/// Doubling widths (under 8, 8-15, 16-31, 32-63, 64 and over): within one, a run's wall scales to another node's cores
/// by the parallelism it measured (JobEngine::wall_ratio); across them the hardware differs in more than core count.
pub const DEFAULT_CLASS_WIDTH_EDGES: &[u32] = &[8, 16, 32, 64];
/// A class's own runs before its measured duration ranks the nodes of that class: the runs a kind needs on that class
/// (placement.finish_runs_min names the runs of a kind anywhere), never under 2.
pub const DEFAULT_CLASS_RUNS_MIN: u64 = 2;

const GIB: f64 = crate::BYTES_PER_GIB as f64;

/// A light node's profile (its catalog's `capabilities.light`).
#[derive(Debug, Clone, PartialEq)]
pub struct Profile { pub job_cores_max: u32, pub job_memory_max_bytes: u64, pub memory_floor_bytes: u64, pub ac_only: bool, pub kinds: Vec<String> }

fn gb(v: Option<&Value>, default: f64) -> u64 {
    (v.and_then(Value::as_f64).filter(|f| f.is_finite() && *f > 0.0).unwrap_or(default) * GIB) as u64
}

/// The node's profile, or None for a node its catalog does not mark light. A field the table leaves out, or names with
/// a value it cannot take, keeps the shipped default: the catalog said the node is light, so it is never read as a build box.
pub fn profile(node: &NodeRecord) -> Option<Profile> {
    let raw = node.extra.get("capabilities").and_then(|c| c.get(PROFILE_KEY)).or_else(|| node.extra.get(PROFILE_KEY))?;
    let table = match raw {
        Value::Bool(false) | Value::Null => return None,
        Value::Number(n) if n.as_f64() == Some(0.0) => return None,
        Value::Object(o) => Some(o),
        _ => None,
    };
    let field = |k: &str| table.and_then(|t| t.get(k));
    Some(Profile {
        job_cores_max: field("job_cores_max").and_then(Value::as_u64).filter(|n| *n >= 1).and_then(|n| u32::try_from(n).ok()).unwrap_or(DEFAULT_JOB_CORES_MAX),
        job_memory_max_bytes: gb(field("job_memory_gb_max"), DEFAULT_JOB_MEMORY_GB_MAX),
        memory_floor_bytes: gb(field("memory_floor_gb"), DEFAULT_MEMORY_FLOOR_GB),
        ac_only: field("ac_only").and_then(Value::as_bool).unwrap_or(DEFAULT_AC_ONLY),
        kinds: field("kinds").and_then(Value::as_array).map(|a| a.iter().filter_map(Value::as_str).map(str::to_owned).collect::<Vec<_>>())
            .filter(|k| !k.is_empty()).unwrap_or_else(|| DEFAULT_KINDS.iter().map(|k| (*k).to_owned()).collect()),
    })
}

/// What a job asks of a light node.
#[derive(Debug, Clone, Copy, Default)]
pub struct Ask<'a> {
    /// The job's kind (TEST, BUILD, LAND, ...); None reads as TEST, the shipped kind.
    pub kind: Option<&'a str>,
    /// The most cores it asks: a job asking more than job_cores_max is no light work, whatever least fab would start it on.
    pub cores: u32,
    /// Its known memory need (bytes; 0 unknown).
    pub mem_need: u64,
    /// A gate, land work, a p0 or a quiet ask: work that must not be stopped for the owner.
    pub held_whole: bool,
    /// It builds Rust (compiler_use rust).
    pub rust: bool,
    /// It runs outside fab's sandbox (an unsandboxed ask, or the site runs none).
    pub unsandboxed: bool,
}

/// A byte figure in the profile's own words (one decimal place), as a refusal or a placement note names it.
pub fn gb_words(b: u64) -> String { format!("{:.1} GB", b as f64 / GIB) }

/// Whether the node's power and memory readings are fresh enough to judge: `now` less the read is within `max_age_ms`.
fn memory_read(node: &NodeRecord, now: u64, max_age_ms: u64) -> Option<u64> {
    let at = node.extra.get(MEMORY_READ_KEY).and_then(Value::as_u64)?;
    (now.saturating_sub(at) <= max_age_ms && node.memory_available_bytes > 0).then_some(node.memory_available_bytes)
}

/// Why the owner takes every lent thread back now, or None: the node on battery (an ac_only profile) or its power
/// unread, its free memory under the floor, or that memory unread or older than `max_age_ms`.
pub fn owner_wakes(p: &Profile, node: &NodeRecord, now: u64, max_age_ms: u64) -> Option<String> {
    let host = &node.host;
    if p.ac_only {
        match node.extra.get(POWER_AC_KEY).and_then(Value::as_bool) {
            Some(true) => {}
            Some(false) => return Some(format!("light_node: {host} runs on battery (capabilities.light ac_only)")),
            None => return Some(format!("light_node: {host}'s power is unread, and capabilities.light ac_only needs it on AC")),
        }
    }
    match memory_read(node, now, max_age_ms) {
        None => Some(format!("light_node: {host}'s free memory is unread or older than placement.reading_max_age_ms {max_age_ms} ms: its capabilities.light memory_floor_gb {} cannot be judged", gb_words(p.memory_floor_bytes))),
        Some(free) if free < p.memory_floor_bytes => Some(format!("light_node: {host} has {} free, under its capabilities.light memory_floor_gb {} kept for its interactive user", gb_words(free), gb_words(p.memory_floor_bytes))),
        Some(_) => None,
    }
}

/// The memory a job is charged to start on a light node: its own known need (its ask or learned need), else, unknown,
/// the profile's job_memory_gb_max. Starting is generous because stopping is cheap: the job still runs under the cap as
/// MemoryMax, and the yield round takes it back when the node reads under memory_floor_gb (owner_wakes). Admission and
/// the placed claim (engine record_placed_claims) charge the same.
pub fn charge(p: &Profile, mem_need: u64) -> u64 {
    if mem_need > 0 { mem_need } else { p.job_memory_max_bytes }
}

/// A job's known memory need, as a light node reads it: 0, unknown, when only job.kinds memory_gb set it. That
/// default keeps room on a build node for work nothing measured; here job_memory_gb_max already stands for the unknown,
/// and the job runs under it.
pub fn known_need(mem_need: u64, family: Option<&str>) -> u64 {
    if family == Some(crate::compiler_use::MEMORY_UNSEEN) { 0 } else { mem_need }
}

/// Why a light node refuses this ask, or None. `rust_toolchain`: the node's probe found a Rust toolchain.
pub fn refusal(p: &Profile, node: &NodeRecord, ask: &Ask<'_>, rust_toolchain: bool, now: u64, max_age_ms: u64) -> Option<String> {
    let host = &node.host;
    let kind = ask.kind.unwrap_or("TEST");
    if !p.kinds.iter().any(|k| k == kind) {
        return Some(format!("light_node: {host} takes only {} jobs (capabilities.light kinds), not {kind}", p.kinds.join(", ")));
    }
    if ask.held_whole {
        return Some(format!("light_node: {host} lends its owner's idle threads only to work it may stop and requeue; a gate, land work and a p0 or quiet ask run on a build node"));
    }
    if ask.cores > p.job_cores_max {
        return Some(format!("light_node: {host} grants at most {} cores a job (capabilities.light job_cores_max), under this job's ask {}", p.job_cores_max, ask.cores));
    }
    if ask.mem_need > p.job_memory_max_bytes {
        return Some(format!("light_node: {host} holds a job to {} (capabilities.light job_memory_gb_max), under this job's known need {}", gb_words(p.job_memory_max_bytes), gb_words(ask.mem_need)));
    }
    if ask.unsandboxed {
        return Some(format!("light_node: {host} runs jobs only inside fab's sandbox: they run as its owner's login"));
    }
    if ask.rust && !rust_toolchain {
        return Some(format!("light_node: {host}'s probe found no Rust toolchain, and this job builds Rust"));
    }
    if let Some(why) = owner_wakes(p, node, now, max_age_ms) { return Some(why); }
    let free = node.memory_available_bytes;
    let charged = charge(p, ask.mem_need);
    let what = if ask.mem_need > 0 { "known need" } else { "start charge, its need unknown (capabilities.light job_memory_gb_max)" };
    (free < p.memory_floor_bytes.saturating_add(charged)).then(|| format!(
        "light_node: {host} has {} free, under this job's {what} {} + its capabilities.light memory_floor_gb {} kept for its interactive user",
        gb_words(free), gb_words(charged), gb_words(p.memory_floor_bytes)))
}

/// The fit tier's settings (`placement.fit_tier.*`).
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct FitTier { pub enabled: bool, pub small_cores_max: u32, pub small_memory_bytes_max: u64, pub small_wall_s_max: u64 }

impl FitTier {
    pub fn read(settings: &BTreeMap<String, Value>, extra: &BTreeMap<String, Value>) -> Self {
        let get = |k: &str| settings.get(k).or_else(|| extra.get(k)).filter(|v| validate(k, v).is_some_and(|r| r.is_ok()));
        FitTier {
            enabled: get(FIT_TIER_KEY).and_then(Value::as_bool).unwrap_or(true),
            small_cores_max: get(SMALL_CORES_KEY).and_then(Value::as_u64).and_then(|n| u32::try_from(n).ok()).unwrap_or(DEFAULT_SMALL_CORES),
            small_memory_bytes_max: (get(SMALL_MEMORY_KEY).and_then(Value::as_f64).unwrap_or(DEFAULT_SMALL_MEMORY_GB) * GIB) as u64,
            small_wall_s_max: get(SMALL_WALL_KEY).and_then(Value::as_u64).unwrap_or(DEFAULT_SMALL_WALL_S),
        }
    }

    /// Whether a job of this core ask and known memory need is small.
    pub fn small(&self, cores: u32, mem_need: u64) -> bool {
        self.enabled && cores <= self.small_cores_max && mem_need <= self.small_memory_bytes_max
    }

    /// The one fit-tier rule: among `light` candidates (host, expected finish in s), the soonest one that finishes a small
    /// job within `placement.fit_tier.small_wall_s_max` and the job's own `wall_s`, while `bigger_waiting` jobs wait.
    /// None: the job ranks by finish as any job.
    pub fn choose<'a>(&self, small: bool, bigger_waiting: usize, wall_s: Option<u64>, light: &[(&'a str, Option<f64>)]) -> Option<(&'a str, f64)> {
        if !small || bigger_waiting == 0 { return None; }
        let bound = wall_s.filter(|&w| w > 0).map_or(self.small_wall_s_max, |w| w.min(self.small_wall_s_max)) as f64;
        light.iter().filter_map(|&(h, f)| f.filter(|s| *s <= bound).map(|s| (h, s))).min_by(|a, b| a.1.total_cmp(&b.1))
    }
}

/// Judge a fit-tier setting: None when `key` is none, else whether `v` is a value it takes.
pub fn validate(key: &str, v: &Value) -> Option<Result<(), String>> {
    let ok = |good: bool, what: &str| if good { Ok(()) } else { Err(format!("policy.{key} must be {what}")) };
    match key {
        FIT_TIER_KEY | CLASS_PREFERS_KEY | CLASS_MEMORY_KEY => Some(ok(v.is_boolean(), "true or false")),
        SMALL_CORES_KEY | SMALL_WALL_KEY => Some(ok(v.is_u64(), "a nonnegative whole number")),
        SMALL_MEMORY_KEY => Some(ok(v.as_f64().is_some_and(|f| f.is_finite() && f >= 0.0), "a nonnegative number of GB")),
        CLASS_RUNS_MIN_KEY => Some(ok(v.as_u64().is_some_and(|n| n >= DEFAULT_CLASS_RUNS_MIN), "a whole number of runs (2 or more)")),
        CLASS_WIDTH_EDGES_KEY => Some(ok(width_edges(v).is_some(), "a list of core counts, each 1 or more, in ascending order ([] for one width)")),
        _ => None,
    }
}

/// placement.node_class_width_edges as a list of edges: None for a value it cannot take (not a list, an edge under 1, or
/// edges out of ascending order).
pub fn width_edges(v: &Value) -> Option<Vec<u32>> {
    let edges = v.as_array()?.iter().map(|e| e.as_u64().filter(|n| *n >= 1).and_then(|n| u32::try_from(n).ok())).collect::<Option<Vec<u32>>>()?;
    edges.windows(2).all(|w| w[0] < w[1]).then_some(edges)
}

/// A node's class as the catalog says it: its declared core speed, its width, whether it is light, and its disk class.
/// Two nodes share a class when all four agree, so a kind's measured runs pool across the nodes of the class they ran in.
#[derive(Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct NodeClass {
    pub speed_milli: u32,
    /// The width the node's usable cores fall in: the largest width edge at or under them (0 under the first edge).
    pub width_from: u32,
    /// The next edge over them, the width's end (None: the widest width, or no edges).
    pub width_to: Option<u32>,
    pub light: bool,
    pub disk_class: String,
}

impl NodeClass {
    /// The class a node's catalog row names: its declared core speed (1000 when it declares none), the width its usable
    /// cores (its total less its declared reserve_threads, at least 1) fall in by `edges`
    /// (placement.node_class_width_edges), its light profile (none: a build node), and its `[node.disk]` class name (""
    /// when its row names none). The width reads the catalog's cores only, never what is free now, so a node's class holds.
    pub fn of(node: &NodeRecord, edges: &[u32]) -> Self {
        let usable = node.total_cores.saturating_sub(node.reserve().threads.unwrap_or(0)).max(1);
        Self {
            speed_milli: node.catalog_speed_milli.filter(|&c| c > 0).unwrap_or(1000),
            width_from: edges.iter().copied().take_while(|&e| e <= usable).last().unwrap_or(0),
            width_to: edges.iter().copied().find(|&e| e > usable),
            light: profile(node).is_some(),
            disk_class: node.extra.get("disk").and_then(|d| d.get("class")).and_then(Value::as_str)
                .unwrap_or("").to_owned(),
        }
    }

    /// The class's name for a placement note: its speed, its width, whether it is light, and its disk class.
    pub fn words(&self) -> String {
        let mut w = format!("speed {}", f64::from(self.speed_milli) / 1000.0);
        match (self.width_from, self.width_to) {
            (0, Some(to)) => w.push_str(&format!(", under {to} cores")),
            (from, Some(to)) => w.push_str(&format!(", {from}-{} cores", to - 1)),
            (from, None) if from > 0 => w.push_str(&format!(", {from}+ cores")),
            _ => {}
        }
        if self.light { w.push_str(", light"); }
        if !self.disk_class.is_empty() { w.push_str(&format!(" disk {}", self.disk_class)); }
        w
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn node(caps: Value, free_gb: f64, ac: Option<bool>, read_ms: u64) -> NodeRecord {
        let mut n: NodeRecord = serde_json::from_value(json!({
            "host": "node-a", "total_cores": 24, "status": "online", "pinned_project": null, "maintenance_reason": null,
            "down_reason": null, "labels": {}, "last_seen_ms": 0, "disk_total_bytes": 0, "disk_used_bytes": 0, "gc_runs": 0,
            "capabilities": caps,
        })).unwrap();
        n.memory_available_bytes = (free_gb * GIB) as u64;
        if let Some(a) = ac { n.extra.insert(POWER_AC_KEY.into(), json!(a)); }
        n.extra.insert(MEMORY_READ_KEY.into(), json!(read_ms));
        n
    }

    #[test]
    fn a_profile_is_the_catalogs_with_named_defaults() {
        let p = profile(&node(json!({ "light": true }), 8.0, Some(true), 0)).unwrap();
        assert_eq!((p.job_cores_max, p.ac_only, p.kinds.clone()), (DEFAULT_JOB_CORES_MAX, DEFAULT_AC_ONLY, vec!["TEST".to_owned()]));
        let p = profile(&node(json!({ "light": { "job_cores_max": 2, "memory_floor_gb": 4, "kinds": ["TEST", "BUILD"] } }), 8.0, None, 0)).unwrap();
        assert_eq!((p.job_cores_max, p.memory_floor_bytes, p.kinds.len()), (2, 4 * crate::BYTES_PER_GIB, 2));
        assert!(profile(&node(json!({ "light": false }), 8.0, None, 0)).is_none());
        assert!(profile(&node(json!({ "spill_lpc": 1 }), 8.0, None, 0)).is_none(), "a build box has no profile");
    }

    #[test]
    fn a_light_node_refuses_what_its_owner_needs_and_fails_closed() {
        let ask = Ask { kind: Some("TEST"), cores: 1, ..Ask::default() };
        let p = profile(&node(json!({ "light": true }), 8.0, Some(true), 1_000)).unwrap();
        let at = |free: f64, ac: Option<bool>, read: u64| node(json!({ "light": true }), free, ac, read);
        assert_eq!(refusal(&p, &at(8.0, Some(true), 1_000), &ask, false, 2_000, 60_000), None);
        assert!(refusal(&p, &at(2.0, Some(true), 1_000), &ask, false, 2_000, 60_000).unwrap().contains("under its capabilities.light memory_floor_gb"));
        assert!(refusal(&p, &at(3.5, Some(true), 1_000), &ask, false, 2_000, 60_000).unwrap().contains("job_memory_gb_max"), "the floor holds beside the job's own cap");
        assert!(refusal(&p, &at(8.0, Some(false), 1_000), &ask, false, 2_000, 60_000).unwrap().contains("battery"));
        assert!(refusal(&p, &at(8.0, None, 1_000), &ask, false, 2_000, 60_000).unwrap().contains("unread"));
        assert!(refusal(&p, &at(8.0, Some(true), 1_000), &ask, false, 100_000, 60_000).unwrap().contains("older than"), "a stale read refuses");
        let n = at(8.0, Some(true), 1_000);
        assert!(refusal(&p, &n, &Ask { cores: 16, ..ask }, false, 2_000, 60_000).unwrap().contains("job_cores_max"));
        assert!(refusal(&p, &n, &Ask { kind: Some("BUILD"), ..ask }, false, 2_000, 60_000).unwrap().contains("kinds"));
        assert!(refusal(&p, &n, &Ask { held_whole: true, ..ask }, false, 2_000, 60_000).is_some());
        assert!(refusal(&p, &n, &Ask { unsandboxed: true, ..ask }, false, 2_000, 60_000).is_some());
        assert!(refusal(&p, &n, &Ask { rust: true, ..ask }, false, 2_000, 60_000).unwrap().contains("Rust"));
        assert_eq!(refusal(&p, &n, &Ask { rust: true, ..ask }, true, 2_000, 60_000), None);
        assert!(refusal(&p, &n, &Ask { mem_need: 2 * crate::BYTES_PER_GIB, ..ask }, false, 2_000, 60_000).is_some());
    }

    #[test]
    fn a_light_node_charges_a_known_need_and_the_cap_only_for_an_unknown_one() {
        let caps = json!({ "light": { "job_memory_gb_max": 4, "memory_floor_gb": 3 } });
        let at = |free: f64| node(caps.clone(), free, Some(true), 1_000);
        let p = profile(&at(5.5)).unwrap();
        let known = Ask { kind: Some("TEST"), cores: 2, mem_need: 2 * crate::BYTES_PER_GIB, ..Ask::default() };
        assert_eq!(refusal(&p, &at(5.5), &known, false, 2_000, 60_000), None, "2 GB need + 3 GB floor fits 5.5 GB free");
        let unknown = Ask { mem_need: 0, ..known };
        assert!(refusal(&p, &at(5.5), &unknown, false, 2_000, 60_000).unwrap().contains("job_memory_gb_max"), "need unknown: the cap");
        assert!(refusal(&p, &at(2.9), &known, false, 2_000, 60_000).unwrap().contains("memory_floor_gb"), "under the floor");
        assert!(refusal(&p, &at(4.5), &known, false, 2_000, 60_000).unwrap().contains("known need"), "need + floor over free");
        assert_eq!((charge(&p, 0), charge(&p, crate::BYTES_PER_GIB)), (4 * crate::BYTES_PER_GIB, crate::BYTES_PER_GIB));
    }

    #[test]
    fn the_fit_tier_prefers_a_light_node_only_while_bigger_work_waits() {
        let t = FitTier::read(&BTreeMap::new(), &BTreeMap::new());
        assert!(t.small(1, 0) && !t.small(16, 0) && !t.small(1, 8 * crate::BYTES_PER_GIB));
        let light = [("node-l", Some(40.0)), ("node-m", Some(30.0)), ("node-n", None)];
        assert_eq!(t.choose(true, 1, Some(600), &light), Some(("node-m", 30.0)));
        assert_eq!(t.choose(true, 0, Some(600), &light), None, "an idle queue ranks by finish");
        assert_eq!(t.choose(false, 3, Some(600), &light), None);
        assert_eq!(t.choose(true, 1, Some(20), &light), None, "no light node finishes it within its wall");
        let mut off = BTreeMap::new();
        off.insert(FIT_TIER_KEY.to_owned(), json!(false));
        assert!(!FitTier::read(&off, &BTreeMap::new()).small(1, 0));
        assert!(validate(SMALL_CORES_KEY, &json!(-1)).unwrap().is_err() && validate("placement.other", &json!(1)).is_none());
    }

    #[test]
    fn a_class_reads_the_width_of_its_usable_cores() {
        let at = |cores: u32, reserve: Option<u32>| {
            let mut n = node(json!({}), 8.0, None, 0);
            n.total_cores = cores;
            if let Some(r) = reserve { n.extra.insert("reserve_threads".into(), json!(r)); }
            n
        };
        let edges = DEFAULT_CLASS_WIDTH_EDGES;
        let class = |cores, reserve| NodeClass::of(&at(cores, reserve), edges);
        assert_eq!(class(48, None), class(40, None), "one width: 32-63");
        assert_ne!(class(8, None), class(48, None), "a few-core node and a many-core one of one speed differ");
        assert_ne!(class(48, None), class(48, Some(20)), "a declared reserve takes its cores out of the width");
        assert_eq!(class(4, None).words(), "speed 1, under 8 cores");
        assert_eq!(class(12, None).words(), "speed 1, 8-15 cores");
        assert_eq!(class(96, None).words(), "speed 1, 64+ cores");
        assert_eq!(NodeClass::of(&at(8, None), &[]), NodeClass::of(&at(48, None), &[]), "no edges: one width, as before");
        assert_eq!(NodeClass::of(&at(8, None), &[]).words(), "speed 1");
        assert_eq!(width_edges(&json!([8, 16])), Some(vec![8, 16]));
        assert_eq!(width_edges(&json!([])), Some(vec![]));
        for bad in [json!([16, 8]), json!([0, 8]), json!([8, 8]), json!(8), json!(["8"])] {
            assert!(validate(CLASS_WIDTH_EDGES_KEY, &bad).unwrap().is_err(), "{bad} refused");
        }
    }
}
