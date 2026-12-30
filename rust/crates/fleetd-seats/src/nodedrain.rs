//! `fleet seat drain --node N` and `fleet seat return --node N`: a node goes under maintenance (the hub, or the GPU node a
//! seat's model is served from) and comes back with every seat it held, each one proven back as itself.
//!
//! NOTHING WAITS IN THE REQUEST (a `cli.run` answers inside `client.op_deadline_ms`, 30 s). The verbs write the
//! record and answer; the seat waker's look (crate::waketick, every `bones.seat_wake.look_s`, beside the queued
//! relaunches) runs [`step`] on each node with work: it queues each drained seat's stop, and on a requested return
//! starts the seats tier by tier in the order `seats.node_return_order` names, ending only this generation's rest
//! on each. A started seat is then proven back as what it was at the drain: its chat waiter armed
//! (crate::census::seat_waiter_with_lazy_options), its carry plugin loaded from no stale release root
//! (`seats.node_return_stale_roots`), its face bound. One that fails within `seats.node_return_check_s` is rested
//! again under the same generation with the failure named, so it stays in maintenance at zero capacity; asking the
//! return again retries it.
//!
//! THE NODE'S OWN HOLD OPENS AND RETURNS IT TOO. A unit identity is never granted seats.manage (units.grants), so a
//! node's maintenance service unit could not run `fleet seat drain` before it power-cycled a node. The look follows
//! each node's hold marker instead (the one fab projects from `fab node drain|maintain`, which the unit already
//! sets): a marker naming a drain gen opens that gen's seat drain when none is open, as the waker's own act, and
//! the record says so (`opened` [`OPENED_BY_HOLD`]); once no hold stands (the marker cleared or expired) the waker
//! returns that drain as `fleet seat return` would. A drain opened by hand is only ever returned by hand; a plain
//! hold (no gen: `fab maint`, a game, a booking) opens nothing; a missing marker directory or
//! `seats.node_hold_follow` false changes nothing.
//!
//! `--dry-run` reads everything and writes nothing. The acts are behind [`Ports`], so a fake process table proves the plan.

use crate::wake::rest::RestRecord;
use crate::wake::Reader;
use serde::{Deserialize, Serialize};
use serde_json::{json, Map, Value};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

/// The rest record's field that marks a maintenance rest: `{"node", "gen", "epoch"}`.
pub const MAINTENANCE: &str = "maintenance";
/// The manifests' folder under `<global>/.state`.
pub const DIR: &str = "node-drain";
pub const MANIFEST_V: i64 = 1;
/// Member states.
pub const HELD_DOWN: &str = "maintenance";
pub const CHECKING: &str = "checking";
pub const RETURNED: &str = "returned";
pub const FAILED: &str = "failed";
/// Another hand's rest took the seat over: that hold stands, and the return leaves it.
pub const LEFT: &str = "left";
/// A seat picked only by its endpoint that another node, not resting, also serves: never rested ([`Manifest::stayed`]).
pub const STAYED: &str = "stayed";
/// Phases.
pub const DRAINED: &str = "drained";
pub const RETURNING: &str = "returning";
/// A member's stop not yet queued.
pub const STOP_PENDING: &str = "pending";
/// The checks a return can ask (`seats.node_return_checks`).
pub const CHECK_WAITER: &str = "waiter";
pub const CHECK_CARRY: &str = "carry";
pub const CHECK_FACE: &str = "face";

/// The settings this module reads, each with its shipped default in the fleet catalog.
pub const KEY_ENDPOINT_FAMILIES: &str = "seats.node_endpoint_families";
pub const KEY_RETURN_ORDER: &str = "seats.node_return_order";
pub const KEY_STALE_ROOTS: &str = "seats.node_return_stale_roots";
pub const KEY_HOLD_DIR: &str = "seats.node_hold_dir";
/// Shipped return checks, batch size, and check window (seconds).
pub const RETURN_CHECKS_DEFAULT: [&str; 3] = [CHECK_WAITER, CHECK_CARRY, CHECK_FACE];
pub const RETURN_CHECK_S_DEFAULT: f64 = 180.0;
pub const RETURN_BATCH_DEFAULT: usize = 4;
/// [`Manifest::opened`] of a drain the seat waker opened from the node's hold marker ([`follow_hold`]).
pub const OPENED_BY_HOLD: &str = "hold";

/// One drained seat: why it was picked, the rest this generation wrote, the recipe it comes back from, and where it is.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct Member {
    pub seat: String,
    /// `process` (its process runs on the node) or `endpoint` (its model is served from the node).
    pub picked: String,
    /// The `at` of the rest this generation wrote; a return ends only that rest.
    #[serde(default)]
    pub rest_at: Option<f64>,
    /// The resume recipe read at the drain (session, config home, plugin dirs, model, harness, argv, start, waiter, face).
    #[serde(default)]
    pub recipe: Map<String, Value>,
    /// What the drain did to its process: [`STOP_PENDING`] until the look queues it.
    #[serde(default)]
    pub stop: String,
    /// [`HELD_DOWN`], [`CHECKING`], [`RETURNED`], [`FAILED`] or [`LEFT`].
    pub state: String,
    /// When the return started it (epoch seconds); its checks run from here.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub started_at: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub why: Option<String>,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct Manifest {
    pub v: i64,
    pub node: String,
    /// The drain generation: the node hold's `drain_gen`, `--gen`, or minted.
    pub gen: String,
    pub epoch: String,
    pub because: String,
    pub by: String,
    pub at: f64,
    /// [`DRAINED`], [`RETURNING`] once a return is asked, [`RETURNED`] once every member is back or left.
    pub phase: String,
    /// The drain's `--force`: a stop is queued even while the seat's background work runs.
    #[serde(default)]
    pub force: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub return_by: Option<String>,
    /// [`OPENED_BY_HOLD`] when the seat waker opened it from the node's hold marker, so the marker's clearing returns it;
    /// None for `fleet seat drain` by hand, which only `fleet seat return` returns.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub opened: Option<String>,
    /// Why a return under way starts no seat now (the node's hold), said once.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub held: Option<String>,
    pub members: Vec<Member>,
    /// Seats the drain picked only by their endpoint and left running, each with why ([`STAYED`]): another node that
    /// serves its model does not rest, so the seat routes around this one. Never rested, so never returned.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub stayed: BTreeMap<String, String>,
}

