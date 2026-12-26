//! What jobs of a kind use while they start, learned from their own runs: the cores a starting job still counts for.
//!
//! A start whose own readings are under its grant may still be about to ramp, so placement keeps cores for it on
//! top of the node's reading (JobEngine::ramp_of). A day of that rule booked 11,144 cores at the moments it was
//! read and 2,356 of them were used later: a job at 0.3 of its 6 cores 248 s after its start held the other 5.7
//! while others waited. Here a kind's finished runs say how much of a grant is really taken.
//!
//! Each run leaves one reading an age band (BANDS_S): the share of its grant it used then, and the share it used on average
//! from there to its end. A start is kept the first figure's percentile of its kind at its age; one that reads quiet
//! (placement.start_quiet_pct) is kept the second figure's of the runs of its kind that were as quiet at that age, so a kind
//! that sleeps first and builds later keeps its cores and a kind that stays quiet gives them back. Too few runs: the whole
//! grant, as before. Memory a start has not grown to yet is not judged here (JobEngine::memory_claims_now).
//!
//! A run's readings go on its own record (job_kinds::USE_KEY, `start`) in the commit that ends it, and a fabd that starts
//! reads them back from the finished jobs its store kept, as the scratch book does.

use crate::job_kinds;
use crate::store::JobRecord;
use serde_json::{json, Value};
use std::collections::{BTreeMap, VecDeque};

/// placement.start_learned: false keeps a start's whole unused grant, as before.
pub const LEARNED: &str = "placement.start_learned";
/// placement.start_learned_pct: the percentile of a kind's runs a start is kept.
pub const PCT: &str = "placement.start_learned_pct";
/// placement.start_learned_runs: the fewest runs of a kind at an age that say anything.
pub const RUNS: &str = "placement.start_learned_runs";
/// placement.start_learned_kept: the newest runs of a kind kept at each age.
pub const KEPT: &str = "placement.start_learned_kept";
/// placement.start_quiet_pct: a start reading at most this percent of its grant is judged by the runs as quiet as it.
pub const QUIET_PCT: &str = "placement.start_quiet_pct";
const DEFAULT_LEARNED: bool = true;
/// The middle run: a box's starts add up, so what each may take at most kept 7.5 cores of 32 to 38 of 128 for a sum
/// that rose by none to 4, and 77 % of the jobs refused cores on a box that would end them sooner were short of
/// one.
const DEFAULT_PCT: u64 = 50;
const DEFAULT_RUNS: u64 = 20;
const DEFAULT_KEPT: u64 = 200;
const DEFAULT_QUIET_PCT: u64 = 10;

/// Seconds from its start where one age band ends and the next begins; the last one ends at job.busy_window_s. No setting:
/// a run's record names its readings by band, so moving one would misread every record kept.
pub const BANDS_S: [u64; 3] = [30, 60, 120];
const BANDS: usize = BANDS_S.len() + 1;

fn band(age_s: f64) -> usize { BANDS_S.iter().filter(|&&s| age_s >= s as f64).count() }

pub fn validate(key: &str, v: &Value) -> Option<Result<(), String>> {
    let (ok, words) = match key {
        LEARNED => (v.is_boolean(), "true or false"),
        PCT => (v.as_u64().is_some_and(|n| (1..=100).contains(&n)), "a whole percent from 1 to 100"),
        QUIET_PCT => (v.as_u64().is_some_and(|n| n <= 100), "a whole percent from 0 to 100"),
        RUNS => (v.as_u64().is_some_and(|n| (1..=10_000).contains(&n)), "a whole number from 1 to 10000"),
        KEPT => (v.as_u64().is_some_and(|n| (1..=10_000).contains(&n)), "a whole number from 1 to 10000"),
        _ => return None,
    };
    Some(if ok { Ok(()) } else { Err(format!("policy.{key} must be {words}")) })
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Rules { pub learned: bool, pub pct: u64, pub runs: usize, pub kept: usize, pub quiet: f64 }

impl Rules {
    pub fn read<'a>(get: impl Fn(&str) -> Option<&'a Value>) -> Self {
        let n = |key: &str, default: u64| get(key).and_then(Value::as_u64).unwrap_or(default);
        Self {
            learned: get(LEARNED).and_then(Value::as_bool).unwrap_or(DEFAULT_LEARNED), pct: n(PCT, DEFAULT_PCT).clamp(1, 100),
            runs: n(RUNS, DEFAULT_RUNS).max(1) as usize, kept: n(KEPT, DEFAULT_KEPT).max(1) as usize,
            quiet: n(QUIET_PCT, DEFAULT_QUIET_PCT).min(100) as f64 / 100.0,
        }
    }
}

