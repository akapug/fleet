//! A reserve is a priority claim of some of a node's cores for its owner's use:
//!
//!   land     no cores of its own (engine/keep_none.rs): only what a landing's train gate takes back of a young pre-gate
//!   (`JobEngine::young_pregate`);
//!   booking  a core booking's cores (`fab book HOST --cores N`, a research hold among them), for its owner;
//!   game     every thread of a node under a game-mode hold (the site's game-mode script sets it with `fab maint`; the game record's reason_prefixes name its tag),
//!   for the player;
//!   interactive every thread of a light node (its catalog's `capabilities.light` profile, crate::light_node: a laptop or small
//!   box its owner uses), for that interactive user: the game's case with a standing owner. It lends only to work
//!   its profile admits, and takes everything back when free memory falls under the profile's floor, the node
//!   leaves AC power, or either goes unread;
//!   threads  the inventory's `reserve.threads` (12 on one hub-class node): a disk-load guard, held only while the node's I/O stall
//!   reads past `placement.admit_io_pressure_max_pct` (or is unread); while it reads calm it is no CPU hold,
//!   for any job, at most `the threads record's lend_share (placement.reserves)` of it (it takes nothing back: the stall gate refuses new
//!   starts while the disk stalls).
//!
//! Land priority: the cores that come free stay with waiting landing work first (`JobEngine::core_hold`), and one speed floor
//! holds land work: the job's own `--min-core-speed`, else `placement.land.min_core_speed`. A land gate (land work that
//! declared its wall, `--wall-min`, as scripts/land's gates, pre-gates and preflights do) holds it estimate or none, hard
//! at p0 (it waits for a node at or above it rather than starting below), soft at any other priority. A soft floor relaxes
//! after `placement.land.floor_patience_s`; other land work always holds a floor of its own, and the fallback only when the job has no finish estimate on any node it may use. With
//! an estimate, the wall decides: land work never starts on a node whose expected finish passes its wall while some node
//! could meet it (`JobEngine::place_among`). `placement.land.floor_patience_s` 0 turns the land floor off. A p0 gate's
//! hard floor is finish-aware (`placement.land.floor_finish_aware`, default on): while no node at the floor can start it,
//! a node under the floor takes it when its learned walls finish it there sooner than the expected wait for a node at the
//! floor (its running jobs' expected ends, else `placement.land.floor_wait_estimate_s` or the gate's own wait so far) plus
//! its run there. Off, or with no estimate, the floor holds hard. p0 work that is no gate (a release build) holds a hard
//! floor of its own only until `placement.land.floor_patience_s` too (`JobEngine::own_floor_terms`).
//!
//! Replaced: the p0 hold (`placement.p0_gate_outranks`), its preempt (`placement.gate_preempt_after_s`, which logged
//! 2,523 "frees 0" lines), the gate floor (`placement.gate_floor.*`), the strict land floor (scripts/land
//! LAND_P0_FLOOR_STRICT) and the game hold's whole-node fence. `placement.reserves_lend` false holds every reserve whole
//! again (a game hold fences its node) and stops no borrower.

use crate::store::NodeHold;
use serde_json::{json, Value};
use std::collections::BTreeMap;
use std::sync::{Arc, LazyLock, Mutex};

