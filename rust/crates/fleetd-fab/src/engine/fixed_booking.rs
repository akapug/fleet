//! A booking of fixed cores (`fab book HOST --cores N --fixed`, N counting CPUs as everywhere): flexible until its run
//! starts (a count, lent while idle), then the whole cores that cover N CPUs, every thread of each, that no fab job may run on and that are lent to nobody, until the booking
//! ends. The node holds them (own_cores::BOOK_CORES_SH) and says at the end how much of them anybody used: what a fixed
//! booking costs is what its cores held idle, kept in its record (`fixed_use`) for the node history.
use super::{now_ms, FabError, JobEngine};
use serde_json::{json, Value};
use std::collections::BTreeMap;
use std::sync::Arc;

/// A booking near its end gives its cores back this long before, while its record can still take what they cost.
const GIVE_EARLY_MS: u64 = 30_000;
/// The node drops a hold nobody gave back this long past the booking's end.
const LATE_S: u64 = 60;

/// How many CPUs a list like "3,8-11" names.
fn cpus_in(list: &str) -> u64 {
    list.split(',').filter_map(|r| {
        let (a, b) = r.split_once('-').unwrap_or((r, r));
        Some(b.trim().parse::<u64>().ok()?.saturating_sub(a.trim().parse().ok()?) + 1)
    }).sum()
}

/// "LIST HELD_MS USED_MS", the node's answer to a give.
fn use_of(said: &Result<String, FabError>) -> Value {
    let said = match said { Ok(s) => s, Err(e) => return json!({ "unread": e.message }) };
    let mut w = said.split_whitespace();
    let (cpus, held, used) = (w.next().map_or(0, cpus_in), w.next().and_then(|n| n.parse::<u64>().ok()), w.next().and_then(|n| n.parse::<u64>().ok()));
    let (Some(held), Some(used)) = (held, used) else { return json!({ "unread": "the node held none" }) };
    json!({ "cpus": cpus, "held_ms": held, "used_ms": used, "idle_core_h": ((cpus * held).saturating_sub(used) as f64 / 36_000.0).round() / 100.0 })
}

/// (booking key, CPU list) of each hold in `node`'s last answer (PROBE_SH `book_hold`) that no live booking accounts for.
pub(crate) fn dead_holds(snap: &super::StoreSnapshot, node: &crate::store::NodeRecord) -> Vec<(String, String)> {
    let Some(held) = node.extra.get(BOOK_HOLDS_KEY).and_then(Value::as_object) else { return Vec::new() };
    let now = now_ms();
    held.iter()
        .filter(|(key, _)| !snap.bookings.on(&node.host).iter().any(|b| b.key() == **key && b.is_live_at(now) && (b.is_fixed() || b.extra.contains_key("fixed"))))
        .filter_map(|(key, cpus)| Some((key.clone(), cpus.as_str()?.to_owned())))
        .collect()
}

/// The CPUs of `node` held apart by live fixed bookings (`--fixed`, already taken on the node).
pub(crate) fn live_fixed_booking_cpus(snap: &super::StoreSnapshot, node: &crate::store::NodeRecord, now: u64) -> u32 {
    let held: u64 = snap.bookings.on(&node.host).iter()
        .filter(|b| b.is_live_at(now) && b.is_fixed())
        .map(|b| b.extra.get("fixed_cpus").and_then(Value::as_str).map(cpus_in)
            .or_else(|| b.booked_cores())
            .unwrap_or(0))
        .sum();
    u32::try_from(held).unwrap_or(u32::MAX).min(node.total_cores)
}

/// The CPUs of `node` shut to fab's jobs that fab counts as open: those of its dead holds, and what to say of them.
pub(crate) fn shut_cpus(snap: &super::StoreSnapshot, node: &crate::store::NodeRecord) -> (u32, Option<String>) {
    let dead = dead_holds(snap, node);
    let shut = u32::try_from(dead.iter().map(|(_, cpus)| cpus_in(cpus)).sum::<u64>()).unwrap_or(u32::MAX).min(node.total_cores);
    let by: Vec<String> = dead.iter().map(|(key, cpus)| format!("ended booking {key} (CPU {cpus})")).collect();
    (shut, (shut > 0).then(|| format!("{} of {} CPUs open to jobs: held by {}", node.total_cores - shut, node.total_cores, by.join(", "))))
}