impl Manifest {
    pub fn member(&self, seat: &str) -> Option<&Member> { self.members.iter().find(|m| m.seat == seat) }
    /// Members still under maintenance (not proven back, not left to another hand's hold).
    pub fn down(&self) -> impl Iterator<Item = &Member> { self.members.iter().filter(|m| m.state != RETURNED && m.state != LEFT) }
    /// A return still making progress: asked, with a member still being checked, or a member waiting to start while no
    /// hold pauses the return. One whose members are all back, left or FAILED has settled, and one paused by a hold
    /// with nothing checking waits for a newer drain (or for the hold to clear).
    pub fn return_active(&self) -> bool {
        self.phase == RETURNING && (
            self.members.iter().any(|m| m.state == CHECKING)
            || (self.held.is_none() && self.members.iter().any(|m| m.state == HELD_DOWN))
        )
    }
    /// Whether a look has anything to do: a stop to queue, or a return under way.
    pub fn has_work(&self) -> bool {
        self.phase == RETURNING || (self.phase == DRAINED && self.members.iter().any(|m| m.state == HELD_DOWN && m.stop.starts_with(STOP_PENDING)))
    }
}

/// A node name: a seat-shaped name that does not start with a dot (fabd writes each marker by an atomic rename from a
/// `.{host}.fabd.{pid}` temp file in the same directory, fleetd-fab node_drain.rs, and "." and ".." are no node either).
pub fn valid_node(node: &str) -> bool { crate::record::valid_name(node) && !node.starts_with('.') }

pub fn node_dir(global: &Path, node: &str) -> PathBuf { global.join(".state").join(DIR).join(node) }

pub fn epoch_of(node: &str, gen: &str) -> String { format!("{node}-{gen}") }

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum NodeHold {
    /// No active hold: no marker, or one past its expiry.
    None,
    /// An active hold naming this drain gen.
    Gen(String),
    /// An active hold that names no gen (a plain §fab maint§ hold), or fabd's §drain_gen=invalid§: what its line says.
    Unversioned(String),
    /// The marker directory is not there: fab's projection (§node.maint_marker_dir§) is opt-in, so whether the node is
    /// held is UNKNOWN, never no hold.
    Unprojected(String),
    /// The marker does not read.
    Unreadable(String),
}

pub const GEN_TOKEN: &str = "drain_gen=";
/// The gen fabd writes for a gen it did not mint.
pub const INVALID_GEN: &str = "invalid";

pub fn node_hold(dir: &Path, node: &str, now: f64) -> NodeHold {
    if !valid_node(node) { return NodeHold::Unreadable(format!("{node:?} is not a node name")); }
    if std::fs::symlink_metadata(dir).is_err() {
        return NodeHold::Unprojected(format!("the node hold marker directory {} is not there (fab projects node holds only where node.maint_marker_dir names it; seats.node_hold_dir must name the same place)", dir.display()));
    }
    let path = dir.join(node);
    let bytes = match crate::wake::read::read_regular(&path) {
        Ok(None) => return NodeHold::None,
        Ok(Some(b)) => b,
        Err(why) => return NodeHold::Unreadable(format!("{node}'s maintenance hold marker {} does not read ({why})", path.display())),
    };
    let text = String::from_utf8_lossy(&bytes).split_whitespace().collect::<Vec<_>>().join(" ");
    let mut words = text.split(' ').filter(|w| !w.is_empty());
    let Some(expiry) = words.next() else { return NodeHold::Unreadable(format!("{node}'s maintenance hold marker {} is empty, not absent", path.display())) };
    if expiry.parse::<f64>().is_ok_and(|until| until <= now) { return NodeHold::None; }
    let said: String = text.chars().take(160).collect();
    match words.next().and_then(|w| w.strip_prefix(GEN_TOKEN)) {
        Some(INVALID_GEN) => NodeHold::Unversioned(format!("{said:?}, whose gen fabd did not mint (drain_gen={INVALID_GEN})")),
        Some(g) if valid_gen(g) => NodeHold::Gen(g.to_owned()),
        Some(g) => NodeHold::Unversioned(format!("{said:?}, whose gen {g:?} is no gen")),
        None => NodeHold::Unversioned(format!("{said:?}")),
    }
}

/// Why a return may not run while §hold§ stands over a drain of §gen§, or None: it runs only with no active hold, or an
/// active hold naming this very gen.
pub fn return_refusal(node: &str, gen: &str, hold: &NodeHold) -> Option<String> {
    match hold {
        NodeHold::None => None,
        NodeHold::Gen(h) if h == gen => None,
        NodeHold::Gen(h) => Some(format!("{node}'s maintenance hold is gen {h} (fab maint), not this seat drain's gen {gen}: a newer drain holds the node")),
        NodeHold::Unversioned(said) => Some(format!("an active maintenance hold of {node} names no drain gen ({said}), so whether it is this drain's ({gen}) or a newer one is UNKNOWN; return once it is cleared (fab maint {node} clear) or names drain_gen={gen}")),
        NodeHold::Unprojected(why) | NodeHold::Unreadable(why) => Some(format!("{why}, so whether a newer drain holds {node} is UNKNOWN")),
    }
}

pub fn valid_gen(gen: &str) -> bool { gen != INVALID_GEN && valid_node(gen) }

pub fn read_latest(global: &Path, node: &str) -> Reader<Manifest> {
    if !valid_node(node) { return Reader::Unknown(format!("{node:?} is not a node name")); }
    let dir = node_dir(global, node);
    let latest = match read_one(&dir.join("latest.json")) {
        Ok(None) => return Reader::Absent,
        Ok(Some(m)) => m,
        Err(why) => return Reader::Unknown(why),
    };
    if latest.node != node || !valid_gen(&latest.gen) || latest.epoch != epoch_of(node, &latest.gen) {
        return Reader::Unknown(format!("the {node} drain record names node {} epoch {}", latest.node, latest.epoch));
    }
    match read_one(&dir.join(format!("{}.json", latest.epoch))) {
        Ok(Some(rec)) if rec == latest => Reader::Read(latest),
        Ok(_) => Reader::Unknown(format!("the {node} drain's latest and epoch records disagree")),
        Err(why) => Reader::Unknown(why),
    }
}