/// The kill switch: false holds every reserve whole (no lending, no yield round).
pub const LEND_KEY: &str = "placement.reserves_lend";
/// The land floor: a core speed land work asks when it names none, used only with no finish estimate.
pub const LAND_FLOOR_KEY: &str = "placement.land.min_core_speed";
/// How long a land floor holds before slower nodes may take the job.
pub const LAND_PATIENCE_KEY: &str = "placement.land.floor_patience_s";
/// A p0 land gate's hard floor gives way to a node under it that is expected to finish the gate sooner than the
/// gate's expected wait plus its run on a node at the floor. false holds the floor hard whatever the finish.
pub const LAND_FINISH_AWARE_KEY: &str = "placement.land.floor_finish_aware";
/// The wait a p0 land gate expects for a node at its floor when the queue has no estimate of that node's release (its
/// running jobs have no learned walls, or a pin or a hold keeps it): this many seconds, or as long as the gate has waited
/// already when that is longer.
pub const LAND_FLOOR_WAIT_KEY: &str = "placement.land.floor_wait_estimate_s";
/// The cores kept for waiting landing work serve work at a reserve priority (fab.reserve_priorities, p0: the land
/// queue's train gate, a p0 release build) first: while one waits short on a node, land work below that priority
/// (the queue's pre-gates and preflights) starts on none of them there, and the yield round sends young such work
/// back to the queue until it fits. false: every land job has them alike.
pub const LAND_FIRST_KEY: &str = "placement.land.reserve_first";
/// How many seconds land work below a reserve priority (another project's push check) waits behind work at one.
/// From then on it goes by its place in line (`JobEngine::turn`): before all landings sent after it, behind those
/// sent before; and it keeps the cores that come free on one node as they do, from them too. 0: it stands behind
/// every landing however long it waits.
pub const LAND_WAITED_FIRST_KEY: &str = "placement.land.waited_first_s";
/// LAND_WAITED_FIRST_KEY's default.
pub const DEFAULT_LAND_WAITED_FIRST_S: u64 = 120;
/// How many seconds a waiting job of landing work at priority background stands in line before it is p0 (`JobEngine::raise_waited_background`):
/// the rounds behind main are sent at background so they take spare room, and none may stand long for that. 0: never.
pub const LAND_BACKGROUND_P0_KEY: &str = "placement.land.background_p0_after_s";
/// LAND_BACKGROUND_P0_KEY's default.
pub const DEFAULT_LAND_BACKGROUND_P0_S: u64 = 300;
/// How long the cores that come free on one node stay with a land or p0 job waiting short of its least there
/// (`JobEngine::core_hold`), from its first hold: the node stays the same while it can still run the job, the
/// leasts of several such jobs add up, and new work below them starts on none of those cores unless it is over
/// before the hold can fill. Nothing running is stopped or shrunk for it. Past it the job holds nothing more, and
/// its reason says so. Replayed over 48 h it saves p0 and train jobs 189 to 237 min of waiting for 348 to 936 idle
/// core-min, as much as 1800 does.
pub const LAND_HOLD_MAX_S: u64 = 600;
/// After how long a wait any other job keeps the cores that come free on one node as a land or p0 job does, for at most
/// LAND_HOLD_MAX_S and once: one such job in the whole pool at a time, the first in dispatch order, on the node the running
/// jobs' expected ends free for it first. Without it a job of 10 cores waited 90 min while every freed core went to a small
/// job that came later. It keeps off no more urgent work. A pinned job has its own hold (placement.pin_hold); background work
/// holds none.
/// Replayed over 10 h of jobs, counting as room only the starts the hold turned away: 144 to
/// 211 waiting jobs start earlier, 1,705 to 2,369 min in all, for 137 to 201 idle core-min and 53 to 184 min of delay to the
/// jobs turned away. 600 holds a node 80 % of the time, 1800 saves a third less.
pub const HOLD_AFTER_WAIT_S: u64 = 1200;
pub const DEFAULT_LAND_FLOOR_MILLI: u32 = 500;
pub const DEFAULT_LAND_PATIENCE_S: u64 = 300;
/// LAND_FLOOR_WAIT_KEY's default: the land floor's own patience (300).
pub const DEFAULT_LAND_FLOOR_WAIT_S: u64 = DEFAULT_LAND_PATIENCE_S;
/// A borrower's record on its job: `{host, cores, least, kinds: {kind: cores}}`.
pub const BORROW_KEY: &str = "reserve_borrow";
/// A borrower asked to stop: `{attempt, host, kind, why, asked_ms, sent_ms}`; it keeps its claim until that attempt ends.
pub const YIELD_KEY: &str = "reserve_yield";

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum Kind { Threads, Land, Booking, Game, Interactive }

impl Kind {
    /// In the order a borrower's lent cores are taken from: the guard first, the owner most likely to wake last.
    pub const ALL: [Kind; 5] = [Kind::Threads, Kind::Land, Kind::Booking, Kind::Game, Kind::Interactive];

    pub fn word(self) -> &'static str {
        match self { Kind::Threads => "threads", Kind::Land => "land", Kind::Booking => "booking", Kind::Game => "game", Kind::Interactive => "interactive" }
    }

    pub fn from_word(w: &str) -> Option<Kind> { Self::ALL.into_iter().find(|k| k.word() == w) }

    /// The disk guard lends to every job while the disk is calm and takes nothing back (the I/O stall gate refuses new
    /// starts while it stalls), so only the other kinds stop a borrower.
    pub fn may_stop(self) -> bool { self != Kind::Threads }

    /// An owner of every thread of its node (a game hold's player, a light node's interactive user): its loan covers a
    /// borrower's whole grant, it stops a borrower whole rather than shrinking it, and it takes back whatever its owner's
    /// use needs, whatever a borrower's age.
    pub fn whole_node(self) -> bool { matches!(self, Kind::Game | Kind::Interactive) }
}

/// The one reserve table (`placement.reserves`): one record per owner, read live (a `config.set` replaces it whole; a kind
/// it leaves out keeps its shipped record). A record names its owner and how it lends:
///
///   {"owner": "land"|"booking"|"game"|"interactive"|"threads", "lend_share": 0..1, "yield_s": n,
///    "preempt_age_cap_s": n | null}, and on the game record "max_jobs": n (0: no limit) and "mem_share": 0..1; on the land
///    record "stop_after_s": n and "loan_max_s": n
pub const TABLE_KEY: &str = "placement.reserves";