/// One reading of a run still going.
#[derive(Debug, Clone, Copy)]
struct Mark { at_ms: u64, cpu_usec: u64, cores: f64, grant: f64 }

/// One finished run at one age: the shares of its grant it used then and from then to its end.
#[derive(Debug, Clone, Copy, PartialEq)]
struct Run { then: f64, later: f64 }

/// The running jobs' readings (one a band) and the finished runs by kind.
#[derive(Debug, Default)]
pub struct StartBook { live: BTreeMap<String, (String, [Option<Mark>; BANDS])>, runs: BTreeMap<String, [VecDeque<Run>; BANDS]> }

impl StartBook {
    /// A reading of `job`'s `attempt`, `age_s` after its start: `cores` now, `cpu_usec` since it began. The first in a band is
    /// kept. The caller gives none past job.busy_window_s.
    #[allow(clippy::too_many_arguments)]
    pub fn note(&mut self, job: &str, attempt: &str, age_s: f64, at_ms: u64, cpu_usec: u64, cores: f64, grant: u32) {
        if grant == 0 || !cores.is_finite() { return; }
        let live = self.live.entry(job.to_owned()).or_default();
        if live.0 != attempt { *live = (attempt.to_owned(), Default::default()); }
        live.1[band(age_s)].get_or_insert(Mark { at_ms, cpu_usec, cores: cores.max(0.0), grant: f64::from(grant) });
    }

    /// Forget the readings of jobs that run no more.
    pub fn keep_live(&mut self, runs: impl Fn(&str) -> bool) { self.live.retain(|job, _| runs(job)); }

    /// `job`'s run is over at `ended_ms` with `cpu_s` used in all: learn it, and give what its record keeps.
    pub fn finish(&mut self, job: &str, attempt: &str, kind: &str, ended_ms: u64, cpu_s: Option<f64>, kept: usize) -> Option<Value> {
        let (of, marks) = self.live.remove(job)?;
        let total = cpu_s.filter(|c| c.is_finite() && *c >= 0.0)?;
        if of != attempt { return None; }
        let round = |share: f64| (share.clamp(0.0, 1.0) * 1000.0).round() / 1000.0;
        let doc: Vec<Value> = marks.iter().enumerate().filter_map(|(i, m)| m.map(|m| {
            let left_s = (ended_ms.saturating_sub(m.at_ms) as f64 / 1000.0).max(1.0);
            json!([i, round(m.cores / m.grant), round((total - m.cpu_usec as f64 / 1e6).max(0.0) / left_s / m.grant)])
        })).collect();
        if doc.is_empty() { return None; }
        let doc = Value::Array(doc);
        self.learn(kind, &doc, kept);
        Some(doc)
    }

    fn learn(&mut self, kind: &str, doc: &Value, kept: usize) {
        for row in doc.as_array().into_iter().flatten() {
            let (Some(i), Some(then), Some(later)) = (row[0].as_u64(), row[1].as_f64(), row[2].as_f64()) else { continue };
            let Some(runs) = self.runs.entry(kind.to_owned()).or_default().get_mut(i as usize) else { continue };
            runs.push_back(Run { then, later });
            while runs.len() > kept { runs.pop_front(); }
        }
    }

