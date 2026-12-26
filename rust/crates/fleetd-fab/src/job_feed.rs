//! Waits on a job's change, woken by the change.

use crate::store::{AuditEntry, FabStore, Principal, Receipt, StoreSnapshot};
use crate::FabError;
use serde_json::Value;
use std::collections::{BTreeMap, BTreeSet, HashMap, VecDeque};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, PoisonError};
use std::time::Instant;

/// `job_wait_poll_ms` paced the reads this feed replaced. A policy file that still holds it starts fabd as before.
pub fn retired(key: &str) -> bool { key == "job_wait_poll_ms" }

fn held<T>(m: &Mutex<T>) -> MutexGuard<'_, T> { m.lock().unwrap_or_else(PoisonError::into_inner) }

/// Who waits for which job. Its lock is taken under the store lock (`publish`), never the other way round.
#[derive(Default)]
pub(crate) struct JobFeed(Mutex<Waiters>);

#[derive(Default)]
struct Waiters {
    last: u64,
    inboxes: HashMap<u64, Arc<Inbox>>,
    watched: BTreeMap<String, Vec<Watch>>,
    /// The callers of streams as their records last read, by waiter.
    callers: HashMap<u64, (String, Option<Principal>)>,
    over: bool,
}

/// The member a waiter is woken as when its caller's own record changed (`Waiter::vouch`). No job's wait is called this.
pub(crate) const CALLER: u64 = 0;

struct Watch { waiter: u64, member: u64, seen: Option<u64> }

/// Whether `job` has ended or left the revision `seen`.
fn moved_on(snap: &StoreSnapshot, job: &str, seen: Option<u64>) -> bool {
    snap.jobs.get(job).is_none_or(|j| j.state.is_terminal() || seen != Some(j.revision))
}

impl JobFeed {
    /// Put this feed between `store` and everyone who commits to it.
    pub(crate) fn attach(store: &Mutex<Box<dyn FabStore>>) -> Arc<Self> {
        let feed = Arc::new(Self::default());
        let mut at = held(store);
        let inner = std::mem::replace(&mut *at, Box::new(Moved(StoreSnapshot::new("", 0, String::new()))));
        *at = Box::new(FedStore { inner, feed: Arc::clone(&feed) });
        feed
    }

    pub(crate) fn open(self: &Arc<Self>) -> Waiter {
        let mut all = held(&self.0);
        all.last += 1;
        let inbox = Arc::new(Inbox::default());
        held(&inbox.post).over = all.over;
        let id = all.last;
        all.inboxes.insert(id, Arc::clone(&inbox));
        Waiter { feed: Arc::clone(self), id, inbox, members: BTreeMap::new() }
    }

    /// Wake every wait for the service's drain, and each one opened later at once.
    pub(crate) fn end(&self) {
        let mut all = held(&self.0);
        all.over = true;
        for inbox in all.inboxes.values() { inbox.end(); }
    }

    fn publish(&self, snap: &StoreSnapshot) {
        let mut all = held(&self.0);
        let all = &mut *all;
        for (id, (name, was)) in &mut all.callers {
            let now = snap.principals.get(name);
            if now != was.as_ref() {
                *was = now.cloned();
                if let Some(inbox) = all.inboxes.get(id) { inbox.ready(CALLER); }
            }
        }
        for (job, watches) in &all.watched {
            for w in watches {
                if moved_on(snap, job, w.seen) {
                    if let Some(inbox) = all.inboxes.get(&w.waiter) { inbox.ready(w.member); }
                }
            }
        }
    }
}

/// What one waiting thread is woken for.
#[derive(Default)]
pub(crate) struct Inbox { post: Mutex<Post>, moved: Condvar }

#[derive(Default)]
struct Post { ready: BTreeSet<u64>, frames: VecDeque<Value>, over: bool }

impl Inbox {
    fn ready(&self, member: u64) {
        if held(&self.post).ready.insert(member) { self.moved.notify_all(); }
    }

    /// Hand a stream's frame to its waiter, holding the reader back while `room` of them lie unread; false once it is over.
    pub(crate) fn push(&self, frame: Value, room: usize) -> bool {
        let mut post = self.moved.wait_while(held(&self.post), |p| !p.over && p.frames.len() >= room).unwrap_or_else(PoisonError::into_inner);
        if post.over { return false; }
        post.frames.push_back(frame);
        self.moved.notify_all();
        true
    }