/// Byte bound of one node-drain manifest read through the stat cache.
const MANIFEST_READ_MAX: u64 = 8 << 20;

fn read_one(path: &Path) -> Result<Option<Manifest>, String> {
    if std::fs::symlink_metadata(path).is_ok_and(|m| m.file_type().is_symlink()) {
        return Err(format!("{} is a symlink", path.display()));
    }
    let bytes = match fleetd_infra::filecache::read_bounded(path, MANIFEST_READ_MAX) {
        Ok(b) => b,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(format!("{} unreadable ({e})", path.display())),
    };
    let value = fleetd_infra::json::decode_strict(&bytes).map_err(|_| format!("{} does not read as one JSON object", path.display()))?;
    let m: Manifest = serde_json::from_value(value).map_err(|e| format!("{} is not a drain record ({e})", path.display()))?;
    if m.v != MANIFEST_V { return Err(format!("{} is drain record v{}, want v{MANIFEST_V}", path.display(), m.v)); }
    Ok(Some(m))
}

pub fn write(global: &Path, m: &Manifest) -> Result<(), String> {
    if !valid_node(&m.node) { return Err(format!("{:?} is not a node name", m.node)); }
    let dir = node_dir(global, &m.node);
    crate::home::create_private_dir(&dir).map_err(|e| format!("{}: {e}", dir.display()))?;
    let doc = serde_json::to_value(m).map_err(|e| e.to_string())?;
    crate::wake::write_atomic_json(&dir.join(format!("{}.json", m.epoch)), &doc)?;
    crate::wake::write_atomic_json(&dir.join("latest.json"), &doc)
}

/// The maintenance a rest record carries: `(node, gen)`, or None for any other rest.
pub fn maintenance_of(rest: &RestRecord) -> Option<(String, String)> {
    let m = rest.rest.get(MAINTENANCE)?.as_object()?;
    Some((m.get("node")?.as_str()?.to_owned(), m.get("gen")?.as_str()?.to_owned()))
}

/// What `fleet seat status` says of a standing maintenance rest.
pub fn status_phrase(rest: &RestRecord, now: f64) -> Option<String> {
    if crate::wake::rest::over(rest, now) { return None; }
    let (node, gen) = maintenance_of(rest)?;
    Some(format!("MAINTENANCE node {node} {gen}: 0 capacity until `fleet seat return --node {node}` proves it back"))
}

pub fn ours(rest: &Reader<RestRecord>, node: &str, gen: &str, rest_at: Option<f64>, now: f64) -> bool {
    let Reader::Read(r) = rest else { return false };
    !crate::wake::rest::over(r, now) && Some(r.at) == rest_at && maintenance_of(r).is_some_and(|(n, g)| n == node && g == gen)
}

/// What a drain reads about the node and its hub, from settings and the system, never a literal host.
#[derive(Debug, Clone, Default)]
pub struct Picking {
    /// The names this front's own node answers to (`fabd_node.host`, the kernel's host name, `hub`, `local`).
    pub here: Vec<String>,
    /// `seats.node_endpoint_families` (`node:family` words): node -> the seat families and providers whose model it serves.
    pub endpoint_families: BTreeMap<String, Vec<String>>,
}

/// The record fields a seat's own endpoint may be named in (a pi seat's `agent_cmd` carries its base URL).
const ENDPOINT_FIELDS: [&str; 4] = ["agent_cmd", "base_url", "endpoint", "upstream"];

fn field<'r>(record: &'r Map<String, Value>, k: &str) -> Option<&'r str> { record.get(k).and_then(Value::as_str).filter(|s| !s.is_empty()) }

/// `seats.node_endpoint_families` (`node:family` words) as node -> the seat families and providers it serves; a word
/// that does not read (`node:` or `:family` empty) names nothing.
pub fn endpoint_families(words: &[String]) -> BTreeMap<String, Vec<String>> {
    let mut out: BTreeMap<String, Vec<String>> = BTreeMap::new();
    for word in words {
        if let Some((node, family)) = word.split_once(':').filter(|(n, f)| !n.is_empty() && !f.is_empty()) {
            out.entry(node.to_owned()).or_default().push(family.to_owned());
        }
    }
    out
}

/// Whether `node`'s `seats.node_endpoint_families` words name the seat's family or provider.
fn words_serve(record: &Map<String, Value>, words: &[String]) -> bool {
    ["family", "provider"].iter().filter_map(|k| field(record, k)).any(|f| words.iter().any(|w| w == f))
}

/// The hosts the seat's endpoint fields name, lowercased: each `://<host>` followed by `:` or `/`.
fn endpoint_hosts(record: &Map<String, Value>) -> Vec<String> {
    let mut hosts = Vec::new();
    for text in ENDPOINT_FIELDS.iter().filter_map(|k| field(record, k)) {
        let text = text.to_ascii_lowercase();
        for (i, _) in text.match_indices("://") {
            let rest = &text[i + 3..];
            if let Some(end) = rest.find([':', '/']).filter(|&e| e > 0) { hosts.push(rest[..end].to_owned()); }
        }
    }
    hosts
}

/// Why `seat` is on `node`: `process` (its record's node, or none for the hub, is that node) or `endpoint` (its model is
/// served there: its family or provider in `seats.node_endpoint_families`, or an endpoint field naming `://<node>:` or
/// `://<node>/`), else None.
pub fn picked_by(record: &Map<String, Value>, node: &str, picking: &Picking) -> Option<&'static str> {
    let on = match crate::census::remote_node(&Value::Object(record.clone())) {
        Some(n) => n.eq_ignore_ascii_case(node),
        None => picking.here.iter().any(|h| h.eq_ignore_ascii_case(node)),
    };
    if on { return Some("process"); }
    let words = picking.endpoint_families.iter().find(|(n, _)| n.eq_ignore_ascii_case(node)).map(|(_, w)| w.as_slice()).unwrap_or(&[]);
    if words_serve(record, words) { return Some("endpoint"); }
    endpoint_hosts(record).iter().any(|h| h.eq_ignore_ascii_case(node)).then_some("endpoint")
}

