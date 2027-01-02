//! What the landing engines heard of each test, held between two failed tests.
//!
//! An engine's log is 200 MB and grows by the minute, and this answers inside a hook: a log is read whole once, and from
//! then on only what was written since. Kept is who answered what on which commit, and which commits a job was asked on.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Condvar, LazyLock, Mutex, PoisonError};
use std::time::Duration;

use fleetd_land::kinds::{Answer, Because, ChangeId, Check, Landed, Oid, Proof, TestId};
use fleetd_land::log::{Ending, Event, Tail};

/// One test on one commit, the second of the last answer. None: red and green there.
/// 12 bytes each so bounded per-test history stays compact.
#[derive(Clone, Copy)]
struct Row {
    sha: u32,
    at_s: u32,
    part: u16,
    green: Option<bool>,
}
const SPARE: usize = 8;
/// How many landing logs are kept warm in memory at once.
const MAX_LOGS: usize = 8;
/// Hard per-log memory budget (8 MiB; live steady state is ~3–6 MiB after stratified compaction).
const MAX_LOG_BYTES: usize = 8 << 20;
/// Retention window: 14 days covers both `FLAKE_WINDOW_S` (7d) and `ORDERED = 12000` commits on main (~13.7d).
const RETENTION_S: u32 = 14 * 86_400;
/// Newest exact green runs preserved per `(test, part)` for commit-level base matches.
const RECENT_GREEN_PER_TEST: usize = 16;
/// Time bucket width for older green anchors within `RETENTION_S` (1 anchor per 6h).
const GREEN_BUCKET_S: u32 = 6 * 3600;
/// Inline compaction trigger per test so even a single hot test never accumulates unbounded green rows.
const COMPACT_TEST_AT: usize = 80;
/// Periodic whole-index compaction cadence during cold log loads.
const COMPACT_EVERY: usize = 32_768;
/// Cap on `jobs` entries kept per log (newest jobs by last proof timestamp).
const MAX_JOBS_PER_LOG: usize = 16_384;

/// Names by number: a commit stands in thousands of rows. Uses one `Arc<str>` shared by `ids` and `all`.
#[derive(Default)]
struct Names {
    ids: HashMap<Arc<str>, u32>,
    all: Vec<Arc<str>>,
}

impl Names {
    fn id(&mut self, name: &str) -> u32 {
        if let Some(id) = self.ids.get(name) {
            return *id;
        }
        let id = u32::try_from(self.all.len()).unwrap_or(u32::MAX);
        let shared: Arc<str> = Arc::from(name);
        self.all.push(Arc::clone(&shared));
        self.ids.insert(shared, id);
        id
    }

    fn of(&self, id: u32) -> &str {
        self.all.get(id as usize).map_or("", |name| name)
    }

    fn bytes(&self) -> usize {
        let strings: usize = self.all.iter().map(|s| s.len() + 2 * std::mem::size_of::<usize>()).sum();
        let vec_b = self.all.capacity() * std::mem::size_of::<Arc<str>>();
        let map_b = self.ids.capacity() * (std::mem::size_of::<(Arc<str>, u32)>() + 1);
        strings + vec_b + map_b
    }
}

#[derive(Default)]
pub(super) struct Index {
    parts: Names,
    shas: Names,
    tests: HashMap<Box<str>, Vec<Row>>,
    /// `job -> (last_at_s, shas)` so old jobs prune alongside old rows.
    jobs: HashMap<Box<str>, (u32, Vec<u32>)>,
    /// Newest failed proof's job id for `(test, part, sha)`, kept only for non-green rows.
    red_jobs: HashMap<(Box<str>, u16, u32), Box<str>>,
    /// What landed, by whom: for whose red a red of main is.
    lands: Vec<Landing>,
    seats: Names,
    /// The change the last hunt named guilty of a `(test, part)`'s red.
    named: HashMap<(Box<str>, u16), Named>,
    max_at_s: u32,
    pending_inserts: usize,
}

/// One landing: its commit on main, when, the author the landing log names, the task its lane names (0: none), and the
/// parts of the project its own files stand in, by the id in `Index::parts`.
#[derive(Clone)]
struct Landing {
    sha: u32,
    at_s: u32,
    who: u32,
    task: u32,
    parts: Vec<u32>,
}