/// One record of the table.
#[derive(Debug, Clone, PartialEq)]
pub struct Record {
    pub owner: Kind, pub lend_share: Option<f64>, pub yield_s: Option<u64>,
    /// None: the field is absent (placement.preempt_max_age_s); Some(None): no cap.
    pub age_cap_s: Option<Option<u64>>,
    /// The game record's hold reason prefixes (`is_game_hold`).
    pub reason_prefixes: Option<Vec<String>>,
    /// The game record's `lend_to_gates` (`Policy::game_borrower`).
    pub lend_to_gates: Option<bool>,
    /// `Policy::stop_after_s` and `Policy::loan_max_s`.
    pub stop_after_s: Option<u64>, pub loan_max_s: Option<u64>,
    /// The game record's bounds on fab's jobs beside a game (`Policy::game_over`).
    pub max_jobs: Option<u32>, pub mem_share: Option<f64>,
}

/// The shipped table: a land gate has a young pre-gate's cores back within 60 s (the retired
/// placement.gate_preempt_after_s); a booking and a game half of theirs (the game-mode script's own split gives fab one CCD,
/// GAME_FAB_CPUS) and take it back whatever a borrower's age, a game within 10 s; the
/// disk guard lends all while the disk is calm. The game lends to land gates too (`lend_to_gates`): the game-mode script
/// confines the player to its own CCD, so a gate on the lent one never contends with the game, and nothing stops it. A
/// light node lends half its threads, as a game, and takes them back within 10 s whatever a borrower's age.
pub fn shipped_table() -> Value {
    json!([
        { "owner": "threads", "lend_share": 1.0 },
        { "owner": "land", "lend_share": 1.0, "yield_s": 60, "stop_after_s": 15, "loan_max_s": 180 },
        { "owner": "booking", "lend_share": 0.5, "yield_s": 30, "preempt_age_cap_s": null },
        { "owner": "game", "lend_share": 0.5, "yield_s": 10, "preempt_age_cap_s": null, "lend_to_gates": true, "max_jobs": 5, "mem_share": 0.7 },
        { "owner": "interactive", "lend_share": 0.5, "yield_s": 10, "preempt_age_cap_s": null },
    ])
}

/// Parse a reserve table.
pub fn parse_table(v: &Value) -> Result<Vec<Record>, String> {
    let bad = |why: String| format!("policy.{TABLE_KEY} {why}: a list of {{owner, lend_share, yield_s, preempt_age_cap_s}}");
    let rows = v.as_array().ok_or_else(|| bad("must be a list".into()))?;
    let mut out: Vec<Record> = Vec::new();
    for r in rows {
        let o = r.as_object().ok_or_else(|| bad("rows must be objects".into()))?;
        if o.get("owner").and_then(Value::as_str) == Some("project") { continue; }
        if let Some(k) = o.keys().find(|k| !matches!(k.as_str(), "owner" | "lend_share" | "yield_s" | "preempt_age_cap_s" | "reason_prefixes" | "lend_to_gates" | "stop_after_s" | "loan_max_s" | "call_back_gain" | "max_jobs" | "mem_share")) {
            return Err(bad(format!("names no field {k}")));
        }
        let owner = o.get("owner").and_then(Value::as_str).and_then(Kind::from_word).ok_or_else(|| bad("needs an owner (land, booking, game, interactive or threads)".into()))?;
        let lend_share = match o.get("lend_share") { None => None, Some(s) => Some(s.as_f64().filter(|f| f.is_finite() && (0.0..=1.0).contains(f)).ok_or_else(|| bad("lend_share must be a share from 0 to 1".into()))?) };
        let yield_s = match o.get("yield_s") { None => None, Some(y) => Some(y.as_u64().ok_or_else(|| bad("yield_s must be whole seconds".into()))?) };
        let age_cap_s = match o.get("preempt_age_cap_s") { None => None, Some(Value::Null) => Some(None), Some(c) => Some(Some(c.as_u64().ok_or_else(|| bad("preempt_age_cap_s must be whole seconds or null".into()))?)) };
        if owner == Kind::Threads && (yield_s.is_some() || age_cap_s.is_some()) { return Err(bad("the threads guard takes nothing back: lend_share only".into())); }
        let reason_prefixes = match o.get("reason_prefixes") {
            None => None,
            Some(_) if owner != Kind::Game => return Err(bad("only the game record names reason_prefixes".into())),
            Some(Value::Array(a)) => Some(a.iter().map(|x| x.as_str().filter(|s| !s.trim().is_empty()).map(str::to_owned).ok_or_else(|| bad("reason_prefixes must be non-empty strings".into()))).collect::<Result<Vec<_>, _>>()?),
            Some(_) => return Err(bad("reason_prefixes must be a list".into())),
        };
        let lend_to_gates = match o.get("lend_to_gates") {
            None => None,
            Some(_) if owner != Kind::Game => return Err(bad("only the game record names lend_to_gates".into())),
            Some(v) => Some(v.as_bool().ok_or_else(|| bad("lend_to_gates must be true or false".into()))?),
        };
        let seconds = |field: &str, of: &[Kind]| match o.get(field) {
            None => Ok(None),
            Some(_) if !of.contains(&owner) => Err(bad(format!("the {} record names no {field}", owner.word()))),
            Some(v) => v.as_u64().map(Some).ok_or_else(|| bad(format!("{field} must be whole seconds"))),
        };
        let (stop_after_s, loan_max_s) = (seconds("stop_after_s", &[Kind::Land])?, seconds("loan_max_s", &[Kind::Land])?);
        if ["max_jobs", "mem_share"].iter().any(|k| o.contains_key(*k)) && owner != Kind::Game {
            return Err(bad("only the game record names max_jobs and mem_share".into()));
        }
        let max_jobs = match o.get("max_jobs") { None => None, Some(n) => Some(n.as_u64().and_then(|n| u32::try_from(n).ok()).ok_or_else(|| bad("max_jobs must be a whole number of jobs (0: no limit)".into()))?) };
        let mem_share = match o.get("mem_share") { None => None, Some(s) => Some(s.as_f64().filter(|f| f.is_finite() && *f > 0.0 && *f <= 1.0).ok_or_else(|| bad("mem_share must be a share above 0, at most 1".into()))?) };
        if out.iter().any(|x| x.owner == owner) { return Err(bad(format!("names {} twice", owner.word()))); }
        out.push(Record { owner, lend_share, yield_s, age_cap_s, reason_prefixes, lend_to_gates, stop_after_s, loan_max_s, max_jobs, mem_share });
    }
    Ok(out)
}

