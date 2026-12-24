//! A job still waiting for a node after its lane or main moved past its commit is cancelled, as a newer push of the same
//! question cancels the older run at its submit (`apply_supersede`, whose key is one branch AND one command). This is the same
//! rule for the runs that key cannot reach: another command of the same lane, and a commit main took since.
//!
//! The source store holds commits and no branch names, so the caller's client says where its lane and main stood
//! ([`LANE_HEAD_KEY`]) and each submit is measured against the newest word on its lane. Only a job whose own commit was its
//! lane's head can be overtaken: a tree with uncommitted changes, a patch, or an older commit asked for by name never is.

use super::{JobEngine, JobRecord, JobState, Value};
use crate::sources::holds_in_history;
use fleetd_infra::text::printable;
use serde_json::json;
use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use std::time::{Duration, Instant};

/// dispatch.overtaken_after_min: how long a background job waits before an overtaken one is cancelled; 0: never.
pub const OVERTAKEN_AFTER: &str = "dispatch.overtaken_after_min";
const DEFAULT_OVERTAKEN_AFTER_MIN: u64 = 60;
/// job.submit `lane_head` {lane, head, trunk?}: the branch the caller's checkout is on, its head commit and main's.
pub(crate) const LANE_HEAD_KEY: &str = "lane_head";
const LANE_MAX: usize = 512;
/// A look takes the store lock once and is of no use more often than this.
const LOOK_EVERY_MS: u64 = 60_000;
/// A word on a lane is forgotten after this; no job waits so long.
const HEARD_KEPT_MS: u64 = 7 * 24 * 3_600_000;
/// How many of main's heads a commit is looked for in: the newest may not be in the source store yet.
const TRUNK_HEADS: usize = 3;
/// How many commit pairs one look asks git about; the rest wait for the next look.
const PAIRS_A_LOOK: usize = 64;
/// No job is judged so soon after fabd starts: who follows which job is known only as each client comes back, and a
/// detached job that `fab job wait` follows carries no word of it.
const CLIENTS_BACK_MS: u64 = 5 * 60_000;
/// How long one look goes on asking git: it runs on the silence watchdog's thread.
const GIT_A_LOOK: Duration = Duration::from_secs(5);

/// The setting's refusal, as it is loaded (daemon.rs) and set live (server.rs); None: another setting.
pub(crate) fn validate(key: &str, v: &Value) -> Option<Result<(), String>> {
    (key == OVERTAKEN_AFTER).then(|| v.as_u64().map(|_| ()).ok_or_else(|| format!("policy.{key} must be a whole number of minutes (0: off)")))
}

