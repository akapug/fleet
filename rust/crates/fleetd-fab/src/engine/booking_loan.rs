//! A booking's idle cores are lent, never given away: it stays live, and a job of its holder that names it takes
//! them back.
use super::{job_draws_booking_in, FabError, JobEngine, BOOKING_KEY};
use crate::placement_health::YIELDED_KEY;
use crate::reserves::{borrow_doc, Kind, BORROW_KEY};
use crate::store::{JobState, NodeBooking, StoreSnapshot};
use serde_json::{json, Value};
use std::collections::BTreeMap;
use std::path::Path;

/// The seat a submit serves (`extra.serves.seat`, as the server normalized it and `overtaken` reads it), or None when the
/// ask names no seat.
pub(super) fn served_seat(req: &super::SubmitRequest) -> Option<&str> {
    req.extra.get("serves")?.get("seat")?.as_str().map(str::trim).filter(|s| !s.is_empty())
}

/// The seat `holder` names, or None where it is a principal's own id or login name, which any seat of a hub may
/// sign as: `JobEngine::holder_principal` reads a name in the same order.
pub(super) fn seat_named<'a>(global: Option<&Path>, snap: &StoreSnapshot, holder: &'a str) -> Option<&'a str> {
    let seat = crate::route_read::holder_seat(holder)?;
    let same = |n: &str| crate::seat_lineage::same_seat(global, n, holder) || crate::seat_lineage::same_seat(global, n, seat);
    let principal = snap.principals.contains_key(holder) || snap.principals.contains_key(seat)
        || snap.principals.values().any(|p| p.extra.get("fleet_name").and_then(Value::as_str).is_some_and(same));
    (!principal).then_some(seat)
}

/// The seat booking `found` was made for by its name. None where a principal holds it, and for a free label: a name that
/// resolved to nobody when it was booked.
pub(super) fn booked_seat<'a>(global: Option<&Path>, snap: &StoreSnapshot, found: &'a NodeBooking) -> Option<&'a str> {
    found.resolved_holder().and_then(|_| seat_named(global, snap, &found.owner))
}

fn live_booking<'a>(snap: &'a StoreSnapshot, bid: &str, now: u64) -> Option<&'a NodeBooking> {
    snap.bookings.values().find(|b| b.book_id() == Some(bid) && b.is_live_at(now))
}

impl JobEngine {
    /// What the answer to a submit says of `job` where it draws on a seat's booking and names no seat. Its record keeps
    /// `serves.seat` absent, as it was sent.
    pub(super) fn unnamed_note(&self, snap: &StoreSnapshot, job: &crate::store::JobRecord) -> Option<String> {
        if job.extra.get("serves").and_then(|s| s.get("seat")).is_some() { return None; }
        let bid = job.extra.get(BOOKING_KEY)?.as_str()?;
        let seat = booked_seat(self.config.fleet_global_dir(), snap, live_booking(snap, bid, super::now_ms())?)?;
        Some(format!("booking {bid} was made for {seat}, and this job names no seat: it draws by its login {}", crate::sqlite_store::holder_name(&job.submitted_by, &snap.principals)))
    }


    /// Whether `a` and `b` are logins of one hub: the same principal, or two its admin enrolled under one fleet by name
    /// (`admin.principal.add` fleet). One added with no fleet stands under the domain's own id, which says nothing of a hub.
    fn one_hub(&self, snap: &StoreSnapshot, a: &str, b: &str) -> bool {
        let fleet = |who: &str| snap.principals.get(who).and_then(|p| p.extra.get("fleet")).and_then(Value::as_str).filter(|f| !f.is_empty() && *f != self.config.domain_id);
        a == b || fleet(a).is_some_and(|f| fleet(b) == Some(f))
    }