/// A guilty change that stands on main, with the first red, or one taken out, with the commit that did it.
#[derive(Clone)]
pub(super) struct Named {
    pub(super) change: ChangeId,
    pub(super) at: Oid,
    pub(super) out: bool,
    at_s: u32,
}

/// Whom a row names guilty of which test. None: its hunt ended and names nobody.
fn names(event: &Event, at_ms: u64) -> Option<(TestId, Option<Named>)> {
    let named = |change: &ChangeId, at: &Oid, out| Named { change: change.clone(), at: at.clone(), out, at_s: u32::try_from(at_ms / 1000).unwrap_or(u32::MAX) };
    match event {
        // The row of the taking out, just before, has the name.
        Event::Hunted { end: Ending::TookOut, .. } => None,
        Event::Hunted { test, first_red, guilty, .. } => Some((test.clone(), guilty.as_ref().map(|g| named(g, first_red, false)))),
        Event::TakenOut { change, commit, because: Because::Test(test), .. } => Some((test.clone(), Some(named(change, commit, true)))),
        _ => None,
    }
}

fn task_of(change: &str) -> u32 {
    let after = change.rsplit_once("task-").map_or("", |(_, rest)| rest);
    after[..after.len() - after.trim_start_matches(|c: char| c.is_ascii_digit()).len()].parse().unwrap_or(0)
}

fn compact_test_rows(rows: &mut Vec<Row>, cutoff: u32, recent_green: usize, bucket_s: u32) {
    rows.retain(|r| r.at_s >= cutoff);
    let green_count = rows.iter().filter(|r| r.green == Some(true)).count();
    if green_count <= recent_green {
        return;
    }
    let mut kept: Vec<Row> = Vec::with_capacity(rows.len().min(recent_green + 64));
    let mut greens: Vec<Row> = Vec::with_capacity(green_count);
    for &r in rows.iter() {
        if r.green == Some(true) {
            greens.push(r);
        } else {
            kept.push(r);
        }
    }
    // Sort greens by (part, at_s desc, sha desc) so each part keeps its newest `recent_green` verbatim
    // plus at most one green anchor per `bucket_s` window for older bases.
    greens.sort_unstable_by(|a, b| a.part.cmp(&b.part).then_with(|| b.at_s.cmp(&a.at_s)).then_with(|| b.sha.cmp(&a.sha)));
    let mut cur_part = u16::MAX;
    let mut part_kept = 0usize;
    let mut last_bucket = u32::MAX;
    for r in greens {
        if r.part != cur_part {
            cur_part = r.part;
            part_kept = 0;
            last_bucket = u32::MAX;
        }
        if part_kept < recent_green {
            kept.push(r);
            part_kept += 1;
        } else if let Some(b) = r.at_s.checked_div(bucket_s) {
            if b != last_bucket {
                last_bucket = b;
                kept.push(r);
            }
        }
    }
    *rows = kept;
    if rows.capacity() > rows.len().saturating_mul(2).max(SPARE) {
        rows.shrink_to_fit();
    }
}

impl Index {
    fn land(&mut self, landed: &Landed, at_ms: u64) {
        let at_s = u32::try_from(at_ms / 1000).unwrap_or(u32::MAX);
        self.max_at_s = self.max_at_s.max(at_s);
        let parts = landed.touched.parts.iter().map(|part| self.parts.id(part)).collect();
        let landing = Landing { sha: self.shas.id(landed.place.commit.as_str()), at_s, who: self.seats.id(&landed.author), task: task_of(&landed.change.0), parts };
        self.lands.push(landing);
    }

    fn name(&mut self, (test, named): (TestId, Option<Named>)) {
        let [part, _, test]: [String; 3] = test.into();
        let key = (test.into(), u16::try_from(self.parts.id(&part)).unwrap_or(u16::MAX));
        match named {
            Some(named) => drop(self.named.insert(key, named)),
            None => drop(self.named.remove(&key)),
        }
    }