/// Every node that serves the seat's model, lowercased: each node whose `seats.node_endpoint_families` words name its
/// family or provider, and each node its endpoint fields name. A loopback host or a bare address names no node (a local
/// gate routes on to somewhere the record does not say), so it never counts as a node the seat can route to.
pub fn serving_nodes(record: &Map<String, Value>, picking: &Picking) -> Vec<String> {
    let named = endpoint_hosts(record).into_iter().filter(|h| {
        let address = h.starts_with('[') || h.chars().all(|c| c.is_ascii_digit() || c == '.');
        !address && h != "localhost" && valid_node(h)
    });
    let mut nodes: Vec<String> = picking.endpoint_families.iter().filter(|(_, w)| words_serve(record, w)).map(|(n, _)| n.to_ascii_lowercase())
        .chain(named).collect();
    nodes.sort();
    nodes.dedup();
    nodes
}

/// Whether `other` rests while `node` is drained: `node` itself does; another node does while its maintenance hold
/// stands ([`Ports::hold`]: a gen, or none named) or its own seat drain still holds it ([`DRAINED`]). A hold or drain
/// record that does not read is UNKNOWN and counts as resting, so a seat is never kept on a guess (it parks, as before).
fn node_rests(ports: &mut dyn Ports, global: &Path, node: &str, other: &str) -> bool {
    if other.eq_ignore_ascii_case(node) || !valid_node(other) { return true; }
    if ports.hold(other) != NodeHold::None { return true; }
    match read_latest(global, other) {
        Reader::Absent => false,
        Reader::Read(m) => m.phase == DRAINED,
        Reader::Unknown(_) => true,
    }
}

/// The nodes serving the seat that do not rest while `node` is drained ([`serving_nodes`], [`node_rests`]); a seat picked
/// only by its endpoint parks only when this is empty. `rests` caches each node's answer for one drain.
fn routes_around(ports: &mut dyn Ports, global: &Path, node: &str, record: &Map<String, Value>, picking: &Picking, rests: &mut BTreeMap<String, bool>) -> Vec<String> {
    serving_nodes(record, picking).into_iter().filter(|n| {
        let rests_now = *rests.entry(n.clone()).or_insert_with(|| node_rests(ports, global, node, n));
        !rests_now
    }).collect()
}

/// `seats.node_return_order`'s tier for a seat: the first word whose comma-separated patterns match its name, project or
/// family (fnmatch); none matching is the longtail after every tier.
pub fn tier_of(seat: &str, record: &Map<String, Value>, order: &[String]) -> usize {
    let names: Vec<&str> = std::iter::once(seat).chain(["project", "family"].iter().filter_map(|k| record.get(*k).and_then(Value::as_str))).collect();
    order.iter().position(|tier| tier.split(',').map(str::trim).filter(|p| !p.is_empty())
        .any(|p| names.iter().any(|n| crate::recipe::fnmatch_case(n, p)))).unwrap_or(order.len())
}

/// The return order: by tier, a lead before the rest of its tier, then by name. Whether a seat leads is asked of its
/// project's team (`crate::duty::leads`), the record's role answering only where there is no team.
pub fn return_order(global: &Path, seats: &[String], records: &BTreeMap<String, Map<String, Value>>, order: &[String]) -> Vec<String> {
    let empty = Map::new();
    let mut keyed: Vec<(usize, bool, String)> = seats.iter().map(|s| {
        let rec = records.get(s).unwrap_or(&empty);
        (tier_of(s, rec, order), !crate::duty::leads(global, s, rec), s.clone())
    }).collect();
    keyed.sort();
    keyed.into_iter().map(|(_, _, s)| s).collect()
}

/// Select one tier in return order, charging every unproven start against the batch.
pub(crate) fn return_wave(ordered: &[String], checking: &[String], records: &BTreeMap<String, Map<String, Value>>, cfg: &Config) -> Vec<String> {
    let empty = Map::new();
    let tier = |seat: &str| tier_of(seat, records.get(seat).unwrap_or(&empty), &cfg.order);
    let Some(first) = ordered.first().map(|s| tier(s)) else { return Vec::new() };
    if checking.iter().any(|s| tier(s) < first) { return Vec::new(); }
    let room = cfg.batch.max(1).saturating_sub(checking.len());
    ordered.iter().take_while(|s| tier(s) == first).take(room).cloned().collect()
}

/// The acts a drain and a return need, bound to the duty in production and to a fake process table in a test.
pub trait Ports {
    /// The node's maintenance hold ([`node_hold`] over `seats.node_hold_dir`).
    fn hold(&mut self, node: &str) -> NodeHold;
    fn records(&mut self) -> Result<BTreeMap<String, Map<String, Value>>, String>;
    /// Whether the seat's process runs: Some(true) live, Some(false) gone, None UNKNOWN.
    fn live(&mut self, seat: &str, record: &Map<String, Value>) -> Option<bool>;
    fn rest(&mut self, seat: &str) -> Reader<RestRecord>;
    /// The resume recipe of a live seat, read before anything is changed.
    fn recipe(&mut self, seat: &str, record: &Map<String, Value>) -> Map<String, Value>;
    fn mark_rest(&mut self, seat: &str, because: &str, maintenance: Value) -> Result<RestRecord, String>;
    fn end_rest(&mut self, seat: &str, because: &str) -> Result<(), String>;
    /// Stop the seat at its turn end (the queued relaunch path); Ok names what was done.
    fn stop_at_turn_end(&mut self, seat: &str, record: &Map<String, Value>, force: bool) -> Result<String, String>;
    /// Stop a drained member at its turn end, naming the drain's own maintenance rest `(node, gen, rest_at)` so the
    /// live door can type `/exit` through that exact rest while still refusing any other hold.
    fn stop_drain_member(&mut self, seat: &str, record: &Map<String, Value>, force: bool, _node: &str, _gen: &str, _rest_at: Option<f64>) -> Result<String, String> {
        self.stop_at_turn_end(seat, record, force)
    }
    /// Start the seat again (its relaunch); Ok names what was done.
    fn start(&mut self, seat: &str) -> Result<String, String>;
    /// One look at the checks the recipe asks; empty when every one passes, else each failure named.
    fn check(&mut self, seat: &str, recipe: &Map<String, Value>, checks: &[String]) -> Vec<String>;
    fn now(&mut self) -> f64;
}