    /// Why `actor` may not draw booking `found` with an ask that serves `served`, or None where it may.
    fn may_not_draw(&self, snap: &StoreSnapshot, found: &NodeBooking, actor: &str, served: Option<&str>) -> Option<String> {
        let global = self.config.fleet_global_dir();
        let name = |who: &str| crate::sqlite_store::holder_name(who, &snap.principals);
        // Never a bare principal id: it says nothing to whoever reads the refusal.
        let sent_by = || crate::sqlite_store::account_name(actor, &snap.principals).unwrap_or("another login");
        let signs = found.held_by_in(global, actor) || found.made_by(actor) && (found.holder_inferred() || found.resolved_holder().is_none_or(|p| p == actor));
        let serves = format!("this ask serves {}", served.unwrap_or("no seat"));
        let why = match (booked_seat(global, snap, found), served) {
            (Some(seat), Some(s)) if crate::seat_lineage::same_seat(global, crate::route_read::holder_seat(s).unwrap_or(s), seat) => {
                let booked_on = [found.resolved_holder(), found.extra.get(crate::placement_health::BOOKED_BY_KEY).and_then(Value::as_str)];
                (!booked_on.into_iter().flatten().any(|p| self.one_hub(snap, p, actor)))
                    .then(|| format!("{serves} but is sent by {}, no login of the hub it was booked on: only that hub's jobs may draw from it", sent_by()))
            }
            (Some(seat), served) => (served.is_some() || !signs).then(|| format!("{serves}: only a job that serves {seat} may draw from it")),
            _ if signs => None,
            _ if found.resolved_holder().is_none() && seat_named(global, snap, &found.owner).is_some() => Some(format!("{serves}: only a job of its maker may draw from it")),
            _ => Some(format!("this ask is sent by {}: only a job sent by {} may draw from it", sent_by(), name(&found.owner))),
        };
        why.map(|why| format!("held by {}, and {why}", name(&found.owner)))
    }

    /// A submit (or its preview) that names a booking runs on the booking's node, or waits for it: the booked cores, memory and cards are nowhere else.
    pub(crate) fn bind_to_booking(&self, actor: &str, req: &mut super::SubmitRequest) -> Result<(), FabError> {
        let Some(named) = req.extra.get(BOOKING_KEY).filter(|v| !v.is_null()) else { return Ok(()) };
        let bid = named.as_str().filter(|s| !s.is_empty() && !s.chars().any(char::is_control))
            .ok_or_else(|| FabError::bad_request("booking must be a booking id string"))?;
        let (host, fixed) = {
            let guard = self.lock_store()?;
            let snap = guard.snapshot();
            let found = live_booking(snap, bid, super::now_ms())
                .ok_or_else(|| FabError::bad_request(format!("booking {bid} is not a live booking: it is unknown, expired or rebooked")))?;
            if let Some(pin) = req.pin_host.as_ref().filter(|h| **h != found.host) {
                return Err(FabError::bad_request(format!("booking {bid} is on {}, not on pinned {pin}", found.host)));
            }
            if let Some(why) = self.may_not_draw(snap, found, actor, served_seat(req)) {
                return Err(FabError::forbidden(format!("booking {bid} is {why}")));
            }
            (found.host.clone(), found.is_fixed().then(|| found.booked_cores().and_then(|c| u32::try_from(c).ok()).unwrap_or(0)))
        };
        if let Some(cpus) = fixed {
            if req.min_cores.is_some_and(|least| least > cpus) {
                return Err(FabError::bad_request(format!("booking {bid} holds {cpus} fixed CPUs on {host}, fewer than the {} this job needs at least: ask for {cpus} or fewer", req.min_cores.unwrap_or(0))));
            }
            req.max_cores = Some(req.max_cores.unwrap_or(cpus).min(cpus));
        }
        req.pin_host = Some(host);
        if !req.strict {
            req.strict = true;
            req.extra.insert("strict_reason".to_owned(), json!(if fixed.is_some() { "its booking's fixed cores are there" } else { "its booking is there" }));
        }
        Ok(())
    }

