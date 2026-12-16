//! Reserves lend, land work calls first (fab placement rebuild wave 2 C and D, journal
//! 2026-12-14-fab-placement-rebuild-design.md). Owner 12-13 23:55Z: "consider the other uses for any box and how they
//! affect reserved resources, and how to never waste idle resources even though some uses have priority and unexpected
//! scheduling and needs".
//!
//! A reserve is a priority claim of some of a node's cores for its owner's use:
//!
//!   land     `fab.land_reserve`'s cores, for land and p0 work (`JobEngine::takes_land_reserve`);
//!   booking  a core booking's cores (`fab book HOST --cores N`, a research hold among them), for its owner;
//!   game     every thread of a node under a game-mode hold (the site's game-mode script sets it with `fab maint`; the game record's reason_prefixes name its tag),
//!            for the player;
//!   project  a project's floor on a node (a project record of `placement.reserves`: {project, host, cores}; gen5's GTP reserve, its
//!            rows set in the site policy), for every job of that project (no client writes a job's CI role yet, so a floor
//!            names no roles: the game-mode read 3a17c977, P1);
//!   threads  the inventory's `reserve.threads` (12 on one hub-class node): a disk-load guard, held only while the node's I/O stall
//!            reads past `placement.admit_io_pressure_max_pct` (or is unread); while it reads calm it is no CPU hold,
//!            for any job, at most `the threads record's lend_share (placement.reserves)` of it (it takes nothing back: the stall gate refuses new
//!            starts while the disk stalls).
//!
//! Its idle part (its cores less what its owner uses now) is lent, at most `its record's lend_share` of the reserve, to
//! work that can give it back: the part of an elastic grant above its least (it shrinks), and a job's least only when fab
//! may stop and requeue it (no pin, a core range, under `placement.gate_preempt_max` bumps). Lower priority alone never
//! makes a job restartable. No new borrower takes a reserve whose owner waits. When the owner wakes (a land job short of
//! cores there, the booking owner's or the player's load rising, the disk stalling), `JobEngine::reserve_yield_round`
//! takes the lent cores back: it shrinks borrowers toward their least first, then stops the ones whose least was lent.
//! A stopped borrower keeps its claim until its attempt has ended (the stop confirmed), and only then goes back to the
//! queue with no attempt charged; a stop that fabd could not send is sent again, and once
//! `its record's yield_s` passes it is also sent to the node's persisted attempt. A stop is never sent when it could
//! not make the owner fit, and never to work older than `placement.preempt_max_age_s`. A drain (`fab node
//! drain|maintain`) still fences its node whole; a plain `fab maint` hold that is no game hold fences every job but its
//! holder's own, as before C and D (`crate::node_drain::fences`, gen3 parity): to keep every job off, drain the node.
//!
//! Land priority: land and p0 work take the land reserve, the yield round reclaims it for them first, and one speed floor
//! holds land work: the job's own `--min-core-speed`, else `placement.land.min_core_speed`. A land gate (land work that
//! declared its wall, `--wall-min`, as scripts/land's gates, pre-gates and preflights do) holds it estimate or none, hard
//! at p0 (it waits for a node at or above it rather than starting below), soft at any other priority. A soft floor relaxes
//! after `placement.land.floor_patience_s`; other land work always holds a floor of its own, and the fallback only when the job has no finish estimate on any node it may use. With
//! an estimate, the wall decides: land work never starts on a node whose expected finish passes its wall while some node
//! could meet it (`JobEngine::place_among`). `placement.land.floor_patience_s` 0 turns the land floor off.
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
/// 0.5: gen3's GATE_FLOOR and scripts/land's retired LAND_GATE_MIN_CORE_SPEED default. 0.35 (the resident's 12-10 drop-in,
/// zz-p0-floor-035.conf) let a train gate onto a 0.35 node, where its wall-budget tests went red (batch 21, 12-14).
pub const DEFAULT_LAND_FLOOR_MILLI: u32 = 500;
/// gen3 `node.floor_patience_s` as shipped (300).
pub const DEFAULT_LAND_PATIENCE_S: u64 = 300;
/// A borrower's record on its job: `{host, cores, least, kinds: {kind: cores}}`.
pub const BORROW_KEY: &str = "reserve_borrow";
/// A borrower asked to stop: `{attempt, host, kind, why, asked_ms, sent_ms}`; it keeps its claim until that attempt ends.
pub const YIELD_KEY: &str = "reserve_yield";

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum Kind { Threads, Land, Project, Booking, Game }