    pub(crate) fn end(&self) {
        held(&self.post).over = true;
        self.moved.notify_all();
    }
}

pub(crate) struct Turn { pub(crate) ready: BTreeSet<u64>, pub(crate) frames: VecDeque<Value>, pub(crate) over: bool }

/// One waiting thread's place in the feed: a call's one job, or the many a stream carries.
pub(crate) struct Waiter { feed: Arc<JobFeed>, id: u64, inbox: Arc<Inbox>, members: BTreeMap<u64, String> }

impl Waiter {
    pub(crate) fn inbox(&self) -> Arc<Inbox> { Arc::clone(&self.inbox) }

    /// Be woken as `member` once `job` ends or leaves the revision `seen`, and at once where `snap` says it already has. The
    /// store's snapshot is only had under its lock, so no commit falls between that look and the watch.
    pub(crate) fn watch(&mut self, snap: &StoreSnapshot, member: u64, job: &str, seen: Option<u64>) {
        if self.members.contains_key(&member) { return; }
        held(&self.feed.0).watched.entry(job.to_owned()).or_default().push(Watch { waiter: self.id, member, seen });
        self.members.insert(member, job.to_owned());
        if moved_on(snap, job, seen) { self.inbox.ready(member); }
    }

    /// Be woken as `CALLER` once `actor`'s keys, tokens or standing change, so a caller cut off loses its waits then and not
    /// at their next answer.
    pub(crate) fn vouch(&self, snap: &StoreSnapshot, actor: &str) {
        held(&self.feed.0).callers.insert(self.id, (actor.to_owned(), snap.principals.get(actor).cloned()));
    }

    pub(crate) fn unwatch(&mut self, member: u64) {
        let Some(job) = self.members.remove(&member) else { return };
        Self::forget(&mut held(&self.feed.0), &job, self.id, Some(member));
        held(&self.inbox.post).ready.remove(&member);
    }

    fn forget(all: &mut Waiters, job: &str, waiter: u64, member: Option<u64>) {
        if let Some(watches) = all.watched.get_mut(job) {
            watches.retain(|w| w.waiter != waiter || member.is_some_and(|m| m != w.member));
            if watches.is_empty() { all.watched.remove(job); }
        }
    }

    /// Sleep until something is there or `until` passes.
    pub(crate) fn take(&self, until: Instant) -> Turn {
        let left = until.saturating_duration_since(Instant::now());
        let (mut post, _) = self.inbox.moved.wait_timeout_while(held(&self.inbox.post), left, |p| !p.over && p.ready.is_empty() && p.frames.is_empty())
            .unwrap_or_else(PoisonError::into_inner);
        let turn = Turn { ready: std::mem::take(&mut post.ready), frames: std::mem::take(&mut post.frames), over: post.over };
        if !turn.frames.is_empty() { self.inbox.moved.notify_all(); }
        turn
    }
}

impl Drop for Waiter {
    fn drop(&mut self) {
        let mut all = held(&self.feed.0);
        all.inboxes.remove(&self.id);
        all.callers.remove(&self.id);
        for job in self.members.values() { Self::forget(&mut all, job, self.id, None); }
        drop(all);
        self.inbox.end();
    }
}

/// The store, telling the feed of every commit. A failed one is told too: it puts the snapshot back.
struct FedStore { inner: Box<dyn FabStore>, feed: Arc<JobFeed> }

