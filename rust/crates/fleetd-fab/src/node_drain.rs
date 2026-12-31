//! `fab node drain|maintain|return`: a node's maintenance hold bound to a drain generation, on the one record every
//! placement already reads (`StoreSnapshot::node_holds`, the hold `fab maint` sets).
//!
//! Plain holds of several setters stand together too: `StoreSnapshot::node_holds` has the strictest (a power or
//! reboot transition, a drain, maintenance, then a desk user's reserve), which is the one every reader meets, and
//! `StoreSnapshot::under_holds` the others, each with its own reason and end. Each is set, renewed and cleared by
//! its own reason prefix ([`stand`], [`end`]), and when the strictest ends the next rises ([`rise`]).

use crate::store::{BookingState, JobRecord, JobState, NodeHold, StoreSnapshot};
use crate::{FabConfig, FabError};
use serde_json::{json, Value};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

/// `NodeHold.extra` key: the drain generation that set the hold.
pub const GEN_KEY: &str = "drain_gen";
/// `NodeHold.extra` key: `drain` (a hold with `node.drain_ttl_s`), `maintain` (no expiry) or `red` (a RED hold, above).
pub const KIND_KEY: &str = "drain_kind";
pub const FROM_KEY: &str = "hold_from";
/// A hold reason's owner tag: a hold set for a person (`fab maint HOST HOURS 'owner: ...'`). A clear with no prefix
/// ends one early only for the seat that set it; anyone else names it with --if-reason-prefix.
pub const OWNER_PREFIX: &str = "owner:";
/// Job submit field (kept in `JobRecord.extra`): this job is the return canary of that drain generation.
pub const CANARY_KEY: &str = "drain_canary";
/// How far a node's clock may stand from the hub's when it returns to work.
const CLOCK_OFF_MAX_S: i64 = 60;
/// The tag a projected marker line ends with: only a marker carrying it is fabd's to rewrite or remove.
pub const MARKER_TAG: &str = "[fabd node hold]";
pub const NO_END_S: u64 = 253_402_300_799;

/// The settings a drain and a return read, each with its default (`node.*`, live via config.set).
pub const SETTINGS: &[(&str, &str)] = &[
    (crate::engine::drive_wear::BAR, "a drive that would last fewer months than this at the last week's writes is told of, once (engine::drive_wear)"),
    ("node.drain_wait_s", "how long `fab node drain` waits for the node's running jobs to finish before it returns (the hold stays)"),
    ("node.drain_poll_s", "how often `fab node drain` and `fab node return` read the node while they wait"),
    ("node.drain_ttl_s", "how long a `fab node drain` hold lasts before it ends by itself (`fab node maintain`: never)"),
    ("node.red_hold_ttl_s", "how long a RED hold (`fab node drain --red-hold`, land and gate work only) lasts before it ends by itself"),
    ("node.return_canary_command", "the canary job `fab node return` and a planned restart place on the node, argv: exit 0 when the node has what every job needs"),
    ("node.return_canary_cores", "the canary job's cores"),
    ("node.return_canary_wait_s", "how long `fab node return` waits for its canary to finish"),
    ("node.maint_marker_check_s", "how often fabd rereads the markers it projects even when no hold changed, so one deleted or edited by hand comes back"),
    ("node.maint_marker_dir", "where fabd writes each held node's maintenance marker from its hold record, every round (<dir>/<host>: '<expiry> [drain_gen=<G>] <reason> (by <holder>) [fabd node hold]', the format fab-suite, hw-vitals, box-booking and disk-watch read; live: ~/.fab/fab-maint); empty: none, the default, so a test's fabd never writes the operator's markers"),
];

/// The canary: that it ran and ended proves the node answers and its runner works, and it reads the rest every job needs.
/// The hot store: a room on the root disk, below a path /etc/fstab mounts something at, says that mount is missing. A room
/// is often bound to another name, so its path on the disk is the mount table's.
/// Memory: no memory controller has counted an uncorrected error since the boot (a node without ECC reads none).
/// The clock is the probe's to read ([`refuse_return`]).
const RETURN_CANARY: &str = r##"r=$(realpath -- "$FAB_JOB_SCRATCH") || exit 1
if [ -r /etc/fstab ] && [ "$(stat -c %d -- "$r")" = "$(stat -c %d /etc/fstab)" ]; then
  at=$(awk -v p="$r/" '{ m = $5; sub("/$", "", m); if (index(p, m "/") == 1 && length(m) >= n) { n = length(m); t = $4; sub("/$", "", t); t = t substr(p, n + 1) } } END { print t }' /proc/self/mountinfo)
  while read -r d m _ o _; do
    case "$d,$o" in '#'*|*noauto*) continue;; esac
    case "$m" in /?*) case "$at" in "$m"/*) echo "the hot store is not mounted: $m"; exit 1;; esac;; esac
  done </etc/fstab
fi
for f in /sys/devices/system/edac/m?/m?[0-9]*/ue_count; do
  [ ! -e "$f" ] || [ "$(cat "$f")" = 0 ] || { echo "bad memory: $f reads $(cat "$f")"; exit 1; }
