//! The finished runs placement learns from (store `current_wall_samples`): a kind's learned width and finish, a node class's
//! preference, a node's measured speed.
//!
//! One bound for all of them, and it is read from the rules it feeds (`Keep::of`): a run stays while any reader
//! still counts its age, and a kind keeps as many runs on each node as the reader that asks most of them.
//!
//! The runs are kept by the kind and node they ran on, so a placement pass reads one kind's few runs (or the newest of a
//! family's, `FAMILY_RUNS_PER_NODE`), never the whole table under the store lock, and the nodes' measured speeds are
//! worked out once per finished run. A run added or dropped is named until it is written (`unwritten`), so a commit
//! copies and compares no history.

use crate::engine::{DEFAULT_LEARNED_CLAIM_PRIOR_FRESH_S, LEARNED_CLAIM_PRIOR_FRESH_S};
use crate::measured_speed::{SpeedPolicy, SpeedSums};
use crate::store::{StoreSnapshot, WallSample};
use crate::FabConfig;
use serde::{Deserialize, Deserializer, Serialize, Serializer};
use serde_json::Value;
use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::sync::{Arc, Mutex};

/// `placement.run_history_max_bytes`: the most memory the finished runs may take, the oldest going first past it. It is the
/// guard against a flood of kinds, not the rule: about 14,000 runs, a day of them, take about 7 MB.
pub(crate) const RUN_HISTORY_MAX_BYTES: &str = "placement.run_history_max_bytes";
const DEFAULT_RUN_HISTORY_MAX_BYTES: u64 = 16 << 20;
/// How long a finish reads a run: a day and a quarter, so that a kind that runs once a day finds its last run. Replayed over
/// 60 h, the newest 512 runs of everything against this: 830 against 656 minutes lost to a box that was not the quickest.
const FINISH_KEPT_MS: u64 = 30 * 3_600_000;
/// How many half-lives (placement.measured_speed_half_life_s) a comparison is kept for: past them it weighs under 1/16.
const SPEED_HALF_LIVES: u64 = 4;
/// The newest runs of a program family read on one node. A family pools every kind of its program, thousands of runs, and
/// stands in only for a kind with too few of its own.
const FAMILY_RUNS_PER_NODE: usize = 64;
/// What one run costs in the maps beside its own bytes.
const ROW_OVERHEAD_BYTES: usize = 160;

/// How long and how many: the widest window and the largest count any reader of the runs asks for.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Keep { pub age_ms: u64, pub per_node: usize, pub max_bytes: u64 }

impl Keep {
    pub fn of(config: &FabConfig, snap: &StoreSnapshot) -> Self {
        let live = |key: &str| snap.settings.get(key).or_else(|| config.extra.get(key)).and_then(Value::as_u64);
        let count = |key: &str, set: usize| live(key).and_then(|n| usize::try_from(n).ok()).unwrap_or(set);
        Self {
            age_ms: learned_fresh_ms(config, snap).max(FINISH_KEPT_MS).max(config.measured_speed_half_life_s.saturating_mul(1000 * SPEED_HALF_LIVES)),
            per_node: config.finish_runs_kept
                .max(count("placement.learned_claim_runs", config.book_policy.learned_claim_runs))
                .max(count("placement.finish_runs_min", config.finish_runs_min))
                .max(count(crate::light_node::CLASS_RUNS_MIN_KEY, crate::light_node::DEFAULT_CLASS_RUNS_MIN as usize)).max(1),
            max_bytes: live(RUN_HISTORY_MAX_BYTES).unwrap_or(DEFAULT_RUN_HISTORY_MAX_BYTES),
        }
    }
}