    /// A submit that `bind_to_booking` let draw booking `bid` is admitted: a booking that was lent has its cores and memory
    /// again from here on; the jobs that started on its node meanwhile, and that a reserve may take back from, owe them as any
    /// borrower does (reserve_yield_round). One that ended in between is not live, and its job runs on as one whose booking
    /// ends while it waits.
    pub(super) fn draw_booking(&self, bid: &str, now: u64) -> Result<(), FabError> {
        let mut guard = self.lock_store()?;
        let Some(host) = live_booking(guard.snapshot(), bid, now).map(|b| b.host.clone()) else { return Ok(()) };
        if self.end_yield(guard.snapshot_mut(), &host, bid, now).is_some() {
            guard.commit()?;
        }
        Ok(())
    }

    /// The yield of booking `key` on `host` ends: its record holds what it gave back again — cores, memory and whole from the yield record, the yield gone, the lend counted — and the jobs that took its lent cores since owe them (a borrow record each, which reserve_yield_round shrinks or stops as the booking's own work needs), so they run out and no new job takes them.
    pub(super) fn end_yield(&self, snap: &mut StoreSnapshot, host: &str, key: &str, now: u64) -> Option<Vec<(String, u32)>> {
        let lent = snap.bookings.on(host).iter().find(|b| b.key() == key)?.extra.get(YIELDED_KEY).and_then(Value::as_object).cloned()?;
        let cores_out = lent.get("cores").is_some() || lent.get("whole").is_some();
        let since = lent.get("at").and_then(Value::as_u64).unwrap_or(0).saturating_mul(1000);
        let cores = lent.get("cores").and_then(Value::as_u64).and_then(|c| u32::try_from(c).ok());
        let mut left = cores.unwrap_or_else(|| snap.nodes.get(host).map_or(0, |n| n.total_cores));
        let mut owe = Vec::new();
        if cores_out {
            for j in self.live_job_ids(snap).iter(snap) {
                if left == 0 { break; }
                if j.assigned_host.as_deref() != Some(host) || !matches!(j.state, JobState::Dispatched | JobState::Running) || j.land_priority
                    || j.extra.contains_key(BORROW_KEY) || j.extra.contains_key(BOOKING_KEY) || !self.kind_needs(snap, j).borrow { continue; }
                if j.current_attempt_id.as_ref().and_then(|a| snap.attempts.get(a)).is_none_or(|a| a.started_ms < since) { continue; }
                let n = left.min(j.allocated_cores);
                left -= n;
                owe.push((j.job_id.clone(), n));
            }
        }
        for (job, n) in &owe {
            if let Some(j) = snap.jobs.get_mut(job) { j.extra.insert(BORROW_KEY.to_owned(), borrow_doc(host, &BTreeMap::from([(Kind::Booking, *n)]), true)); }
        }
        if let Some(b) = snap.bookings.find_mut(host, key) {
            b.extra.remove(YIELDED_KEY);
            for k in ["cores", "mem_gb", "whole"] { if let Some(v) = lent.get(k) { b.extra.insert(k.to_owned(), v.clone()); } }
            let times = b.extra.get("lent").and_then(|l| l.get("times")).and_then(Value::as_u64).unwrap_or(0) + 1;
            b.extra.insert("lent".to_owned(), json!({ "times": times, "last_at": lent.get("at"), "back_at": now / 1000 }));
        }
        Some(owe)
    }

    /// The least cores that jobs drawing on `booking` wait for: its loans come back for them, and it lends none of these.
    pub(crate) fn booking_waits(&self, snap: &StoreSnapshot, booking: &NodeBooking) -> u32 {
        if booking.book_id().is_none() { return 0; }
        let g = self.config.fleet_global_dir();
        self.live_job_ids(snap).iter(snap).filter(|j| j.state == JobState::Accepted && job_draws_booking_in(g, booking, j)).map(|j| j.min_cores).sum()
    }
}