impl Kind {
    /// In the order a borrower's lent cores are taken from: the guard first, the owner most likely to wake last.
    pub const ALL: [Kind; 5] = [Kind::Threads, Kind::Land, Kind::Project, Kind::Booking, Kind::Game];

    pub fn word(self) -> &'static str {
        match self { Kind::Threads => "threads", Kind::Land => "land", Kind::Project => "project", Kind::Booking => "booking", Kind::Game => "game" }
    }

    pub fn from_word(w: &str) -> Option<Kind> { Self::ALL.into_iter().find(|k| k.word() == w) }

    /// The disk guard lends to every job while the disk is calm and takes nothing back (the I/O stall gate refuses new
    /// starts while it stalls), so only the other kinds stop a borrower.
    pub fn may_stop(self) -> bool { self != Kind::Threads }
}

/// The one reserve table (`placement.reserves`): one record per owner, read live (a `config.set` replaces it whole; a kind
/// it leaves out keeps its shipped record). A record names its owner and how it lends:
///
///   {"owner": "land"|"booking"|"game"|"threads"|"project", "lend_share": 0..1, "yield_s": n,
///    "preempt_age_cap_s": n | null, "project": P, "host": H, "cores": n}
///
/// `lend_share` caps the share of the reserve lent; `yield_s` bounds how long a stop may stay unconfirmed before it is sent
/// again; `preempt_age_cap_s` spares a borrower older than it (absent: placement.preempt_max_age_s; null: no borrower is
/// spared and the owner takes back as much as its borrowers can give, as a game and a booking do). A record with
/// `project` is a project's floor of `cores` on `host` for that project's jobs, lending by its own share or else the
/// "project" record's; it holds only what its owner does not use there. A field a record leaves out keeps the shipped
/// record's (the game-mode read 3a17c977, P3). The land reserve's cores stay `fab.land_reserve`'s,
/// a booking's its own, a game's every thread of its node, the guard's the inventory's reserve.threads.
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
}

/// The shipped table: land lends all its idle part (a gate reclaims it within 60 s, the retired
/// placement.gate_preempt_after_s); a booking and a game half of theirs (the game-mode script's own split gives fab one CCD,
/// GAME_FAB_CPUS) and take it back whatever a borrower's age, a game within 10 s; project floors lend all and, as a game,
/// take it back whatever a borrower's age (their rows are the site policy's: no project name is kept in the tree); the
/// disk guard lends all while the disk is calm.
pub fn shipped_table() -> Value {
    json!([
        { "owner": "threads", "lend_share": 1.0 },
        { "owner": "land", "lend_share": 1.0, "yield_s": 60 },
        { "owner": "project", "lend_share": 1.0, "yield_s": 60, "preempt_age_cap_s": null },
        { "owner": "booking", "lend_share": 0.5, "yield_s": 30, "preempt_age_cap_s": null },
        { "owner": "game", "lend_share": 0.5, "yield_s": 10, "preempt_age_cap_s": null },
    ])
}

