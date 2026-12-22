//! A reserve is a priority claim of some of a node's cores for its owner's use:
//!
//! Land priority: land and p0 work take the land reserve, the yield round reclaims it for them first, and one speed floor
//! holds land work: the job's own `--min-core-speed`, else `placement.land.min_core_speed`. A land gate (land work that
//! declared its wall, `--wall-min`, as scripts/land's gates, pre-gates and preflights do) holds it estimate or none, hard
//! at p0 (it waits for a node at or above it rather than starting below), soft at any other priority. A soft floor relaxes
//! after `placement.land.floor_patience_s`; other land work always holds a floor of its own, and the fallback only when the job has no finish estimate on any node it may use. With
//! an estimate, the wall decides: land work never starts on a node whose expected finish passes its wall while some node
//! could meet it (`JobEngine::place_among`). `placement.land.floor_patience_s` 0 turns the land floor off. A p0 gate's
//! hard floor is finish-aware (`placement.land.floor_finish_aware`, default on): while no node at the floor can start it,
//! a node under the floor takes it when its learned walls finish it there sooner than the expected wait for a node at the
//! floor (its running jobs' expected ends, else `placement.land.floor_wait_estimate_s` or the gate's own wait so far) plus
//! its run there. Off, or with no estimate, the floor holds hard.
//!
//! Replaced: the p0 hold (`placement.p0_gate_outranks`), its preempt (`placement.gate_preempt_after_s`, which logged
//! 2,523 "frees 0" lines), the gate floor (`placement.gate_floor.*`), the strict land floor (scripts/land
//! LAND_P0_FLOOR_STRICT) and the game hold's whole-node fence. `placement.reserves_lend` false holds every reserve whole
//! again (a game hold fences its node) and stops no borrower.

use crate::store::NodeHold;
use serde_json::{json, Value};
use std::collections::BTreeMap;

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
/// The land reserve serves work at a reserve priority (fab.reserve_priorities, p0: the land queue's train gate, a
/// p0 release build) first: while one waits short on a node, land work below that priority (the queue's pre-gates
/// and preflights) starts on none of the reserve's cores there, and the yield round sends young such work back to
/// the queue until it fits. false: every land job owns it alike.
pub const LAND_FIRST_KEY: &str = "placement.land.reserve_first";
pub const DEFAULT_LAND_FLOOR_MILLI: u32 = 500;
pub const DEFAULT_LAND_PATIENCE_S: u64 = 300;
/// LAND_FLOOR_WAIT_KEY's default: the land floor's own patience (300).
pub const DEFAULT_LAND_FLOOR_WAIT_S: u64 = DEFAULT_LAND_PATIENCE_S;
/// A borrower's record on its job: `{host, cores, least, kinds: {kind: cores}}`.
pub const BORROW_KEY: &str = "reserve_borrow";
/// A borrower asked to stop: `{attempt, host, kind, why, asked_ms, sent_ms}`; it keeps its claim until that attempt ends.
pub const YIELD_KEY: &str = "reserve_yield";

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum Kind { Threads, Land, Project, Booking, Game, Interactive }

impl Kind {
    /// In the order a borrower's lent cores are taken from: the guard first, the owner most likely to wake last.
    pub const ALL: [Kind; 6] = [Kind::Threads, Kind::Land, Kind::Project, Kind::Booking, Kind::Game, Kind::Interactive];