/// Every reserve setting, read live (a `config.set` over the config file's value).
#[derive(Debug, Clone, PartialEq)]
pub struct Policy {
    pub lend: bool,
    share: [f64; 5],
    yield_s: [u64; 5],
    age_cap_s: [Option<Option<u64>>; 5],
    game_prefixes: Vec<String>,
    /// The game record's `lend_to_gates`: whether a game lends to land gates, not only to work fab may stop.
    game_lends_gates: bool,
    /// Within what time nine in ten runs of a kind end that is lent its least (0: no bound).
    pub loan_max_s: u64,
    stop_after_s: [u64; 5],
    game_max_jobs: u32, game_mem_share: f64,
    pub land_floor_milli: u32,
    pub land_patience_s: u64,
    /// LAND_FINISH_AWARE_KEY (default true).
    pub land_finish_aware: bool,
    /// LAND_FLOOR_WAIT_KEY (default DEFAULT_LAND_FLOOR_WAIT_S).
    pub land_floor_wait_s: u64,
    /// LAND_FIRST_KEY (default true).
    pub land_first: bool,
    /// LAND_WAITED_FIRST_KEY (default DEFAULT_LAND_WAITED_FIRST_S; 0: never).
    pub land_waited_first_s: u64,
    /// LAND_BACKGROUND_P0_KEY (default DEFAULT_LAND_BACKGROUND_P0_S; 0: never).
    pub land_background_p0_s: u64,
}

/// Every setting key `Policy::read` inspects.
const SETTING_KEYS: [&str; 9] = [
    LEND_KEY, TABLE_KEY, LAND_FLOOR_KEY, LAND_PATIENCE_KEY, LAND_FINISH_AWARE_KEY,
    LAND_FLOOR_WAIT_KEY, LAND_FIRST_KEY, LAND_WAITED_FIRST_KEY, LAND_BACKGROUND_P0_KEY,
];

type CachedPolicy = ([Option<Value>; SETTING_KEYS.len()], Arc<Policy>);

/// Cached `Policy` keyed on the live reserve settings over immutable `config.extra`.
pub(crate) struct PolicyCache {
    default: Arc<Policy>,
    live: Mutex<Option<CachedPolicy>>,
}

impl PolicyCache {
    pub(crate) fn new(extra: &BTreeMap<String, Value>) -> Self {
        Self { default: Arc::new(Policy::read(&BTreeMap::new(), extra)), live: Mutex::new(None) }
    }

    pub(crate) fn read(&self, settings: &BTreeMap<String, Value>, extra: &BTreeMap<String, Value>) -> Arc<Policy> {
        if settings.is_empty() || !SETTING_KEYS.iter().any(|k| settings.contains_key(*k)) {
            return Arc::clone(&self.default);
        }
        let key: [Option<Value>; SETTING_KEYS.len()] = std::array::from_fn(|i| settings.get(SETTING_KEYS[i]).cloned());
        let Ok(mut kept) = self.live.lock() else { return Arc::new(Policy::read(settings, extra)) };
        if let Some((prev, policy)) = kept.as_ref() {
            if *prev == key { return Arc::clone(policy); }
        }
        let policy = Arc::new(Policy::read(settings, extra));
        *kept = Some((key, Arc::clone(&policy)));
        policy
    }
}