    /// Whom the engine named guilty of a test's red, by part of the workspace.
    pub(super) fn named<'a>(&'a self, test: &'a str) -> impl Iterator<Item = (&'a str, &'a Named)> {
        self.named.iter().filter(move |((t, _), _)| **t == *test).map(|((_, part), named)| (self.parts.of((*part).into()), named))
    }

    /// The landings held: the commit, the author, the task, and the parts of the project its own files stand in.
    pub(super) fn lands(&self) -> impl Iterator<Item = (&str, &str, u32, Vec<&str>)> {
        self.lands.iter().map(|l| (self.shas.of(l.sha), self.seats.of(l.who), l.task, l.parts.iter().map(|id| self.parts.of(*id)).collect()))
    }

    fn take(&mut self, proof: &Proof) {
        let at_s = u32::try_from(proof.ended_ms / 1000).unwrap_or(u32::MAX);
        if at_s > self.max_at_s {
            self.max_at_s = at_s;
        }
        let cutoff = self.max_at_s.saturating_sub(RETENTION_S);
        if at_s < cutoff {
            return;
        }
        let sha = self.shas.id(proof.place.commit.as_str());
        let job_entry = self.jobs.entry(proof.job.as_str().into()).or_insert_with(|| (at_s, Vec::new()));
        if at_s > job_entry.0 {
            job_entry.0 = at_s;
        }
        if !job_entry.1.contains(&sha) {
            job_entry.1.push(sha);
        }
        let Check::Test(id) = &proof.check else { return };
        let green = match proof.answer {
            Answer::Passed => true,
            Answer::Failed => false,
            Answer::NotAnswered(_) => return,
        };
        let [part, _, name]: [String; 3] = id.clone().into();
        let part = u16::try_from(self.parts.id(&part)).unwrap_or(u16::MAX);
        let row = Row { part, sha, at_s, green: Some(green) };
        let test_name: Box<str> = name.into();
        if !green && !proof.job.is_empty() {
            self.red_jobs.insert((test_name.clone(), part, sha), proof.job.as_str().into());
        }
        let rows = self.tests.entry(test_name).or_default();
        match rows.iter_mut().find(|r| (r.part, r.sha) == (row.part, row.sha)) {
            Some(r) => *r = Row { green: r.green.filter(|g| *g == green), ..row },
            None => {
                if rows.len() == rows.capacity() {
                    rows.reserve_exact(SPARE);
                }
                rows.push(row);
                if rows.len() >= COMPACT_TEST_AT {
                    compact_test_rows(rows, cutoff, RECENT_GREEN_PER_TEST, GREEN_BUCKET_S);
                }
            }
        }
        self.pending_inserts += 1;
        if self.pending_inserts >= COMPACT_EVERY {
            self.compact();
        }
    }

    fn compact(&mut self) {
        self.pending_inserts = 0;
        let cutoff = self.max_at_s.saturating_sub(RETENTION_S);
        self.compact_with(cutoff, RECENT_GREEN_PER_TEST, GREEN_BUCKET_S, MAX_JOBS_PER_LOG);
        if self.bytes() > MAX_LOG_BYTES {
            self.compact_with(cutoff, 4, 86_400, 4_096);
        }
        if self.bytes() > MAX_LOG_BYTES {
            let short_cutoff = self.max_at_s.saturating_sub(7 * 86_400);
            self.compact_with(short_cutoff, 2, 0, 2_048);
        }
    }

    fn compact_with(&mut self, cutoff: u32, recent_green: usize, bucket_s: u32, max_jobs: usize) {
        for rows in self.tests.values_mut() {
            compact_test_rows(rows, cutoff, recent_green, bucket_s);
        }
        self.tests.retain(|_, v| !v.is_empty());
        self.red_jobs.retain(|(test, part, sha), _| {
            self.tests.get(test).is_some_and(|rows| rows.iter().any(|r| r.part == *part && r.sha == *sha && r.green != Some(true)))
        });
        self.jobs.retain(|_, (at, _)| *at >= cutoff);
        self.lands.retain(|l| l.at_s >= cutoff);
        self.named.retain(|_, n| n.at_s >= cutoff);
        if self.jobs.len() > max_jobs {
            let mut ages: Vec<u32> = self.jobs.values().map(|(at, _)| *at).collect();
            let keep_idx = ages.len().saturating_sub(max_jobs);
            let (_, nth, _) = ages.select_nth_unstable(keep_idx);
            let min_keep = *nth;
            self.jobs.retain(|_, (at, _)| *at >= min_keep);
            if self.jobs.len() > max_jobs {
                let excess = self.jobs.len() - max_jobs;
                let drop_keys: Vec<Box<str>> = self
                    .jobs
                    .iter()
                    .filter(|(_, (at, _))| *at == min_keep)
                    .take(excess)
                    .map(|(k, _)| k.clone())
                    .collect();
                for k in drop_keys {
                    self.jobs.remove(&k);
                }
            }
        }
        self.gc_shas();
    }

    fn gc_shas(&mut self) {
        if self.shas.all.len() < 128 {
            return;
        }
        let mut live: HashSet<u32> = HashSet::new();
        for rows in self.tests.values() {
            for r in rows {
                live.insert(r.sha);
            }
        }
        for (_, shas) in self.jobs.values() {
            for &s in shas {
                live.insert(s);
            }
        }
        live.extend(self.lands.iter().map(|l| l.sha));
        if live.len().saturating_mul(4) >= self.shas.all.len().saturating_mul(3) {
            return;
        }
        let mut fresh = Names::default();
        let mut remap = vec![u32::MAX; self.shas.all.len()];
        for (old_id, name) in self.shas.all.iter().enumerate() {
            if live.contains(&(old_id as u32)) {
                remap[old_id] = fresh.id(name);
            }
        }
        for rows in self.tests.values_mut() {
            for r in rows.iter_mut() {
                if let Some(&new_id) = remap.get(r.sha as usize) {
                    r.sha = new_id;
                }
            }
        }
        for (_, shas) in self.jobs.values_mut() {
            for s in shas.iter_mut() {
                if let Some(&new_id) = remap.get(*s as usize) {
                    *s = new_id;
                }
            }
        }
        for l in &mut self.lands {
            if let Some(&new_id) = remap.get(l.sha as usize) {
                l.sha = new_id;
            }
        }
        let mut fresh_red_jobs = HashMap::with_capacity(self.red_jobs.len());
        for ((test, part, sha), job) in std::mem::take(&mut self.red_jobs) {
            if let Some(&new_id) = remap.get(sha as usize).filter(|&&id| id != u32::MAX) {
                fresh_red_jobs.insert((test, part, new_id), job);
            }
        }
        self.red_jobs = fresh_red_jobs;
        self.shas = fresh;
    }

    /// The answers of a test's name by part of the workspace: the part, the commit, when, and what.
    #[cfg_attr(not(test), allow(dead_code))]
    pub(super) fn of<'a>(&'a self, test: &str) -> impl Iterator<Item = (&'a str, &'a str, f64, Option<bool>)> {
        let rows = self.tests.get(test).into_iter().flatten();
        rows.map(|r| (self.parts.of(r.part.into()), self.shas.of(r.sha), f64::from(r.at_s), r.green))
    }

    /// The answers of a test's name with the newest failed proof's job id when red.
    pub(super) fn of_with_job<'a>(&'a self, test: &str) -> impl Iterator<Item = (&'a str, &'a str, f64, Option<bool>, Option<&'a str>)> {
        let rows = self.tests.get(test).into_iter().flatten();
        let key_test = self.tests.get_key_value(test).map(|(k, _)| k);
        rows.map(move |r| {
            let job = (r.green != Some(true))
                .then(|| key_test.and_then(|k| self.red_jobs.get(&(k.clone(), r.part, r.sha)).map(Box::as_ref)))
                .flatten();
            (self.parts.of(r.part.into()), self.shas.of(r.sha), f64::from(r.at_s), r.green, job)
        })
    }

    /// The commits a job was asked on.
    pub(super) fn asked_in<'a>(&'a self, job: &str) -> impl Iterator<Item = &'a str> {
        self.jobs.get(job).into_iter().flat_map(|(_, shas)| shas.iter()).map(|sha| self.shas.of(*sha))
    }

    fn bytes(&self) -> usize {
        let names = self.parts.bytes() + self.shas.bytes();
        let tests_map = self.tests.capacity() * (std::mem::size_of::<(Box<str>, Vec<Row>)>() + 1);
        let tests_keys: usize = self.tests.keys().map(|k| k.len()).sum();
        let tests_vecs: usize = self.tests.values().map(|v| v.capacity() * std::mem::size_of::<Row>()).sum();
        let jobs_map = self.jobs.capacity() * (std::mem::size_of::<(Box<str>, (u32, Vec<u32>))>() + 1);
        let jobs_keys: usize = self.jobs.keys().map(|k| k.len()).sum();
        let jobs_vecs: usize = self.jobs.values().map(|(_, v)| v.capacity() * std::mem::size_of::<u32>()).sum();
        let red_jobs_map = self.red_jobs.capacity() * (std::mem::size_of::<((Box<str>, u16, u32), Box<str>)>() + 1);
        let red_jobs_strings: usize = self.red_jobs.iter().map(|((t, _, _), j)| t.len() + j.len()).sum();
        let named: usize = self.named.iter().map(|((test, _), n)| std::mem::size_of::<((Box<str>, u16), Named)>() + test.len() + n.change.0.len() + n.at.as_str().len()).sum();
        names + named + tests_map + tests_keys + tests_vecs + jobs_map + jobs_keys + jobs_vecs + red_jobs_map + red_jobs_strings + self.seats.bytes() + self.lands.capacity() * std::mem::size_of::<Landing>()
    }
}