done"##;

fn default_of(key: &str) -> Value {
    match key {
        "node.drain_wait_s" => json!(1800),
        crate::engine::drive_wear::BAR => json!(crate::engine::drive_wear::BAR_DEFAULT),
        "node.drain_poll_s" => json!(30),
        "node.drain_ttl_s" => json!(4 * 3600),
        "node.red_hold_ttl_s" => json!(6 * 3600),
        "node.return_canary_command" => json!(["bash", "-c", RETURN_CANARY]),
        "node.return_canary_cores" => json!(1),
        "node.return_canary_wait_s" => json!(900),
        "node.maint_marker_check_s" => json!(30),
        _ => json!(""),
    }
}

/// A drain setting: the live value (config.set), else the config file's, else its default.
pub fn setting(snap: &StoreSnapshot, config: &FabConfig, key: &str) -> Value {
    snap.settings.get(key).or_else(|| config.extra.get(key)).cloned().unwrap_or_else(|| default_of(key))
}

/// Every drain setting as one object, for the client that waits and places the canary.
pub fn settings_doc(snap: &StoreSnapshot, config: &FabConfig) -> Value {
    Value::Object(SETTINGS.iter().map(|(k, _)| ((*k).to_owned(), setting(snap, config, k))).collect())
}

/// The drain generation that set `hold`, or None for a plain `fab maint` (or power, or reboot) hold.
pub fn gen_of(hold: &NodeHold) -> Option<&str> {
    hold.extra.get(GEN_KEY).and_then(Value::as_str).filter(|g| !g.is_empty())
}

/// `hold` is in force at `now`.
pub fn live(hold: &NodeHold, now: u64) -> bool {
    hold.expires_ms.is_none_or(|e| e > now)
}

/// `hold` is a RED hold: it fences land and gate work only.
pub fn is_red(hold: &NodeHold) -> bool {
    hold.extra.get(KIND_KEY).and_then(Value::as_str) == Some(RED_KIND)
}

/// Every hold in force on `host`: its one maintenance hold (`node_holds`) and its RED hold.
pub fn holds_on<'a>(snap: &'a StoreSnapshot, host: &str, now: u64) -> impl Iterator<Item = &'a NodeHold> + 'a {
    [plain(snap, host, now), snap.red_holds.get(host)].into_iter().flatten().filter(move |h| live(h, now))
}

/// The plain hold in force on `host`: its `node_holds` one, or from that one's end until the next dispatch pass moves it up
/// ([`rise`]) the first live one under it.
pub fn plain<'a>(snap: &'a StoreSnapshot, host: &str, now: u64) -> Option<&'a NodeHold> {
    snap.node_holds.get(host).into_iter().chain(snap.under_holds.get(host).into_iter().flatten()).find(|h| live(h, now))
}

/// The hold in force on `host` that `fab node return` ends: its RED hold, else its one other hold.
pub fn returnable<'a>(snap: &'a StoreSnapshot, host: &str, now: u64) -> Option<&'a NodeHold> {
    holds_on(snap, host, now).max_by_key(|h| is_red(h))
}

/// Whether `hold` is a desk user's reserve (crate::reserves::is_game_hold), by the site's reserve table.
pub fn is_reserve(snap: &StoreSnapshot, config: &FabConfig, hold: &NodeHold) -> bool {
    crate::reserves::Policy::read(&snap.settings, &config.extra).is_game_hold(hold)
}

/// How much a plain hold keeps off its node; the strictest of a node's stands in `node_holds`.
pub(crate) fn strictness(hold: &NodeHold, reserve: bool) -> u8 {
    if hold.reason.starts_with(crate::node_lifecycle::POWER_HOLD_PREFIX) || hold.reason.starts_with("node-reboot:") { 3 }
    else if gen_of(hold).is_some() { 2 } else { u8::from(!reserve) }
}