static SHIPPED_RECORDS: LazyLock<Vec<Record>> = LazyLock::new(|| parse_table(&shipped_table()).unwrap_or_default());

fn idx(k: Kind) -> usize { Kind::ALL.iter().position(|x| *x == k).unwrap_or(0) }

impl Policy {
    pub fn read(settings: &BTreeMap<String, Value>, extra: &BTreeMap<String, Value>) -> Self {
        let get = |k: &str| settings.get(k).or_else(|| extra.get(k)).filter(|v| validate(k, v).is_some_and(|r| r.is_ok()));
        let mut p = Policy {
            lend: get(LEND_KEY).and_then(Value::as_bool).unwrap_or(true),
            share: [1.0; 5], yield_s: [60; 5], age_cap_s: [None; 5], game_prefixes: Vec::new(), game_lends_gates: false,
            game_max_jobs: 0, game_mem_share: 1.0,
            loan_max_s: 0, stop_after_s: [0; 5],
            land_floor_milli: get(LAND_FLOOR_KEY).and_then(Value::as_f64).map_or(DEFAULT_LAND_FLOOR_MILLI, |f| (f * 1000.0).round() as u32),
            land_patience_s: get(LAND_PATIENCE_KEY).and_then(Value::as_u64).unwrap_or(DEFAULT_LAND_PATIENCE_S),
            land_finish_aware: get(LAND_FINISH_AWARE_KEY).and_then(Value::as_bool).unwrap_or(true),
            land_floor_wait_s: get(LAND_FLOOR_WAIT_KEY).and_then(Value::as_u64).unwrap_or(DEFAULT_LAND_FLOOR_WAIT_S),
            land_first: get(LAND_FIRST_KEY).and_then(Value::as_bool).unwrap_or(true),
            land_waited_first_s: get(LAND_WAITED_FIRST_KEY).and_then(Value::as_u64).unwrap_or(DEFAULT_LAND_WAITED_FIRST_S),
            land_background_p0_s: get(LAND_BACKGROUND_P0_KEY).and_then(Value::as_u64).unwrap_or(DEFAULT_LAND_BACKGROUND_P0_S),
        };
        let shipped = &*SHIPPED_RECORDS;
        let live = settings.get(TABLE_KEY).or_else(|| extra.get(TABLE_KEY)).and_then(|v| parse_table(v).ok()).unwrap_or_default();
        for k in Kind::ALL {
            for r in [shipped.iter(), live.iter()].into_iter().flatten().filter(|r| r.owner == k) {
                if let Some(s) = r.lend_share { p.share[idx(k)] = s; }
                if let Some(y) = r.yield_s { p.yield_s[idx(k)] = y; }
                if r.age_cap_s.is_some() { p.age_cap_s[idx(k)] = r.age_cap_s; }
                if let Some(px) = &r.reason_prefixes { p.game_prefixes = px.clone(); }
                if let Some(g) = r.lend_to_gates { p.game_lends_gates = g; }
                if let Some(s) = r.stop_after_s { p.stop_after_s[idx(k)] = s; }
                if let Some(s) = r.loan_max_s { p.loan_max_s = s; }
                if let Some(n) = r.max_jobs { p.game_max_jobs = n; }
                if let Some(s) = r.mem_share { p.game_mem_share = s; }
            }
        }
        p
    }

    /// How long a waiting job must have waited before a `k` reserve stops a borrower this old for it: a twentieth of
    /// the borrower's time past `yield_s`, at most `yield_s`, and never less than `stop_after_s`. Meanwhile the waiter
    /// often starts elsewhere or is called off.
    pub fn spared_ms(&self, k: Kind, age_ms: u64) -> u64 {
        let yield_s = self.yield_s(k);
        ((age_ms / 1000).saturating_sub(yield_s) / 20).min(yield_s).max(self.stop_after_s[idx(k)]) * 1000
    }
    /// The share of a `k` reserve lent (0 with the kill switch off).
    pub fn share(&self, k: Kind) -> f64 { if self.lend { self.share[idx(k)] } else { 0.0 } }
    pub fn yield_s(&self, k: Kind) -> u64 { self.yield_s[idx(k)] }
    /// The age past which a `k` reserve spares its borrower: None, no age spares one (and it takes back what it can).
    pub fn age_cap_s(&self, k: Kind, preempt_max_age_s: u64) -> Option<u64> { self.age_cap_s[idx(k)].unwrap_or(Some(preempt_max_age_s)) }
    /// Whether `hold` is a game hold under this table's game record.
    pub fn is_game_hold(&self, hold: &NodeHold) -> bool { is_game_hold(hold, &self.game_prefixes) }
    /// Whether work may borrow a game hold's loan: work fab may stop (`borrower`), or a land gate (`gate`: a declared
    /// gate or land work, never a plain p0 job or a quiet ask) while the game record's `lend_to_gates` is on.
    pub fn game_borrower(&self, borrower: bool, gate: bool, quiet: bool) -> bool {
        self.lend && (borrower || (self.game_lends_gates && gate && !quiet))
    }