/// Not StatCache: eviction is a fixed cap (`MAX_LOGS` = 8) that must protect one named path from
/// eviction (`evict_over_cap(protect)`) — StatCache evicts by LRU with no per-key protection.
#[derive(Default)]
struct Logs {
    tick: u64,
    entries: BTreeMap<PathBuf, (u64, Tail, Index)>,
}

impl Logs {
    fn evict_over_cap(&mut self, protect: &Path) {
        while self.entries.len() > MAX_LOGS {
            let Some(oldest) = self
                .entries
                .iter()
                .filter(|(k, _)| k.as_path() != protect)
                .min_by_key(|(_, (t, _, _))| *t)
                .map(|(k, _)| k.clone())
            else {
                break;
            };
            self.entries.remove(&oldest);
        }
    }
}

static LOGS: Mutex<Logs> = Mutex::new(Logs { tick: 0, entries: BTreeMap::new() });

static LOGS_FILLED: LazyLock<Condvar> = LazyLock::new(Condvar::new);

static READING: LazyLock<Mutex<HashMap<PathBuf, std::thread::JoinHandle<()>>>> = LazyLock::new(|| Mutex::new(HashMap::new()));

static READS: LazyLock<Mutex<HashMap<PathBuf, usize>>> = LazyLock::new(|| Mutex::new(HashMap::new()));