/// Set the plain hold `hold` on its node: in place of the first of the node's holds `own` names, else beside them all.
pub fn stand(snap: &mut StoreSnapshot, config: &FabConfig, hold: NodeHold, own: impl Fn(&NodeHold) -> bool, now: u64) -> Option<NodeHold> {
    let host = hold.host.clone();
    let mut all: Vec<NodeHold> = snap.node_holds.remove(&host).into_iter().chain(snap.under_holds.remove(&host).unwrap_or_default())
        .filter(|h| live(h, now)).collect();
    let replaced = match all.iter().position(own) {
        Some(i) => Some(std::mem::replace(&mut all[i], hold)),
        None => { all.push(hold); None }
    };
    let policy = crate::reserves::Policy::read(&snap.settings, &config.extra);
    // A stable sort: among equals the older stays first, so a renewal never moves the hold a reader meets.
    all.sort_by_key(|h| std::cmp::Reverse(strictness(h, policy.is_game_hold(h))));
    let mut all = all.into_iter();
    snap.node_holds.extend(all.next().map(|h| (host.clone(), h)));
    let under: Vec<NodeHold> = all.collect();
    if !under.is_empty() { snap.under_holds.insert(host, under); }
    replaced
}

/// End the strictest of `host`'s plain holds that `own` names; the next one rises.
pub fn end(snap: &mut StoreSnapshot, host: &str, own: impl Fn(&NodeHold) -> bool, now: u64) -> Option<NodeHold> {
    if snap.node_holds.get(host).is_some_and(&own) {
        let ended = snap.node_holds.remove(host);
        rise(snap, host, now);
        return ended;
    }
    let under = snap.under_holds.get_mut(host)?;
    let ended = under.iter().position(own).map(|i| under.remove(i));
    if under.is_empty() { snap.under_holds.remove(host); }
    ended
}

/// Where `host`'s plain hold has ended, the strictest of those under it takes its place. Whether anything moved.
pub fn rise(snap: &mut StoreSnapshot, host: &str, now: u64) -> bool {
    if snap.node_holds.get(host).is_some_and(|h| live(h, now)) { return false; }
    let Some(under) = snap.under_holds.remove(host) else { return false };
    let mut under = under.into_iter().filter(|h| live(h, now));
    if let Some(next) = under.next() { snap.node_holds.insert(host.to_owned(), next); }
    let rest: Vec<NodeHold> = under.collect();
    if !rest.is_empty() { snap.under_holds.insert(host.to_owned(), rest); }
    true
}

/// The hold `end` with `own` would take off `host`, without taking it: its strictest plain hold `own` names, else the first under it `own` names — end's own order.
pub fn pick<'a>(snap: &'a StoreSnapshot, host: &str, own: &dyn Fn(&NodeHold) -> bool) -> Option<&'a NodeHold> {
    if snap.node_holds.get(host).is_some_and(own) {
        return snap.node_holds.get(host);
    }
    snap.under_holds.get(host).and_then(|u| u.iter().find(|h| own(h)))
}

/// The `from` a hold op carries (`params["from"]`, what the caller's client says of itself: its seat and session),
/// sanitized as node.book's is (engine.rs): two names, each at most 200 chars.
pub fn caller_from(params: &Value) -> Value {
    let from: serde_json::Map<String, Value> = ["seat", "session"].iter()
        .filter_map(|k| Some(((*k).to_owned(), json!(params["from"].get(*k)?.as_str()?.chars().take(200).collect::<String>()))))
        .collect();
    Value::Object(from)
}

pub fn record_from(global: Option<&Path>, hold: &mut NodeHold, from: &Value) {
    let normalized = crate::seat_lineage::normalize_from(global, from.clone());
    if normalized.as_object().is_some_and(|o| !o.is_empty()) {
        hold.extra.insert(FROM_KEY.to_owned(), normalized);
    }
}

/// The seat or session asking now (`from`) is the one that set `hold`: its recorded `hold_from` names it (resolved
/// through seat rename lineage). One login is every seat's: the seat, not the holder, tells them apart.
pub fn asked_by_setter(global: Option<&Path>, hold: &NodeHold, from: &Value) -> bool {
    crate::seat_lineage::same_from(global, hold.extra.get(FROM_KEY), from)
}

pub fn person(from: &Value) -> bool {
    ["seat", "session"].iter().all(|k| from.get(*k).and_then(Value::as_str).is_none_or(|v| v.is_empty()))
}

/// `hold` is tagged for a person (`owner:`): a clear with no prefix ends it early only for the seat that set it.
pub fn owner_tagged(hold: &NodeHold) -> bool {
    crate::node_lifecycle::display_maint_reason(&hold.reason).starts_with(OWNER_PREFIX)
}