/// placement.learned_claim_prior_fresh_s in ms: how old a run may be to count in a learned width.
pub(crate) fn learned_fresh_ms(config: &FabConfig, snap: &StoreSnapshot) -> u64 {
    snap.settings.get(LEARNED_CLAIM_PRIOR_FRESH_S).or_else(|| config.extra.get(LEARNED_CLAIM_PRIOR_FRESH_S)).and_then(Value::as_u64)
        .unwrap_or(DEFAULT_LEARNED_CLAIM_PRIOR_FRESH_S).max(1).saturating_mul(1000)
}

pub(crate) fn validate(key: &str, v: &Value) -> Result<(), String> {
    if v.as_u64().is_some_and(|n| n > 0) { Ok(()) } else { Err(format!("policy.{key} must be a whole number of bytes >= 1")) }
}

#[derive(Debug)]
struct Run { seq: u64, sample: WallSample }

/// One kind's or family's runs by node, oldest first on each.
type Nodes = BTreeMap<String, VecDeque<Arc<Run>>>;

/// The runs one reader asked for: at most `per_node` of the newest on each node.
#[derive(Clone, Copy)]
pub struct Runs<'a> { nodes: Option<&'a Nodes>, per_node: usize, #[cfg(test)] read: &'a std::sync::atomic::AtomicU64 }

impl<'a> Runs<'a> {
    /// True when this pool holds no runs on any node.
    pub fn is_empty(self) -> bool { self.nodes.is_none_or(BTreeMap::is_empty) }

    /// The runs on `host`, newest first.
    pub fn on_node(self, host: &str) -> impl Iterator<Item = &'a WallSample> {
        self.nodes.and_then(|m| m.get(host)).into_iter().flat_map(move |runs| self.newest(runs))
    }

    /// Each node with its runs, newest first.
    pub fn by_node(self) -> impl Iterator<Item = (&'a str, impl Iterator<Item = &'a WallSample>)> {
        self.nodes.into_iter().flatten().map(move |(host, runs)| (host.as_str(), self.newest(runs)))
    }

    /// Every one of them, newest first on each node.
    pub fn iter(self) -> impl Iterator<Item = &'a WallSample> { self.by_node().flat_map(|(_, runs)| runs) }

    fn newest(self, runs: &'a VecDeque<Arc<Run>>) -> impl Iterator<Item = &'a WallSample> {
        runs.iter().rev().take(self.per_node).map(move |r| {
            #[cfg(test)]
            self.read.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            &r.sample
        })
    }
}

/// The nodes' speed evidence as of the last run, for every read until the next one (`measured_speed::measured_speeds`).
/// A copy of the history works its own out.
#[derive(Debug, Default)]
struct SpeedMemo(Mutex<Option<(u64, SpeedSums)>>);

impl Clone for SpeedMemo {
    fn clone(&self) -> Self { Self::default() }
}

#[derive(Debug, Clone, Default)]
pub struct RunHistory {
    runs: BTreeMap<u64, Arc<Run>>,
    kinds: BTreeMap<String, Nodes>,
    families: BTreeMap<String, Nodes>,
    next_seq: u64,
    bytes: u64,
    /// The runs added and dropped since the last write (`unwritten`).
    added: BTreeSet<u64>,
    dropped: Vec<Arc<Run>>,
    /// Moves with every run added or dropped.
    version: u64,
    speeds: SpeedMemo,
    #[cfg(test)]
    pub(crate) read: Arc<std::sync::atomic::AtomicU64>,
}

fn pool_key(project: &str, repo: &str, word: &str) -> String { format!("{project}\0{repo}\0{word}") }

fn bytes_of(s: &WallSample) -> u64 {
    let words = s.host.len() + s.project.len() + s.repo.len() + s.kind.as_ref().map_or(0, String::len) + s.family.as_ref().map_or(0, String::len);
    (std::mem::size_of::<Run>() + words + ROW_OVERHEAD_BYTES) as u64
}

fn index(pools: &mut BTreeMap<String, Nodes>, key: String, run: &Arc<Run>) {
    let runs = pools.entry(key).or_default().entry(run.sample.host.clone()).or_default();
    let at = runs.partition_point(|r| r.seq < run.seq);
    runs.insert(at, Arc::clone(run));
}