/// The settings a drain and a return run on.
#[derive(Debug, Clone, Default)]
pub struct Config {
    pub picking: Picking,
    pub order: Vec<String>,
    pub checks: Vec<String>,
    pub check_s: f64,
    /// Seats a look starts at once, within one tier.
    pub batch: usize,
}

/// What a verb did (or, dry, would do): one line a seat.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Report {
    pub lines: Vec<String>,
    /// A seat was held: the verb answers non-zero.
    pub failed: bool,
    pub manifest: Option<Manifest>,
}

fn read_or_refuse(global: &Path, node: &str) -> Result<Option<Manifest>, String> {
    match read_latest(global, node) {
        Reader::Read(m) => Ok(Some(m)),
        Reader::Absent => Ok(None),
        Reader::Unknown(why) => Err(format!("the {node} drain record is UNKNOWN ({why}); nothing was changed")),
    }
}

/// `fleet seat drain --node N`: pick the node's live seats, record each one's recipe, and rest it as maintenance of the
/// node's maintenance gen; the look queues each stop at its turn end. A seat another hand already rests is left alone; a
/// member of an earlier gen of this node still down is carried into this one with its recipe. `opened` is how the record
/// says it was opened ([`Manifest::opened`]).
#[allow(clippy::too_many_arguments)]
pub fn drain(ports: &mut dyn Ports, global: &Path, node: &str, asked: Option<&str>, because: &str, by: &str, cfg: &Config, force: bool, dry: bool, opened: Option<&str>) -> Result<Report, String> {
    if !valid_node(node) { return Err(format!("{node:?} is not a node name")); }
    let prev = read_or_refuse(global, node)?;
    let now = ports.now();
    // A hold without a usable gen does not stop a drain (it takes --gen or mints one); it stops the return, said here.
    let hold_now = ports.hold(node);
    // A return paused by the live hold (even before step() persists `held`) with no member CHECKING yields to a newer
    // drain; one still checking a started seat, or unpaused with members waiting, refuses until it finishes.
    if let Some(p) = prev.as_ref().filter(|m| {
        m.return_active()
            && (m.members.iter().any(|x| x.state == CHECKING)
                || return_refusal(node, &m.gen, &hold_now).is_none())
    }) {
        return Err(format!("a return of {node} is under way (gen {}); `fleet seat return --node {node} --status` follows it, and a drain waits for it to finish", p.gen));
    }
    let (hold, unversioned) = match hold_now {
        NodeHold::Gen(g) => (Some(g), None),
        NodeHold::None => (None, None),
        NodeHold::Unversioned(said) => (None, Some(format!("{node}'s maintenance hold names no drain gen ({said})"))),
        NodeHold::Unprojected(why) => (None, Some(why)),
        NodeHold::Unreadable(why) => return Err(format!("{why}; nothing was rested")),
    };
    let (gen, minted) = match (asked, hold) {
        (Some(a), Some(h)) if a != h => return Err(format!("--gen {a} is not {node}'s maintenance hold gen {h} (fab maint): a seat drain shares the node's gen; nothing was rested")),
        (Some(a), _) => (a.to_owned(), false),
        (None, Some(h)) => (h, false),
        (None, None) => (format!("s{}", (now * 1000.0) as u64), true),
    };
    if !valid_gen(&gen) { return Err(format!("{gen:?} is not a gen; nothing was rested")); }
    let records = ports.records()?;
    // records() can omit an unreadable register entry. Before re-marking even the first seat,
    // make sure the replacement can account for every outstanding rest. Otherwise latest.json
    // would forget an old-generation rest and clearing the marker could never bring it back.
    // Still check ownership again at the point of use: a different hand's rest must stand.
    if let Some(prior) = &prev {
        for member in prior.down() {
            let seat = &member.seat;
            let rest = ports.rest(seat);
            if let Reader::Unknown(why) = &rest {
                return Err(format!("{seat}: cannot carry gen {} because its rest does not read ({why}); nothing was changed", prior.gen));
            }
            if !records.contains_key(seat) && ours(&rest, node, &prior.gen, member.rest_at, now) {
                return Err(format!("{seat}: cannot carry gen {} without its seat record; nothing was changed", prior.gen));
            }
        }
    }
    let epoch = epoch_of(node, &gen);
    let mut report = Report::default();
    if let Some(said) = &unversioned {
        report.lines.push(format!("  note: {said}; a return waits until no hold stands or the hold names drain_gen={gen}"));
    }
    report.lines.insert(0, format!("fleet seat drain --node {node}: gen {gen} (epoch {epoch}){}{}", if minted { "; no maintenance hold of the node names a gen and no --gen was given, so this one was minted" } else { "" }, if dry { " - plan, nothing changed" } else { "" }));
    let mut members: Vec<Member> = Vec::new();
    let mut stayed: BTreeMap<String, String> = BTreeMap::new();
    let mut rests: BTreeMap<String, bool> = BTreeMap::new();
    for (seat, record) in &records {
        let carried = prev.as_ref().and_then(|m| m.member(seat)).filter(|m| m.state != RETURNED && m.state != LEFT).cloned();
        let fresh = picked_by(record, node, &cfg.picking);
        let Some(picked) = fresh.map(str::to_owned).or_else(|| carried.as_ref().map(|c| c.picked.clone())) else { continue };
        let rest = ports.rest(seat);
        let mine = carried.as_ref().is_some_and(|c| prev.as_ref().is_some_and(|p| ours(&rest, node, &p.gen, c.rest_at, now)));
        // A seat picked only by its endpoint parks only when every node that serves it rests; one another node still
        // serves routes around this one and stays (a seat still under this drain's own rest is carried, never dropped).
        if fresh == Some("endpoint") && !mine {
            let live = routes_around(ports, global, node, record, &cfg.picking, &mut rests);
            if !live.is_empty() {
                let why = format!("also served from {}, which does not rest; a seat picked by its endpoint parks only when every node that serves it rests", live.join(", "));
                report.lines.push(format!("  {seat} ({picked}): {STAYED} - {why}"));
                stayed.insert(seat.clone(), why);
                continue;
            }
        }
        match &rest {
            Reader::Unknown(why) => {
                report.lines.push(format!("  {seat} ({picked}): HELD - its rest record does not read ({why}); not rested"));
                report.failed = true;
                continue;
            }
            Reader::Read(r) if !crate::wake::rest::over(r, now) && !mine => {
                report.lines.push(format!("  {seat} ({picked}): left alone - {}", crate::wake::rest::phrase_named(r, &crate::wake::rest::owner_names(global))));
                continue;
            }
            _ => {}
        }
        let live = ports.live(seat, record);
        if !mine && live == Some(false) {
            report.lines.push(format!("  {seat} ({picked}): left alone - its process does not run, so there is nothing to stop or bring back"));
            continue;
        }
        // A seat whose rest is still this drain's own (mine) is carried even when whether its process runs is UNKNOWN
        // (an incomplete census, mid-reboot — the very hour a drain exists for): its open-ended maintenance rest stands
        // either way, and dropping it here strands that rest — no later return names it, so nothing ever ends it.
        if live.is_none() && !mine {
            report.lines.push(format!("  {seat} ({picked}): HELD - whether its process runs is UNKNOWN; not rested"));
            report.failed = true;
            continue;
        }
        let recipe = match &carried { Some(c) if mine => c.recipe.clone(), _ => ports.recipe(seat, record) };
        let stop = if live == Some(true) { STOP_PENDING.to_owned() } else { carried.as_ref().map_or_else(|| "already stopped".to_owned(), |c| c.stop.clone()) };
        let reason = format!("maintenance {node} {gen}: {because}");
        let mut member = Member { seat: seat.clone(), picked: picked.clone(), rest_at: None, recipe, stop, state: HELD_DOWN.to_owned(), started_at: None, why: None };
        if dry {
            let does = if live == Some(true) { "and stop it at its turn end" } else { "(already stopped)" };
            report.lines.push(format!("  {seat} ({picked}): would rest it (\"{reason}\"), record its recipe {does}"));
            members.push(member);
            continue;
        }
        match ports.mark_rest(seat, &reason, json!({"node": node, "gen": gen, "epoch": epoch})) {
            Ok(r) => member.rest_at = Some(r.at),
            Err(why) => {
                report.lines.push(format!("  {seat} ({picked}): HELD - its rest did not write ({why})"));
                report.failed = true;
                continue;
            }
        }
        let stop = if member.stop == STOP_PENDING { "queued at its turn end by the seat waker's next look" } else { member.stop.as_str() };
        report.lines.push(format!("  {seat} ({picked}): rested (\"{reason}\"); recipe recorded; stop: {stop}"));
        members.push(member);
    }
    if members.is_empty() && stayed.is_empty() { report.lines.push(format!("  no live seat runs on {node} or is served from it")); }
    let manifest = Manifest { v: MANIFEST_V, node: node.to_owned(), gen: gen.clone(), epoch: epoch.clone(), because: because.to_owned(), by: by.to_owned(), at: now,
        phase: DRAINED.to_owned(), force, return_by: None, opened: opened.map(str::to_owned), held: None, members, stayed };
    if !dry {
        write(global, &manifest).map_err(|why| format!("{}; the drain record did not write ({why}), so no stop is queued and no return knows these rests; `fleet seat rest <seat> --end` ends each by hand", report.lines.join(" | ")))?;
        report.lines.push(format!("  record: {}", node_dir(global, node).join(format!("{epoch}.json")).display()));
        report.lines.push(format!("  back: fleet seat return --node {node}   (gen {gen})"));
    }
    report.manifest = Some(manifest);
    Ok(report)
}