pub(super) fn fill(log: &Path) -> Option<(Tail, Index)> {
    let (mut tail, mut index) = (Tail::default(), Index::default());
    let mut named = Vec::new();
    let read = tail.fold(log, |entry| match &entry.event {
        Event::Landed(l) => index.land(l, entry.at_ms),
        event => {
            named.extend(names(event, entry.at_ms));
            event.for_each_proof(|proof| index.take(&proof));
        }
    });
    match read {
        Ok(_) => {
            named.into_iter().for_each(|n| index.name(n));
            index.compact();
            Some((tail, index))
        }
        // fail-open-allow: an unread log has no row, and no row is no sentence
        Err(_) => None,
    }
}

pub(super) fn start_read(log: &Path) {
    let mut reading = READING.lock().unwrap_or_else(PoisonError::into_inner);
    if reading.contains_key(log) {
        return;
    }
    // It may have been filled while this ask was looking: then there is nothing to read.
    if LOGS.lock().unwrap_or_else(PoisonError::into_inner).entries.contains_key(log) {
        return;
    }
    let owned = log.to_owned();
    // fail-open-allow: a thread that cannot start leaves the log unheld, and the next ask starts it again
    let spawned = std::thread::Builder::new()
        .name(format!("heard-read {}", owned.display()))
        .spawn({
            let path = owned.clone();
            move || {
                let filled = fill(&path);
                let mut logs = LOGS.lock().unwrap_or_else(PoisonError::into_inner);
                if let Some((tail, index)) = filled {
                    logs.tick = logs.tick.wrapping_add(1);
                    let tick = logs.tick;
                    logs.entries.insert(path.clone(), (tick, tail, index));
                    logs.evict_over_cap(&path);
                    LOGS_FILLED.notify_all();
                }
                drop(logs);
                READING.lock().unwrap_or_else(PoisonError::into_inner).remove(&path);
            }
        });
    match spawned {
        Ok(handle) => {
            reading.insert(owned.clone(), handle);
            *READS.lock().unwrap_or_else(PoisonError::into_inner).entry(owned).or_default() += 1;
        }
        // fail-open-allow: no thread, nothing held, and the next ask tries again
        Err(_) => {}
    }
}