    /// Why `jobs` fab jobs whose memory needs sum to `mem_bytes` are too many beside a game on a node of
    /// `mem_total_bytes` (0: unread, the job count alone judges): the game record's max_jobs, then its mem_share.
    pub fn game_over(&self, jobs: u32, mem_bytes: u64, mem_total_bytes: u64) -> Option<String> {
        if self.game_max_jobs > 0 && jobs > self.game_max_jobs {
            return Some(format!("{jobs} jobs are past the game record's max_jobs {}", self.game_max_jobs));
        }
        let cap = (mem_total_bytes as f64 * self.game_mem_share) as u64;
        (mem_total_bytes > 0 && mem_bytes > cap).then(|| format!("{} GB of memory needs are past the game record's mem_share {} of {} GB",
            mem_bytes.div_ceil(crate::BYTES_PER_GIB), self.game_mem_share, mem_total_bytes / crate::BYTES_PER_GIB))
    }
}

impl Default for Policy {
    fn default() -> Self { Self::read(&BTreeMap::new(), &BTreeMap::new()) }
}

/// Judge a reserve setting: None when `key` is no reserve setting, else whether `v` is a value it takes.
pub fn validate(key: &str, v: &Value) -> Option<Result<(), String>> {
    let ok = |good: bool, what: &str| if good { Ok(()) } else { Err(format!("policy.{key} must be {what}")) };
    if key == TABLE_KEY { return Some(parse_table(v).map(|_| ())); }
    if key == LEND_KEY { return Some(ok(v.is_boolean(), "true or false")); }
    if key == LAND_FLOOR_KEY { return Some(ok(v.as_f64().is_some_and(|f| f.is_finite() && f > 0.0 && f <= 100.0), "a core speed above 0")); }
    if key == LAND_PATIENCE_KEY { return Some(ok(v.is_u64(), "a whole number of seconds")); }
    if key == LAND_FIRST_KEY { return Some(ok(v.is_boolean(), "true or false")); }
    if key == LAND_FINISH_AWARE_KEY { return Some(ok(v.is_boolean(), "true or false")); }
    if key == LAND_FLOOR_WAIT_KEY || key == LAND_WAITED_FIRST_KEY || key == LAND_BACKGROUND_P0_KEY { return Some(ok(v.is_u64(), "a whole number of seconds")); }
    None
}

/// The cores a reserve lends now: its idle part (`reserved` less what its owner uses), at most `share` of the reserve.
pub fn lendable(reserved: u32, owner_use: f64, share: f64) -> u32 {
    let idle = (f64::from(reserved) - owner_use.max(0.0)).max(0.0);
    let cap = f64::from(reserved) * share.clamp(0.0, 1.0);
    (idle.min(cap) + 1e-9).floor() as u32
}

pub fn is_game_hold(hold: &NodeHold, prefixes: &[String]) -> bool {
    if crate::node_drain::gen_of(hold).is_some() || hold.reason.starts_with(crate::node_lifecycle::POWER_HOLD_PREFIX) { return false; }
    let game = |s: &str| prefixes.iter().any(|p| !p.is_empty() && s.trim_start().starts_with(p.as_str()));
    if hold.extra.get("kind").and_then(Value::as_str) == Some("game") || hold.extra.get("prior_reason").and_then(Value::as_str).is_some_and(game) { return true; }
    match crate::node_lifecycle::parse_maint_metadata(&hold.reason) {
        Some(m) => m.drain.is_none() && game(&m.reason),
        None => !hold.reason.starts_with(crate::node_lifecycle::MAINT_HOLD_PREFIX) && game(&hold.reason),
    }
}