fn unindex(pools: &mut BTreeMap<String, Nodes>, key: &str, run: &Run) {
    let Some(nodes) = pools.get_mut(key) else { return };
    if let Some(runs) = nodes.get_mut(&run.sample.host) {
        if let Ok(at) = runs.binary_search_by_key(&run.seq, |r| r.seq) { runs.remove(at); }
        if runs.is_empty() { nodes.remove(&run.sample.host); }
    }
    if nodes.is_empty() { pools.remove(key); }
}

impl RunHistory {
    /// The runs as the store holds them, by row number.
    pub(crate) fn stored(rows: impl IntoIterator<Item = (u64, WallSample)>) -> Self {
        let mut history = Self::default();
        for (seq, sample) in rows { history.insert(Arc::new(Run { seq, sample })); }
        history
    }

    /// Every run, oldest first.
    pub fn iter(&self) -> impl Iterator<Item = &WallSample> {
        self.runs.values().map(|r| {
            #[cfg(test)]
            self.read.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            &r.sample
        })
    }

    /// Add a run, dropping none (`record` is the one that also bounds them).
    pub fn push(&mut self, sample: WallSample) {
        let seq = self.next_seq;
        self.added.insert(seq);
        self.insert(Arc::new(Run { seq, sample }));
    }

    /// Add a finished run and drop what no reader asks for any more. A kind's metered runs on a node and its unmetered
    /// ones are counted apart: a finish reads both, a width only the metered, and neither pushes the other out.
    pub fn record(&mut self, sample: WallSample, keep: &Keep) {
        let (host, kind, metered, now) = (sample.host.clone(), Self::kind_key(&sample), sample.used_cores.is_some(), sample.finished_ms);
        self.push(sample);
        if let Some(runs) = self.kinds.get(&kind).and_then(|nodes| nodes.get(&host)) {
            let same: Vec<u64> = runs.iter().filter(|r| r.sample.used_cores.is_some() == metered).map(|r| r.seq).collect();
            let over = same.len().saturating_sub(keep.per_node);
            for seq in &same[..over] { self.drop_run(*seq); }
        }
        while let Some((&seq, oldest)) = self.runs.first_key_value().filter(|_| self.runs.len() > 1) {
            if oldest.sample.finished_ms.saturating_add(keep.age_ms) >= now && self.bytes <= keep.max_bytes { break; }
            self.drop_run(seq);
        }
    }