#[allow(clippy::too_many_arguments)]
pub fn journal(config: &FabConfig, op: &str, host: &str, actor: &str, from: &Value, ended: &[NodeHold], new_reason: Option<&str>, now: u64) {
    let ended: Vec<Value> = ended.iter().map(|h| {
        let mut row = json!({
            "reason": crate::node_lifecycle::display_maint_reason(&h.reason),
            "minutes_left": h.expires_ms.map(|e| e.saturating_sub(now) / 60_000),
            "holder": h.holder,
        });
        if let Some(f) = h.extra.get(FROM_KEY) { row["from"] = f.clone(); }
        row
    }).collect();
    let mut row = json!({
        "event": "node.hold", "op": op, "ts_ms": now, "host": host, "node": host, "by": actor,
        "ended": ended, "new_reason": new_reason,
    });
    if let Some(obj) = row.as_object_mut() {
        for k in ["seat", "session"] {
            if let Some(v) = from.get(k).and_then(Value::as_str).filter(|s| !s.is_empty()) { obj.insert(k.to_owned(), json!(v)); }
        }
    }
    let path = config.data_dir.join(crate::placement_health::DEFAULT_EVENTS_FILE_NAME);
    let (written, why) = crate::event_ledger::append_checked(&path, &row, crate::event_ledger::AppendOptions::default(), Some(&config.data_dir));
    if !written { eprintln!("fabd: node hold journal line not written ({host} {op} by {actor}): {}", why.unwrap_or_else(|| "unknown".into())); }
}

/// `hold` keeps a job off its node: every job while it lives, whoever submitted it, save a drain's own generation's
/// return canary; a RED hold only land and gate work (`land`).
pub fn fences(hold: &NodeHold, canary: Option<&str>, land: bool, now: u64) -> bool {
    if !live(hold, now) || (is_red(hold) && !land) {
        return false;
    }
    match gen_of(hold) {
        Some(gen) => canary != Some(gen),
        None => true,
    }
}

/// Why an attempt placed on `host` must not launch now: a drain hold in force there that the job (the return canary of
/// `canary`, if any) is not the canary of. A plain hold fences placement only; a drain fences the launch too, so a drain
/// set between an attempt's placement and its launch sends it back to the queue unlaunched.
pub fn launch_withdrawn(holds: &BTreeMap<String, NodeHold>, host: &str, canary: Option<&str>, now: u64) -> Option<String> {
    let hold = holds.get(host).filter(|h| live(h, now))?;
    let gen = gen_of(hold)?;
    (canary != Some(gen)).then(|| format!("launch_withdrawn: {host} is draining ({gen})"))
}

/// "NODE is held: WHY" while `job`'s node takes no new work and waits for its jobs to end, this one too: under a drain or
/// maintain hold (not a RED one, nor a plain hold, which waits for nobody), or another's booking of the whole node that drains.
pub fn waits_out(global: Option<&Path>, snap: &StoreSnapshot, job: &JobRecord, now: u64) -> Option<String> {
    let host = job.assigned_host.as_deref()?;
    let hold = snap.node_holds.get(host).into_iter().chain(snap.under_holds.get(host).into_iter().flatten())
        .find(|h| gen_of(h).is_some() && fences(h, canary_of(job), false, now)).map(|h| crate::node_lifecycle::display_maint_reason(&h.reason));
    // One login books and submits for several seats: where the booking and the job each name a seat, another seat's job is
    // not the holder's own.
    let served = job.extra.get("serves").and_then(|s| s["seat"].as_str()).filter(|s| !s.is_empty());
    let same = |a: &str, b: &str| crate::seat_lineage::same_seat(global, a, b);
    let others = |b: &crate::store::NodeBooking| {
        // When booked for a seat, compare with that seat, not the maker's. A login alias names no particular seat.
        if let Some(principal) = b.resolved_holder() {
            if !same(principal, &job.submitted_by) { return true; }
            let owner_seat = crate::route_read::holder_seat(&b.owner).unwrap_or(&b.owner);
            return !same(&b.owner, principal) && !same(owner_seat, principal)
                && served.is_some_and(|seat| !same(seat, &b.owner) && !same(seat, owner_seat) && !same(owner_seat, &crate::sqlite_store::holder_name(principal, &snap.principals)));
        }
        !same(&b.owner, &job.submitted_by) || b.extra.get(crate::placement_health::BOOKED_FROM_KEY)
            .and_then(|f| f["seat"].as_str()).filter(|s| !s.is_empty()).zip(served).is_some_and(|(made, serves)| !same(made, serves))
    };
    let booked = || snap.bookings.holding(host, now)
        .find(|b| b.state == BookingState::Draining && b.is_whole() && !crate::engine::job_draws_booking_in(global, b, job) && others(b))
        .map(|b| format!("booked whole by {}: {}", b.owner, b.extra.get("whole").and_then(Value::as_str).unwrap_or_else(|| b.purpose())));
    hold.or_else(booked).map(|why| format!("{host} is held: {why}"))
}