/// The node record's key for the holds its last answer named, {booking key: CPU list}.
pub(crate) const BOOK_HOLDS_KEY: &str = "book_holds";

impl JobEngine {
    /// A submit that names `actor`'s own booking of fixed cores runs on those cores: it is pinned to their node and
    /// asks no wider than they are.
    pub(super) fn bind_to_fixed(&self, actor: &str, req: &mut super::SubmitRequest) -> Result<(), FabError> {
        let Some(bid) = req.extra.get(super::BOOKING_KEY).and_then(Value::as_str) else { return Ok(()) };
        let (host, cpus) = {
            let guard = self.lock_store()?;
            let g = self.config.fleet_global_dir();
            let Some(b) = guard.snapshot().bookings.values().find(|b| b.book_id() == Some(bid) && b.is_fixed() && b.is_live_at(now_ms()) && (b.held_by_in(g, actor) || b.made_by(actor))) else { return Ok(()) };
            (b.host.clone(), b.booked_cores().and_then(|c| u32::try_from(c).ok()).unwrap_or(0))
        };
        if req.pin_host.as_ref().is_some_and(|h| *h != host) { return Ok(()); } // draw_booking refuses it in words
        if req.min_cores.is_some_and(|least| least > cpus) {
            return Err(FabError::bad_request(format!("booking {bid} holds {cpus} fixed CPUs on {host}, fewer than the {} this job needs at least: ask for {cpus} or fewer", req.min_cores.unwrap_or(0))));
        }
        req.max_cores = Some(req.max_cores.unwrap_or(cpus).min(cpus));
        req.pin_host = Some(host);
        if !req.strict {
            req.strict = true;
            req.extra.insert("strict_reason".to_owned(), json!("its booking's fixed cores are there"));
        }
        Ok(())
    }

    /// What a booking's fixed cores leave a job that names it: no other work runs there, so only its holder's own jobs count,
    /// never the node's load, claims or reserves.
    #[allow(clippy::result_large_err, clippy::too_many_arguments)]
    pub(super) fn fixed_fit(&self, snap: &super::StoreSnapshot, b: &crate::store::NodeBooking, cpus: u32, min_cores: u32, max_cores: u32, is_reserve: bool, blocking_jobs: Vec<String>) -> Result<super::CpuFit, super::QueueBlocker> {
        let used = self.booking_claims(snap, b);
        let free = cpus.saturating_sub(used);
        let said = || format!("booking {} holds {cpus} fixed CPUs on {}, {used} of them in use by its other jobs", b.key(), b.host);
        if free < min_cores {
            let mut short = super::QueueBlocker::for_node(said(), &b.host, min_cores, free, blocking_jobs);
            short.cores_short = true;
            return Err(short);
        }
        Ok(super::CpuFit { free, measured: false, want_limit: u32::MAX, short_reason: (free < max_cores).then(said), borrowed: BTreeMap::new(), borrowed_least: false,
            blocking_jobs, now: now_ms(), is_reserve, booked_mem: Default::default() })
    }

    /// The cores of booking `key`, if it asked fixed ones, held on its node: what its record gains. Where the node cannot hold
    /// them its run is not started: one made to start at once is given back, one made before stays the count it was.
    pub(super) fn take_fixed(&self, host: &str, key: &str) -> Result<BTreeMap<String, Value>, FabError> {
        let ask = {
            let guard = self.lock_store()?;
            guard.snapshot().bookings.on(host).iter().find(|b| b.key() == key)
                .and_then(|b| Some((u32::try_from(b.extra.get("fixed")?.as_u64()?).ok()?, b.expires_ms / 1000 + LATE_S, b.is_yielded())))
        };
        let Some((cores, until, yielded)) = ask else { return Ok(BTreeMap::new()) };
        if yielded { return Err(FabError::conflict(format!("NOT_FIXED: booking {key} gave its cores back to queued fab work; book again once it ran"))); }
        let list = self.executor.book_cores(host, key, Some((cores, until)))
            .map_err(|e| FabError::conflict(format!("NOT_FIXED: the run of booking {key} is not started (the CPUs asked are held as {cores} whole cores): {}", e.message)))?;
        Ok(BTreeMap::from([("cores".to_owned(), json!(cpus_in(&list))), ("fixed_cpus".to_owned(), json!(list))]))
    }