/// Which of `loans` (cores held, age in ms) to stop so that `need` cores come free with the least work lost: cores times
/// age, and a core-minute for each new start (its checkout). The youngest that cover it together, less any they can do
/// without, or the one that covers it alone. Empty when all fall short.
pub fn least_lost(loans: &[(u32, u64)], need: u32) -> Vec<usize> {
    let lost = |i: usize| u64::from(loans[i].0).saturating_mul(loans[i].1).saturating_add(60_000);
    let mut by_age: Vec<usize> = (0..loans.len()).collect();
    by_age.sort_by_key(|&i| (loans[i].1, lost(i)));
    let (mut picked, mut got) = (Vec::new(), 0u32);
    for i in by_age { if got < need { picked.push(i); got = got.saturating_add(loans[i].0); } }
    if got < need { return Vec::new(); }
    picked.sort_by_key(|&i| std::cmp::Reverse(lost(i)));
    picked.retain(|&i| { let spare = got - loans[i].0 >= need; if spare { got -= loans[i].0; } !spare });
    let one = (0..loans.len()).filter(|&i| loans[i].0 >= need).min_by_key(|&i| lost(i));
    match one { Some(i) if lost(i) < picked.iter().map(|&p| lost(p)).sum() => vec![i], _ => picked }
}

/// Split `cores` lent to one borrower over the reserves that lent them, in `Kind::ALL` order.
pub fn attribute(mut cores: u32, lent: &[(Kind, u32)]) -> BTreeMap<Kind, u32> {
    let mut out = BTreeMap::new();
    for k in Kind::ALL {
        if cores == 0 { break; }
        let Some(&(_, n)) = lent.iter().find(|(x, _)| *x == k) else { continue };
        let take = n.min(cores);
        if take > 0 { out.insert(k, take); cores -= take; }
    }
    out
}

/// The borrow record a placement leaves on its job.
pub fn borrow_doc(host: &str, kinds: &BTreeMap<Kind, u32>, least: bool) -> Value {
    let by: serde_json::Map<String, Value> = kinds.iter().map(|(k, n)| (k.word().to_owned(), json!(n))).collect();
    // A whole-node owner's loan (a game, a light node's user) covers the whole grant, not additional cores on top of the other loans.
    let cores = kinds.iter().find(|(k, _)| k.whole_node()).map(|(_, n)| *n).unwrap_or_else(|| kinds.values().sum::<u32>());
    json!({ "host": host, "cores": cores, "least": least, "kinds": by })
}

