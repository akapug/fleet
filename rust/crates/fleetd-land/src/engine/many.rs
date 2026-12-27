//! When a job behind main ends with five or more new reds, the engine says one row at once: how many, on which head, the
//! commonest failure line (numbers folded, count beside it), and the changes since the last green head whose files or words
//! that line names. It accuses nobody and takes nothing out; the hunts go on as they are. Each commonest line is said once
//! until it clears from a round.

use super::{held, Board, Engine};
use crate::clocks::Clocks;
use crate::kinds::{Answer, Check, Fault, Landed, Oid, Proof, TestId};
use crate::log::Event;
use crate::said::{fold_numbers, is_noise, plain, truncate_chars, without_warnings, MAX_LINE_CHARS, Green};
use std::cmp::Reverse;
use std::collections::{BTreeMap, BTreeSet, HashSet};

/// From this many new reds in a round behind main, one summary row goes out at once.
pub const MANY_REDS: usize = 5;
/// At most this many matching changes since the last green head are named in the row.
const MOST_NAMED: usize = 6;

enum Cause {
    Common { line: String, count: usize },
    Different { distinct: usize },
    NoWords,
}

impl Engine<'_> {
    /// Inspects the proofs just returned behind main on `head` against `before` (the clocks prior to those proofs).
    pub(super) fn many_reds(&self, board: &Board, before: &Clocks, head: &Landed, proofs: &[Proof]) -> Result<(), Fault> {
        let mut passed: HashSet<&TestId> = HashSet::new();
        let mut any_answered = false;
        for p in proofs {
            if p.place.commit != head.place.commit {
                continue;
            }
            let Check::Test(t) = &p.check else { continue };
            match p.answer {
                Answer::Passed => {
                    any_answered = true;
                    passed.insert(t);
                }
                Answer::Failed => {
                    any_answered = true;
                }
                Answer::NotAnswered(_) => {}
            }
        }
        if !any_answered {
            // A head whose open reds were already answered green (for example by `main_first` before the round behind
            // main ran) leaves zero due tests in this round; once no listed test is red, the prior line has cleared.
            if before.listed().next().is_some() && before.listed().all(|t| before.red(t).is_none()) {
                held(&board.many_said).clear();
            }
            return Ok(());
        }
        let mut all_failing: Vec<&Proof> = Vec::new();
        let mut new_reds: BTreeSet<&TestId> = BTreeSet::new();
        let mut new_failing: Vec<&Proof> = Vec::new();
        for p in proofs {
            let Check::Test(t) = &p.check else { continue };
            if p.place.commit != head.place.commit || p.answer != Answer::Failed || passed.contains(t) {
                continue;
            }
            all_failing.push(p);
            if before.of(t).and_then(|c| c.first_red()).is_none() {
                new_reds.insert(t);
                new_failing.push(p);
            }
        }
        if all_failing.is_empty() {
            held(&board.many_said).clear();
            return Ok(());
        }
        if new_reds.len() < MANY_REDS {
            if !held(&board.many_said).is_empty() {
                let (logs, _) = self.read_logs(&all_failing);
                let present = folded_counts(&logs);
                forget_cleared(&mut held(&board.many_said), &head.place.commit, &present, None);
            }
            return Ok(());
        }
        let (new_logs, new_diffs) = self.read_logs(&new_failing);
        let new_counts = folded_counts(&new_logs);
        if !held(&board.many_said).is_empty() {
            let new_jobs: HashSet<&str> = new_failing.iter().filter(|p| !p.job.is_empty()).map(|p| p.job.as_str()).collect();
            let extra_failing: Vec<&Proof> = all_failing
                .iter()
                .copied()
                .filter(|p| {
                    let Check::Test(t) = &p.check else { return false };
                    !new_reds.contains(t) && (p.job.is_empty() || !new_jobs.contains(p.job.as_str()))
                })
                .collect();
            let extra_counts = (!extra_failing.is_empty()).then(|| folded_counts(&self.read_logs(&extra_failing).0));
            forget_cleared(&mut held(&board.many_said), &head.place.commit, &new_counts, extra_counts.as_ref());
        }
        let cause = commonest_from(&new_counts);
        let key = match &cause {
            Cause::Common { line, .. } => line.clone(),
            Cause::Different { .. } => format!("\0different:{}", head.place.commit),
            Cause::NoWords => format!("\0nowords:{}", head.place.commit),
        };
        if held(&board.many_said).contains(&key) {
            return Ok(());
        }
        let n = new_reds.len();
        let commit = &head.place.commit;
        let row = match cause {
            Cause::Common { line, count } => {
                let empty = BTreeSet::new();
                let diff = new_diffs.get(&line).unwrap_or(&empty);
                let who = self.matching_since_green(before, head, &new_reds, &line, diff)?;
                let changes = if who.is_empty() {
                    "no change since last green matches its files or words".to_owned()
                } else {
                    format!("matching since last green: {}", who.join(", "))
                };
                format!("!!!! MANY REDS: {n} new reds on {commit}; commonest ({count}x): {line}; {changes}. Nobody is accused and nothing goes out; the hunts go on")
            }
            Cause::Different { distinct } => {
                format!("!!!! MANY REDS: {n} new reds on {commit} from different causes ({distinct} distinct failure lines, none repeated). Nobody is accused and nothing goes out; the hunts go on")
            }
            Cause::NoWords => {
                format!("!!!! MANY REDS: {n} new reds on {commit}; no failure output read. Nobody is accused and nothing goes out; the hunts go on")
            }
        };
        (self.say)(&row);
        held(&board.many_said).insert(key);
        Ok(())
    }

    fn read_logs(&self, failing: &[&Proof]) -> ReadLogs {
        let mut by_job: BTreeMap<&str, Vec<&Proof>> = BTreeMap::new();
        let mut unnamed: Vec<&Proof> = Vec::new();
        for &p in failing {
            if p.job.is_empty() {
                unnamed.push(p);
            } else {
                by_job.entry(p.job.as_str()).or_default().push(p);
            }
        }
        let mut logs: Vec<(usize, String)> = Vec::new();
        let mut diffs: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();
        for proofs in by_job.into_values().chain(unnamed.into_iter().map(|p| vec![p])) {
            let Some(words) = proofs.first().and_then(|p| self.shop.words(p)) else { continue };
            let words = plain(&words);
            // The commonest count is over the reds' own lines, not the job's other chatter: where the job's words can be
            // read per test, each red says the one line its notice would. Where they cannot, its lines are counted as they are.
            if crate::said::scoped(&words) {
                let tests = proofs.iter().filter_map(|p| if let Check::Test(t) = &p.check { Some(t.clone()) } else { None }).collect();
                let (green, none) = (self.green_words(&tests), Green::default());
                let own: Vec<String> = proofs
                    .iter()
                    .filter_map(|p| match &p.check {
                        Check::Test(t) => crate::heads::red_says(&words, green.get(t).map_or(&none, |g| &**g), t).map(|said| {
                            if !said.diff.is_empty() {
                                diffs.entry(said.line.clone()).or_default().extend(said.diff);
                            }
                            said.line
                        }),
                        _ => None,
                    })
                    .collect();
                if !own.is_empty() {
                    logs.push((proofs.len(), own.join("\n")));
                }
            } else {
                logs.push((proofs.len(), words.into_owned()));
            }
        }
        (logs, diffs)
    }

    /// Changes still on main landed after the last green head of `new_reds` up to `head` whose files or words `line` names.
    fn matching_since_green(&self, before: &Clocks, head: &Landed, new_reds: &BTreeSet<&TestId>, line: &str, diff: &BTreeSet<String>) -> Result<Vec<String>, Fault> {
        Ok(self
            .matching_landed(before, head, new_reds, line, diff)?
            .iter()
            .map(|l| {
                if l.author.is_empty() { l.change.0.clone() } else { format!("{} of {}", l.change.0, l.author) }
            })
            .collect())
    }

    /// The landings `matching_since_green` names, for a tell that wants their authors rather than their words.
    pub(super) fn matching_landed(&self, before: &Clocks, head: &Landed, new_reds: &BTreeSet<&TestId>, line: &str, diff: &BTreeSet<String>) -> Result<Vec<Landed>, Fault> {
        let rows = self.log.after(0, usize::MAX)?;
        let from_seq = new_reds.iter().filter_map(|t| before.of(t)?.last_green.as_ref().map(|g| g.head)).min();
        let head_seq = before
            .head(&head.place.commit)
            .or_else(|| rows.iter().rev().find_map(|e| matches!(&e.event, Event::Landed(l) if l.place.commit == head.place.commit).then_some(e.seq)))
            .unwrap_or(u64::MAX);
        let mut seen = HashSet::new();
        let mut landed: Vec<(u64, &Landed)> = Vec::new();
        for e in &rows {
            if e.seq > head_seq {
                break;
            }
            if let Event::Landed(l) = &e.event {
                if seen.insert(&l.place.commit) {
                    landed.push((e.seq, l));
                }
            }
        }
        let since: Vec<&Landed> = match from_seq {
            Some(from) => landed.into_iter().filter(|(seq, _)| *seq > from).map(|(_, l)| l).collect(),
            // Nothing is known of what lies before the log, so its first row is nobody's fault here.
            None => landed.into_iter().skip(1).map(|(_, l)| l).collect(),
        };
        let mut suspects: Vec<&Landed> = Vec::new();
        for l in since {
            match &l.undoes {
                Some(gone) => suspects.retain(|s| s.change != *gone),
                None => suspects.push(l),
            }
        }
        if suspects.is_empty() {
            return Ok(Vec::new());
        }
        Ok(crate::heads::named_by(line, diff, &suspects, self.trees, MOST_NAMED)
            .into_iter()
            .map(|n| (*suspects[n]).clone())
            .collect())
    }
}