impl FabStore for FedStore {
    fn writer_epoch(&self) -> u64 { self.inner.writer_epoch() }
    fn writer_instance(&self) -> &str { self.inner.writer_instance() }
    fn snapshot(&self) -> &StoreSnapshot { self.inner.snapshot() }
    fn snapshot_mut(&mut self) -> &mut StoreSnapshot { self.inner.snapshot_mut() }
    fn commit(&mut self) -> Result<(), FabError> {
        let done = self.inner.commit();
        self.feed.publish(self.inner.snapshot());
        done
    }
    fn commit_receipt(&mut self, lookup: &str) -> Result<(), FabError> {
        let done = self.inner.commit_receipt(lookup);
        self.feed.publish(self.inner.snapshot());
        done
    }
    fn job_beyond_snapshot(&self, job_id: &str) -> Result<Option<StoreSnapshot>, FabError> { self.inner.job_beyond_snapshot(job_id) }
    fn read_back_job(&self, job_id: &str) -> Result<Option<crate::store::JobRecord>, FabError> { self.inner.read_back_job(job_id) }
    fn persist_job_extra(
        &mut self,
        job_id: &str,
        update: &mut dyn FnMut(&mut crate::store::JobRecord) -> Result<(), FabError>,
    ) -> Result<Option<crate::store::JobRecord>, FabError> {
        let done = self.inner.persist_job_extra(job_id, update);
        self.feed.publish(self.inner.snapshot());
        done
    }
    fn jobs_starting(&self, project: &str, start: &str) -> Result<Vec<String>, FabError> { self.inner.jobs_starting(project, start) }
    fn receipt_beyond_snapshot(&self, principal: &str, op: &str, key: &str) -> Result<Option<Receipt>, FabError> {
        self.inner.receipt_beyond_snapshot(principal, op, key)
    }
    /// The trait default here would keep every receipt for the process: the bounds live in the store the rows are written to.
    fn receipt_window(&self) -> (u64, u64) { self.inner.receipt_window() }
    fn rewrite_specs(&mut self, rows: &[crate::spec_text::Rewrite]) -> Result<u64, FabError> { self.inner.rewrite_specs(rows) }
    fn retire_results(&mut self, jobs: &[(String, String)], before: i64, free: crate::store::Free<'_>) -> Result<u64, FabError> { self.inner.retire_results(jobs, before, free) }
    fn retire_outbox(&mut self, before: i64, through: i64, limit: usize) -> Result<u64, FabError> { self.inner.retire_outbox(before, through, limit) }
    fn append_audit(&mut self, actor: &str, op: &str, payload_hash: &str) -> Result<AuditEntry, FabError> { self.inner.append_audit(actor, op, payload_hash) }
    fn verify_audit_chain(&self) -> Result<u64, FabError> { self.inner.verify_audit_chain() }
}

/// Stands in the mutex while `attach` holds its lock, so nobody reads it.
struct Moved(StoreSnapshot);

impl FabStore for Moved {
    fn writer_epoch(&self) -> u64 { 0 }
    fn writer_instance(&self) -> &str { "" }
    fn snapshot(&self) -> &StoreSnapshot { &self.0 }
    fn snapshot_mut(&mut self) -> &mut StoreSnapshot { &mut self.0 }
    fn commit(&mut self) -> Result<(), FabError> { Err(FabError::internal("the store is being moved")) }
    fn append_audit(&mut self, _: &str, _: &str, _: &str) -> Result<AuditEntry, FabError> { Err(FabError::internal("the store is being moved")) }
    fn verify_audit_chain(&self) -> Result<u64, FabError> { Err(FabError::internal("the store is being moved")) }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::store::{JobRecord, JobState};
    use std::time::Duration;

    fn store(jobs: usize) -> Mutex<Box<dyn FabStore>> {
        struct Memory(StoreSnapshot);
        impl FabStore for Memory {
            fn writer_epoch(&self) -> u64 { 1 }
            fn writer_instance(&self) -> &str { "test" }
            fn snapshot(&self) -> &StoreSnapshot { &self.0 }
            fn snapshot_mut(&mut self) -> &mut StoreSnapshot { &mut self.0 }
            fn commit(&mut self) -> Result<(), FabError> { Ok(()) }
            fn append_audit(&mut self, _: &str, _: &str, _: &str) -> Result<AuditEntry, FabError> { Err(FabError::internal("unused")) }
            fn verify_audit_chain(&self) -> Result<u64, FabError> { Ok(0) }
        }
        let mut snap = StoreSnapshot::new("test", 1, "test".to_owned());
        let row: JobRecord = serde_json::from_value(serde_json::json!({
            "job_id": "", "project": "p", "repo": "r", "submitted_by": "root", "command": ["true"], "workdir": null, "env": {},
            "state": "RUNNING", "min_cores": 1, "max_cores": 1, "allocated_cores": 1, "pin_host": null, "strict": false,
            "exclude_hosts": [], "land_priority": false, "assigned_host": null, "current_attempt_id": null, "attempt_count": 0,
            "exit_code": null, "log_path": null, "artifacts": [], "created_ms": 0, "updated_ms": 0, "finished_ms": null,
            "displaced_by": null, "revision": 1,
        })).unwrap();
        for n in 0..jobs { snap.jobs.insert(name(n), JobRecord { job_id: name(n), ..row.clone() }); }
        Mutex::new(Box::new(Memory(snap)))
    }