    fn kind_key(s: &WallSample) -> String { pool_key(&s.project, &s.repo, s.kind.as_deref().unwrap_or("")) }
    /// The pools a run is read in beside its kind's: its family's, and its family's for the crates it builds or tests, whatever
    /// their targets and with those (reds_first::tests_of).
    fn family_keys(s: &WallSample) -> impl Iterator<Item = String> + '_ {
        use crate::reds_first::{TARGETS_MARK, TESTS_MARK};
        let before = |mark: &str| s.family.as_deref().and_then(|f| f.split_once(TESTS_MARK)?.1.split_once(mark)).map(|(_, rest)| rest.len() + mark.len());
        let whole = s.family.as_deref();
        let crates = whole.zip(before(TARGETS_MARK)).map(|(f, rest)| &f[..f.len() - rest]);
        let family = whole.and_then(|f| f.split_once(TESTS_MARK)).map(|(program, _)| program);
        whole.into_iter().chain(crates).chain(family).map(|f| pool_key(&s.project, &s.repo, f))
    }

    fn insert(&mut self, run: Arc<Run>) {
        index(&mut self.kinds, Self::kind_key(&run.sample), &run);
        for key in Self::family_keys(&run.sample) { index(&mut self.families, key, &run); }
        self.bytes += bytes_of(&run.sample);
        self.next_seq = self.next_seq.max(run.seq + 1);
        self.version += 1;
        self.runs.insert(run.seq, run);
    }

    fn remove(&mut self, seq: u64) -> Option<Arc<Run>> {
        let run = self.runs.remove(&seq)?;
        unindex(&mut self.kinds, &Self::kind_key(&run.sample), &run);
        for key in Self::family_keys(&run.sample) { unindex(&mut self.families, &key, &run); }
        self.bytes = self.bytes.saturating_sub(bytes_of(&run.sample));
        self.version += 1;
        Some(run)
    }

    fn drop_run(&mut self, seq: u64) {
        if let Some(run) = self.remove(seq) {
            // One the store never held has no row to delete.
            if !self.added.remove(&seq) { self.dropped.push(run); }
        }
    }

    /// The kept runs of one kind.
    pub fn of_kind(&self, project: &str, repo: &str, kind: &str) -> Runs<'_> {
        self.pool(if kind.is_empty() { None } else { self.kinds.get(&pool_key(project, repo, kind)) }, usize::MAX)
    }

    /// The newest runs of one program family on each node.
    pub fn of_family(&self, project: &str, repo: &str, family: &str) -> Runs<'_> {
        self.pool(self.families.get(&pool_key(project, repo, family)), FAMILY_RUNS_PER_NODE)
    }

    /// Every kind that is named, one group each.
    pub(crate) fn kinds(&self) -> impl Iterator<Item = Runs<'_>> {
        self.kinds.iter().filter(|(key, _)| !key.ends_with('\0')).map(|(_, nodes)| self.pool(Some(nodes), usize::MAX))
    }

    fn pool<'a>(&'a self, nodes: Option<&'a Nodes>, per_node: usize) -> Runs<'a> {
        Runs { nodes, per_node, #[cfg(test)] read: &self.read }
    }

    /// The nodes' speed evidence at `now`: the last run's, faded to now, or worked out again after a run, a new declared
    /// speed or another policy, and for a moment before the newest run it holds.
    pub(crate) fn speed_sums(&self, snap: &StoreSnapshot, now: u64, policy: &SpeedPolicy) -> SpeedSums {
        let mut memo = self.speeds.0.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some(sums) = memo.as_ref().filter(|(version, _)| *version == self.version).and_then(|(_, sums)| sums.faded(snap, now, policy)) { return sums; }
        let sums = SpeedSums::of(snap, now, policy);
        *memo = Some((self.version, sums.clone()));
        sums
    }

    /// What the store has yet to write: the rows to delete, and the runs to add under their row numbers.
    pub(crate) fn unwritten(&self) -> (Vec<u64>, Vec<(u64, &WallSample)>) {
        (self.dropped.iter().map(|r| r.seq).collect(), self.added.iter().filter_map(|seq| Some((*seq, &self.runs.get(seq)?.sample))).collect())
    }

    /// The store holds these runs now.
    pub(crate) fn written(&mut self) {
        self.added.clear();
        self.dropped.clear();
    }

    /// Back to what the store holds, after a write that failed.
    pub(crate) fn put_back(&mut self) {
        for seq in std::mem::take(&mut self.added) { self.remove(seq); }
        for run in std::mem::take(&mut self.dropped) { self.insert(run); }
    }
}

impl Serialize for RunHistory {
    fn serialize<S: Serializer>(&self, s: S) -> Result<S::Ok, S::Error> { s.collect_seq(self.iter()) }
}

impl<'de> Deserialize<'de> for RunHistory {
    fn deserialize<D: Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        Ok(Self::stored(Vec::<WallSample>::deserialize(d)?.into_iter().zip(1..).map(|(s, seq)| (seq, s))))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const HOUR: u64 = 3_600_000;
    const NOW: u64 = 100 * HOUR;