/// `fleet seat return --node N [--gen G]`: ask the look to bring the drain's seats back, in order. A gen other than the
/// drain record's, or a node hold naming another gen, is refused (a stale return never clears a newer drain). A failed
/// member is retried.
pub fn request_return(ports: &mut dyn Ports, global: &Path, node: &str, asked: Option<&str>, by: &str, cfg: &Config, dry: bool) -> Result<Report, String> {
    if !valid_node(node) { return Err(format!("{node:?} is not a node name")); }
    let Some(mut m) = read_or_refuse(global, node)? else { return Err(format!("no drain of {node} is recorded, so there is nothing to return")) };
    if let Some(g) = asked.filter(|g| *g != m.gen) {
        return Err(format!("gen {g} is stale: {node}'s latest seat drain is gen {} ({}), and returning another would clear a newer drain; nothing was changed", m.gen, m.epoch));
    }
    if let Some(why) = return_refusal(node, &m.gen, &ports.hold(node)) {
        return Err(format!("{why}; nothing was changed"));
    }
    let records = ports.records()?;
    let down: Vec<String> = m.down().map(|x| x.seat.clone()).collect();
    let mut report = Report::default();
    report.lines.push(format!("fleet seat return --node {node}: gen {} (epoch {}), {} seat(s) down{}", m.gen, m.epoch, down.len(), if dry { " - plan, nothing changed" } else { "" }));
    let now = ports.now();
    let empty = Map::new();
    for (i, seat) in return_order(global, &down, &records, &cfg.order).iter().enumerate() {
        let tier = tier_of(seat, records.get(seat).unwrap_or(&empty), &cfg.order);
        let member = m.member(seat).cloned().unwrap_or_default();
        let held = !ours(&ports.rest(seat), node, &m.gen, member.rest_at, now);
        let note = if held { " - its maintenance rest changed since the drain, so it is left to that hold" } else if member.state == FAILED { " - retried after its failed check" } else { "" };
        report.lines.push(format!("  {}. {seat} (tier {}){note}", i + 1, tier + 1));
    }
    if dry {
        report.manifest = Some(m);
        return Ok(report);
    }
    m.held = None;
    if down.is_empty() {
        m.phase = RETURNED.to_owned();
    } else {
        for member in m.members.iter_mut().filter(|x| x.state == FAILED) {
            member.state = HELD_DOWN.to_owned();
            member.started_at = None;
        }
        m.phase = RETURNING.to_owned();
        m.return_by = Some(by.to_owned());
    }
    write(global, &m)?;
    report.lines.push(format!("  the seat waker starts them at its next look (bones.seat_wake.look_s), {} at once a tier, and checks {} within seats.node_return_check_s {}s; `fleet seat return --node {node} --status` follows it", cfg.batch.max(1), cfg.checks.join(", "), cfg.check_s));
    report.manifest = Some(m);
    Ok(report)
}