    pub fn word(self) -> &'static str {
        match self { Kind::Threads => "threads", Kind::Land => "land", Kind::Project => "project", Kind::Booking => "booking", Kind::Game => "game", Kind::Interactive => "interactive" }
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
///   {"owner": "land"|"booking"|"game"|"interactive"|"threads"|"project", "lend_share": 0..1, "yield_s": n,
///    "preempt_age_cap_s": n | null, "project": P, "host": H, "cores": n}
pub const TABLE_KEY: &str = "placement.reserves";

/// One record of the table (`project` set: a project floor).
#[derive(Debug, Clone, PartialEq)]
pub struct Record {
    pub owner: Kind, pub lend_share: Option<f64>, pub yield_s: Option<u64>,
    /// None: the field is absent (placement.preempt_max_age_s); Some(None): no cap.
    pub age_cap_s: Option<Option<u64>>,
    pub floor: Option<ProjectReserve>,
    /// The game record's hold reason prefixes (`is_game_hold`).
    pub reason_prefixes: Option<Vec<String>>,
    /// The game record's `lend_to_gates` (`Policy::game_borrower`).
    pub lend_to_gates: Option<bool>,
}

/// The shipped table: land lends all its idle part (a gate reclaims it within 60 s, the retired
/// placement.gate_preempt_after_s); a booking and a game half of theirs (the game-mode script's own split gives fab one CCD,
/// GAME_FAB_CPUS) and take it back whatever a borrower's age, a game within 10 s; project floors lend all and, as a game,
/// take it back whatever a borrower's age (their rows are the site policy's: no project name is kept in the tree); the
/// disk guard lends all while the disk is calm. The game lends to land gates too (`lend_to_gates`): the game-mode script
/// confines the player to its own CCD, so a gate on the lent one never contends with the game, and nothing stops it. A
/// light node lends half its threads, as a game, and takes them back within 10 s whatever a borrower's age.
pub fn shipped_table() -> Value {
    json!([
        { "owner": "threads", "lend_share": 1.0 },
        { "owner": "land", "lend_share": 1.0, "yield_s": 60 },
        { "owner": "project", "lend_share": 1.0, "yield_s": 60, "preempt_age_cap_s": null },
        { "owner": "booking", "lend_share": 0.5, "yield_s": 30, "preempt_age_cap_s": null },
        { "owner": "game", "lend_share": 0.5, "yield_s": 10, "preempt_age_cap_s": null, "lend_to_gates": true },
        { "owner": "interactive", "lend_share": 0.5, "yield_s": 10, "preempt_age_cap_s": null },
    ])
}

/// Parse a reserve table.
pub fn parse_table(v: &Value) -> Result<Vec<Record>, String> {
    let bad = |why: String| format!("policy.{TABLE_KEY} {why}: a list of {{owner, lend_share, yield_s, preempt_age_cap_s, project, host, cores}}");
    let rows = v.as_array().ok_or_else(|| bad("must be a list".into()))?;
    let mut out: Vec<Record> = Vec::new();
    for r in rows {
        let o = r.as_object().ok_or_else(|| bad("rows must be objects".into()))?;
        if let Some(k) = o.keys().find(|k| !matches!(k.as_str(), "owner" | "lend_share" | "yield_s" | "preempt_age_cap_s" | "project" | "host" | "cores" | "reason_prefixes" | "lend_to_gates")) {
            return Err(bad(format!("names no field {k}")));
        }
        let owner = o.get("owner").and_then(Value::as_str).and_then(Kind::from_word).ok_or_else(|| bad("needs an owner (land, booking, game, interactive, threads or project)".into()))?;
        let lend_share = match o.get("lend_share") { None => None, Some(s) => Some(s.as_f64().filter(|f| f.is_finite() && (0.0..=1.0).contains(f)).ok_or_else(|| bad("lend_share must be a share from 0 to 1".into()))?) };
        let yield_s = match o.get("yield_s") { None => None, Some(y) => Some(y.as_u64().ok_or_else(|| bad("yield_s must be whole seconds".into()))?) };
        let age_cap_s = match o.get("preempt_age_cap_s") { None => None, Some(Value::Null) => Some(None), Some(c) => Some(Some(c.as_u64().ok_or_else(|| bad("preempt_age_cap_s must be whole seconds or null".into()))?)) };
        if owner == Kind::Threads && (yield_s.is_some() || age_cap_s.is_some()) { return Err(bad("the threads guard takes nothing back: lend_share only".into())); }
        let reason_prefixes = match o.get("reason_prefixes") {
            None => None,
            Some(_) if owner != Kind::Game || o.contains_key("project") => return Err(bad("only the game record names reason_prefixes".into())),
            Some(Value::Array(a)) => Some(a.iter().map(|x| x.as_str().filter(|s| !s.trim().is_empty()).map(str::to_owned).ok_or_else(|| bad("reason_prefixes must be non-empty strings".into()))).collect::<Result<Vec<_>, _>>()?),
            Some(_) => return Err(bad("reason_prefixes must be a list".into())),
        };
        let lend_to_gates = match o.get("lend_to_gates") {
            None => None,
            Some(_) if owner != Kind::Game || o.contains_key("project") => return Err(bad("only the game record names lend_to_gates".into())),
            Some(v) => Some(v.as_bool().ok_or_else(|| bad("lend_to_gates must be true or false".into()))?),
        };
        let floor = match o.get("project") {
            None => {
                if ["host", "cores"].iter().any(|k| o.contains_key(*k)) { return Err(bad("host and cores belong to a project's floor".into())); }
                if out.iter().any(|x| x.owner == owner && x.floor.is_none()) { return Err(bad(format!("names {} twice", owner.word()))); }
                None
            }
            Some(_) if owner != Kind::Project => return Err(bad("only a project record names a project".into())),
            Some(p) => {
                // Yield and retry operate by kind; a named floor can override its share, not timing.
                if yield_s.is_some() || age_cap_s.is_some() {
                    return Err(bad("set yield_s and preempt_age_cap_s on the project owner record without a project name, not on a project floor".into()));
                }
                let text = |v: Option<&Value>| v.and_then(Value::as_str).map(str::trim).filter(|s| !s.is_empty() && !s.contains(char::is_whitespace)).map(str::to_owned);
                let project = text(Some(p)).ok_or_else(|| bad("a project floor needs a project".into()))?;
                let host = text(o.get("host")).ok_or_else(|| bad("a project floor needs a host".into()))?;
                let cores = o.get("cores").and_then(Value::as_u64).filter(|n| *n >= 1).and_then(|n| u32::try_from(n).ok()).ok_or_else(|| bad("a project floor needs cores >= 1".into()))?;
                if out.iter().any(|x| x.floor.as_ref().is_some_and(|f| f.project == project && f.host == host)) { return Err(bad(format!("names {project} on {host} twice"))); }
                Some(ProjectReserve { project, host, cores, lend_share })
            }
        };
        out.push(Record { owner, lend_share, yield_s, age_cap_s, floor, reason_prefixes, lend_to_gates });
    }
    Ok(out)
}

/// Every reserve setting, read live (a `config.set` over the config file's value).
#[derive(Debug, Clone, PartialEq)]
pub struct Policy {
    pub lend: bool,
    share: [f64; 6],
    yield_s: [u64; 6],
    age_cap_s: [Option<Option<u64>>; 6],
    floors: Vec<ProjectReserve>,
    game_prefixes: Vec<String>,
    /// The game record's `lend_to_gates`: whether a game lends to land gates, not only to work fab may stop.
    game_lends_gates: bool,
    pub land_floor_milli: u32,
    pub land_patience_s: u64,
    /// LAND_FINISH_AWARE_KEY (default true).
    pub land_finish_aware: bool,
    /// LAND_FLOOR_WAIT_KEY (default DEFAULT_LAND_FLOOR_WAIT_S).
    pub land_floor_wait_s: u64,
    /// LAND_FIRST_KEY (default true).
    pub land_first: bool,
}

fn idx(k: Kind) -> usize { Kind::ALL.iter().position(|x| *x == k).unwrap_or(0) }

impl Policy {
    pub fn read(settings: &BTreeMap<String, Value>, extra: &BTreeMap<String, Value>) -> Self {
        let get = |k: &str| settings.get(k).or_else(|| extra.get(k)).filter(|v| validate(k, v).is_some_and(|r| r.is_ok()));
        let mut p = Policy {
            lend: get(LEND_KEY).and_then(Value::as_bool).unwrap_or(true),
            share: [1.0; 6], yield_s: [60; 6], age_cap_s: [None; 6], floors: Vec::new(), game_prefixes: Vec::new(), game_lends_gates: false,
            land_floor_milli: get(LAND_FLOOR_KEY).and_then(Value::as_f64).map_or(DEFAULT_LAND_FLOOR_MILLI, |f| (f * 1000.0).round() as u32),
            land_patience_s: get(LAND_PATIENCE_KEY).and_then(Value::as_u64).unwrap_or(DEFAULT_LAND_PATIENCE_S),
            land_finish_aware: get(LAND_FINISH_AWARE_KEY).and_then(Value::as_bool).unwrap_or(true),
            land_floor_wait_s: get(LAND_FLOOR_WAIT_KEY).and_then(Value::as_u64).unwrap_or(DEFAULT_LAND_FLOOR_WAIT_S),
            land_first: get(LAND_FIRST_KEY).and_then(Value::as_bool).unwrap_or(true),
        };
        let shipped = parse_table(&shipped_table()).unwrap_or_default();
        let live = get(TABLE_KEY).and_then(|v| parse_table(v).ok()).unwrap_or_default();
        for k in Kind::ALL {
            for r in [shipped.iter(), live.iter()].into_iter().flatten().filter(|r| r.owner == k && r.floor.is_none()) {
                if let Some(s) = r.lend_share { p.share[idx(k)] = s; }
                if let Some(y) = r.yield_s { p.yield_s[idx(k)] = y; }
                if r.age_cap_s.is_some() { p.age_cap_s[idx(k)] = r.age_cap_s; }
                if let Some(px) = &r.reason_prefixes { p.game_prefixes = px.clone(); }
                if let Some(g) = r.lend_to_gates { p.game_lends_gates = g; }
            }
        }
        p.floors = live.into_iter().filter_map(|r| r.floor).collect();
        p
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

    /// The project floors (the table's project records).
    pub fn floors(&self) -> &[ProjectReserve] { &self.floors }
    /// A project floor's share lent: its own, else the "project" record's.
    pub fn floor_share(&self, f: &ProjectReserve) -> f64 { if self.lend { f.lend_share.unwrap_or(self.share[idx(Kind::Project)]) } else { 0.0 } }
}

impl Default for Policy {
    fn default() -> Self { Self::read(&BTreeMap::new(), &BTreeMap::new()) }
}

/// A project's floor on a node (a project record of `placement.reserves`).
#[derive(Debug, Clone, PartialEq)]
pub struct ProjectReserve { pub project: String, pub host: String, pub cores: u32, pub lend_share: Option<f64> }

impl ProjectReserve {
    /// Every job of `project` is this floor's owner.
    pub fn owns(&self, project: &str) -> bool { self.project == project }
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
    if key == LAND_FLOOR_WAIT_KEY { return Some(ok(v.is_u64(), "a whole number of seconds")); }
    None
}

/// Settings the reserves replaced, ignored when a policy file or `config.set` still names them: the gate floor
/// (`placement.gate_floor.*`), the p0 hold (`placement.p0_gate_outranks`) and its preempt
/// (`placement.gate_preempt_after_s`).
pub fn retired(key: &str) -> bool {
    key.starts_with("placement.gate_floor.") || matches!(key, "placement.p0_gate_outranks" | "placement.gate_preempt_after_s")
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
    fn one_table_holds_every_owner_and_project_floors_come_from_the_site_policy() {
        let p = Policy::default();
        assert!(p.floors().is_empty(), "no project name is kept in the tree: the site policy names them");
        assert_eq!((p.share(Kind::Land), p.yield_s(Kind::Land), p.age_cap_s(Kind::Land, 1800)), (1.0, 60, Some(1800)));
        assert_eq!((p.share(Kind::Game), p.yield_s(Kind::Game), p.age_cap_s(Kind::Game, 1800)), (0.5, 10, None), "a game spares no borrower for its age");
        assert_eq!((p.share(Kind::Booking), p.age_cap_s(Kind::Booking, 1800)), (0.5, None));
        assert_eq!(p.age_cap_s(Kind::Project, 1800), None, "a project floor spares no borrower for its age either");
        assert_eq!((p.share(Kind::Interactive), p.yield_s(Kind::Interactive), p.age_cap_s(Kind::Interactive, 1800)), (0.5, 10, None), "a light node's user takes back as a player does");
        assert!(Kind::Interactive.whole_node() && Kind::Game.whole_node() && !Kind::Land.whole_node());
        let mut s = BTreeMap::new();
        s.insert(TABLE_KEY.to_owned(), json!([
            { "owner": "game", "lend_share": 0.25, "reason_prefixes": ["example-game-mode:"] },
            { "owner": "project", "project": "example", "host": "node-b", "cores": 12 },
            { "owner": "project", "project": "other", "host": "node-a", "cores": 4, "lend_share": 0.5 },
        ]));
        let p = Policy::read(&s, &BTreeMap::new());
        assert_eq!((p.share(Kind::Game), p.yield_s(Kind::Game), p.age_cap_s(Kind::Game, 1800)), (0.25, 10, None), "a partial record keeps the shipped record's other fields");
        assert_eq!(p.share(Kind::Land), 1.0, "a kind the table leaves out keeps its shipped record");
        assert_eq!(p.yield_s(Kind::Project), 60, "a project floor without a timing override keeps the shipped yield");
        let f = p.floors();
        assert_eq!(f[0], ProjectReserve { project: "example".into(), host: "node-b".into(), cores: 12, lend_share: None });
        assert_eq!((p.floor_share(&f[0]), p.floor_share(&f[1])), (1.0, 0.5));
        assert!(f[0].owns("example") && !f[0].owns("fleet"));
        let mut timing = BTreeMap::new();
        timing.insert(TABLE_KEY.to_owned(), json!([{"owner":"project", "yield_s":7, "preempt_age_cap_s":90}]));
        let timed = Policy::read(&timing, &BTreeMap::new());
        assert_eq!((timed.yield_s(Kind::Project), timed.age_cap_s(Kind::Project, 1800)), (7, Some(90)));
        for bad in [json!({}), json!([{"owner": "nobody"}]), json!([{"owner": "game", "lend_share": 2.0}]),
                    json!([{"owner":"project", "project":"p", "host":"h", "cores":2, "preempt_age_cap_s":90}]),
                    json!([{"owner":"project", "project":"p", "host":"h", "cores":2, "yield_s":7}]),
                    json!([{"owner": "project", "project": "p", "host": "h"}]), json!([{"owner": "land", "host": "h"}]),
                    json!([{"owner": "threads", "yield_s": 3}]), json!([{"owner": "game"}, {"owner": "game"}]),
                    json!([{"owner": "game", "share": 0.5}]),
                    json!([{"owner": "land", "lend_to_gates": true}]), json!([{"owner": "game", "lend_to_gates": "yes"}]),
                    json!([{"owner": "project", "project": "p", "host": "h", "cores": 2, "roles": ["keeper"]}])] {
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
        assert_eq!((off.share(Kind::Land), off.floor_share(&off.floors()[0])), (0.0, 0.0), "the kill switch lends nothing");
    }

    #[test]
    fn attribution_takes_the_land_reserve_first_and_the_game_last() {
        let a = attribute(10, &[(Kind::Game, 8), (Kind::Land, 4), (Kind::Booking, 3)]);
        assert_eq!(a.get(&Kind::Land), Some(&4));
        assert_eq!(a.get(&Kind::Booking), Some(&3));
        assert_eq!(a.get(&Kind::Game), Some(&3));
        let doc = borrow_doc("node-a", &a, true);
        let mut extra = BTreeMap::new();
        extra.insert(BORROW_KEY.to_owned(), doc);
        let (host, kinds, least) = borrow_of(&extra).unwrap();
        assert_eq!((host.as_str(), kinds, least), ("node-a", a, true));
    }
}