type Counts = BTreeMap<String, (usize, usize, usize)>;
type ReadLogs = (Vec<(usize, String)>, BTreeMap<String, BTreeSet<String>>);

/// Drops previously reported lines that are no longer failing in the current round.
fn forget_cleared(said: &mut HashSet<String>, commit: &Oid, present: &Counts, extra: Option<&Counts>) {
    let commit = commit.as_str();
    said.retain(|key| {
        if key.starts_with('\0') {
            key.rsplit_once(':').is_some_and(|(_, c)| c == commit)
        } else {
            present.contains_key(key) || extra.is_some_and(|e| e.contains_key(key))
        }
    });
}

/// Counts folded non-noise failure lines across `(tests_in_job, log)` pairs after stripping warnings and runner noise.
fn folded_counts(logs: &[(usize, String)]) -> Counts {
    // folded line -> (total occurrences, distinct jobs containing it, max tests in any job containing it)
    let mut counts: Counts = BTreeMap::new();
    for (tests, log) in logs {
        let cleaned = without_warnings(log);
        let mut in_failures = false;
        let mut seen_here: HashSet<String> = HashSet::new();
        for raw in cleaned.lines() {
            let trimmed = raw.trim();
            if trimmed == "failures:" {
                in_failures = true;
                continue;
            }
            if in_failures {
                if raw.starts_with("    ") {
                    continue;
                }
                in_failures = false;
            }
            if is_noise(trimmed) {
                continue;
            }
            let folded = truncate_chars(&fold_numbers(trimmed), MAX_LINE_CHARS);
            let entry = counts.entry(folded.clone()).or_default();
            entry.0 += 1;
            if seen_here.insert(folded) {
                entry.1 += 1;
                entry.2 = entry.2.max(*tests);
            }
        }
    }
    counts
}

/// Picks the commonest failure line from `counts`. A line is common if it appears across at least two jobs, or repeats
/// inside a batch job that itself holds at least two new reds.
fn commonest_from(counts: &Counts) -> Cause {
    if counts.is_empty() {
        return Cause::NoWords;
    }
    let best = counts
        .iter()
        .filter(|(_, (count, in_logs, max_tests))| *in_logs >= 2 || (*count >= 2 && *max_tests >= 2))
        .max_by(|(la, (ca, ia, _)), (lb, (cb, ib, _))| {
            let rank = (*ca, *ia, informative(la), la.len(), Reverse(la.as_str()));
            let other = (*cb, *ib, informative(lb), lb.len(), Reverse(lb.as_str()));
            rank.cmp(&other)
        });
    match best {
        Some((line, (count, _, _))) => Cause::Common { line: line.clone(), count: *count },
        None => Cause::Different { distinct: counts.len() },
    }
}

/// Tie-breaker when two failure lines have the same count: lines naming a file or error beat generic short lines.
fn informative(line: &str) -> bool {
    let lower = line.to_ascii_lowercase();
    lower.contains("error") || line.split_whitespace().any(|w| w.contains(['/', '.']) && w.bytes().any(|b| b.is_ascii_alphabetic()))
}