/// The drain generation a job is the return canary of, if any.
pub fn canary_of(job: &JobRecord) -> Option<&str> {
    job.extra.get(CANARY_KEY).and_then(Value::as_str).filter(|g| !g.is_empty())
}

/// The reason a drain starts with to set a RED hold (scripts/land's node hold writes it, then its evidence).
pub const RED_PREFIX: &str = "node-red:";
/// `KIND_KEY` of a RED hold.
pub const RED_KIND: &str = "red";

/// A new generation id: the hold's time in ms and 6 random hex digits.
pub fn new_gen(now_ms: u64) -> String {
    let salt = fleetd_infra::crypto::random_bytes::<3>().map(|b| fleetd_infra::crypto::hex_encode(&b)).unwrap_or_else(|_| format!("{:06x}", now_ms % 0x100_0000));
    format!("d{now_ms}-{salt}")
}

/// The jobs started on `host` and not ended: what a drain waits out.
pub fn running_jobs<'a>(snap: &'a StoreSnapshot, host: &'a str) -> impl Iterator<Item = &'a JobRecord> + 'a {
    snap.jobs.values().filter(move |j| j.assigned_host.as_deref() == Some(host) && j.state.is_live() && j.state != JobState::Accepted)
}

/// `running_jobs` as a drain answers them. `land`: the row is land or gate work, the only work a RED hold fences, so the
/// only work `fab node return` of a RED hold waits out (ordinary work places and runs under one by design).
pub fn running_on(snap: &StoreSnapshot, config: &FabConfig, host: &str) -> Vec<Value> {
    running_jobs(snap, host)
        .map(|j| json!({
            "job": j.job_id, "project": j.project, "by": j.submitted_by, "state": format!("{:?}", j.state).to_uppercase(),
            "cores": j.allocated_cores, "canary": canary_of(j), "land": crate::engine::JobEngine::land_work_under(config, j),
        }))
        .collect()
}

/// One hold as a drain answers it.
pub fn hold_doc(hold: &NodeHold) -> Value {
    json!({
        "holder": hold.holder, "reason": crate::node_lifecycle::display_maint_reason(&hold.reason),
        "until": hold.expires_ms.map(|e| e / 1000), "gen": gen_of(hold),
        "kind": hold.extra.get(KIND_KEY).cloned().unwrap_or(Value::Null),
    })
}

fn stale(node: &str, msg: String, kind: &str) -> FabError {
    FabError::with_details(crate::ErrorCode::Conflict, msg, json!({ "error_kind": kind, "node": node, "host": node }))
}

/// Refuse a name no node has, with the names there are.
pub fn known(snap: &StoreSnapshot, node: &str) -> Result<(), FabError> {
    if snap.nodes.contains_key(node) {
        return Ok(());
    }
    let mut names: Vec<&str> = snap.nodes.keys().map(String::as_str).collect();
    names.sort_unstable();
    Err(FabError::not_found(format!("node '{node}' not found (known: {})", names.join(", "))))
}