/// The record's members, one line each, for `--status`.
pub fn status_lines(m: &Manifest) -> Vec<String> {
    let from = if m.opened.as_deref() == Some(OPENED_BY_HOLD) { ", opened from its hold marker (returned when it clears)" } else { "" };
    let mut lines = vec![format!("{}: gen {} ({}), phase {}, drained by {} because {}{from}", m.node, m.gen, m.epoch, m.phase, m.by, m.because)];
    for x in &m.members {
        let why = x.why.as_deref().map(|w| format!(" - {w}")).unwrap_or_default();
        lines.push(format!("  {} ({}): {}; stop: {}{why}", x.seat, x.picked, x.state, x.stop));
    }
    lines.extend(m.stayed.iter().map(|(seat, why)| format!("  {seat} (endpoint): {STAYED} - {why}")));
    lines
}

/// Every node whose latest drain has work for a look: one listdir of `.state/node-drain` at rest.
pub fn nodes_with_work(global: &Path) -> Vec<String> {
    let Ok(dir) = std::fs::read_dir(global.join(".state").join(DIR)) else { return Vec::new() };
    let mut nodes: Vec<String> = dir.flatten().filter_map(|e| e.file_name().to_str().map(str::to_owned)).filter(|n| valid_node(n))
        .filter(|n| matches!(read_latest(global, n), Reader::Read(m) if m.has_work())).collect();
    nodes.sort();
    nodes
}

/// The nodes a look follows the hold of ([`follow_hold`]): each marker under `holds`, and each drain a marker opened that is still
/// drained (its marker may be gone). Empty when `holds` does not list: fab's projection is opt-in, so no hold is known.
pub fn nodes_to_follow(global: &Path, holds: &Path) -> Vec<String> {
    let Ok(markers) = std::fs::read_dir(holds) else { return Vec::new() };
    let named = |e: std::fs::DirEntry| e.file_name().to_str().map(str::to_owned).filter(|n| valid_node(n));
    let mut nodes: std::collections::BTreeSet<String> = markers.flatten().filter_map(named).collect();
    if let Ok(drains) = std::fs::read_dir(global.join(".state").join(DIR)) {
        nodes.extend(drains.flatten().filter_map(named)
            .filter(|n| matches!(read_latest(global, n), Reader::Read(m) if m.phase == DRAINED && m.opened.as_deref() == Some(OPENED_BY_HOLD))));
    }
    nodes.into_iter().collect()
}

/// One look at a node's hold marker, as the seat waker `by`: a hold naming a drain gen not yet drained opens that gen's
/// seat drain when the node's latest drain is returned, or is one a marker opened that is still drained (a newer gen
/// supersedes it and carries its seats) or whose return is no longer active (settled with seats failed, or paused by
/// the hold with no member checking: the new gen carries the down seats and re-drains any already returned); a
/// drain already of that gen is left, so a look never opens it twice. With no hold standing, a drain the marker opened
/// is returned, as `fleet seat return --node N`. A hand drain (never touched while open), a plain hold (no gen), a marker
/// that does not read and an unprojected marker directory change nothing. -> what changed.
pub fn follow_hold(ports: &mut dyn Ports, global: &Path, node: &str, by: &str, cfg: &Config) -> Vec<String> {
    let latest = match read_latest(global, node) { Reader::Read(m) => Some(m), Reader::Absent => None, Reader::Unknown(_) => return Vec::new() };
    let said = |what: &str, done: Result<Report, String>| match done {
        Ok(report) => report.lines.iter().map(|l| format!("{node} hold marker {what}: {}", l.trim())).collect(),
        Err(why) => vec![format!("{node} hold marker {what}: refused - {why}")],
    };
    match ports.hold(node) {
        NodeHold::Gen(gen) => {
            let open = match &latest {
                None => true,
                Some(m) if m.gen == gen => false,
                Some(m) if m.phase == RETURNED => true,
                Some(m) if m.opened.as_deref() != Some(OPENED_BY_HOLD) => false,
                Some(m) if m.phase == DRAINED => true,
                Some(m) => !m.return_active(),
            };
            if !open { return Vec::new(); }
            let because = format!("its maintenance hold marker names drain_gen={gen} ({KEY_HOLD_DIR})");
            said("drain", drain(ports, global, node, Some(&gen), &because, by, cfg, false, false, Some(OPENED_BY_HOLD)))
        }
        NodeHold::None => match latest.filter(|m| m.phase == DRAINED && m.opened.as_deref() == Some(OPENED_BY_HOLD)) {
            Some(m) => said("cleared, return", request_return(ports, global, node, Some(&m.gen), by, cfg, false)),
            None => Vec::new(),
        },
        NodeHold::Unversioned(_) | NodeHold::Unprojected(_) | NodeHold::Unreadable(_) => Vec::new(),
    }
}