    /// The fixed cores of the booking on `host` that `key` names, or of its only one, back to fab's jobs.
    pub(super) fn give_fixed(&self, host: &str, key: Option<&str>) {
        let only = self.lock_store().ok().and_then(|g| match g.snapshot().bookings.on(host).iter().filter(|b| !b.is_planned_at(now_ms())).collect::<Vec<_>>()[..] { [b] => Some(b.key()), _ => None });
        let Some(key) = key.map(str::to_owned).or(only) else { return };
        for (host, key) in self.fixed_now(|b| b.host == host && b.key() == key) {
            Self::give_one(&self.store, self.executor.as_ref(), &host, &key);
        }
    }

    /// Those whose hours are about to run out, beside the dispatch round and never in it.
    pub(super) fn give_fixed_due(&self) {
        let due = self.fixed_now(|b| b.expires_ms <= now_ms().saturating_add(GIVE_EARLY_MS));
        if due.is_empty() { return; }
        let (store, executor) = (Arc::clone(&self.store), Arc::clone(&self.executor));
        let started = std::thread::Builder::new().name("fabd-book-give".into())
            .spawn(move || due.iter().for_each(|(host, key)| Self::give_one(&store, executor.as_ref(), host, key)));
        if let Err(e) = started { eprintln!("fabd: cannot give fixed cores back, their node does at their end: {e}"); }
    }

    /// The bookings that hold fixed cores and that `which` means, each marked as being given back: one give each.
    fn fixed_now(&self, which: impl Fn(&crate::store::NodeBooking) -> bool) -> Vec<(String, String)> {
        let Ok(mut guard) = self.lock_store() else { return Vec::new() };
        let of = |b: &crate::store::NodeBooking| b.is_fixed() && !b.extra.contains_key("fixed_use") && which(b);
        if !guard.snapshot().bookings.values().any(&of) { return Vec::new(); }
        let out = guard.snapshot_mut().bookings.values_mut().filter(|b| of(b)).map(|b| {
            b.extra.insert("fixed_use".to_owned(), json!({ "unread": "being given back" }));
            (b.host.clone(), b.key())
        }).collect();
        let _ = guard.commit();
        out
    }

    /// The holds `host`'s last answer named for no live booking of fixed cores go back, asked again at every answer
    /// until the node says so.
    pub fn give_dead_holds(&self, host: &str) {
        let dead = match self.lock_store() {
            Ok(g) => g.snapshot().nodes.get(host).map_or_else(Vec::new, |node| dead_holds(g.snapshot(), node)),
            Err(_) => return,
        };
        for (key, cpus) in dead {
            eprintln!("fabd: {host}: CPUs {cpus} are still held for booking {key}, which holds none now: giving them back");
            Self::give_one(&self.store, self.executor.as_ref(), host, &key);
        }
    }

    fn give_one(store: &std::sync::Mutex<Box<dyn super::FabStore>>, executor: &dyn super::Executor, host: &str, key: &str) {
        let cost = use_of(&executor.book_cores(host, key, None));
        if cost.get("unread").is_some() { eprintln!("fabd: {host}: fixed cores of booking {key}: {cost}"); }
        let Ok(mut guard) = store.lock() else { return };
        if let Some(b) = guard.snapshot_mut().bookings.find_mut(host, key) { b.extra.insert("fixed_use".to_owned(), cost); }
        let _ = guard.commit();
    }
}