    fn run(kind: &str, host: &str, finished_ms: u64, used: Option<f64>) -> WallSample {
        WallSample { host: host.into(), project: "p".into(), repo: "r".into(), actual_ms: 60_000, expected_ms: None, finished_ms,
            kind: Some(kind.into()), family: Some("bash".into()), cores: Some(8), used_cores: used, memory_bytes: None }
    }
    fn count(h: &RunHistory, kind: &str) -> usize { h.of_kind("p", "r", kind).iter().count() }

    /// danger: stuck: a bound under a reader's window starves the rule in silence, as 512 runs of everything did.
    #[test]
    fn the_bound_covers_the_widest_window_and_count_a_reader_asks() {
        let config = FabConfig::for_dir(std::path::Path::new("/nonexistent"));
        let mut snap = StoreSnapshot::new("d", 1, "i".into());
        assert_eq!(Keep::of(&config, &snap), Keep { age_ms: 30 * HOUR, per_node: 12, max_bytes: 16 << 20 });
        snap.settings.insert(LEARNED_CLAIM_PRIOR_FRESH_S.into(), 172_800.into());
        snap.settings.insert("placement.learned_claim_runs".into(), 20.into());
        assert_eq!(Keep::of(&config, &snap), Keep { age_ms: 48 * HOUR, per_node: 20, max_bytes: 16 << 20 }, "a rule set wider keeps its own runs");
    }

    #[test]
    fn a_run_goes_by_age_by_count_and_by_bytes_and_metered_runs_are_counted_apart() {
        let mut h = RunHistory::default();
        let keep = Keep { age_ms: HOUR, per_node: 3, max_bytes: 1 << 20 };
        for i in 0..5 { h.record(run("k", "a", NOW + i, Some(i as f64)), &keep); }
        for i in 5..9 { h.record(run("k", "a", NOW + i, None), &keep); }
        let used: Vec<f64> = h.of_kind("p", "r", "k").iter().filter_map(|s| s.used_cores).collect();
        assert_eq!((used, count(&h, "k")), (vec![4.0, 3.0, 2.0], 6), "unmetered runs push out no metered one");
        h.record(run("late", "a", NOW + 2 * HOUR, Some(1.0)), &keep);
        assert_eq!((h.runs.len(), count(&h, "k"), h.of_family("p", "r", "bash").iter().count()), (1, 0, 1), "past the window nobody reads them");
        let one = h.bytes;
        for i in 0..50 { h.record(run(&format!("n{i:03}"), "a", NOW + 2 * HOUR + i, Some(1.0)), &Keep { max_bytes: 10 * one, ..keep }); }
        assert!(h.bytes <= 10 * one && h.runs.len() >= 9, "{} runs of {} bytes", h.runs.len(), h.bytes);
        assert_eq!(count(&h, "n049"), 1, "the oldest go first");
    }

    /// danger: lost-data: a write the store refused would leave the history without runs the table still holds.
    #[test]
    fn a_failed_write_puts_back_what_the_store_holds_and_a_write_names_only_the_change() {
        let mut h = RunHistory::stored((1..=3).map(|i| (i * 10, run("k", "a", NOW + i, Some(i as f64)))));
        let keep = Keep { age_ms: HOUR, per_node: 3, max_bytes: 1 << 20 };
        let before: Vec<WallSample> = h.iter().cloned().collect();
        for i in 4..=5 { h.record(run("k", "a", NOW + i, Some(i as f64)), &keep); }
        let (gone, new) = h.unwritten();
        assert_eq!((gone, new.iter().map(|(seq, _)| *seq).collect::<Vec<_>>()), (vec![10, 20], vec![31, 32]));
        h.put_back();
        assert_eq!(h.iter().cloned().collect::<Vec<_>>(), before);
        assert_eq!(h.of_kind("p", "r", "k").iter().filter_map(|s| s.used_cores).collect::<Vec<_>>(), [3.0, 2.0, 1.0]);
        h.record(run("k", "a", NOW + 6, Some(6.0)), &keep);
        h.written();
        assert_eq!(h.unwritten(), (vec![], vec![]));
    }
}