/// One look at a node's drain: queue each pending stop; on a return, prove the started seats, then start the next tier's
/// seats whose rest is still this generation's. -> what changed, one line a seat.
pub fn step(ports: &mut dyn Ports, global: &Path, node: &str, cfg: &Config) -> Vec<String> {
    let mut m = match read_latest(global, node) { Reader::Read(m) => m, _ => return Vec::new() };
    let (gen, epoch, force) = (m.gen.clone(), m.epoch.clone(), m.force);
    let mut said = Vec::new();
    let Ok(records) = ports.records() else { return said };
    let now = ports.now();
    if m.phase == DRAINED {
        for x in m.members.iter_mut().filter(|x| x.state == HELD_DOWN && x.stop.starts_with(STOP_PENDING)) {
            let Some(record) = records.get(&x.seat) else { continue };
            // A process that ended on its own (or by the reboot) needs no stop; one still live is stopped at its turn end.
            let stop = match ports.live(&x.seat, record) {
                Some(false) => "already stopped".to_owned(),
                _ => match ports.stop_drain_member(&x.seat, record, force, node, &gen, x.rest_at) {
                    Ok(done) => done,
                    Err(why) => format!("{STOP_PENDING}: {why}"),
                },
            };
            if stop != x.stop {
                said.push(format!("{} (drain {node} {gen}): stop {stop}", x.seat));
                x.stop = stop;
            }
        }
    }
    if m.phase == RETURNING {
        for x in m.members.iter_mut().filter(|x| x.state == CHECKING) {
            let failures = ports.check(&x.seat, &x.recipe, &cfg.checks);
            if failures.is_empty() {
                x.state = RETURNED.to_owned();
                x.why = None;
                said.push(format!("{} (return {node} {gen}): back; checks passed ({})", x.seat, cfg.checks.join(", ")));
            } else if now - x.started_at.unwrap_or(now) >= cfg.check_s {
                let why = format!("not back within seats.node_return_check_s {}s: {}", cfg.check_s, failures.join("; "));
                fail(ports, x, node, &gen, &epoch, &why, &mut said);
            }
        }
        let down: Vec<String> = m.members.iter().filter(|x| x.state == HELD_DOWN).map(|x| x.seat.clone()).collect();
        let checking: Vec<String> = m.members.iter().filter(|x| x.state == CHECKING).map(|x| x.seat.clone()).collect();
        let ordered = return_order(global, &down, &records, &cfg.order);
        // A HOLD THAT IS NOT THIS DRAIN'S STARTS NOTHING: a newer or unversioned hold taken after the return was asked
        // (a replacement maintenance) keeps every seat not yet started down, said once.
        let refusal = if ordered.is_empty() { None } else { return_refusal(node, &gen, &ports.hold(node)) };
        if refusal != m.held {
            if let Some(why) = &refusal { said.push(format!("{node} {gen}: return paused - {why}")); } else if m.held.is_some() { said.push(format!("{node} {gen}: return resumes")); }
            m.held = refusal.clone();
        }
        // A tier starts once every earlier tier is settled: none of its seats is still checking.
        if refusal.is_none() {
            for seat in &return_wave(&ordered, &checking, &records, cfg) {
                let Some(x) = m.members.iter_mut().find(|x| &x.seat == seat) else { continue };
                let rest = ports.rest(seat);
                if !ours(&rest, node, &gen, x.rest_at, now) {
                    let why = match &rest {
                        Reader::Read(r) if !crate::wake::rest::over(r, now) => format!("its rest changed since the drain ({}); that hold stands", crate::wake::rest::phrase_named(r, &crate::wake::rest::owner_names(global))),
                        Reader::Unknown(w) => format!("its rest record does not read ({w})"),
                        _ => "its maintenance rest was ended by another hand".to_owned(),
                    };
                    said.push(format!("{seat} (return {node} {gen}): left - {why}"));
                    x.state = LEFT.to_owned();
                    x.why = Some(why);
                    continue;
                }
                if let Err(why) = ports.end_rest(seat, &format!("return --node {node} {gen}")) {
                    said.push(format!("{seat} (return {node} {gen}): waits - its rest did not end ({why})"));
                    x.why = Some(format!("its rest did not end ({why})"));
                    continue;
                }
                match ports.start(seat) {
                    Ok(started) => {
                        said.push(format!("{seat} (return {node} {gen}): started - {started}"));
                        x.state = CHECKING.to_owned();
                        x.started_at = Some(now);
                        x.why = None;
                    }
                    Err(why) => fail(ports, x, node, &gen, &epoch, &format!("its relaunch was refused: {why}"), &mut said),
                }
            }
        }
        if m.down().next().is_none() {
            m.phase = RETURNED.to_owned();
            said.push(format!("{node} {gen}: every seat is back"));
        }
    }
    if !said.is_empty() {
        if let Err(why) = write(global, &m) { said.push(format!("{node} {gen}: its drain record did not write ({why})")); }
    }
    said
}

/// A member that did not come back: rested again under this generation with its failure named, so it stays in
/// maintenance at zero capacity until the return is asked again.
fn fail(ports: &mut dyn Ports, x: &mut Member, node: &str, gen: &str, epoch: &str, why: &str, said: &mut Vec<String>) {
    x.state = FAILED.to_owned();
    x.started_at = None;
    let reason = format!("maintenance {node} {gen}: return check failed: {why}");
    let again = ports.mark_rest(&x.seat, &reason, json!({"node": node, "gen": gen, "epoch": epoch}));
    let why = match again {
        Ok(r) => {
            x.rest_at = Some(r.at);
            why.to_owned()
        }
        Err(e) => format!("{why}; and its maintenance rest did not write again ({e})"),
    };
    said.push(format!("{} (return {node} {gen}): STAYS IN MAINTENANCE - {why}", x.seat));
    x.why = Some(why);
}

#[cfg(test)]
mod tests {
    use super::*;

    /// danger: false-green: uncached node-drain reads re-read latest + epoch manifests on every /health draw
    #[test]
    fn read_latest_serves_settled_manifests_from_cache_and_refuses_symlinks() {
        let root = std::env::temp_dir().join(format!(
            "g5-nodedrain-cache-{}-{}",
            std::process::id(),
            std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_nanos())
        ));
        let _ = std::fs::remove_dir_all(&root);
        let m = Manifest {
            v: MANIFEST_V,
            node: "node-a".into(),
            gen: "g1".into(),
            epoch: epoch_of("node-a", "g1"),
            because: "p".repeat(32 * 1024),
            by: "owner".into(),
            at: 1_800_000_000.0,
            phase: DRAINED.into(),
            ..Default::default()
        };
        write(&root, &m).unwrap();
        let dir = node_dir(&root, "node-a");
        let settled = fleetd_infra::time::advance_test_clock(std::time::Duration::from_secs(3));
        assert!(matches!(read_latest(&root, "node-a"), Reader::Read(_)));

        #[cfg(target_os = "linux")]
        {
            let b = fleetd_infra::proc::thread_read_bytes().expect("rchar");
            let second = read_latest(&root, "node-a");
            let d = fleetd_infra::proc::thread_read_bytes().expect("rchar").saturating_sub(b);
            assert!(matches!(second, Reader::Read(_)));
            assert!(d < 4096, "warm nodedrain::read_latest must serve settled files from cache (rchar={d})");
        }

        drop(settled);
        // Symlinked latest.json must fail closed (Reader::Unknown).
        let latest = dir.join("latest.json");
        let outside = root.join("outside.json");
        std::fs::rename(&latest, &outside).unwrap();
        std::os::unix::fs::symlink(&outside, &latest).unwrap();
        assert!(matches!(read_latest(&root, "node-a"), Reader::Unknown(_)));
        let _ = std::fs::remove_dir_all(&root);
    }
}