/// Parse a reserve table.
pub fn parse_table(v: &Value) -> Result<Vec<Record>, String> {
    let bad = |why: String| format!("policy.{TABLE_KEY} {why}: a list of {{owner, lend_share, yield_s, preempt_age_cap_s, project, host, cores}}");
    let rows = v.as_array().ok_or_else(|| bad("must be a list".into()))?;
    let mut out: Vec<Record> = Vec::new();
    for r in rows {
        let o = r.as_object().ok_or_else(|| bad("rows must be objects".into()))?;
        if let Some(k) = o.keys().find(|k| !matches!(k.as_str(), "owner" | "lend_share" | "yield_s" | "preempt_age_cap_s" | "project" | "host" | "cores" | "reason_prefixes")) {
            return Err(bad(format!("names no field {k}")));
        }
        let owner = o.get("owner").and_then(Value::as_str).and_then(Kind::from_word).ok_or_else(|| bad("needs an owner (land, booking, game, threads or project)".into()))?;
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
        out.push(Record { owner, lend_share, yield_s, age_cap_s, floor, reason_prefixes });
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
    floors: Vec<ProjectReserve>,
    game_prefixes: Vec<String>,
    pub land_floor_milli: u32,
    pub land_patience_s: u64,
}

fn idx(k: Kind) -> usize { Kind::ALL.iter().position(|x| *x == k).unwrap_or(0) }

impl Policy {
    pub fn read(settings: &BTreeMap<String, Value>, extra: &BTreeMap<String, Value>) -> Self {
        let get = |k: &str| settings.get(k).or_else(|| extra.get(k)).filter(|v| validate(k, v).is_some_and(|r| r.is_ok()));
        let mut p = Policy {
            lend: get(LEND_KEY).and_then(Value::as_bool).unwrap_or(true),
            share: [1.0; 5], yield_s: [60; 5], age_cap_s: [None; 5], floors: Vec::new(), game_prefixes: Vec::new(),
            land_floor_milli: get(LAND_FLOOR_KEY).and_then(Value::as_f64).map_or(DEFAULT_LAND_FLOOR_MILLI, |f| (f * 1000.0).round() as u32),
            land_patience_s: get(LAND_PATIENCE_KEY).and_then(Value::as_u64).unwrap_or(DEFAULT_LAND_PATIENCE_S),
        };
        let shipped = parse_table(&shipped_table()).unwrap_or_default();
        let live = get(TABLE_KEY).and_then(|v| parse_table(v).ok()).unwrap_or_default();
        // The shipped record first; a live record overrides only the fields it names (a partial record never restores a
        // default the shipped record overrode, the game-mode read 3a17c977 P3).
        for k in Kind::ALL {
            for r in [shipped.iter(), live.iter()].into_iter().flatten().filter(|r| r.owner == k && r.floor.is_none()) {
                if let Some(s) = r.lend_share { p.share[idx(k)] = s; }
                if let Some(y) = r.yield_s { p.yield_s[idx(k)] = y; }
                if r.age_cap_s.is_some() { p.age_cap_s[idx(k)] = r.age_cap_s; }
                if let Some(px) = &r.reason_prefixes { p.game_prefixes = px.clone(); }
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

/// A game-mode hold: `kind` "game", or a reason starting one of `prefixes` (the game record's `reason_prefixes`, set in
/// the site policy to the tag the site's game-mode script writes: plain, the inner reason of a `fab maint` record, or a
/// gen3 reason). Never a drain, a power transition, another operator's maintenance, or a reason merely containing the
/// word (the game-mode read 87bfae81, F1: "endgame bisect" lent half its node).
pub fn is_game_hold(hold: &NodeHold, prefixes: &[String]) -> bool {
    if crate::node_drain::gen_of(hold).is_some() || hold.reason.starts_with(crate::node_lifecycle::POWER_HOLD_PREFIX) { return false; }
    let game = |s: &str| prefixes.iter().any(|p| !p.is_empty() && s.trim_start().starts_with(p.as_str()));
    if hold.extra.get("kind").and_then(Value::as_str) == Some("game") || hold.extra.get("gen3_reason").and_then(Value::as_str).is_some_and(game) { return true; }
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
    // A game hold covers the whole grant, not additional cores on top of the other loans.
    let cores = kinds.get(&Kind::Game).copied().unwrap_or_else(|| kinds.values().sum::<u32>());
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
                    json!([{"owner": "project", "project": "p", "host": "h", "cores": 2, "roles": ["keeper"]}])] {
            assert!(validate(TABLE_KEY, &bad).unwrap().is_err(), "{bad}");
        }
        s.insert(LEND_KEY.to_owned(), json!(false));
        let off = Policy::read(&s, &BTreeMap::new());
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
