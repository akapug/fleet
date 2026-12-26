//! A booking's idle cores are lent, never given away: it stays live, and a job of its holder that names it takes
//! them back.
use super::{job_draws_booking, FabError, JobEngine, BOOKING_KEY};
use crate::placement_health::YIELDED_KEY;
use crate::reserves::{borrow_doc, Kind, BORROW_KEY};
use crate::store::{JobState, NodeBooking, StoreSnapshot};
use serde_json::{json, Value};
use std::collections::BTreeMap;

impl JobEngine {
    /// `actor` submits a job on booking `bid` pinned to `pin`.
    pub(super) fn draw_booking(&self, actor: &str, bid: &str, pin: Option<&str>, now: u64) -> Result<(), FabError> {
        let mut guard = self.lock_store()?;
        let snap = guard.snapshot();
        let found = snap.bookings.values().find(|b| b.book_id() == Some(bid) && b.is_live_at(now))
            .ok_or_else(|| FabError::bad_request(format!("booking {bid} is not a live booking: it is unknown, expired or rebooked")))?;
        if let Some(host) = pin.filter(|h| *h != found.host) {
            return Err(FabError::bad_request(format!("booking {bid} is on {}, not on pinned {host}", found.host)));
        }
        if found.owner != actor && !found.made_by(actor) {
            return Err(FabError::forbidden(format!("booking {bid} is held by {}, not by {actor}: only its holder may draw from it", found.owner)));
        }
        let Some(lent) = found.extra.get(YIELDED_KEY).and_then(Value::as_object).cloned() else { return Ok(()) };
        let host = found.host.clone();
        let since = lent.get("at").and_then(Value::as_u64).unwrap_or(0).saturating_mul(1000);
        let cores = lent.get("cores").and_then(Value::as_u64).and_then(|c| u32::try_from(c).ok());
        let mut left = cores.unwrap_or_else(|| snap.nodes.get(&host).map_or(0, |n| n.total_cores));
        let mut owe = Vec::new();
        for j in self.live_job_ids(snap).iter(snap) {
            if left == 0 { break; }
            if j.assigned_host.as_deref() != Some(host.as_str()) || !matches!(j.state, JobState::Dispatched | JobState::Running) || j.land_priority
                || j.extra.contains_key(BORROW_KEY) || j.extra.contains_key(BOOKING_KEY) || !self.kind_needs(snap, j).borrow { continue; }
            if j.current_attempt_id.as_ref().and_then(|a| snap.attempts.get(a)).is_none_or(|a| a.started_ms < since) { continue; }
            let n = left.min(j.allocated_cores);
            left -= n;
            owe.push((j.job_id.clone(), n));
        }
        let snap = guard.snapshot_mut();
        for (job, n) in owe {
            if let Some(j) = snap.jobs.get_mut(&job) { j.extra.insert(BORROW_KEY.to_owned(), borrow_doc(&host, &BTreeMap::from([(Kind::Booking, n)]), true)); }
        }
        if let Some(b) = snap.bookings.find_mut(&host, bid) {
            b.extra.remove(YIELDED_KEY);
            for key in ["cores", "mem_gb", "whole"] { if let Some(v) = lent.get(key) { b.extra.insert(key.to_owned(), v.clone()); } }
            let times = b.extra.get("lent").and_then(|l| l.get("times")).and_then(Value::as_u64).unwrap_or(0) + 1;
            b.extra.insert("lent".to_owned(), json!({ "times": times, "last_at": lent.get("at"), "back_at": now / 1000 }));
        }
        guard.commit()
    }

    /// The least cores that jobs drawing on `booking` wait for: its loans come back for them, and it lends none of these.
    pub(crate) fn booking_waits(&self, snap: &StoreSnapshot, booking: &NodeBooking) -> u32 {
        if booking.book_id().is_none() { return 0; }
        self.live_job_ids(snap).iter(snap).filter(|j| j.state == JobState::Accepted && job_draws_booking(booking, j)).map(|j| j.min_cores).sum()
    }
}