    fn name(n: usize) -> String { format!("job_{n:024x}") }

    fn change(store: &Mutex<Box<dyn FabStore>>, job: usize, with: impl Fn(&mut JobRecord)) {
        let mut at = held(store);
        with(at.snapshot_mut().jobs.get_mut(&name(job)).unwrap());
        at.commit().unwrap();
    }

    fn woken(w: &Waiter) -> Turn { w.take(Instant::now()) }

    #[test]
    fn one_change_among_a_thousand_waits_wakes_one() {
        let store = store(1000);
        let feed = JobFeed::attach(&store);
        let waits: Vec<Waiter> = (0..1000).map(|n| { let mut w = feed.open(); w.watch(held(&store).snapshot(), 1, &name(n), Some(1)); w }).collect();
        change(&store, 617, |j| j.revision += 1);
        let woke: Vec<usize> = waits.iter().enumerate().filter(|(_, w)| !woken(w).ready.is_empty()).map(|(n, _)| n).collect();
        assert_eq!(woke, [617]);
        held(&store).commit().unwrap();
        change(&store, 5, |j| { j.extra.insert("note".to_owned(), serde_json::json!("same revision")); });
        assert!(waits[5].take(Instant::now()).ready.is_empty(), "a commit that left the revision alone woke its wait");
    }

    /// A commit after the wait was named and before it sleeps is found by the sleep: this is the gap a condition with no
    /// record of what it was rung for loses.
    #[test]
    fn a_change_between_the_read_and_the_sleep_wakes_the_sleep() {
        let store = store(2);
        let feed = JobFeed::attach(&store);
        let mut wait = feed.open();
        wait.watch(held(&store).snapshot(), 1, &name(0), Some(1));
        wait.watch(held(&store).snapshot(), 2, &name(1), Some(1));
        assert!(woken(&wait).ready.is_empty(), "nothing has changed");
        change(&store, 0, |j| j.revision += 1);
        change(&store, 1, |j| j.state = JobState::Succeeded);
        let turn = wait.take(Instant::now() + Duration::from_secs(120));
        assert_eq!(turn.ready, BTreeSet::from([1, 2]), "a job that moved on, and one that ended at the same revision");
        assert!(!turn.over);
        wait.unwatch(1);
        change(&store, 0, |j| j.revision += 1);
        assert!(!woken(&wait).ready.contains(&1), "a wait given up was woken");
        for (member, job) in [(3, 0), (4, 1)] { wait.watch(held(&store).snapshot(), member, &name(job), Some(1)); }
        assert_eq!(woken(&wait).ready, BTreeSet::from([3, 4]), "a wait named after its job moved on is told at once");
    }

    #[test]
    fn a_drain_wakes_every_wait_and_those_that_come_after() {
        let feed = JobFeed::attach(&store(1));
        let before: Vec<Waiter> = (0..50).map(|_| feed.open()).collect();
        assert!(before.iter().all(|w| !woken(w).over));
        feed.end();
        assert!(before.iter().chain(&[feed.open()]).all(|w| woken(w).over));
    }

    #[test]
    fn a_waiter_that_left_leaves_nothing_behind() {
        let store = store(3);
        let feed = JobFeed::attach(&store);
        let mut wait = feed.open();
        for n in 0..3 { wait.watch(held(&store).snapshot(), n as u64 + 1, &name(n), Some(1)); }
        wait.vouch(held(&store).snapshot(), "root");
        drop(wait);
        let all = held(&feed.0);
        assert!(all.inboxes.is_empty() && all.watched.is_empty() && all.callers.is_empty());
    }
}