/// The hold a drain of `node` by `actor` sets now, or why none: a live plain hold of another's is never replaced (its
/// setter clears it first), save a desk user's reserve, which stands on under the drain; a drain hold, anyone's, is replaced by a new generation, so the older generation's return
/// is stale. `red`: the request asked for a RED hold by its action (never read from the reason, so a full drain whose
/// reason happens to start with node-red: stays a full drain).
#[allow(clippy::too_many_arguments)]
pub fn drain_hold(snap: &StoreSnapshot, config: &FabConfig, node: &str, actor: &str, reason: &str, maintain: bool, red: bool, now: u64) -> Result<NodeHold, FabError> {
    known(snap, node)?;
    // `plain`, not `node_holds`: a hold under one that ran out is in force before a dispatch pass has moved it up.
    if let Some(h) = plain(snap, node, now).filter(|h| !red && gen_of(h).is_none() && h.holder != actor && !is_reserve(snap, config, h)) {
        return Err(stale(node, format!("HELD: {node} is held by {} ({}); a drain never replaces another's hold: its setter clears it (fab maint {node} clear) first", h.holder, crate::node_lifecycle::display_maint_reason(&h.reason)), "HELD"));
    }
    let red = red && !maintain;
    if let Some(h) = holds_on(snap, node, now).find(|h| red && gen_of(h).is_some()) {
        return Err(stale(node, format!("HELD: {node} is already held by {} ({}); a RED hold never replaces a live drain or RED hold", h.holder, crate::node_lifecycle::display_maint_reason(&h.reason)), "HELD"));
    }
    // A booking waits under a hold (op_node_drain displaces it): a RED hold is no maintenance, so it never takes a booked node.
    if let Some(b) = snap.bookings.live_on(node, now).next().filter(|_| red) {
        return Err(stale(node, format!("BOOKED: {node} is booked by {} until {}; a RED hold never takes a booked node", b.owner, b.expires_ms / 1000), "BOOKED"));
    }
    let gen = new_gen(now);
    let expires_ms = if maintain { None } else {
        let (key, fallback) = if red { ("node.red_hold_ttl_s", 6 * 3600) } else { ("node.drain_ttl_s", 4 * 3600) };
        let ttl_s = setting(snap, config, key).as_u64().filter(|s| *s > 0).unwrap_or(fallback);
        Some(now.saturating_add(ttl_s.saturating_mul(1000)))
    };
    let kind = if maintain { "maintain" } else if red { RED_KIND } else { "drain" };
    let extra = BTreeMap::from([(GEN_KEY.to_owned(), json!(gen))]);
    let mut hold = NodeHold { host: node.to_owned(), holder: actor.to_owned(), reason: reason.to_owned(), created_ms: now, expires_ms, extra };
    set_end(&mut hold, kind, expires_ms);
    Ok(hold)
}

/// Give a drain's hold its kind and end (None: only its return ends it), in its fields and in the record the store keeps.
pub fn set_end(hold: &mut NodeHold, kind: &str, expires_ms: Option<u64>) {
    let until_s = expires_ms.map_or(NO_END_S, |e| e / 1000);
    let gen = gen_of(hold).unwrap_or_default().to_owned();
    let (extra, reason, actor) = (&mut hold.extra, &hold.reason, &hold.holder);
    extra.insert(KIND_KEY.to_owned(), json!(kind));
    extra.insert("prior_reason".to_owned(), json!(crate::node_lifecycle::encode_drain_reason(reason, actor, i64::try_from(until_s).unwrap_or(i64::MAX), &gen, kind)));
    hold.expires_ms = expires_ms;
}

/// Why a return of `node` under `gen`, proven by `canary_job`, may not clear its hold now; None: it may.
pub fn refuse_return(snap: &StoreSnapshot, node: &str, gen: &str, canary_job: &str, now: u64) -> Option<FabError> {
    let dormant = snap.node_holds.get(node).is_some_and(|top| live(top, now) && gen_of(top) != Some(gen))
        && snap.under_holds.get(node).is_some_and(|under| under.iter().any(|h| live(h, now) && gen_of(h) == Some(gen)));
    if dormant {
        return None;
    }
    let Some(hold) = returnable(snap, node, now) else {
        return Some(stale(node, format!("NOT_DRAINED: {node} is under no hold; nothing to return"), "NOT_DRAINED"));
    };
    let Some(current) = gen_of(hold) else {
        return Some(stale(node, format!("NOT_A_DRAIN: {node}'s hold ({}) was set by fab maint, not fab node drain: fab maint {node} clear ends it", crate::node_lifecycle::display_maint_reason(&hold.reason)), "NOT_A_DRAIN"));
    };
    if current != gen {
        return Some(stale(node, format!("STALE_DRAIN: generation {gen} no longer holds {node}; {current} does ({} by {}): its own return clears it", hold.extra.get(KIND_KEY).and_then(Value::as_str).unwrap_or("drain"), hold.holder), "STALE_DRAIN"));
    }
    let proven = snap.jobs.get(canary_job).is_some_and(|j| canary_of(j) == Some(gen) && j.assigned_host.as_deref() == Some(node) && j.state == JobState::Succeeded);
    if !proven {
        let seen = snap.jobs.get(canary_job).map_or_else(|| "no such job".to_owned(), |j| format!("{:?} on {}, canary of {}", j.state, j.assigned_host.as_deref().unwrap_or("no node"), canary_of(j).unwrap_or("no drain")));
        return Some(stale(node, format!("CANARY_UNPROVEN: {canary_job} is not a succeeded canary of {gen} on {node} ({seen}); {node} stays held"), "CANARY_UNPROVEN"));
    }
    // Read by the last probe that answered; none read says nothing against the node.
    if let Some(off) = snap.nodes.get(node).and_then(|n| n.extra.get(crate::probe::CLOCK_OFF_KEY)?.as_i64()).filter(|s| s.abs() > CLOCK_OFF_MAX_S) {
        return Some(stale(node, format!("CLOCK_WRONG: {node}'s clock is {off} s from the hub's; {node} stays held: set it, then return it again"), "CLOCK_WRONG"));
    }
    None
}