#[cfg(test)]
fn reads_started(log: &Path) -> usize {
    *READS.lock().unwrap_or_else(PoisonError::into_inner).get(log).unwrap_or(&0)
}

#[cfg(test)]
fn wait_read(log: &Path) {
    let handle = READING.lock().unwrap_or_else(PoisonError::into_inner).remove(log);
    // The guard drops here: the read thread takes READING last, and holding it across join deadlocks.
    if let Some(handle) = handle {
        let _ = handle.join();
    }
}

const FIRST_READ_WAIT: Duration = Duration::from_millis(250);

/// What `ask` finds in this log.
pub(super) fn with<T>(log: &Path, ask: impl FnOnce(&Index) -> T) -> Option<T> {
    if !LOGS.lock().unwrap_or_else(PoisonError::into_inner).entries.contains_key(log) {
        start_read(log);
        let held = LOGS.lock().unwrap_or_else(PoisonError::into_inner);
        let (held, _) = LOGS_FILLED
            .wait_timeout_while(held, FIRST_READ_WAIT, |held| !held.entries.contains_key(log))
            .unwrap_or_else(PoisonError::into_inner);
        if !held.entries.contains_key(log) {
            return None;
        }
        drop(held);
    }
    let mut logs = LOGS.lock().unwrap_or_else(PoisonError::into_inner);
    logs.tick = logs.tick.wrapping_add(1);
    let tick = logs.tick;
    let (entry_tick, tail, index) = logs.entries.entry(log.to_owned()).or_default();
    *entry_tick = tick;
    // Another file under the name voids what was held, and that is known only after its first row.
    let (mut new, mut landed, mut named) = (Vec::new(), Vec::new(), Vec::new());
    let whole = index.jobs.is_empty() && index.lands.is_empty();
    let read = tail.fold(log, |entry| match &entry.event {
        Event::Landed(l) if whole => index.land(l, entry.at_ms),
        Event::Landed(l) => landed.push((l.clone(), entry.at_ms)),
        event => {
            named.extend(names(event, entry.at_ms));
            event.for_each_proof(|proof| if whole { index.take(&proof) } else { new.push(proof) });
        }
    });
    match read {
        Ok((anew, _)) => {
            if anew && !whole {
                *index = Index::default();
            }
            new.iter().for_each(|proof| index.take(proof));
            landed.iter().for_each(|(l, at_ms)| index.land(l, *at_ms));
            named.into_iter().for_each(|n| index.name(n));
            if whole || !new.is_empty() || index.bytes() > MAX_LOG_BYTES {
                index.compact();
            }
            let out = ask(index);
            logs.evict_over_cap(log);
            Some(out)
        }
        // fail-open-allow: an unread log has no row, and no row is no sentence
        Err(_) => {
            logs.entries.remove(log);
            None
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use fleetd_land::kinds::TestId;
    use fleetd_land::log::{Log, Rows};

    fn proof(sha: &str, job: &str, test: &str, answer: Answer, at_s: u64) -> Proof {
        let oid: fleetd_land::kinds::Oid = serde_json::from_value(serde_json::Value::String(sha.into())).unwrap();
        let tid = TestId::try_from(["fleetd-hooks".into(), "lib".into(), test.into()]).unwrap();
        Proof {
            check: Check::Test(tid),
            place: fleetd_land::kinds::Place { commit: oid.clone(), tree: oid.clone(), parent: oid },
            answer,
            inputs: None,
            runner: "test".into(),
            job: job.into(),
            started_ms: at_s * 1000,
            ended_ms: at_s * 1000,
            core_ms: 10,
            tests_ms: 0,
        }
    }

    // danger: release: prevents unbounded hooks.pa_hint.heard growth past the box_fleetd_mb release gate
    #[test]
    fn heard_index_bounds_green_history_drops_stale_keeps_reds_and_flakes() {
        let now_s: u64 = 1_800_000_000;
        let mut idx = Index::default();
        // 20 days of green runs (every 30 min = 960 commits), plus 1 red & 1 flaky within 7 days.
        for i in 0..960u64 {
            let sha = format!("{:040x}", i + 1);
            let job = format!("job_{i:024x}");
            let at_s = now_s - (959 - i) * 1800;
            idx.take(&proof(&sha, &job, "hot_test", Answer::Passed, at_s));
        }
        let red_sha = format!("{:040x}", 10_001);
        let flake_sha = format!("{:040x}", 10_002);
        idx.take(&proof(&red_sha, "job_red00000000000000000001", "hot_test", Answer::Failed, now_s - 3600));
        idx.take(&proof(&flake_sha, "job_flk00000000000000000001", "hot_test", Answer::Passed, now_s - 7200));
        idx.take(&proof(&flake_sha, "job_flk00000000000000000002", "hot_test", Answer::Failed, now_s - 7100));

        // Red and flaky rows within 7d must survive intact; newest green must survive; total rows bounded.
        let rows: Vec<_> = idx.of("hot_test").collect();
        assert!(rows.iter().any(|(_, s, _, g)| *s == red_sha && *g == Some(false)), "red row lost");
        assert!(rows.iter().any(|(_, s, _, g)| *s == flake_sha && g.is_none()), "flaky row lost");
        let newest_green = format!("{:040x}", 960);
        assert!(rows.iter().any(|(_, s, _, g)| *s == newest_green && *g == Some(true)), "newest green lost");
        assert!(
            rows.len() <= 96,
            "heard index must compact old/redundant green rows (got {} rows for 1 test)",
            rows.len()
        );
        // Stale (>14d old) commit must be pruned.
        let stale_sha = format!("{:040x}", 1);
        assert!(
            !rows.iter().any(|(_, s, _, _)| *s == stale_sha),
            "20-day-old green row must be pruned beyond retention window"
        );
    }

    fn written_log(tag: &str, sha: &str, test: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("heard-18549-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let log = dir.join("log.jsonl");
        let rows = Rows::open(&log).unwrap();
        let oid: fleetd_land::kinds::Oid = serde_json::from_value(serde_json::Value::String(sha.into())).unwrap();
        let place = fleetd_land::kinds::Place { commit: oid.clone(), tree: oid.clone(), parent: oid };
        let at_s = 1_800_000_000u64;
        rows.append(at_s * 1000, Event::Landed(fleetd_land::kinds::Landed::plain(fleetd_land::kinds::ChangeId("c1".into()), "akapug".into(), place.clone(), at_s * 1000))).unwrap();
        rows.append(at_s * 1000, Event::Answered(proof(sha, "job_18549", test, Answer::Failed, at_s))).unwrap();
        drop(rows);
        log
    }

    #[test]
    fn heard_with_not_held_starts_one_background_read_and_gives_rows_after() {
        let log = written_log("read", &format!("{:040x}", 7), "read_test");
        // A log not held starts one background read of it. This small log is read within the first ask's wait bound,
        // so the first ask itself gives the rows.
        assert_eq!(reads_started(&log), 0, "no read yet before the first ask");
        let rows = with(&log, |index| index.of_with_job("read_test").map(|(part, sha, _, green, job)| (part.to_owned(), sha.to_owned(), green, job.map(str::to_owned))).collect::<Vec<_>>());
        assert_eq!(reads_started(&log), 1, "the first ask must start one background read");
        // A second ask right behind it, before anybody waited for that read to end, starts no second one.
        let again = with(&log, |index| index.of("read_test").count());
        assert_eq!(reads_started(&log), 1, "a second ask must not start a second read");
        wait_read(&log);
        assert_eq!(again, Some(1), "the second ask is answered too");
        assert_eq!(rows, Some(vec![("fleetd-hooks".to_owned(), format!("{:040x}", 7), Some(false), Some("job_18549".to_owned()))]));
        let _ = std::fs::remove_dir_all(log.parent().unwrap());
    }
}
