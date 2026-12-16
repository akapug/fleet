//! A duty's body, run off the connection's thread so the caller is answered at its deadline (`handler_deadline`)
//! whatever the body does, and the attempts memo (client/PROTOCOL.md "Attempts", gen3 fleetd/server.py `Attempts`): a
//! write a client retries carries one `attempt` on every try, and the tries share one run. A try that finds its key
//! running joins that run; one that finds it finished reads its answer from the memo. A body that panicked is not kept,
//! so a try after it runs again. Another caller, op or request under a reused attempt is its own write.

use fleetd_infra::duty::Refusal;
use serde_json::Value;
use std::collections::{HashMap, VecDeque};
use std::sync::{Arc, Condvar, Mutex, MutexGuard};
use std::time::{Duration, Instant};

fn lock_unpoison<T>(m: &Mutex<T>) -> MutexGuard<'_, T> { m.lock().unwrap_or_else(|e| e.into_inner()) }

/// What a body ended with: its answer, or nothing (it panicked).
pub type Ended = Option<Result<Value, Refusal>>;

/// One body's run, which the connection that started it and any try that joins it wait on.
#[derive(Default)]
pub struct Run { ended: Mutex<Option<Ended>>, done: Condvar }

impl Run {
    pub fn ended(answer: Ended) -> Arc<Run> {
        let run = Run::default();
        *lock_unpoison(&run.ended) = Some(answer);
        Arc::new(run)
    }

    pub fn finish(&self, answer: Ended) {
        *lock_unpoison(&self.ended) = Some(answer);
        self.done.notify_all();
    }

    /// The body's end, or None when `until` came first.
    pub fn wait(&self, until: Instant) -> Option<Ended> {
        let mut ended = lock_unpoison(&self.ended);
        loop {
            if let Some(answer) = ended.as_ref() { return Some(answer.clone()); }
            let left = until.saturating_duration_since(Instant::now());
            if left.is_zero() { return None; }
            ended = self.done.wait_timeout(ended, left).unwrap_or_else(|e| e.into_inner()).0;
        }
    }
}

/// (caller, op, attempt, the request's digest).
pub type Key = (String, String, String, String);

/// Summary of the oldest currently running keyed write attempt.
#[derive(Clone, Debug, PartialEq)]
pub struct OldestRunningAttempt {
    pub age_s: f64,
    pub running: usize,
    pub op: String,
    pub verb: Option<String>,
}

struct RunningEntry {
    run: Arc<Run>,
    started_at: Instant,
    verb: Option<String>,
}

#[derive(Default)]
struct Memo { running: HashMap<Key, RunningEntry>, done: HashMap<Key, (Instant, Result<Value, Refusal>)>, order: VecDeque<Key> }

pub struct Attempts { keep: usize, keep_for: Duration, memo: Mutex<Memo> }

impl Attempts {
    pub fn new(keep: usize, keep_for: Duration) -> Attempts { Attempts { keep, keep_for, memo: Mutex::new(Memo::default()) } }

    /// The run for `key`: a finished one's kept answer, the one still running, or a new one `start` begins. True when
    /// this try started it (its body must call `finished`).
    pub fn run(&self, key: Key, start: impl FnOnce() -> Result<Arc<Run>, Refusal>) -> Result<(Arc<Run>, bool), Refusal> {
        self.run_noted(key, None, start)
    }

    /// As [`Self::run`], recording an optional sub-verb (such as the `cli.run` verb) for live hung-attempt reporting.
    pub fn run_noted(
        &self,
        key: Key,
        verb: Option<String>,
        start: impl FnOnce() -> Result<Arc<Run>, Refusal>,
    ) -> Result<(Arc<Run>, bool), Refusal> {
        let now = Instant::now();
        let mut memo = lock_unpoison(&self.memo);
        memo.prune(now, self.keep, self.keep_for);
        if let Some((_, answer)) = memo.done.get(&key) { return Ok((Run::ended(Some(answer.clone())), false)); }
        if let Some(entry) = memo.running.get(&key) { return Ok((Arc::clone(&entry.run), false)); }
        let run = start()?;
        memo.running.insert(key, RunningEntry { run: Arc::clone(&run), started_at: now, verb });
        Ok((run, true))
    }

    /// The oldest currently running attempt, or None when 0 attempts are running.
    pub fn oldest_running_attempt(&self) -> Option<OldestRunningAttempt> {
        self.oldest_running_attempt_at(Instant::now())
    }

    /// Deterministic clock form of [`Self::oldest_running_attempt`].
    pub fn oldest_running_attempt_at(&self, now: Instant) -> Option<OldestRunningAttempt> {
        let memo = lock_unpoison(&self.memo);
        let running = memo.running.len();
        let (key, entry) = memo.running.iter().min_by(|(ka, ea), (kb, eb)| {
            ea.started_at
                .cmp(&eb.started_at)
                .then_with(|| ka.1.cmp(&kb.1))
                .then_with(|| ka.2.cmp(&kb.2))
        })?;
        Some(OldestRunningAttempt {
            age_s: now.saturating_duration_since(entry.started_at).as_secs_f64(),
            running,
            op: key.1.clone(),
            verb: entry.verb.clone(),
        })
    }

    /// The started run for `key` ended: keep its answer, unless its body panicked.
    pub fn finished(&self, key: &Key, ended: &Ended) {
        let mut memo = lock_unpoison(&self.memo);
        memo.running.remove(key);
        if let Some(answer) = ended {
            let now = Instant::now();
            if memo.done.insert(key.clone(), (now, answer.clone())).is_some() { memo.order.retain(|k| k != key); }
            memo.order.push_back(key.clone());
            memo.prune(now, self.keep, self.keep_for);
        }
    }