/// The marker line each live hold projects, by host (a host name that is no plain file name projects none).
pub fn marker_lines(snap: &StoreSnapshot, now: u64) -> BTreeMap<String, String> {
    snap.node_holds
        .values()
        .filter(|h| live(h, now) && !h.host.is_empty() && !h.host.starts_with('.') && !h.host.contains('/'))
        .map(|h| (h.host.clone(), marker_line(h)))
        .collect()
}

pub fn marker_line(h: &NodeHold) -> String {
    let until = h.expires_ms.map_or(NO_END_S, |e| e / 1000);
    let reason = crate::node_lifecycle::display_maint_reason(&h.reason).replace(['\n', '\r'], " ").replace("drain_gen=", "drain_gen:");
    let gen = gen_of(h).map(|g| {
        let minted = g.len() <= 64 && g.starts_with('d') && g.chars().all(|c| c.is_ascii_alphanumeric() || c == '-');
        format!("drain_gen={} ", if minted { g } else { "invalid" })
    });
    format!("{until} {}{reason} (by {}) {MARKER_TAG}\n", gen.unwrap_or_default(), h.holder)
}

/// `~/x` under HOME; any other path as written.
pub fn expand_home(dir: &str) -> PathBuf {
    match (dir.strip_prefix("~/"), std::env::var_os("HOME")) {
        (Some(rest), Some(home)) => PathBuf::from(home).join(rest),
        _ => PathBuf::from(dir),
    }
}