fn commit(v: Option<&Value>) -> Option<&str> {
    v.and_then(Value::as_str).filter(|s| matches!(s.len(), 40 | 64) && s.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f')))
}

/// The submit's `lane_head` as its job keeps it.
pub(crate) fn lane_head_spec(v: &Value) -> Result<Value, String> {
    let lane = v.get("lane").and_then(Value::as_str).filter(|l| !l.trim().is_empty() && l.len() <= LANE_MAX && l.chars().all(printable));
    let trunk = v.get("trunk").filter(|t| !t.is_null());
    match (lane, commit(v.get("head"))) {
        (Some(lane), Some(head)) if trunk.is_none() || commit(trunk).is_some() => {
            let mut kept = json!({ "lane": lane, "head": head });
            if let Some(t) = trunk { kept["trunk"] = t.clone(); }
            Ok(kept)
        }
        _ => Err(format!("{LANE_HEAD_KEY} is {{lane, head, trunk}}: a branch name of at most {LANE_MAX} characters and full commit ids (trunk may be absent)")),
    }
}

/// Whose word it is: heads are compared within one project, repository and caller, as `apply_supersede` compares its keys.
type Scope = (String, String, String);
fn scope(j: &JobRecord) -> Scope { (j.project.clone(), j.repo.clone(), j.submitted_by.clone()) }

fn seat(j: &JobRecord) -> &str { j.extra.get("serves").and_then(|s| s["seat"].as_str()).unwrap_or("") }

#[derive(Default)]
pub(super) struct Heads {
    looked_ms: u64,
    /// Lane -> each seat's newest submit there (no seat: ""): when it came, and the head it named. Every box's jobs come from
    /// one caller, so the seat tells two checkouts of one branch name apart.
    lanes: HashMap<(Scope, String), HashMap<String, (u64, String)>>,
    /// Main's newest heads, newest first.
    trunks: HashMap<Scope, Vec<(u64, String)>>,
    /// Whether the second commit's history holds the first; None: the store lacks one of them yet, asked again next look.
    held: HashMap<(String, String), Option<bool>>,
}

impl Heads {
    fn hear(&mut self, j: &JobRecord) {
        let Some(said) = j.extra.get(LANE_HEAD_KEY) else { return };
        let (Some(lane), Some(head)) = (said["lane"].as_str(), said["head"].as_str()) else { return };
        let newest = self.lanes.entry((scope(j), lane.to_owned())).or_default().entry(seat(j).to_owned()).or_default();
        if j.created_ms > newest.0 { *newest = (j.created_ms, head.to_owned()); }
        let Some(trunk) = said["trunk"].as_str() else { return };
        let heads = self.trunks.entry(scope(j)).or_default();
        match heads.iter_mut().find(|(_, sha)| sha == trunk) {
            Some(known) => known.0 = known.0.max(j.created_ms),
            None => heads.push((j.created_ms, trunk.to_owned())),
        }
        heads.sort_by(|a, b| b.cmp(a));
        heads.truncate(TRUNK_HEADS);
    }

    /// The lane's newest head, as `seat` said it or a submit that named no seat; a job that names none hears them all.
    fn lane_head(&self, scope: &Scope, lane: &str, seat: &str) -> Option<String> {
        let said = self.lanes.get(&(scope.clone(), lane.to_owned()))?;
        said.iter().filter(|(by, _)| by.is_empty() || seat.is_empty() || *by == seat).map(|(_, word)| word).max().map(|(_, sha)| sha.clone())
    }

    fn forget(&mut self, now: u64) {
        let fresh = |at: u64| now.saturating_sub(at) < HEARD_KEPT_MS;
        self.lanes.retain(|_, seats| { seats.retain(|_, (at, _)| fresh(*at)); !seats.is_empty() });
        self.trunks.retain(|_, heads| heads.first().is_some_and(|(at, _)| fresh(*at)));
    }
}

/// What moved past a waiting job's commit: its lane's newer head, or main, where the commit landed.
struct Overtaken { id: String, by: String }

/// By its own words the run is a bisect or a mutation. Read only to spare it: a job kept in vain costs a place in line, one
/// cancelled in vain costs an answer.
fn is_proof(j: &JobRecord) -> bool {
    const WORDS: [&str; 5] = ["bisect", "mutant", "mutat", "mut=", "mut-"];
    let says = |text: &str| { let text = text.to_ascii_lowercase(); WORDS.iter().any(|w| text.contains(w)) };
    ["idempotency_key", "serves"].iter().any(|k| j.extra.get(*k).is_some_and(|v| says(&v.to_string()))) || j.command.iter().any(|w| says(w)) || j.env.keys().any(|k| k.eq_ignore_ascii_case("mut") || says(k))
}

/// A waiting job that may have been overtaken, as the look copied it off the store.
struct Waiter { id: String, scope: Scope, lane: String, seat: String, tip: String, bare: PathBuf, trunk: Option<String> }

impl JobEngine {
    /// The submit path's word on a lane: a job that starts and ends between two looks is heard too.
    pub(super) fn hear_lane_head(&self, job: &JobRecord) {
        if job.extra.contains_key(LANE_HEAD_KEY) { if let Ok(mut heads) = self.lane_heads.lock() { heads.hear(job); } }
    }

    /// Background work of the bulk class that has never started, that any node may take, and whose commit was its lane's
    /// head when it was sent. A pin, a strict or exact ask and a pair is a measurement of that commit; land, gate, proof and
    /// keeper runs have owners that withdraw them. A bisect or a mutation asks about the commit it names, whatever came after.
    fn may_be_overtaken(&self, j: &JobRecord) -> bool {
        let asked = |key: &str| j.extra.get(key).is_some_and(|v| !v.is_null());
        j.state == JobState::Accepted && j.assigned_host.is_none() && j.current_attempt_id.is_none() && j.attempt_count == 0 && j.displaced_by.is_none()
            && crate::priority_rank(&j.priority) >= crate::priority_rank(crate::RESEARCH_PRIORITY)
            && self.job_class(j) == "bulk" && j.extra.get("kind").and_then(Value::as_str) != Some("LAND") && !asked("gate")
            && j.pin_host.is_none() && !j.strict && !asked("cores_exact") && !asked(super::BOOKING_KEY)
            && crate::node_drain::canary_of(j).is_none() && !crate::requirements::has_pair_marker(&j.extra)
            && j.extra.get(LANE_HEAD_KEY).is_some_and(|said| said["head"].is_string() && j.extra.get("tip") == Some(&said["head"]))
            && !is_proof(j)
    }

    /// A client waits for this job's end now, or did within the grace a lost one has to come back.
    fn awaited(&self, j: &JobRecord, now: u64, grace_ms: u64) -> bool {
        let (active, last) = self.followers.lock().ok().and_then(|m| m.get(&j.job_id).copied()).unwrap_or((0, None));
        let attached = j.extra.get("custody").and_then(Value::as_str) == Some("attached");
        // After a restart no follower is known yet: an attached client has the same grace from the start.
        let seen = if attached { Some(last.unwrap_or(0).max(self.started_at_ms)) } else { last };
        active > 0 || seen.is_some_and(|at| now.saturating_sub(at) < grace_ms)
    }

    /// Cancel each overtaken job that waited past [`OVERTAKEN_AFTER`]; the jobs cancelled. The store lock is held for one
    /// walk of the live jobs and again for the cancels, which judge each job anew; git runs beside it.
    pub fn stop_overtaken(&self, now: u64) -> Vec<String> {
        if now.saturating_sub(self.started_at_ms) < CLIENTS_BACK_MS { return Vec::new(); }
        match self.lane_heads.lock() {
            Ok(mut heads) if now.saturating_sub(heads.looked_ms) >= LOOK_EVERY_MS => heads.looked_ms = now,
            _ => return Vec::new(),
        }
        if self.is_draining() { return Vec::new(); }
        let (after_ms, grace_ms, waiting) = {
            let Ok(guard) = self.lock_store() else { return Vec::new() };
            let snap = guard.snapshot();
            let after_ms = self.live_setting(snap, OVERTAKEN_AFTER).and_then(Value::as_u64).unwrap_or(DEFAULT_OVERTAKEN_AFTER_MIN).saturating_mul(60_000);
            if after_ms == 0 { return Vec::new(); }
            let grace_ms = self.client_lost_grace_s(snap).saturating_mul(1000).max(LOOK_EVERY_MS);
            let Ok(mut heads) = self.lane_heads.lock() else { return Vec::new() };
            let live = self.live_job_ids(snap);
            let waiting: Vec<Waiter> = live.iter(snap).inspect(|j| heads.hear(j))
                .filter(|j| waited_ms(j, now) >= after_ms && self.may_be_overtaken(j) && !self.awaited(j, now, grace_ms))
                .filter_map(|j| Some(Waiter {
                    id: j.job_id.clone(), scope: scope(j), lane: j.extra.get(LANE_HEAD_KEY)?["lane"].as_str()?.to_owned(), seat: seat(j).to_owned(),
                    tip: j.extra.get("tip")?.as_str()?.to_owned(), bare: PathBuf::from(j.extra.get("source_bare_dir")?.as_str()?),
                    trunk: j.extra.get(LANE_HEAD_KEY)?["trunk"].as_str().map(str::to_owned),
                })).collect();
            heads.forget(now);
            (after_ms, grace_ms, waiting)
        };
        let overtaken = self.overtaken(&waiting);
        if overtaken.is_empty() { return Vec::new(); }
        let Ok(mut guard) = self.lock_store() else { return Vec::new() };
        let mut stopped = Vec::new();
        for Overtaken { id, by } in overtaken {
            // Judged anew under the lock: it may have started, ended or found a waiter while git ran.
            let Some(job) = guard.snapshot_mut().jobs.get_mut(&id) else { continue };
            if waited_ms(job, now) < after_ms || !self.may_be_overtaken(job) || self.awaited(job, now, grace_ms) { continue; }
            let reason = format!("overtaken by {by} after {} min; send it again if you still need it (--no-supersede keeps it in line)", waited_ms(job, now) / 60_000);
            job.extra.insert("reason".to_owned(), json!(reason));
            job.extra.remove("last_reason");
            job.state = JobState::Cancelled;
            job.set_failure_class(None);
            (job.finished_ms, job.updated_ms, job.revision) = (Some(now), now, job.revision.saturating_add(1));
            self.sync_active_job(guard.snapshot(), &id, false);
            stopped.push(id);
        }
        if stopped.is_empty() || self.commit_store(guard.as_mut()).is_err() { return Vec::new(); }
        stopped
    }

    /// Each waiter whose lane or main moved past its commit, and what overtook it.
    fn overtaken(&self, waiting: &[Waiter]) -> Vec<Overtaken> {
        let (mut asked, mut found) = (HashSet::new(), Vec::new());
        let (mut left, began) = (PAIRS_A_LOOK, Instant::now());
        let mut holds = |bare: &std::path::Path, of: &str, by: &str| -> Option<bool> {
            let pair = (of.to_owned(), by.to_owned());
            let known = self.lane_heads.lock().ok().and_then(|h| h.held.get(&pair).copied());
            let said = match known {
                Some(said) => said,
                None if left == 0 || began.elapsed() >= GIT_A_LOOK => return None,
                None => { left -= 1; holds_in_history(bare, of, by, GIT_A_LOOK) }
            };
            if let Ok(mut h) = self.lane_heads.lock() { h.held.insert(pair.clone(), said); }
            asked.insert(pair);
            said
        };
        for w in waiting {
            let (head, trunks) = match self.lane_heads.lock() {
                Ok(h) => (h.lane_head(&w.scope, &w.lane, &w.seat), h.trunks.get(&w.scope).cloned().unwrap_or_default()),
                Err(_) => return found,
            };
            // A commit main held when it was sent is a test of main, by a fresh lane's baseline, a bisect by hand or a control: neither
            // main nor its lane moves past it. Where its main is not in the store yet that is not known, and the job stays.
            if w.trunk.as_ref().is_some_and(|m| *m == w.tip || holds(&w.bare, &w.tip, m) != Some(false)) { continue; }
            let newest_holding = trunks.iter().find(|(_, m)| *m != w.tip && holds(&w.bare, &w.tip, m) == Some(true)).map(|(_, m)| m);
            let by = if newest_holding.is_some() || trunks.iter().any(|(_, m)| *m == w.tip) {
                // Main's newest head itself is overtaken by nothing.
                newest_holding.filter(|_| trunks.first().is_some_and(|(_, m)| *m != w.tip))
                    .map(|m| format!("{} on main, where its commit {} landed,", short(m), short(&w.tip)))
            } else {
                // Only a head that holds this job's commit is a move past it: an older checkout of the lane does not, nor does the tip
                // of other work sent under the same lane name, nor a rebuilt lane. One the store lacks proves nothing.
                head.filter(|h| *h != w.tip && holds(&w.bare, &w.tip, h) == Some(true)).map(|h| format!("{} on {}", short(&h), w.lane))
            };
            if let Some(by) = by { found.push(Overtaken { id: w.id.clone(), by }); }
        }
        if let Ok(mut h) = self.lane_heads.lock() { h.held.retain(|pair, said| said.is_some() && asked.contains(pair)); }
        found
    }
}

fn short(sha: &str) -> &str { sha.get(..12).unwrap_or(sha) }
fn waited_ms(j: &JobRecord, now: u64) -> u64 { now.saturating_sub(if j.queued_ms > 0 { j.queued_ms } else { j.created_ms }) }