    /// Live `(running, done, order)` entry counts for the heap census.
    pub(crate) fn census_counts(&self) -> (usize, usize, usize) {
        let memo = lock_unpoison(&self.memo);
        (memo.running.len(), memo.done.len(), memo.order.len())
    }
}

impl Memo {
    fn prune(&mut self, now: Instant, keep: usize, keep_for: Duration) {
        while let Some(oldest) = self.order.front() {
            let stale = self.done.get(oldest).is_none_or(|(at, _)| now.saturating_duration_since(*at) > keep_for);
            if !stale && self.order.len() <= keep { break; }
            let oldest = self.order.pop_front().expect("front was Some");
            self.done.remove(&oldest);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn key(n: &str) -> Key {
        ("p".into(), "op".into(), n.into(), "d".into())
    }

    #[test]
    fn a_kept_answer_is_bounded_in_count_and_age_and_a_panic_is_not_kept() {
        let a = Attempts::new(2, Duration::from_secs(60));
        for n in ["1", "2", "3"] {
            let (run, started) = a.run(key(n), || Ok(Arc::new(Run::default()))).unwrap();
            assert!(started);
            a.finished(&key(n), &Some(Ok(json!(n))));
            run.finish(Some(Ok(json!(n))));
        }
        let (_, started) = a.run(key("1"), || Ok(Arc::new(Run::default()))).unwrap();
        assert!(started, "the oldest went past the count");
        let (kept, started) = a.run(key("3"), || panic!("kept")).unwrap();
        assert!(!started);
        assert_eq!(kept.wait(Instant::now()), Some(Some(Ok(json!("3")))));
        a.finished(&key("1"), &None);
        let (_, started) = a.run(key("1"), || Ok(Arc::new(Run::default()))).unwrap();
        assert!(started, "a panicked run is not kept");
        let aged = Attempts::new(8, Duration::from_millis(1));
        aged.run(key("x"), || Ok(Arc::new(Run::default()))).unwrap();
        aged.finished(&key("x"), &Some(Ok(json!(1))));
        std::thread::sleep(Duration::from_millis(5));
        assert!(
            aged.run(key("x"), || Ok(Arc::new(Run::default())))
                .unwrap()
                .1,
            "past its age"
        );
    }

    #[test]
    fn oldest_running_attempt_tracks_age_verb_and_clears_on_finish() {
        let a = Attempts::new(8, Duration::from_secs(60));
        assert_eq!(a.oldest_running_attempt(), None);
        let k1: Key = ("p".into(), "cli.run".into(), "a1".into(), "d1".into());
        let k2: Key = ("p".into(), "chat.redact".into(), "a2".into(), "d2".into());
        let (_r1, s1) = a.run_noted(k1.clone(), Some("gate".into()), || Ok(Arc::new(Run::default()))).unwrap();
        assert!(s1);
        std::thread::sleep(Duration::from_millis(20));
        let (_r2, s2) = a.run_noted(k2.clone(), None, || Ok(Arc::new(Run::default()))).unwrap();
        assert!(s2);
        let oldest = a.oldest_running_attempt_at(Instant::now() + Duration::from_secs(10)).expect("oldest present");
        assert_eq!(oldest.running, 2);
        assert_eq!(oldest.op, "cli.run");
        assert_eq!(oldest.verb.as_deref(), Some("gate"));
        assert!(oldest.age_s >= 10.0, "{oldest:?}");
        a.finished(&k1, &Some(Ok(json!(1))));
        let next = a.oldest_running_attempt().expect("second still running");
        assert_eq!(next.running, 1);
        assert_eq!(next.op, "chat.redact");
        assert_eq!(next.verb, None);
        a.finished(&k2, &Some(Ok(json!(2))));
        assert_eq!(a.oldest_running_attempt(), None);
    }
}

#[cfg(test)]
mod hardening_tests {
    use super::*;
    use serde_json::json;

    fn hkey(n: &str) -> Key {
        ("p".into(), "op".into(), n.into(), "d".into())
    }

    #[test]
    fn hardening_memo_prune_does_not_panic_on_future_timestamp() {
        let mut memo = Memo::default();
        let future = Instant::now() + Duration::from_secs(60);
        let k = hkey("future");
        memo.done.insert(k.clone(), (future, Ok(json!(1))));
        memo.order.push_back(k);
        memo.prune(Instant::now(), 8, Duration::from_secs(60));
        assert_eq!(memo.done.len(), 1);
    }

    #[test]
    fn hardening_refinishing_front_key_does_not_pin_expired_entries_behind_it() {
        let attempts = Attempts::new(8, Duration::from_millis(25));
        let k1 = hkey("k1");
        let k2 = hkey("k2");
        attempts.finished(&k1, &Some(Ok(json!(1))));
        attempts.finished(&k2, &Some(Ok(json!(2))));
        std::thread::sleep(Duration::from_millis(15));
        attempts.finished(&k1, &Some(Ok(json!(11))));
        std::thread::sleep(Duration::from_millis(15));
        let (_, started) = attempts
            .run(k2, || Ok(Arc::new(Run::default())))
            .unwrap();
        assert!(
            started,
            "expired k2 must be evicted even after k1 at the front was re-finished"
        );
    }
}