/// Make `dir`'s markers say `want`: write each wanted line (the custody record is the authority while its hold is in
/// force, so a hand-written stopgap marker for a held node becomes fabd's own and goes when the hold ends), and remove
/// each tagged marker no live hold wants. A marker another writer left for a node fabd holds nothing on is never
/// touched, nor is a link. -> how many files changed.
pub fn project_markers(dir: &Path, want: &BTreeMap<String, String>) -> std::io::Result<usize> {
    std::fs::create_dir_all(dir)?;
    let mut changed = 0;
    // A marker is read without following a link (fleetd_infra::fs::read_regular): a link there is no marker of fabd's.
    let ours = |path: &Path| fleetd_infra::fs::read_regular(path).ok().map(|b| {
        let s = String::from_utf8_lossy(&b).into_owned();
        (s.contains(MARKER_TAG), s)
    });
    for (host, line) in want {
        let path = dir.join(host);
        match ours(&path) {
            Some((_, ref s)) if s == line => continue,
            None if std::fs::symlink_metadata(&path).is_ok() => continue,
            _ => {}
        }
        let tmp = dir.join(format!(".{host}.fabd.{}", std::process::id()));
        std::fs::write(&tmp, line)?;
        std::fs::rename(&tmp, &path)?;
        changed += 1;
    }
    for entry in std::fs::read_dir(dir)? {
        let entry = entry?;
        let name = entry.file_name().to_string_lossy().into_owned();
        if name.starts_with('.') || want.contains_key(&name) || !entry.file_type().is_ok_and(|t| t.is_file()) {
            continue;
        }
        if ours(&entry.path()).is_some_and(|(tagged, _)| tagged) {
            std::fs::remove_file(entry.path())?;
            changed += 1;
        }
    }
    Ok(changed)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn hold(holder: &str, gen: Option<&str>, expires_ms: Option<u64>) -> NodeHold {
        let mut extra = BTreeMap::new();
        if let Some(g) = gen { extra.insert(GEN_KEY.to_owned(), json!(g)); }
        NodeHold { host: "n1".to_owned(), holder: holder.to_owned(), reason: "ram swap".to_owned(), created_ms: 1, expires_ms, extra }
    }

    #[test]
    fn a_drain_fences_its_own_holder_and_lets_only_its_canary_through() {
        let plain = hold("alice", None, None);
        assert!(fences(&plain, None, false, 10), "a plain fab maint hold fences its holder's own jobs too (admission_held)");
        assert!(fences(&plain, Some("d1-aa"), false, 10), "a plain hold lets no canary through");
        let drain = hold("alice", Some("d1-aa"), None);
        assert!(fences(&drain, None, false, 10), "a drain fences its holder's own strict pins too");
        assert!(fences(&drain, Some("d0-old"), false, 10), "another generation's canary is fenced");
        assert!(!fences(&drain, Some("d1-aa"), false, 10), "its own generation's canary passes");
        assert!(!fences(&hold("alice", Some("d1-aa"), Some(5)), None, false, 10), "an expired hold fences nothing");
    }

    #[test]
    fn a_red_hold_fences_land_work_only_withdraws_no_launch_and_projects_no_marker() {
        let mut red = hold("alice", Some("d1-aa"), None);
        red.reason = format!("{RED_PREFIX} 2 land gates red alone here, green alone elsewhere");
        red.extra.insert(KIND_KEY.to_owned(), json!(RED_KIND));
        assert!(fences(&red, None, true, 10), "land and gate work waits off a RED-held node");
        assert!(!fences(&red, None, false, 10), "ordinary work still places there");
        let mut snap = StoreSnapshot::new("d", 1, "w".to_owned());
        snap.red_holds.insert("n1".to_owned(), red);
        assert_eq!(launch_withdrawn(&snap.node_holds, "n1", None, 10), None, "a RED hold fences placement only");
        assert!(marker_lines(&snap, 10).is_empty(), "a RED hold is no maintenance: no marker");
        assert!(fences(&hold("alice", Some("d1-aa"), None), None, false, 10), "a plain drain fences ordinary work as before");
    }

    #[test]
    fn a_drain_withdraws_an_unlaunched_attempt_save_its_canary() {
        let mut holds = BTreeMap::new();
        holds.insert("n1".to_owned(), hold("alice", Some("d1-aa"), None));
        assert!(launch_withdrawn(&holds, "n1", None, 10).is_some_and(|w| w.contains("draining (d1-aa)")));
        assert!(launch_withdrawn(&holds, "n1", Some("d0-old"), 10).is_some());
        assert_eq!(launch_withdrawn(&holds, "n1", Some("d1-aa"), 10), None, "its own canary launches");
        assert_eq!(launch_withdrawn(&holds, "n2", None, 10), None, "another node's drain is no fence");
        holds.insert("n1".to_owned(), hold("alice", None, None));
        assert_eq!(launch_withdrawn(&holds, "n1", None, 10), None, "a plain hold fences placement only");
    }

    #[test]
    fn a_marker_carries_the_custody_gen_and_no_reason_poses_as_one() {
        let mut drain = hold("alice", Some("d1797095000000-a1b2c3"), Some(123_000));
        assert_eq!(marker_line(&drain), format!("123 drain_gen=d1797095000000-a1b2c3 ram swap (by alice) {MARKER_TAG}\n"));
        drain.extra.insert(GEN_KEY.to_owned(), json!("d1 x"));
        assert!(marker_line(&drain).starts_with("123 drain_gen=invalid "), "{}", marker_line(&drain));
        let mut plain = hold("alice", None, None);
        plain.reason = "drain_gen=d9-ff fake".to_owned();
        let line = marker_line(&plain);
        assert!(line.starts_with(&format!("{NO_END_S} drain_gen:d9-ff fake")) && !line.contains("drain_gen="), "{line}");
    }

    #[test]
    fn markers_project_live_holds_and_remove_only_their_own() {
        let dir = std::env::temp_dir().join(format!("fabd-maint-markers-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("other"), "99 game mode\n").unwrap();
        std::fs::write(dir.join("stopgap"), "1797200000 rome cpu swap\n").unwrap();
        let mut want = BTreeMap::new();
        want.insert("n1".to_owned(), format!("123 ram swap (by alice) {MARKER_TAG}\n"));
        want.insert("stopgap".to_owned(), format!("5 drain_gen=d1-aa x (by bob) {MARKER_TAG}\n"));
        assert_eq!(project_markers(&dir, &want).unwrap(), 2);
        assert_eq!(std::fs::read_to_string(dir.join("other")).unwrap(), "99 game mode\n", "a marker for a node fabd holds nothing on stands");
        assert!(std::fs::read_to_string(dir.join("n1")).unwrap().starts_with("123 ram swap"));
        assert!(std::fs::read_to_string(dir.join("stopgap")).unwrap().starts_with("5 drain_gen=d1-aa"), "a held node's hand marker becomes the custody line");
        assert_eq!(project_markers(&dir, &want).unwrap(), 0, "an unchanged projection writes nothing");
        assert_eq!(project_markers(&dir, &BTreeMap::new()).unwrap(), 2, "the ended holds' markers go; the other stays");
        assert!(!dir.join("n1").exists() && !dir.join("stopgap").exists() && dir.join("other").exists());
        let _ = std::fs::remove_dir_all(&dir);
    }
}