    /// The book as the finished jobs a store kept left it, oldest first.
    pub fn of<'a>(jobs: impl Iterator<Item = &'a JobRecord>, kept: usize) -> Self {
        let mut rows: Vec<(u64, &str, &Value)> = jobs.filter_map(|j| {
            let u = j.extra.get(job_kinds::USE_KEY)?;
            Some((j.finished_ms?, u.get("kind")?.as_str()?, u.get(job_kinds::START_KEY)?))
        }).collect();
        rows.sort_by_key(|r| r.0);
        let mut book = Self::default();
        for (_, kind, doc) in rows { book.learn(kind, doc, kept); }
        book
    }

    /// The share of its grant a start of `kind` is kept `age_s` after its start while it reads `now` of it (None: not read
    /// yet, so what its kind uses at that age); None with too few runs. A quiet one with too few runs as quiet is kept what its kind uses at that age.
    pub fn share(&self, kind: &str, age_s: f64, now: Option<f64>, rules: &Rules) -> Option<f64> {
        if !rules.learned { return None; }
        let runs = &self.runs.get(kind)?[band(age_s)];
        let top = |mut v: Vec<f64>| {
            if v.len() < rules.runs { return None; }
            let i = (v.len() as u64 * rules.pct).div_ceil(100).max(1) as usize - 1;
            Some(*v.select_nth_unstable_by(i, f64::total_cmp).1)
        };
        let quiet = if now.is_some_and(|n| n <= rules.quiet) { top(runs.iter().filter(|r| r.then <= rules.quiet).map(|r| r.later).collect()) } else { None };
        // A run at its grant by then had ramped, and such a start is kept nothing more (JobEngine::ramp_of): it is no like of this one.
        quiet.or_else(|| top(runs.iter().filter(|r| r.then < 1.0).map(|r| r.then).collect()))
    }

    pub fn len(&self) -> usize { self.live.len() + self.runs.values().flatten().map(VecDeque::len).sum::<usize>() }
    pub fn is_empty(&self) -> bool { self.len() == 0 }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A run's readings become its record, and a book read back from the records says what the live one did.
    #[test]
    fn a_run_leaves_what_it_used_then_and_later_and_a_restart_keeps_it() {
        let rules = Rules { pct: 90, runs: 2, kept: 3, ..Rules::read(|_| None) };
        let mut book = StartBook::default();
        let mut records = Vec::new();
        for n in 0..5u64 {
            let job = format!("j{n}");
            // 6 cores: 0.3 of them at 70 s, 3 at 130 s; a second reading in a band changes nothing.
            book.note(&job, "a1", 70.0, 70_000, 21_000_000, 0.3, 6);
            book.note(&job, "a1", 100.0, 100_000, 30_000_000, 5.0, 6);
            book.note(&job, "a1", 130.0, 130_000, 51_000_000, 3.0, 6);
            // It ends at 170 s with 321 CPU-seconds: 3 cores on average since 70 s, 6.75 (its whole grant) since 130 s.
            let doc = book.finish(&job, "a1", "compile", 170_000, Some(321.0), rules.kept).expect("a record");
            assert_eq!(doc, json!([[2, 0.05, 0.5], [3, 0.5, 1.0]]));
            records.push(serde_json::from_value::<JobRecord>(json!({
                "job_id": job, "project": "p", "repo": "r", "submitted_by": "s", "command": ["make"], "workdir": null, "env": {}, "state": "SUCCEEDED",
                "min_cores": 6, "max_cores": 6, "allocated_cores": 6, "pin_host": null, "strict": false, "exclude_hosts": [], "land_priority": false,
                "assigned_host": "node-a", "current_attempt_id": null, "attempt_count": 1, "exit_code": 0, "log_path": null, "artifacts": [],
                "created_ms": n, "updated_ms": n, "finished_ms": n, "displaced_by": null, (job_kinds::USE_KEY): { "kind": "compile", (job_kinds::START_KEY): doc },
            })).unwrap());
        }
        let back = StartBook::of(records.iter(), rules.kept);
        for b in [&book, &back] {
            assert_eq!(b.len(), 6, "3 kept at each of 2 ages");
            assert_eq!(b.share("compile", 70.0, Some(0.05), &rules), Some(0.5), "quiet: what runs as quiet went on to use");
            assert_eq!(b.share("compile", 70.0, Some(0.4), &rules), Some(0.05), "not quiet: what its kind uses at that age");
            assert_eq!(b.share("compile", 70.0, None, &rules), Some(0.05), "not read yet: the same");
            assert_eq!(b.share("compile", 200.0, Some(0.05), &rules), Some(0.5), "no run was quiet at that age: its kind's use there");
            assert_eq!((b.share("compile", 10.0, Some(0.0), &rules), b.share("test", 70.0, Some(0.0), &rules)), (None, None));
            assert_eq!(b.share("compile", 70.0, Some(0.05), &Rules { learned: false, ..rules }), None);
        }
        // Runs at their whole grant by then are left out: two that were not say 0.4, though six others had ramped.
        let mut ramped = StartBook::default();
        for then in [0.4, 1.0, 1.0, 0.3, 1.0, 1.0, 1.0, 1.0] { ramped.learn("test", &json!([[2, then, 0.9]]), 10); }
        assert_eq!(ramped.share("test", 70.0, Some(0.2), &rules), Some(0.4));
        // A run whose CPU nobody counted, or whose readings were another attempt's, teaches nothing.
        book.note("x", "a1", 70.0, 0, 0, 0.0, 6);
        assert_eq!(book.finish("x", "a1", "compile", 90_000, None, 3), None);
        book.note("x", "a1", 70.0, 0, 0, 0.0, 6);
        assert_eq!(book.finish("x", "a2", "compile", 90_000, Some(1.0), 3), None);
        assert_eq!(book.len(), 6);
    }
}