/// A job's borrow record: (host, cores per kind, whether its least was lent).
pub fn borrow_of(extra: &BTreeMap<String, Value>) -> Option<(String, BTreeMap<Kind, u32>, bool)> {
    let doc = extra.get(BORROW_KEY)?;
    let host = doc.get("host")?.as_str()?.to_owned();
    let kinds = doc.get("kinds")?.as_object()?.iter()
        .filter_map(|(k, v)| Some((Kind::from_word(k)?, u32::try_from(v.as_u64()?).ok()?)))
        .filter(|(_, n)| *n > 0).collect::<BTreeMap<_, _>>();
    if kinds.is_empty() { return None; }
    Some((host, kinds, doc.get("least").and_then(Value::as_bool).unwrap_or(false)))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn lendable_is_the_idle_part_capped_by_the_share() {
        assert_eq!(lendable(12, 0.0, 1.0), 12);
        assert_eq!(lendable(12, 5.5, 1.0), 6);
        assert_eq!(lendable(32, 4.0, 0.5), 16);
        assert_eq!(lendable(32, 20.0, 0.5), 12);
        assert_eq!(lendable(32, 40.0, 0.5), 0);
        assert_eq!(lendable(8, 0.0, 0.0), 0);
    }

    #[test]
    fn a_game_hold_is_a_plain_or_maintenance_hold_naming_the_game_never_a_drain() {
        let hold = |reason: String, extra: Value| {
            let mut doc = json!({ "host": "node-a", "holder": "seat-x", "reason": reason, "created_ms": 1, "expires_ms": null });
            if let (Some(d), Some(x)) = (doc.as_object_mut(), extra.as_object()) { d.extend(x.clone()); }
            serde_json::from_value::<NodeHold>(doc).unwrap()
        };
        let px = vec!["example-game-mode:".to_owned()];
        let maint = |inner: &str| format!("{}{}", crate::node_lifecycle::MAINT_HOLD_PREFIX, json!({ "reason": inner, "holders": {}, "asks": {} }));
        assert!(is_game_hold(&hold("example-game-mode: Steam window open".into(), json!({})), &px));
        assert!(is_game_hold(&hold("a desk hold".into(), json!({ "kind": "game" })), &px));
        assert!(!is_game_hold(&hold("endgame bisect".into(), json!({})), &px), "a word containing game is no game hold");
        assert!(!is_game_hold(&hold("bisect".into(), json!({ "holder": "gamer" })), &px));
        assert!(is_game_hold(&hold(maint("example-game-mode: a game runs"), json!({})), &px));
        assert!(!is_game_hold(&hold(maint("kernel update"), json!({})), &px), "another operator's maintenance");
        assert!(!is_game_hold(&hold("example-game-mode: x".into(), json!({ "drain_gen": "g1" })), &px), "a drain stays a fence");
        assert!(!is_game_hold(&hold(format!("{}{{}}", crate::node_lifecycle::POWER_HOLD_PREFIX), json!({})), &px));
    }

    #[test]
    fn one_table_holds_every_owner_and_a_projects_floor_holds_nothing() {
        let p = Policy::default();
        assert_eq!((p.share(Kind::Land), p.yield_s(Kind::Land), p.age_cap_s(Kind::Land, 1800)), (1.0, 60, Some(1800)));
        assert_eq!((p.share(Kind::Game), p.yield_s(Kind::Game), p.age_cap_s(Kind::Game, 1800)), (0.5, 10, None), "a game spares no borrower for its age");
        assert_eq!((p.share(Kind::Booking), p.age_cap_s(Kind::Booking, 1800)), (0.5, None));
        assert_eq!((p.share(Kind::Interactive), p.yield_s(Kind::Interactive), p.age_cap_s(Kind::Interactive, 1800)), (0.5, 10, None), "a light node's user takes back as a player does");
        assert!(Kind::Interactive.whole_node() && Kind::Game.whole_node() && !Kind::Land.whole_node());
        let mut s = BTreeMap::new();
        s.insert(TABLE_KEY.to_owned(), json!([
            { "owner": "game", "lend_share": 0.25, "reason_prefixes": ["example-game-mode:"] },
            { "owner": "project", "project": "example", "host": "node-b", "cores": 12, "short_loan_s": 60 },
        ]));
        let p = Policy::read(&s, &BTreeMap::new());
        assert_eq!((p.share(Kind::Game), p.yield_s(Kind::Game), p.age_cap_s(Kind::Game, 1800)), (0.25, 10, None), "a partial record keeps the shipped record's other fields, and a project's floor of before 12-26 costs the table nothing");
        assert_eq!(p.share(Kind::Land), 1.0, "a kind the table leaves out keeps its shipped record");
        for bad in [json!({}), json!([{"owner": "nobody"}]), json!([{"owner": "game", "lend_share": 2.0}]),
                    json!([{"owner": "land", "host": "h"}]),
                    json!([{"owner": "threads", "yield_s": 3}]), json!([{"owner": "game"}, {"owner": "game"}]),
                    json!([{"owner": "game", "share": 0.5}]),
                    json!([{"owner": "land", "max_jobs": 3}]), json!([{"owner": "booking", "mem_share": 0.5}]),
                    json!([{"owner": "game", "max_jobs": -1}]), json!([{"owner": "game", "mem_share": 0}]),
                    json!([{"owner": "land", "lend_to_gates": true}]), json!([{"owner": "game", "lend_to_gates": "yes"}])] {
            assert!(validate(TABLE_KEY, &bad).unwrap().is_err(), "{bad}");
        }
        // A game lends to land gates as shipped; the game record's lend_to_gates false keeps them off.
        assert!(p.game_borrower(false, true, false) && !p.game_borrower(false, true, true) && !p.game_borrower(false, false, false));
        let mut gates_off = BTreeMap::new();
        gates_off.insert(TABLE_KEY.to_owned(), json!([{"owner": "game", "lend_to_gates": false}]));
        let gates_off = Policy::read(&gates_off, &BTreeMap::new());
        assert!(!gates_off.game_borrower(false, true, false) && gates_off.game_borrower(true, false, false));
        s.insert(LEND_KEY.to_owned(), json!(false));
        let off = Policy::read(&s, &BTreeMap::new());
        assert!(!off.game_borrower(true, true, false), "the kill switch lends a game to nobody");
        assert_eq!(off.share(Kind::Booking), 0.0, "the kill switch lends nothing");
    }

    #[test]
    fn attribution_takes_the_disk_guard_first_and_the_game_last() {
        // The stops that lose the least work: the young two before the old one, one alone where it covers the need cheaper.
        assert_eq!(least_lost(&[(8, 900_000), (4, 10_000), (4, 20_000)], 8).len(), 2);
        assert_eq!(least_lost(&[(8, 30_000), (4, 600_000), (4, 700_000)], 8), [0]);
        assert_eq!(least_lost(&[(4, 0)], 8), Vec::<usize>::new());
        let a = attribute(10, &[(Kind::Game, 8), (Kind::Threads, 4), (Kind::Booking, 3)]);
        assert_eq!(a.get(&Kind::Threads), Some(&4));
        assert_eq!(a.get(&Kind::Booking), Some(&3));
        assert_eq!(a.get(&Kind::Game), Some(&3));
        let doc = borrow_doc("node-a", &a, true);
        let mut extra = BTreeMap::new();
        extra.insert(BORROW_KEY.to_owned(), doc);
        let (host, kinds, least) = borrow_of(&extra).unwrap();
        assert_eq!((host.as_str(), kinds, least), ("node-a", a, true));
    }
}
