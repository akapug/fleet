//! `fleet land heads [PROJECT|LOG]`: what the landing system knows now of one project, read from its log.

use crate::answered::{One, State};
use crate::areas::Areas;
use crate::bad::Bad;
use crate::behind;
use crate::clocks::{Clocks, Mark};
use crate::joined::Builds;
use crate::kinds::{TestsBehind, Answer, Change, ChangeId, Check, Fault, Landed, Oid, Project, Proof, Refusal, TestId};
use crate::log::{self, Catalog, Ended, Ending, Entry, Event, IncrementalCache, Strange};
use crate::names::Names;
use crate::project::Kept;
use crate::scans::Scans;
use crate::take_out::{GREEN_ON, ONE_RED};
use crate::said::Green;
use crate::watch;
use crate::words::ProofAgain;
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::fs::File;
use std::io::{BufRead, BufReader, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, OnceLock};

/// Bounded resident cache of folded landing-log state shared across `heads`, `pace` and `lifecycle`.
const HEADS_CACHE_CAP: usize = 16;
/// Matches `land-watch`'s quiet gap threshold (every part beats once a minute; 10 min without a row is quiet).
const WATCH_QUIET_S: f64 = 600.0;
static NEXT_GENERATION: AtomicU64 = AtomicU64::new(1);

/// A commit pushed on main past the landing engine (`land-watch` / `past`).
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct PastPush {
    pub at_ms: u64,
    pub commit: String,
    pub author: String,
    pub paths: Vec<String>,
}

struct CachedHeads {
    next_seq: u64,
    /// Sequence number of the last entry that could change [`Told`] (`open`, `lifecycle`, `failed`, or `strange`).
    told_seq: u64,
    passed: Strange,
    catalog: Catalog,
    asked_by_id: HashMap<ChangeId, Change>,
    first_landed_by_commit: HashMap<Oid, ChangeId>,
    bad: Bad,
    still: crate::engine::Still,
    names: Names,
    reds: Reds,
    silent: watch::SilentState,
    unanswered: watch::UnansweredState,
    /// What came past the door and what its look for secrets said.
    scans: Scans,
    open: BTreeMap<ChangeId, Change>,
    head: Option<(u64, Oid)>,
    landed: u32,
    /// Whether the log has ever recorded a flagged unread landing (a non-undo landing carrying dangers and marked unread).
    had_flagged: bool,
    refused: u32,
    behind_beat: Option<String>,
    /// Since when the project's tests have been its own; a restart in between ends it not.
    own_since: Option<u64>,
    /// Changes asked once more the tests that what they bring back went out for: all, still red, without an answer in time.
    proofs_again: [u32; 3],
    builds: Builds,
    last_at_ms: Option<u64>,
    verdict_landed: BTreeMap<Oid, u64>,
    verdict_head: Option<(u64, Oid)>,
    verdicts: Vec<Verdict>,
    lands: crate::lands::Lands,
    areas: Areas,
    lifecycle: Vec<Entry>,
    /// The answers that said red: with `lifecycle`, the rows a red is told from.
    failed: Vec<Entry>,
    pace: crate::pace::PaceState,
}

impl Default for CachedHeads {
    fn default() -> Self {
        Self {
            next_seq: 1,
            told_seq: 0,
            passed: Strange::new(),
            catalog: Catalog::default(),
            asked_by_id: HashMap::new(),
            first_landed_by_commit: HashMap::new(),
            bad: Bad::default(),
            still: crate::engine::Still::default(),
            names: Names::default(),
            reds: Reds::default(),
            silent: watch::SilentState::default(),
            unanswered: watch::UnansweredState::default(),
            scans: Scans::default(),
            open: BTreeMap::new(),
            head: None,
            landed: 0,
            had_flagged: false,
            refused: 0,
            behind_beat: None,
            own_since: None,
            proofs_again: [0; 3],
            builds: Builds::default(),
            last_at_ms: None,
            verdict_landed: BTreeMap::new(),
            verdict_head: None,
            verdicts: Vec::new(),
            lands: crate::lands::Lands::default(),
            areas: Areas::default(),
            lifecycle: Vec::new(),
            failed: Vec::new(),
            pace: crate::pace::PaceState::default(),
        }
    }
}

/// Slim watch-only fold kept in [`watch_cache`]: retains only the fields [`show_watch`] reads, avoiding
/// duplicating `lifecycle`, `failed`, `verdicts`, `builds`, `scans`, `names`,
/// `areas`, `unanswered`, `pace`, and `open` beside [`heads_cache`].
#[derive(serde::Serialize, serde::Deserialize)]
struct WatchHeads {
    /// Fresh per process: a fold resumed from a checkpoint gets a new one on load, never the writer's.
    #[serde(skip)]
    generation: u64,
    next_seq: u64,
    /// The log offset the checkpoint beside it was last written or loaded through; 0 while none stands.
    #[serde(skip)]
    ckpt_to: u64,
    passed: Strange,
    catalog: Catalog,
    asked_by_id: HashMap<ChangeId, Change>,
    first_landed_by_commit: HashMap<Oid, ChangeId>,
    bad: Bad,
    still: crate::engine::Still,
    reds: Reds,
    silent: watch::SilentState,
    last_at_ms: Option<u64>,
    lands: crate::lands::Lands,
    /// Non-undo landing count (`lands.landed.len()`) right after each landed commit (undo commits included).
    landed_pos: HashMap<Oid, usize>,
    first_at_ms: Option<u64>,
    quiet: Vec<(u64, u64)>,
    behind_round: Option<(u64, behind::Tally, Ended)>,
    behind_due_streak: u64,
    #[serde(default)]
    behind_parts_incomplete: Option<PartsIncomplete>,
    /// Which resident the `behind` rounds count in: bumped each time a `behind` beat's round falls below
    /// the last one seen, because the counter begins at 0 with each resident (behind.rs `Standing::new`).
    #[serde(default)]
    behind_epoch: u64,
    /// The round of the last `behind` beat folded; a smaller one marks a new resident's start.
    #[serde(default)]
    behind_last_round: Option<u64>,
    behind_wait: Option<String>,
    behind_own: bool,
    lints: crate::lints::Lints,
    now: crate::answered::Now,
    left: watch::LeftState,
    past_begun: bool,
    past_pushes: Vec<PastPush>,
    speed: crate::speed::SpeedState,
}

#[derive(serde::Serialize, serde::Deserialize)]
struct PartsIncomplete {
    /// When its first beat was written, so a spell says since when and keys one line of its own.
    at_ms: u64,
    /// How many rounds in a row its parts listing came incomplete.
    rounds: u64,
    /// The words of its newest beat: the commit it ran on, its job and the reason that job ended before its
    /// list. The same round read again is no new round, so the round it came from is held beside the words.
    words: String,
    /// The `behind` round the newest beat came from. A beat of another round is the next round of the spell;
    /// one of this same round read again only restates it.
    round: u64,
    /// The resident the round counts in: a smaller round than the last one seen is a new start
    /// (the counter begins at 0 with each resident, behind.rs `Standing::new`), so a round number of
    /// an old resident never matches the new one's — the spell's `round` means a round of ITS resident.
    #[serde(default)]
    epoch: u64,
}

/// Whether the commit a beat names is the commit `commit`: the beat says `parts listing incomplete on COMMIT (`.
fn same_commit(words: &str, commit: &str) -> bool {
    words.strip_prefix(behind::INCOMPLETE).and_then(|rest| rest.split_once(' ')).is_some_and(|(c, _)| c == commit)
}

impl Default for WatchHeads {
    fn default() -> Self {
        Self {
            generation: NEXT_GENERATION.fetch_add(1, Ordering::Relaxed),
            next_seq: 1,
            ckpt_to: 0,
            passed: Strange::new(),
            catalog: Catalog::default(),
            asked_by_id: HashMap::new(),
            first_landed_by_commit: HashMap::new(),
            bad: Bad::default(),
            still: crate::engine::Still::default(),
            reds: Reds::default(),
            silent: watch::SilentState::default(),
            last_at_ms: None,
            lands: crate::lands::Lands::default(),
            landed_pos: HashMap::new(),
            first_at_ms: None,
            quiet: Vec::new(),
            behind_round: None,
            behind_due_streak: 0,
            behind_parts_incomplete: None,
            behind_epoch: 0,
            behind_last_round: None,
            behind_wait: None,
            behind_own: false,
            lints: crate::lints::Lints::default(),
            now: crate::answered::Now::default(),
            left: watch::LeftState::default(),
            past_begun: false,
            past_pushes: Vec::new(),
            speed: crate::speed::SpeedState::default(),
        }
    }
}

struct FoldThrough<'a> {
    asked_by_id: &'a HashMap<ChangeId, Change>,
    first_landed_by_commit: &'a HashMap<Oid, ChangeId>,
}

impl log::ThroughFacts for FoldThrough<'_> {
    fn asked(&self, change: &ChangeId) -> Option<&Change> {
        self.asked_by_id.get(change)
    }
    fn landed_by(&self, commit: &Oid) -> Option<&ChangeId> {
        self.first_landed_by_commit.get(commit)
    }
}

impl WatchHeads {
    #[allow(clippy::cast_precision_loss, reason = "milliseconds since 1970 fit")]
    fn take(&mut self, mut entry: Entry) {
        // Fold `left` before `Event::Through` is rewritten to `Event::Asked(through: Some)` so refusal clearance matches `watch::LeftState`.
        self.left.take(&entry);
        if let Event::Through { change, commit } = &entry.event {
            let facts = FoldThrough { asked_by_id: &self.asked_by_id, first_landed_by_commit: &self.first_landed_by_commit };
            if let Some(said) = log::through_as_asked(&facts, change, commit) {
                entry.event = said;
            }
        }
        if let Event::Asked(c) = &entry.event {
            self.asked_by_id.insert(c.id.clone(), c.clone());
        }
        if let Event::Landed(l) = &entry.event {
            self.first_landed_by_commit.entry(l.place.commit.clone()).or_insert_with(|| l.change.clone());
        }
        let one = std::slice::from_ref(&entry);
        self.first_at_ms.get_or_insert(entry.at_ms);
        if let Some(prev) = self.last_at_ms {
            if prev > 0 && (entry.at_ms as f64 / 1000.0) - (prev as f64 / 1000.0) > WATCH_QUIET_S {
                self.quiet.push((prev, entry.at_ms));
            }
        }
        self.last_at_ms = Some(entry.at_ms);
        if let Event::Beat { part, round, did, ended, tally, .. } = &entry.event {
            if part == behind::PART {
                // A round smaller than the last one seen is a new resident's start: the counter begins
                // at 0 with each one, so the spell's `round` of an old resident never matches the new
                // resident's round of the same number.
                if self.behind_last_round.is_some_and(|last| *round < last) {
                    self.behind_epoch += 1;
                }
                self.behind_last_round = Some(*round);
                if did == behind::OWN || did == behind::OWN_BEFORE {
                    self.behind_own = true;
                } else if !did.starts_with("begins") {
                    self.behind_own = false;
                }
                // Every test of the head stands on a carried answer: nothing was asked, and the head is tested all the same.
                let carried = || tally.as_ref().filter(|t| t.whole() && t.carried > 0).map(|_| Ended { asked: 0, answered: 0 });
                if let Some(ended) = ended.or_else(carried) {
                    if let Some(t) = tally.clone().or_else(|| behind::tally(did)) {
                        // A round that was cut continues the streak: it answered fewer tests than it asked.
                        // `due` is not that: a round that answered all it asked can still hold `due` tests (reds
                        // waiting for their green, what became due meanwhile), and saying "time limit" there is false.
                        self.behind_due_streak = if ended.answered < ended.asked { self.behind_due_streak.saturating_add(1) } else { 0 };
                        let whole = t.whole();
                        self.behind_round = Some((entry.at_ms, t, ended));
                        if whole && self.behind_parts_incomplete.as_ref().is_none_or(|held| held.epoch != self.behind_epoch || held.round != *round) {
                            self.behind_parts_incomplete = None;
                        }
                    }
                }
                if did.starts_with(behind::WAIT) {
                    self.behind_wait = Some(did.clone());
                } else {
                    self.behind_wait = None;
                }
                if did.starts_with(behind::INCOMPLETE) {
                    let held = self.behind_parts_incomplete.take();
                    self.behind_parts_incomplete = Some(match held {
                        // The same round of the same resident read again is no new round, whatever commit it
                        // names; a round of another resident that lands on the same number is the next round
                        // of the spell, and a newer one is the next round of the spell.
                        Some(held) if held.round == *round && held.epoch == self.behind_epoch => held,
                        Some(held) => PartsIncomplete { at_ms: held.at_ms, rounds: held.rounds + 1, words: did.clone(), round: *round, epoch: self.behind_epoch },
                        None => PartsIncomplete { at_ms: entry.at_ms, rounds: 1, words: did.clone(), round: *round, epoch: self.behind_epoch },
                    });
                }
            }
        }
        if let Event::Listed { place, .. } = &entry.event {
            self.behind_parts_incomplete = self.behind_parts_incomplete.take().filter(|held| same_commit(&held.words, place.commit.as_str()));
        }
        self.lints.read(one);
        self.now.take(&entry);
        if let Event::Landed(l) = &entry.event {
            if std::mem::replace(&mut self.past_begun, true) && l.undoes.is_none() && l.change.0 == l.place.commit.as_str() {
                let paths = l.touched.paths.iter().map(ToString::to_string).collect();
                self.past_pushes.push(PastPush { at_ms: entry.at_ms, commit: l.place.commit.to_string(), author: l.author.clone(), paths });
            }
        }
        self.bad.read(one);
        self.still.take(&entry);
        self.reds.read_deferred(one);
        self.lands.take(entry.clone());
        if let Event::Landed(l) = &entry.event {
            self.landed_pos.insert(l.place.commit.clone(), self.lands.landed.len());
        }
        let asked_at_ms = match &entry.event {
            Event::Landed(l) if l.undoes.is_none() => self
                .lands
                .landed
                .last()
                .filter(|x| x.commit == l.place.commit)
                .and_then(|x| x.asked.as_ref().map(|(_, at)| *at)),
            _ => None,
        };
        let first_red_ms = match &entry.event {
            Event::TakenOut { because: crate::kinds::Because::Test(test), .. } => self.reds.first_red_ms(test),
            _ => None,
        };
        self.speed.take(&entry, asked_at_ms, first_red_ms);
        self.silent.take(&entry);
    }

    fn round_lag(&self) -> RoundLag {
        let total = self.lands.landed.len();
        let (since, pos) = match &self.behind_round {
            Some((_, tally, _)) => (Some(tally.head.clone()), self.landed_pos.get(&tally.head).copied().unwrap_or(0)),
            None => (None, 0),
        };
        let landings = total.saturating_sub(pos);
        let first_untested_ms = (landings > 0).then(|| self.lands.landed[pos].at_ms);
        RoundLag { since, landings, first_untested_ms, own_tests: self.behind_own }
    }

}

impl CachedHeads {
    fn take(&mut self, mut entry: Entry) {
        if let Event::Through { change, commit } = &entry.event {
            let facts = FoldThrough { asked_by_id: &self.asked_by_id, first_landed_by_commit: &self.first_landed_by_commit };
            if let Some(said) = log::through_as_asked(&facts, change, commit) {
                entry.event = said;
            }
        }
        if let Event::Asked(c) = &entry.event {
            self.asked_by_id.insert(c.id.clone(), c.clone());
        }
        if let Event::Landed(l) = &entry.event {
            self.first_landed_by_commit.entry(l.place.commit.clone()).or_insert_with(|| l.change.clone());
        }
        let had_red = !self.reds.red.is_empty() || !self.reds.clocks().red_tests().is_empty();
        let one = std::slice::from_ref(&entry);
        self.last_at_ms = Some(entry.at_ms);
        self.bad.read(one);
        self.builds.read(one);
        self.still.take(&entry);
        self.names.take(&entry);
        self.reds.read_deferred(one);
        self.record_verdict(&entry);
        self.lands.take(entry.clone());
        self.areas.take(&entry);
        self.silent.take(&entry);
        self.unanswered.take(&entry);
        self.scans.read(one);
        self.pace.take(&entry);
        let in_lifecycle = matches!(
            &entry.event,
            Event::Asked(_) | Event::Landed(_) | Event::Refused { .. } | Event::TakenOut { .. } | Event::Through { .. }
        ) || matches!(&entry.event, Event::ReadAfter { fix, why, .. } if fix.is_some() || !why.trim().is_empty());
        if in_lifecycle {
            self.lifecycle.push(entry.clone());
        }
        let in_failed = matches!(&entry.event, Event::Answered(Proof { answer: Answer::Failed, .. }));
        if in_failed {
            self.failed.push(entry.clone());
        }
        let affects_told = in_lifecycle
            || in_failed
            || matches!(&entry.event, Event::Hunted { .. } | Event::Shaky { .. } | Event::Listed { .. })
            || matches!(&entry.event, Event::Beat { did, .. } if crate::words::new_words(did).is_some())
            || (matches!(&entry.event, Event::Answered(Proof { check: Check::Test(_), answer: Answer::Passed, .. }) | Event::PassedBatch(_))
                && (had_red || !self.reds.clocks().red_tests().is_empty()));
        if affects_told {
            self.told_seq = entry.seq;
        }
        if let Some(id) = entry.event.answers() {
            self.open.remove(id);
        } else if let Event::Asked(c) = &entry.event {
            self.open.insert(c.id.clone(), c.clone());
        }
        match &entry.event {
            Event::Landed(l) => {
                self.landed += 1;
                if l.undoes.is_none() && l.unread && !l.touched.dangers.is_empty() {
                    self.had_flagged = true;
                }
                self.head = Some((entry.seq, l.place.commit.clone()));
            }
            Event::Refused { .. } => self.refused += 1,
            Event::Beat { did, .. } if let Some((_, end, _)) = crate::words::proof_again(did) => {
                self.proofs_again[0] += 1;
                self.proofs_again[1] += u32::from(end == ProofAgain::Red);
                self.proofs_again[2] += u32::from(end == ProofAgain::Silent);
            }
            Event::Beat { part, did, .. } if part == behind::PART => {
                self.behind_beat = Some(did.clone());
                if did == behind::OWN || did == behind::OWN_BEFORE {
                    self.own_since.get_or_insert(entry.at_ms);
                } else if !did.starts_with("begins") {
                    self.own_since = None;
                }
            }
            _ => {}
        }
    }

    fn record_verdict(&mut self, entry: &Entry) {
        let of = match &entry.event {
            Event::Landed(l) => {
                self.verdict_landed.insert(l.place.commit.clone(), entry.seq);
                Some(&l.place.commit)
            }
            Event::Answered(proof) => Some(&proof.place.commit),
            Event::PassedBatch(batch) => Some(&batch.place.commit),
            _ => None,
        };
        let Some(of) = of else { return };
        if self.reds.judged(of) {
            if let Some(seq) = self.verdict_landed.get(of).copied() {
                let next = (seq, of.clone());
                if self.verdict_head.as_ref().is_none_or(|cur| next > *cur) {
                    self.verdict_head = Some(next);
                }
            }
        }
        let Some((_, commit)) = &self.verdict_head else { return };
        let red = self.reds.red.len();
        if self.verdicts.last().is_none_or(|v| v.commit != *commit || v.red != red) {
            self.verdicts.push(Verdict { at_ms: entry.at_ms, commit: commit.clone(), red });
        }
    }

    fn format(&self, log: &Path, kept: Option<&Kept>, now_ms: u64, extra_strange: Option<String>) -> Vec<String> {
        let at = |x: Option<&(u64, Oid)>| x.map_or("none".to_string(), |(n, c)| format!("{} (entry {n})", short(c)));
        let mut out = vec![format!(
            "head {}; {} landed, {} refused, {} entries read",
            at(self.head.as_ref()),
            self.landed,
            self.refused,
            self.reds.clocks().read_to(),
        )];
        out.extend(extra_strange.or_else(|| log::say(&self.passed)));
        out.extend(self.scans.say(now_ms, kept.is_some_and(|k| !k.project.secrets.is_empty())));
        out.extend(self.builds.note(now_ms, Default::default()));
        out.extend(self.still.lines(now_ms));
        out.extend(late_from(&self.bad, &self.reds, now_ms));
        if self.had_flagged || crate::unread_book::of(log).is_file() {
            out.push(crate::unread_book::last(log, now_ms));
        }
        out.extend(self.names.say());
        let own_tests = kept.map_or_else(|| self.behind_beat.as_deref() == Some(behind::OWN), |k| k.project.tests_behind == TestsBehind::Own);
        if own_tests {
            out.push(behind::OWN.to_string());
            out.extend(self.own_since.map(|at| format!("its tests are its own since {}, for {} h now", fleetd_infra::time::epoch_ts((at / 1000) as i64), now_ms.saturating_sub(at) / 3_600_000)));
        }
        out.extend(kept.filter(|k| k.project.tests_behind == TestsBehind::Engine).map(|k| match k.engine.out.tests_at.as_slice() {
            [] => "tests_at: not said, so a change that brings its own red test is only named".to_string(),
            at => format!("tests_at: {}", at.join(" ")),
        }));
        out.extend(
            self.behind_beat
                .as_deref()
                .filter(|did| did.starts_with(behind::NO_ROUND))
                .map(|did| format!("RED the tests behind stand still: {did}")),
        );
        out.extend(
            self.behind_beat
                .as_deref()
                .filter(|did| did.starts_with(behind::WAIT))
                .map(str::to_owned),
        );
        let [asked, red, silent] = self.proofs_again;
        if asked > 0 {
            out.push(format!("changes that brought back what went out for a red test: {asked} asked that test again, {red} refused, {silent} let in without an answer in time"));
        }
        out.extend(self.unanswered.say(now_ms));
        out.extend(self.areas.line(now_ms));
        out.extend(self.bad.say(now_ms));
        let now = crate::desk::waits_on(log);
        out.extend(self.open.values().map(|c| {
            let at = crate::desk::waits_word(&now, &c.id.0, now_ms).unwrap_or_else(|| "if nobody waits for it, enter it again".into());
            format!("ASKED {} ({}) by {}: no answer yet; {at}", c.id.0, c.tip, c.author)
        }));
        out.extend(self.silent.lines(self.reds.clocks(), now_ms, watch::SILENT_MS).iter().map(|s| format!("SILENT {}: for {} min: {}", s.part, now_ms.saturating_sub(s.since_ms) / 60_000, s.why)));
        let causeless = self.reds.causeless(now_ms);
        if !causeless.is_empty() {
            let newest = self.reds.causeless_newest(now_ms, TOLD);
            out.push(format!(
                "went red without a cause found within a day: {} tests. The newest {} below; all of them are among the hunted rows that say {GREEN_ON:?} in {}",
                causeless.len(),
                newest.len(),
                log.display()
            ));
            out.extend(newest.iter().map(|test| format!("went red without a cause found: {test}, {} times within a day", causeless[test])));
        }
        let again = self.reds.green_again.iter().rev().filter(|(_, at, ..)| at.saturating_add(DAY_MS) > now_ms);
        out.extend(again.take(TOLD).map(|(test, _, since, lanes)| {
            let more = lanes.len().checked_sub(3).filter(|n| *n > 0).map_or_else(String::new, |n| format!(" and {n} more"));
            format!("green again since {}; between them landed: {}{more}: {test}", short(since), lanes[..lanes.len().min(3)].join(", "))
        }));
        for red in self.reds.open() {
            let green = red.last_green.as_ref().map_or("never", short);
            let suspects: Vec<&str> = red.suspects.iter().map(|c| c.0.as_str()).collect();
            let ended = hunted(red.ended.map(|(end, _)| end), red.guilty.is_some(), red.kept_by.as_deref());
            let again = causeless.get(&red.test).map_or_else(String::new, |n| format!(", red without a cause found {n} times within a day"));
            out.push(format!("RED {}: last green {green}, first red {}, suspects {}, {ended}{again}", red.test, short(&red.first_red), suspects.join(" ")));
        }
        out
    }

}

trait FoldDelta {
    fn next_seq(&self) -> u64;
    fn bump_seq(&mut self);
    fn catalog_mut(&mut self) -> &mut Catalog;
    fn catalog_and_passed_mut(&mut self) -> (&mut Catalog, &mut Strange);
    fn note_strange(&mut self, _seq: u64) {}
    fn take_entry(&mut self, entry: Entry);
    fn flush_reds(&mut self);
}

impl FoldDelta for CachedHeads {
    fn next_seq(&self) -> u64 { self.next_seq }
    fn bump_seq(&mut self) { self.next_seq += 1; }
    fn catalog_mut(&mut self) -> &mut Catalog { &mut self.catalog }
    fn catalog_and_passed_mut(&mut self) -> (&mut Catalog, &mut Strange) { (&mut self.catalog, &mut self.passed) }
    fn note_strange(&mut self, seq: u64) { self.told_seq = seq; }
    fn take_entry(&mut self, entry: Entry) { self.take(entry); }
    fn flush_reds(&mut self) { self.reds.flush(); }
}

impl FoldDelta for WatchHeads {
    fn next_seq(&self) -> u64 { self.next_seq }
    fn bump_seq(&mut self) { self.next_seq += 1; }
    fn catalog_mut(&mut self) -> &mut Catalog { &mut self.catalog }
    fn catalog_and_passed_mut(&mut self) -> (&mut Catalog, &mut Strange) { (&mut self.catalog, &mut self.passed) }
    fn take_entry(&mut self, entry: Entry) { self.take(entry); }
    fn flush_reds(&mut self) { self.reds.flush(); }
}

fn heads_cache() -> &'static IncrementalCache<CachedHeads> {
    static CACHE: OnceLock<IncrementalCache<CachedHeads>> = OnceLock::new();
    CACHE.get_or_init(|| IncrementalCache::new(HEADS_CACHE_CAP))
}

/// Land-watch's own slim reading of the same logs. A reading is held while it is filled, and the watch waits for no reader.
fn watch_cache() -> &'static IncrementalCache<WatchHeads> {
    static CACHE: OnceLock<IncrementalCache<WatchHeads>> = OnceLock::new();
    CACHE.get_or_init(|| IncrementalCache::new(HEADS_CACHE_CAP))
}

fn scan_delta<S: FoldDelta>(path: &Path, file: &mut File, read_to: &mut u64, state: &mut S) -> Result<(), Fault> {
    let fault = |e: String| Fault(format!("{}: {e}", path.display()));
    file.seek(SeekFrom::Start(*read_to)).map_err(|e| fault(e.to_string()))?;
    let mut from = BufReader::with_capacity(log::SCAN_BUF_BYTES, file);
    let mut line = Vec::new();
    loop {
        line.clear();
        let read = from.read_until(b'\n', &mut line).map_err(|e| fault(e.to_string()))?;
        if line.last() != Some(&b'\n') {
            break;
        }
        let n = state.next_seq();
        let mut saw_strange = false;
        let (catalog, passed) = state.catalog_and_passed_mut();
        let (seq, entry) = match log::whole(&line, catalog, &mut |kind| {
            saw_strange = true;
            log::pass(passed, kind)
        }) {
            Err(_) if line.contains(&0) && log::in_one_write(&mut from) => break,
            read => read.map_err(|e| fault(format!("line {n}: {e}")))?,
        };
        if seq != n {
            return Err(fault(format!("line {n} holds entry {seq}")));
        }
        if saw_strange {
            state.note_strange(seq);
        }
        if let Some(entry) = entry {
            if let Event::Listed { reads, gone, .. } = &entry.event {
                state.catalog_mut().observe_listed(reads, gone);
            }
            state.take_entry(entry);
        }
        state.bump_seq();
        *read_to += read as u64;
    }
    state.flush_reds();
    Ok(())
}

/// The first line of a watch scan checkpoint's payload: the byte probes that prove the log's prefix at the offset the folded state below was read through.
#[derive(serde::Serialize, serde::Deserialize)]
struct WatchCkptHead {
    v: u32,
    head: Vec<u8>,
    tail: Vec<u8>,
}

const WATCH_CKPT_MIN: u64 = 16 << 20;

/// The state line of a watch checkpoint, out of its zstd frame, whole in memory: the tests read it to see
/// what the checkpoint wrote.
#[cfg(test)]
fn unpacked(packed: &[u8]) -> Option<Vec<u8>> {
    use std::io::Read as _;
    let mut plain = Vec::new();
    ruzstd::decoding::StreamingDecoder::new(packed).ok()?.read_to_end(&mut plain).ok()?;
    Some(plain)
}

fn unpacked_state<'a, T: for<'de> serde::Deserialize<'de>>(packed: &'a [u8]) -> Option<T> {
    let plain = std::io::BufReader::new(ruzstd::decoding::StreamingDecoder::new(std::io::Cursor::new(packed)).ok()?);
    log::names_once(|| serde_json::from_reader(plain)).ok()
}

/// The folded watch state `path`'s checkpoint beside it holds for a cold start, when the checkpoint's cursor still names the file and its probes still prove the prefix the state was folded through — the same proof [`IncrementalCache`] demands of its own cursor.
fn load_watch_ckpt(path: &Path, file: &mut File) -> Option<(u64, WatchHeads)> {
    let (offset, payload) = log::scan_ckpt_at(&log::watch_checkpoint(path), path, file, &log::fold_stamp("heads::watch"))?;
    let (eol, rest) = payload.iter().position(|b| *b == b'\n').map(|i| (i, &payload[i + 1..]))?;
    let head: WatchCkptHead = serde_json::from_slice(&payload[..eol]).ok()?;
    if head.v != 2 {
        return None;
    }
    let (probes_head, probes_tail) = log::read_probes(file, offset).ok()?;
    if head.head != probes_head || head.tail != probes_tail {
        return None;
    }
    let mut state: WatchHeads = unpacked_state(rest)?;
    if !state.passed.is_empty() || state.next_seq == 0 {
        return None;
    }
    state.generation = NEXT_GENERATION.fetch_add(1, Ordering::Relaxed);
    state.ckpt_to = offset;
    Some((offset, state))
}

/// Writes the checkpoint beside `path` once the scan has gone `WATCH_CKPT_MIN` past the offset the last one
/// was written or loaded through, and moves `state.ckpt_to` whether the write stood or not, so a failing
/// disk is asked once per `WATCH_CKPT_MIN` of growth, not once a call. A scan that met a kind it cannot name
/// writes none. A checkpoint that cannot be written costs the next boot a whole read, never a wrong watch.
fn save_watch_ckpt(path: &Path, file: &mut File, read_to: u64, state: &mut WatchHeads) {
    if !state.passed.is_empty() || read_to < WATCH_CKPT_MIN || read_to.saturating_sub(state.ckpt_to) < WATCH_CKPT_MIN {
        return;
    }
    state.ckpt_to = read_to;
    let written = (|| -> Result<(), String> {
        let (probes_head, probes_tail) = log::read_probes(file, read_to).map_err(|e| e.to_string())?;
        let head = WatchCkptHead { v: 2, head: probes_head, tail: probes_tail };
        let plain = log::names_once(|| log::scan_ckpt_payload(&head, std::slice::from_ref(state)))?;
        let line = plain.iter().position(|b| *b == b'\n').map_or(plain.len(), |i| i + 1);
        let mut payload = plain[..line].to_vec();
        payload.extend(ruzstd::encoding::compress_to_vec(&plain[line..], ruzstd::encoding::CompressionLevel::Fastest));
        log::save_scan_ckpt_at(&log::watch_checkpoint(path), path, file, read_to, &log::fold_stamp("heads::watch"), &payload)
    })();
    if let Err(why) = written {
        eprintln!("{}: its scan checkpoint is not written: {why}", path.display());
    }
}

fn scan_watch(path: &Path, file: &mut File, read_to: &mut u64, state: &mut WatchHeads) -> Result<(), Fault> {
    // `read_to` is 0 only while this state has folded nothing: a fresh cursor, or an append onto a log
    // nothing had been read of yet. A checkpoint then stands in for a fold that saw no rows, never one
    // already in flight.
    if *read_to == 0 {
        if let Some((offset, folded)) = load_watch_ckpt(path, file) {
            *read_to = offset;
            *state = folded;
        }
    }
    scan_delta(path, file, read_to, state)?;
    save_watch_ckpt(path, file, *read_to, state);
    Ok(())
}

pub const USAGE: &str = "usage: fleet land heads [--whole-green | --at SHA | --at newest] [PROJECT|LOG|SETTINGS.json]\nThe head; who was named to go out and is still on main; the changes asked and not answered; every red test with the changes that can be behind it. PROJECT is this folder's when none is named; SETTINGS.json is the standing runner's: it names the log. --at SHA says as one line of JSON how that exact commit stands: \"state\" green, red, unfinished, not_listed, not_landed, too_old, unknown_project, log_unreadable or engine_not_running; how many tests ran on it, how many were carried and from which commits, each red by name, what has no answer, by part. It exits 0 for green alone, 1 red, 3 when an answer may still come, 4 when nobody can say. The rounds stop at the newest heads, so most commits are not_listed: --at newest answers for the newest green one, and --whole-green prints only its full sha, or exits 1. Reads only.";

/// What `fleet land heads` reads where nothing is named: the settings of a project there, else its log alone.
pub fn of(dir: &Path, project: &str) -> PathBuf {
    let settings = dir.join(format!("{project}.json"));
    if settings.is_file() { settings } else { dir.join(format!("{project}.jsonl")) }
}

/// [`of`] for a name a person typed: one that has no log here is told which have, for a wrong name is no project where nothing landed.
pub fn of_named(dir: &Path, project: &str) -> Result<PathBuf, Fault> {
    let from = of(dir, project);
    if from.is_file() { return Ok(from); }
    // fail-open-allow: a folder that does not read names nobody, and the refusal stands without the names
    let mut here: Vec<String> = std::fs::read_dir(dir).into_iter().flatten().flatten()
        .filter_map(|e| Some(e.file_name().to_str()?.strip_suffix(".jsonl")?.to_owned())).filter(|n| !n.contains('.')).collect();
    here.sort();
    Err(Fault(format!("no landing log of {project} here: no project has that name, or nothing of it has landed yet. The ones that have one: {}", here.join(", "))))
}

/// The log a `heads` word reads, named directly or through a standing runner's settings file.
fn kept_log(from: &Path) -> Result<(PathBuf, Option<Kept>), Fault> {
    let kept = if from.extension().is_some_and(|x| x == "json") { Some(Kept::read(from)?) } else { None };
    let log = kept.as_ref().map_or_else(|| from.to_path_buf(), |k| k.log.clone());
    if !log.is_file() {
        return Err(Fault(format!("no log at {}: nothing has entered by the new landing system", log.display())));
    }
    Ok((log, kept))
}

pub fn say(from: &Path, now_ms: u64) -> Result<Vec<String>, Fault> {
    let (log, kept) = kept_log(from)?;
    if log.extension().is_some_and(|x| x == "zst") {
        let (rows, strange) = log::look(&log)?;
        let mut state = CachedHeads::default();
        for e in rows {
            state.take(e);
        }
        state.reds.flush();
        return Ok(state.format(&log, kept.as_ref(), now_ms, strange));
    }
    heads_cache().read(
        &log,
        |file, read_to, state| scan_delta(&log, file, read_to, state),
        |state| state.format(&log, kept.as_ref(), now_ms, None),
    )
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MainSnapshot {
    pub last_at_ms: Option<u64>,
    pub verdicts: Vec<Verdict>,
    pub landed: Vec<Arc<crate::lands::Land>>,
}

/// The whole log folded once, for the reads that are not the paged heads answer. Fails closed on an
/// unknown event kind, matching [`log::read`], and on a kind the fold itself could not read.
fn folded(log: &Path) -> Result<CachedHeads, Fault> {
    let rows = log::read(log)?;
    let mut state = CachedHeads::default();
    for e in rows {
        state.take(e);
    }
    state.reds.flush();
    if let Some(said) = log::say(&state.passed) {
        return Err(Fault(format!("{}: {said}", log.display())));
    }
    Ok(state)
}

/// Reads main's latest timestamp, verdicts, and landings incrementally through [`heads_cache`].
/// Fails closed if the log holds an unknown event kind, matching [`log::read`].
pub fn main_snapshot(log: &Path) -> Result<MainSnapshot, Fault> {
    if log.extension().is_some_and(|x| x == "zst") {
        let state = folded(log)?;
        return Ok(MainSnapshot { last_at_ms: state.last_at_ms, verdicts: state.verdicts, landed: state.lands.landed });
    }
    heads_cache().read(
        log,
        |file, read_to, state| scan_delta(log, file, read_to, state),
        |state| {
            if let Some(said) = log::say(&state.passed) {
                return Err(Fault(format!("{}: {said}", log.display())));
            }
            Ok(MainSnapshot {
                last_at_ms: state.last_at_ms,
                verdicts: state.verdicts.clone(),
                landed: state.lands.landed.clone(),
            })
        },
    )?
}

/// The newest listed head of main that has every answer and none red, as `fleet land heads --whole-green` prints it for a script:
/// the full sha, or `None`. The judge is the one of [`at`], so the two never name different heads.
pub fn whole_green(from: &Path) -> Result<Option<Oid>, Fault> {
    let (log, kept) = kept_log(from)?;
    crate::answered::newest_green(&log, kept.as_ref().map(|k| &k.project))
}

/// `fleet land heads PROJECT --at SHA`: what the log says of this exact commit, or with None of the newest green one.
/// `from` is the project's settings; a log alone does not say what its project asks of a commit.
pub fn at(from: &Path, commit: Option<&Oid>, now_ms: u64) -> One {
    let name = from.file_stem().and_then(|s| s.to_str()).unwrap_or_default();
    let named = commit.map_or("", Oid::as_str);
    let not = |state: State, why: String| One::not(name, named, state, why, now_ms);
    if !from.is_file() || from.extension().is_none_or(|x| x != "json") {
        return not(State::UnknownProject, format!("no settings of the landing system at {}", from.display()));
    }
    match kept_log(from) {
        Ok((log, Some(kept))) => at_project(&log, &from.with_extension(""), &kept.project, commit, now_ms),
        Ok((_, None)) => not(State::UnknownProject, format!("no settings in {}", from.display())),
        Err(why) => not(State::LogUnreadable, why.0),
    }
}

/// Like [`at`] when the engine's project is already known, including engines without a settings file.
pub fn at_project(log: &Path, store: &Path, project: &Project, commit: Option<&Oid>, now_ms: u64) -> One {
    let files_at = |at: &Oid| {
        let names = crate::watch::git(&store.join(".git"), &["ls-tree", "-r", "-z", "--name-only", at.as_str()], b"")?;
        Some(String::from_utf8(names).ok()?.split_terminator('\0').map(str::to_owned).collect())
    };
    crate::answered::one(log, project, commit, &files_at, now_ms)
}

/// Like [`whole_green`] with the engine's effective checks and whole-suite paths.
pub fn whole_green_project(log: &Path, project: &Project) -> Result<Option<Oid>, Fault> {
    crate::answered::newest_green(log, Some(project))
}

/// Reads compact lifecycle entries (`Asked`, `Landed`, `Refused`, `TakenOut`, rewritten `Through`) from `log`
/// through the shared [`heads_cache`], avoiding a second full scan of multi-hundred-MB landing logs.
pub fn with_lifecycle<T>(log: &Path, strict: bool, f: impl FnOnce(&[Entry]) -> T) -> Result<T, Fault> {
    if log.extension().is_some_and(|x| x == "zst") {
        let mut lc = log::Lifecycle::default();
        return Ok(f(lc.read(log, strict)?));
    }
    heads_cache().read(
        log,
        |file, read_to, state| scan_delta(log, file, read_to, state),
        |state| {
            if strict {
                if let Some(said) = log::say(&state.passed) {
                    return Err(Fault(format!("{}: {said}", log.display())));
                }
            }
            Ok(f(&state.lifecycle))
        },
    )?
}

/// The reds of a log, and the rows they are told from.
pub struct Told {
    pub open: Vec<OpenRed>,
    /// The changes somebody named to go out that are on main still.
    pub going: Vec<ChangeId>,
    /// What [`with_lifecycle`] gives, with the failed answers among it, in the log's order.
    pub rows: Vec<Entry>,
    /// The number of the next entry: the same one as before says that nothing new is there.
    pub next_seq: u64,
    /// What to say of the rows of a newer engine that were passed over.
    pub strange: Option<String>,
}

/// Whoever tells the reds of a log takes them from the one reading the process keeps ([`heads_cache`]). None where
/// nothing affecting `open`, `rows`, or `strange` has been appended since `seen`.
pub fn told(log: &Path, seen: Option<u64>) -> Result<Option<Told>, Fault> {
    heads_cache().read(
        log,
        |file, read_to, state| scan_delta(log, file, read_to, state),
        |state| {
            (seen != Some(state.told_seq)).then(|| {
                let mut rows: Vec<Entry> = state.lifecycle.iter().chain(&state.failed).cloned().collect();
                rows.sort_by_key(|e| e.seq);
                Told { open: state.reds.open(), going: state.bad.named().keys().cloned().collect(), rows, next_seq: state.told_seq, strange: log::say(&state.passed) }
            })
        },
    )
}

/// The reds of a log as a watch shows them.
#[derive(Debug, Default)]
pub struct Shown {
    pub open: Vec<OpenRed>,
    /// Every red that is over: from when to when.
    pub mended: Vec<(u64, u64)>,
    /// [`Reds::over`].
    pub over: Vec<Arc<OverRed>>,
    /// [`Reds::judged`]: the commits a test gave its answer on.
    pub judged: BTreeSet<Oid>,
    /// [`Reds::shaky`].
    pub shaky: Vec<(TestId, Oid, u64)>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct RoundLag {
    /// Commit of the last ended whole round (`None` when no whole round has ended yet).
    pub since: Option<Oid>,
    /// Non-undo landings on main after `since` (all non-undo landings when `since` is `None` or predates the log).
    pub landings: usize,
    /// Timestamp (`at_ms`) of the first non-undo landing after `since`, when `landings > 0`.
    pub first_untested_ms: Option<u64>,
    /// True when the project runs its own tests (`behind::OWN` / `behind::OWN_BEFORE`), so the engine runs no rounds.
    pub own_tests: bool,
}

/// Full watch state of one landing log, as land-watch holds it between looks.
#[derive(Debug)]
pub struct WatchShown {
    pub beats: crate::engine::Still,
    pub reds: Shown,
    pub red_lint: Option<crate::lints::RedOwned>,
    lint_snapshot_seq: u64,
    pub landed: Vec<Arc<crate::lands::Land>>,
    pub waits: Vec<(String, u64)>,
    pub past: Vec<PastPush>,
    pub from: Option<u64>,
    pub to: u64,
    pub quiet: Vec<(u64, u64)>,
    pub head_commit: Option<Oid>,
    pub head_stand: Option<crate::answered::Stand>,
    pub round: Option<(u64, behind::Tally, Ended)>,
    pub round_due_streak: u64,
    pub round_parts_incomplete: Option<(u64, u64, String)>,
    pub round_lag: RoundLag,
    pub behind_wait: Option<String>,
    pub strange: Option<String>,
    pub left: Vec<(u64, Change, Refusal)>,
    pub speed: crate::speed::SpeedSamples,
    generation: u64,
    next_seq: u64,
    reads: log::IncrementalCache<WatchHeads>,
    /// The log this watch holds in [`watch_cache`], kept out of its eviction while the watch lives.
    held: Option<PathBuf>,
}

impl Default for WatchShown {
    fn default() -> Self {
        Self {
            beats: Default::default(),
            reds: Default::default(),
            red_lint: None,
            lint_snapshot_seq: 0,
            landed: Vec::new(),
            waits: Vec::new(),
            past: Vec::new(),
            from: None,
            to: 0,
            quiet: Vec::new(),
            head_commit: None,
            head_stand: None,
            round: None,
            round_due_streak: 0,
            round_parts_incomplete: None,
            round_lag: Default::default(),
            behind_wait: None,
            strange: None,
            left: Vec::new(),
            speed: Default::default(),
            generation: 0,
            next_seq: 0,
            reads: watch_cache().clone(),
            held: None,
        }
    }
}

impl Drop for WatchShown {
    fn drop(&mut self) {
        if let Some(log) = self.held.take() {
            watch_cache().release(&log);
        }
    }
}

/// Brings `shown` up to date from the reading `shown` holds of its own, reading only delta bytes
/// (0 bytes when another pass already scanned the log) and skipping snapshot clones when neither
/// generation nor `next_seq` moved. When `owes_due` is true or the log was newly loaded/replaced,
/// returns `(late, silent)` for `now_ms` and `red_lies_ms` inside the same cache read.
#[allow(clippy::type_complexity)]
pub fn show_watch(
    log: &Path,
    shown: &mut WatchShown,
    now_ms: u64,
    owes_due: bool,
    red_lies_ms: u64,
    left_after_ms: Option<u64>,
) -> Result<Option<(Vec<String>, Vec<watch::Silent>)>, Fault> {
    if shown.held.as_deref() != Some(log) {
        if let Some(old) = shown.held.take() {
            watch_cache().release(&old);
        }
        watch_cache().hold(log);
        shown.held = Some(log.to_path_buf());
    }
    let reads = shown.reads.clone();
    reads.read(
        log,
        |file, read_to, state| scan_watch(log, file, read_to, state),
        |state| {
            let anew = shown.generation != state.generation;
            if anew || shown.next_seq != state.next_seq {
                let shaky = state.reds.shaky().map(|(t, c, at)| (t.clone(), c.clone(), at)).collect();
                shown.beats = state.still.clone();
                shown.reds = Shown {
                    open: state.reds.open(),
                    mended: state.reds.mended.clone(),
                    over: state.reds.over.clone(),
                    judged: state.reds.judged.clone(),
                    shaky,
                };
                // Keep the shared attribution history across beats and unrelated answers.
                if anew || shown.lint_snapshot_seq != state.lints.snapshot_seq {
                    shown.red_lint = state.lints.red_owned();
                    shown.lint_snapshot_seq = state.lints.snapshot_seq;
                }
                shown.landed = state.lands.landed.clone();
                shown.waits = state.lands.waits().map(|(b, _, at)| (b.to_owned(), at)).collect();
                shown.past = state.past_pushes.clone();
                shown.from = state.first_at_ms;
                shown.to = state.last_at_ms.unwrap_or(0);
                shown.quiet = state.quiet.clone();
                shown.head_commit = state.now.commit().cloned();
                shown.head_stand = state.now.stand();
                shown.round = state.behind_round.clone();
                shown.round_due_streak = state.behind_due_streak;
                shown.round_parts_incomplete = state.behind_parts_incomplete.as_ref().map(|h| (h.at_ms, h.rounds, h.words.clone()));
                shown.round_lag = state.round_lag();
                shown.behind_wait = state.behind_wait.clone();
                shown.strange = log::say(&state.passed);
                shown.speed = state.speed.snapshot();
                shown.generation = state.generation;
                shown.next_seq = state.next_seq;
            }
            if let Some(after_ms) = left_after_ms {
                shown.left = state.left.left(now_ms, after_ms);
            }
            (anew || owes_due).then(|| (late_from(&state.bad, &state.reds, now_ms), state.silent.lines(state.reds.clocks(), now_ms, red_lies_ms)))
        },
    )
}

/// The tests currently open-red on main in `log`, read from the same [`watch_cache`] that
/// [`show_watch`] and `fleet q main` read. Returns an empty list when the log file does not exist.
pub fn open_reds_of(log: &Path) -> Result<Vec<OpenRed>, Fault> {
    if matches!(log.try_exists(), Ok(false)) {
        return Ok(Vec::new());
    }
    watch_cache().read(
        log,
        |file, read_to, state| scan_watch(log, file, read_to, state),
        |state| state.reds.open(),
    )
}

/// What each test last answered green on main, and when. A test with no green here is left out: no answer of its own is
/// not a green, and a row that asks for one keeps its ask.
pub fn greens_of(log: &Path) -> Result<HashMap<TestId, Mark>, Fault> {
    watch_cache().read(
        log,
        |file, read_to, state| scan_watch(log, file, read_to, state),
        |state| {
            state
                .reds
                .clocks
                .all()
                .filter_map(|(test, clock)| clock.green_head().map(|g| (test.clone(), g.clone())))
                .collect()
        },
    )
}

/// The rows the unread count reads: who has a change in hand, who read what, what landed and what a reader found clean.
#[derive(Default)]
struct CachedUnread {
    rows: Vec<Entry>,
    lines: u64,
    /// Lines that were decoded. A log is mostly lists and answers of tests, and those are passed over unread.
    decoded: u64,
    passed: log::Strange,
    /// The log offset a scan checkpoint beside it was last written or loaded through; 0 while none stands.
    ckpt_to: u64,
}

const UNREAD_CKPT_MIN: u64 = 4 << 20;

/// The kinds no reader of [`unread_entries`] looks at. A kind that is not here is decoded, so a new one still fails closed.
const UNREAD_PASSES: [&str; 14] = [
    "answered", "asked", "found", "hunted", "judged", "line", "listed", "live_may_follow", "passed_batch", "refused", "shaky",
    "stays", "taken_out", "through",
];

fn unread_cache() -> &'static IncrementalCache<CachedUnread> {
    static CACHE: OnceLock<IncrementalCache<CachedUnread>> = OnceLock::new();
    CACHE.get_or_init(|| {
        IncrementalCache::new(HEADS_CACHE_CAP)
    })
}

/// A line's number and the name of its event's kind, from its first bytes, without decoding it.
fn head_of(line: &[u8]) -> Option<(u64, &str)> {
    let rest = line.strip_prefix(b"{\"seq\":")?;
    let seq = std::str::from_utf8(rest.split(|b| !b.is_ascii_digit()).next()?).ok()?.parse().ok()?;
    let head = &line[..line.len().min(96)];
    let needle = b"\"event\":{\"";
    let from = head.windows(needle.len()).position(|w| w == needle)? + needle.len();
    let kind = head[from..].split(|b| *b == b'"').next()?;
    Some((seq, std::str::from_utf8(kind).ok()?))
}

/// A landing without the names of the tests chosen for it: they are most of the row and in its short form cannot be read
/// without the log's lists.
fn landed_of(line: &[u8]) -> Result<(u64, Option<Entry>), String> {
    #[derive(serde::Deserialize)]
    struct Line {
        seq: u64,
        at_ms: u64,
        event: Kind,
    }
    #[derive(serde::Deserialize)]
    struct Kind {
        landed: Bare,
    }
    #[derive(serde::Deserialize)]
    struct Bare {
        change: ChangeId,
        author: String,
        place: crate::kinds::Place,
        touched: crate::kinds::Touched,
        asked_at_ms: u64,
        #[serde(default)]
        undoes: Option<ChangeId>,
        #[serde(default)]
        unread: bool,
        #[serde(default)]
        looked_at: Option<crate::kinds::Place>,
    }
    let Line { seq, at_ms, event: Kind { landed: l } } = serde_json::from_slice(line).map_err(|e| e.to_string())?;
    let landed = crate::kinds::Landed {
        change: l.change,
        author: l.author,
        place: l.place,
        touched: l.touched,
        chosen: Vec::new(),
        asked_at_ms: l.asked_at_ms,
        waited: Vec::new(),
        undoes: l.undoes,
        unread: l.unread,
        none_owed: None,
        reader_ms: 0,
        lines: None,
        looked_at: l.looked_at,
    };
    Ok((seq, Some(Entry::new(seq, at_ms, Event::Landed(landed)))))
}

/// The rows `fleet land where` (`heads::landings`) reads: what was handed in (`Asked`), landed
/// (`Landed`, stripped of `chosen`/`waited`), and taken out (`TakenOut`). Kept behind an `Arc` so
/// concurrent readers borrow without cloning the whole history or holding the cache lock across git calls.
#[derive(Default)]
struct CachedLandings {
    rows: Arc<Vec<Entry>>,
    /// The log offset a landings checkpoint beside it was last written or loaded through; 0 while none stands.
    ckpt_to: u64,
}

const LANDINGS_CKPT_MIN: u64 = 4 << 20;

fn landings_cache() -> &'static IncrementalCache<CachedLandings> {
    static CACHE: OnceLock<IncrementalCache<CachedLandings>> = OnceLock::new();
    CACHE.get_or_init(|| IncrementalCache::new(HEADS_CACHE_CAP))
}

#[derive(serde::Serialize, serde::Deserialize)]
struct LandingsCkptHead {
    v: u32,
    head: Vec<u8>,
    tail: Vec<u8>,
}

fn load_landings_ckpt(path: &Path, file: &mut File) -> Option<(u64, Vec<Entry>)> {
    let (offset, payload) = log::scan_ckpt_at(&log::landings_checkpoint(path), path, file, &log::fold_stamp("heads::landings"))?;
    let (eol, rest) = payload.iter().position(|b| *b == b'\n').map(|i| (i, &payload[i + 1..]))?;
    let head: LandingsCkptHead = serde_json::from_slice(&payload[..eol]).ok()?;
    if head.v != 2 {
        return None;
    }
    let (probes_head, probes_tail) = log::read_probes(file, offset).ok()?;
    if head.head != probes_head || head.tail != probes_tail {
        return None;
    }
    let mut rows = Vec::new();
    let mut last = 0;
    for line in rest.split(|b| *b == b'\n') {
        if line.is_empty() {
            continue;
        }
        let stamped: log::Stamped = serde_json::from_slice(line).ok()?;
        if stamped.seq <= last {
            return None;
        }
        last = stamped.seq;
        rows.push(Entry::new(stamped.seq, stamped.at_ms, stamped.event));
    }
    Some((offset, rows))
}

fn save_landings_ckpt(path: &Path, file: &mut File, read_to: u64, state: &mut CachedLandings) {
    if read_to < LANDINGS_CKPT_MIN || read_to.saturating_sub(state.ckpt_to) < LANDINGS_CKPT_MIN {
        return;
    }
    state.ckpt_to = read_to;
    let written = (|| -> Result<(), String> {
        let (probes_head, probes_tail) = log::read_probes(file, read_to).map_err(|e| e.to_string())?;
        let head = LandingsCkptHead { v: 2, head: probes_head, tail: probes_tail };
        let payload = log::scan_ckpt_payload(&head, &state.rows)?;
        log::save_scan_ckpt_at(&log::landings_checkpoint(path), path, file, read_to, &log::fold_stamp("heads::landings"), &payload)
    })();
    if let Err(why) = written {
        eprintln!("{}: its landings checkpoint is not written: {why}", path.display());
    }
}

fn decode_landings_line(line: &[u8], none: &log::Catalog, passed: &mut Strange) -> Result<Option<Entry>, String> {
    let decoded = match head_of(line) {
        Some((_, "landed")) => landed_of(line),
        Some((_, "asked" | "taken_out" | "refused")) => log::whole(line, none, &mut |kind| log::pass(passed, kind)),
        _ => return Ok(None),
    };
    Ok(decoded?.1)
}

fn scan_landings(path: &Path, file: &mut File, read_to: &mut u64, state: &mut CachedLandings) -> Result<(), Fault> {
    let fault = |e: String| Fault(format!("{}: {e}", path.display()));
    if *read_to == 0 && state.rows.is_empty() {
        if let Some((offset, rows)) = load_landings_ckpt(path, &mut *file) {
            *read_to = offset;
            state.rows = Arc::new(rows);
            state.ckpt_to = offset;
        }
    }
    file.seek(SeekFrom::Start(*read_to)).map_err(|e| fault(e.to_string()))?;
    let mut from = BufReader::with_capacity(log::SCAN_BUF_BYTES, &mut *file);
    let (mut line, mut passed, none) = (Vec::new(), Strange::new(), log::Catalog::default());
    let mut added = Vec::new();
    loop {
        line.clear();
        let read = from.read_until(b'\n', &mut line).map_err(|e| fault(e.to_string()))?;
        if line.last() != Some(&b'\n') {
            break;
        }
        if line.contains(&0) && log::in_one_write(&mut from) {
            break;
        }
        if let Some(entry) = decode_landings_line(&line, &none, &mut passed).map_err(fault)? {
            added.push(entry);
        }
        *read_to += read as u64;
    }
    if !added.is_empty() {
        Arc::make_mut(&mut state.rows).extend(added);
    }
    save_landings_ckpt(path, file, *read_to, state);
    Ok(())
}

/// What was handed in, landed and went out, oldest first, for one who asks where a change stands.
pub fn landings_shared(path: &Path) -> Result<Arc<Vec<Entry>>, Fault> {
    landings_cache().read(
        path,
        |file, read_to, state| scan_landings(path, file, read_to, state),
        |state| Arc::clone(&state.rows),
    )
}

/// Owned copy of [`landings_shared`] for callers that need a `Vec<Entry>`.
pub fn landings(path: &Path) -> Result<Vec<Entry>, Fault> {
    Ok((*landings_shared(path)?).clone())
}

/// The red tests of a log, and whether a test has answered on one of these commits: from the fold that is kept on disk.
pub fn behind(log: &Path, commits: &[Oid]) -> Result<(Vec<OpenRed>, bool), Fault> {
    watch_cache().read(
        log,
        |file, read_to, state| scan_watch(log, file, read_to, state),
        |state| (state.reds.open(), commits.iter().any(|c| state.reds.judged(c))),
    )
}

fn wanted_unread(event: &Event) -> bool {
    match event {
        Event::Reading { .. } | Event::ReadingOver { .. } | Event::ReadAfter { .. } | Event::Read { .. } | Event::Reread { .. } | Event::Landed(_) => true,
        Event::Beat { did, .. } => crate::words::no(did).is_some() || crate::words::retract(did).is_some(),
        _ => false,
    }
}

/// The first line of an unread scan checkpoint's payload: the byte probes that prove the log's head, and the counts the scan had reached. The wanted rows
/// follow it, one entry a line, as the log writes them. `passed` is always empty in a checkpoint that was
/// written: the kinds a scan cannot name are this version's verdict, and a checkpoint must not carry that
/// verdict past an upgrade that may know them. The selection itself, `wanted_unread`/`UNREAD_PASSES`, is held to
/// the same by the checkpoint's stamp ([`log::fold_stamp`]).
#[derive(serde::Serialize, serde::Deserialize)]
struct UnreadCkptHead {
    v: u32,
    head: Vec<u8>,
    tail: Vec<u8>,
    lines: u64,
    decoded: u64,
    passed: log::Strange,
}

struct UnreadCkpt {
    offset: u64,
    lines: u64,
    decoded: u64,
    rows: Vec<Entry>,
}

/// The rows a checkpoint beside `log` holds for it, when it still proves the log's head — the checkpoint's own
/// cursor check plus the same first and last bytes before its offset the in-memory cursor proves. A checkpoint
/// carrying kinds the scan could not name is refused too: `passed` is this version's verdict on the log, and a
/// newer binary may know those kinds, so only a whole scan can say. Anything else is no checkpoint, and the
/// scan reads the log whole: a cache miss, never a wrong count.
fn load_unread_ckpt(path: &Path, file: &mut File) -> Option<UnreadCkpt> {
    let (offset, payload) = log::scan_ckpt(path, file, &log::fold_stamp("heads::unread"))?;
    let (eol, rest) = payload.iter().position(|b| *b == b'\n').map(|i| (i, &payload[i + 1..]))?;
    let head: UnreadCkptHead = serde_json::from_slice(&payload[..eol]).ok()?;
    if head.v != 1 || !head.passed.is_empty() {
        return None;
    }
    let (probes_head, probes_tail) = log::read_probes(file, offset).ok()?;
    if head.head != probes_head || head.tail != probes_tail {
        return None;
    }
    let mut rows = Vec::new();
    let mut last = 0;
    for line in rest.split(|b| *b == b'\n') {
        if line.is_empty() {
            continue;
        }
        let stamped: log::Stamped = serde_json::from_slice(line).ok()?;
        if stamped.seq <= last || stamped.seq > head.lines {
            return None;
        }
        last = stamped.seq;
        rows.push(Entry::new(stamped.seq, stamped.at_ms, stamped.event));
    }
    Some(UnreadCkpt { offset, lines: head.lines, decoded: head.decoded, rows })
}

/// Writes the checkpoint beside `log` once the scan has gone `UNREAD_CKPT_MIN` past the last one written or
/// loaded, and moves `state.ckpt_to` whether the write stood or not, so a failing disk is asked once per
/// `UNREAD_CKPT_MIN` of growth, not once a call. A scan that met a kind it cannot name writes none: `passed`
/// is this version's verdict, and a checkpoint must not pin it past an upgrade — the read errs on it now, and
/// a whole scan after the upgrade says what the new version knows. A checkpoint that cannot be written costs
/// the next boot a whole read, never a wrong count.
fn save_unread_ckpt(path: &Path, file: &mut File, read_to: u64, state: &mut CachedUnread) {
    if !state.passed.is_empty() || read_to < UNREAD_CKPT_MIN || read_to.saturating_sub(state.ckpt_to) < UNREAD_CKPT_MIN {
        return;
    }
    state.ckpt_to = read_to;
    let written = (|| -> Result<(), String> {
        let (probes_head, probes_tail) = log::read_probes(file, read_to).map_err(|e| e.to_string())?;
        let head = UnreadCkptHead { v: 1, head: probes_head, tail: probes_tail, lines: state.lines, decoded: state.decoded, passed: state.passed.clone() };
        let payload = log::scan_ckpt_payload(&head, &state.rows)?;
        log::save_scan_ckpt(path, file, read_to, &log::fold_stamp("heads::unread"), &payload)
    })();
    if let Err(why) = written {
        eprintln!("{}: its scan checkpoint is not written: {why}", path.display());
    }
}

fn scan_unread(path: &Path, file: &mut File, read_to: &mut u64, state: &mut CachedUnread) -> Result<(), Fault> {
    let fault = |e: String| Fault(format!("{}: {e}", path.display()));
    if *read_to == 0 && state.lines == 0 {
        if let Some(ck) = load_unread_ckpt(path, &mut *file) {
            *read_to = ck.offset;
            state.rows = ck.rows;
            state.lines = ck.lines;
            state.decoded = ck.decoded;
            state.ckpt_to = ck.offset;
        }
    }
    file.seek(SeekFrom::Start(*read_to)).map_err(|e| fault(e.to_string()))?;
    let mut from = BufReader::with_capacity(log::SCAN_BUF_BYTES, &mut *file);
    let (mut line, none) = (Vec::new(), log::Catalog::default());
    loop {
        line.clear();
        let read = from.read_until(b'\n', &mut line).map_err(|e| fault(e.to_string()))?;
        if line.last() != Some(&b'\n') {
            break;
        }
        let n = state.lines + 1;
        let head = head_of(&line).filter(|_| !line.contains(&0));
        let (seq, entry) = match head {
            Some((seq, kind)) if UNREAD_PASSES.contains(&kind) => (seq, None),
            _ => {
                state.decoded += 1;
                let decoded = match head {
                    Some((_, "landed")) => landed_of(&line),
                    _ => log::whole(&line, &none, &mut |kind| log::pass(&mut state.passed, kind)),
                };
                match decoded {
                    Err(_) if line.contains(&0) && log::in_one_write(&mut from) => break,
                    decoded => decoded.map_err(|e| fault(format!("line {n}: {e}")))?,
                }
            }
        };
        if seq != n {
            return Err(fault(format!("line {n} holds entry {seq}")));
        }
        state.rows.extend(entry.filter(|e| wanted_unread(&e.event)));
        state.lines = n;
        *read_to += read as u64;
    }
    save_unread_ckpt(path, file, *read_to, state);
    Ok(())
}

/// The unread count's entries of `log` (`Reading`, `ReadingOver`, `ReadAfter`, `Read`, `Reread`, `Landed`, a clean word in a beat), failing closed on unknown event kinds.
pub fn unread_entries(log: &Path) -> Result<Vec<Entry>, Fault> {
    if log.extension().is_some_and(|x| x == "zst") {
        return Ok(log::read(log)?.into_iter().filter(|e| wanted_unread(&e.event)).collect());
    }
    unread_cache().read(
        log,
        |file, read_to, state| scan_unread(log, file, read_to, state),
        |state| match log::say(&state.passed) {
            Some(said) => Err(Fault(format!("{}: {said}", log.display()))),
            None => Ok(state.rows.clone()),
        },
    )?
}

/// The newest no that a reader said of this very commit. An `Asked` alone does not say it, and the way in lifts it for a newer commit.
pub fn no_of(log: &Path, tip: &Oid) -> Result<Option<crate::words::No>, Fault> {
    Ok(unread_entries(log)?.iter().rev().find_map(|e| if let Event::Beat { did, .. } = &e.event { crate::words::no(did).filter(|no| no.tip == *tip) } else { None }))
}

/// Reads the landing pace snapshot for `log` at `now_ms` through the shared [`heads_cache`].
pub(crate) fn pace(log: &Path, now_ms: u64) -> Result<crate::pace::Pace, Fault> {
    let fault = |Fault(e)| Fault(format!("no source: {e}"));
    heads_cache()
        .read(
            log,
            |file, read_to, state| scan_delta(log, file, read_to, state),
            |state| state.pace.snapshot(log, now_ms),
        )
        .map_err(fault)?
}
/// A test that is red now.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OpenRed {
    pub test: TestId,
    pub first_red: Oid,
    /// When it began: the last answer of the head it is red on, or the run that first turned it red, whichever came first.
    pub since_ms: u64,
    pub last_green: Option<Oid>,
    /// What landed after the last green, up to the first red.
    pub suspects: Vec<ChangeId>,
    /// The run that showed it red there: its log is under this name.
    pub job: String,
    /// How the last hunt behind this very red ended, and when that was written. None: it is still hunted.
    pub ended: Option<(Ending, u64)>,
    /// The change that hunt found behind it, still on main.
    pub guilty: Option<ChangeId>,
    /// What kept that hunt from taking a change out.
    pub kept_by: Option<String>,
    /// Failed answers with no pass since ([crate::clocks::Clock::red_fails]): the second is a red confirmed.
    pub fails: u32,
}

/// A red of main that is over. A tree has it that holds `red` and lacks `green`.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct OverRed {
    pub test: TestId,
    /// The oldest commit it was seen red on, and the one it was green on again.
    pub red: Oid,
    pub green: Oid,
    pub since_ms: u64,
    pub until_ms: u64,
    /// What landed after the green before it, up to `green`: who made it and who cured it are among them.
    pub lanes: Vec<String>,
}

/// So long a red that is over is kept whole: a lane cut from it fails on it for days.
const OVER_KEPT_MS: u64 = 3 * 86_400_000;

#[cfg(test)]
pub(crate) fn open_reds(rows: &[Entry]) -> Vec<OpenRed> {
    let mut reds = Reds::default();
    reds.read(rows);
    reds.open()
}

/// The reds of a log, for whoever follows it: each look gives it only the new rows.
#[derive(Debug, Default, serde::Serialize, serde::Deserialize)]
pub struct Reds {
    clocks: Clocks,
    /// Every red seen, by its test and first red commit: when its hunt ended last, and how.
    #[serde(serialize_with = "crate::log::ser_pairs", deserialize_with = "crate::log::de_pairs")]
    ends: BTreeMap<(TestId, Oid), (Ending, u64)>,
    /// The change the last hunt found guilty of a red.
    #[serde(serialize_with = "crate::log::ser_pairs", deserialize_with = "crate::log::de_pairs")]
    guilty: BTreeMap<(TestId, Oid), ChangeId>,
    /// What kept it on main.
    #[serde(serialize_with = "crate::log::ser_pairs", deserialize_with = "crate::log::de_pairs")]
    kept_by: BTreeMap<(TestId, Oid), String>,
    #[serde(serialize_with = "crate::log::ser_pairs", deserialize_with = "crate::log::de_pairs")]
    jobs: BTreeMap<(TestId, Oid), String>,
    landed: Vec<(u64, Oid, ChangeId)>,
    /// The commits a test gave an answer on.
    judged: BTreeSet<Oid>,
    /// When a test that is red now went red.
    #[serde(serialize_with = "crate::log::ser_pairs", deserialize_with = "crate::log::de_pairs")]
    red: BTreeMap<TestId, u64>,
    /// Most recent first-red onset per test (retained across an immediately preceding revert `Landed` so `TakenOut` still reads it).
    #[serde(serialize_with = "crate::log::ser_pairs", deserialize_with = "crate::log::de_pairs")]
    last_first_red: BTreeMap<TestId, u64>,
    /// Every red that is over: from when to when.
    mended: Vec<(u64, u64)>,
    /// Those of the last days, with their test and commits.
    over: Vec<Arc<OverRed>>,
    /// Of each open red: the head of the green before it, and the head and commit it was first seen red on.
    #[serde(serialize_with = "crate::log::ser_pairs", deserialize_with = "crate::log::de_pairs")]
    began: BTreeMap<TestId, (u64, u64, Oid)>,
    /// Each time a red ended with no cause found: the test passed when it was asked, on a commit it also failed on.
    causeless: Vec<(TestId, u64)>,
    /// The commits a test failed on since a hunt of it last ended green.
    #[serde(serialize_with = "crate::log::ser_pairs", deserialize_with = "crate::log::de_pairs")]
    failed: BTreeMap<TestId, BTreeSet<Oid>>,
    /// Each time it passed on a commit newer than every one it failed on: when, that commit, and the lanes that landed between.
    green_again: Vec<(TestId, u64, Oid, Vec<String>)>,
}

impl Reds {
    pub fn read(&mut self, rows: &[Entry]) {
        self.read_deferred(rows);
        self.flush();
    }

    pub(crate) fn flush(&mut self) {
        self.clocks.flush();
    }

    pub(crate) fn read_deferred(&mut self, rows: &[Entry]) {
        for e in rows {
            self.clocks.read_deferred(std::slice::from_ref(e));
            match &e.event {
                Event::Hunted { test, first_red, end, guilty, why } => {
                    let of = (test.clone(), first_red.clone());
                    let took_out = self.ends.get(&of).is_some_and(|(prev, _)| *prev == Ending::TookOut)
                        || self.failed.get(test).is_some_and(|cs| cs.iter().any(|c| self.ends.get(&(test.clone(), c.clone())).is_some_and(|(prev, _)| *prev == Ending::TookOut)));
                    // Green once and still open is not over; a red already taken out is not without a cause.
                    if *end == Ending::Cured && guilty.is_none() && why.as_deref().is_some_and(|w| w.starts_with(GREEN_ON)) && self.clocks.of(test).is_none_or(|c| c.first_red().is_none()) {
                        if took_out {
                            self.failed.remove(test);
                        } else {
                            self.passed_alone(test, why.as_deref().and_then(|w| w.strip_prefix(GREEN_ON)), e.at_ms);
                        }
                    }
                    if !(took_out && *end == Ending::Cured) {
                        self.ends.insert(of.clone(), (*end, e.at_ms));
                        match why {
                            Some(why) => drop(self.kept_by.insert(of.clone(), why.clone())),
                            None => drop(self.kept_by.remove(&of)),
                        }
                        match guilty {
                            Some(change) => drop(self.guilty.insert(of, change.clone())),
                            None => drop(self.guilty.remove(&of)),
                        }
                    }
                    self.turned(std::slice::from_ref(test), e.at_ms);
                }
                Event::Shaky { test, commit } => drop(self.ends.entry((test.clone(), commit.clone())).or_insert((Ending::Unsteady, e.at_ms))),
                Event::Answered(_) | Event::PassedBatch(_) => e.event.for_each_proof(|Proof { check, answer, place, job, ended_ms, .. }| {
                    let Check::Test(test) = check else { return };
                    if answer == Answer::Failed {
                        self.jobs.entry((test.clone(), place.commit.clone())).or_insert(job);
                        self.failed.entry(test.clone()).or_default().insert(place.commit.clone());
                    }
                    if matches!(answer, Answer::Passed | Answer::Failed) {
                        self.judged.insert(place.commit);
                    }
                    // A red is over from the run that passed, however late its row came.
                    let at_ms = if answer == Answer::Passed { ended_ms.min(e.at_ms) } else { e.at_ms };
                    self.turned(&[test], at_ms);
                }),
                Event::Beat { did, .. } => {
                    let Some((test, _)) = crate::words::new_words(did) else { continue };
                    // The red of the old words is over at its last red with them; what is open now is another one.
                    let until = self.clocks.of(&test).and_then(|c| c.old_words()).map(|m| m.at_ms);
                    if let Some((since, until)) = self.red.get(&test).copied().zip(until) {
                        self.mended.push((since, until));
                        self.red.remove(&test);
                        self.ended(&test, since, until);
                        self.turned(&[test], e.at_ms);
                    }
                }
                // An answer that came before its commit counts from here on, and a pass moves on to a head by itself.
                Event::Landed(_) | Event::Listed { .. } => {
                    if let Event::Landed(l) = &e.event {
                        self.landed.push((e.seq, l.place.commit.clone(), l.change.clone()));
                    }
                    let red_now = self.clocks.red_tests();
                    let mut changed: Vec<TestId> = red_now.iter().filter(|t| !self.red.contains_key(*t)).cloned().collect();
                    changed.extend(self.red.keys().filter(|t| !red_now.contains(*t)).cloned());
                    self.turned(&changed, e.at_ms);
                }
                _ => {}
            }
        }
    }

    /// A red that a hunt ended because the test passed: it went both ways on one commit, or it is green since a newer one.
    fn passed_alone(&mut self, test: &TestId, on: Option<&str>, at_ms: u64) {
        let failed = self.failed.remove(test).unwrap_or_default();
        let at = |commit: &str| self.landed.iter().position(|(_, c, _)| c.as_str() == commit);
        let green = on.and_then(|words| words.split(|c: char| !c.is_ascii_hexdigit()).next()).and_then(at);
        let red = failed.iter().filter_map(|c| at(c.as_str())).max();
        match (red, green) {
            (Some(red), Some(green)) if green > red => {
                let mut lanes: Vec<String> = Vec::new();
                for (_, _, change) in &self.landed[red + 1..=green] {
                    let lane = crate::desk::branch_of(change).to_owned();
                    if !lanes.contains(&lane) {
                        lanes.push(lane);
                    }
                }
                self.green_again.push((test.clone(), at_ms, self.landed[green].1.clone(), lanes));
            }
            _ if on.is_some_and(|words| words.contains(ONE_RED)) => {}
            _ => self.causeless.push((test.clone(), at_ms)),
        }
    }

    /// Keeps when each test went red, and what a red that is over lasted.
    fn turned(&mut self, tests: &[TestId], at_ms: u64) {
        for test in tests {
            let clock = self.clocks.of(test);
            if let Some((c, red)) = clock.and_then(|c| Some((c, c.first_red()?))) {
                self.began.insert(test.clone(), (c.from().map_or(0, |g| g.head), red.head, red.commit.clone()));
            }
            match (clock.and_then(|c| c.first_red()), self.red.contains_key(test)) {
                (Some(red), false) => {
                    self.red.insert(test.clone(), red.at_ms);
                    self.last_first_red.insert(test.clone(), red.at_ms);
                }
                (None, true) => {
                    let Some(since) = self.red.remove(test) else { continue };
                    self.mended.push((since, at_ms));
                    self.ended(test, since, at_ms);
                }
                _ => {}
            }
        }
    }

    /// Keeps a red that is over with its commits. One that ended without a green of its own ends at the newest landing.
    fn ended(&mut self, test: &TestId, since_ms: u64, until_ms: u64) {
        let Some((from, head, red)) = self.began.remove(test) else { return };
        let passed = self.clocks.of(test).and_then(|c| c.green_head()).filter(|g| g.head > head).map(|g| (g.head, g.commit.clone()));
        let Some((to, green)) = passed.or_else(|| self.landed.last().map(|(seq, c, _)| (*seq, c.clone()))) else { return };
        let mut lanes: Vec<String> = self.landed.iter().rev().take_while(|(seq, ..)| *seq > from).filter(|(seq, ..)| *seq <= to)
            .map(|(.., change)| crate::desk::branch_of(change).to_owned()).collect();
        lanes.sort_unstable();
        lanes.dedup();
        self.over.retain(|o| o.until_ms + OVER_KEPT_MS > until_ms);
        self.over.push(Arc::new(OverRed { test: test.clone(), red, green, since_ms, until_ms, lanes }));
    }

    pub(crate) fn first_red_ms(&self, test: &TestId) -> Option<u64> {
        self.red.get(test).copied().or_else(|| self.last_first_red.get(test).copied())
    }

    /// The tests that were red and green on one commit: that commit, and when that was found.
    pub fn shaky(&self) -> impl Iterator<Item = (&TestId, &Oid, u64)> {
        self.ends.iter().filter(|(_, (end, _))| *end == Ending::Unsteady).map(|((test, commit), (_, at))| (test, commit, *at))
    }

    /// Whether a test gave its answer on this commit.
    pub fn judged(&self, commit: &Oid) -> bool {
        self.judged.contains(commit)
    }

    /// The tests that went red within the day before `now_ms` and no cause was found, each with how often.
    pub fn causeless(&self, now_ms: u64) -> BTreeMap<&TestId, usize> {
        let mut times = BTreeMap::new();
        for (test, _) in self.causeless.iter().filter(|(_, at)| at.saturating_add(DAY_MS) > now_ms) {
            *times.entry(test).or_default() += 1;
        }
        times
    }

    /// The last `most` of the tests of [Self::causeless], the newest first.
    fn causeless_newest(&self, now_ms: u64, most: usize) -> Vec<&TestId> {
        let mut newest: Vec<&TestId> = Vec::new();
        for (test, _) in self.causeless.iter().rev().filter(|(_, at)| at.saturating_add(DAY_MS) > now_ms) {
            if newest.len() < most && !newest.contains(&test) {
                newest.push(test);
            }
        }
        newest
    }

    pub(crate) fn clocks(&self) -> &Clocks {
        &self.clocks
    }

    pub fn open(&self) -> Vec<OpenRed> {
        let mut red_ids: Vec<&TestId> = self.clocks.red_tests().iter().collect();
        red_ids.sort();
        red_ids
            .into_iter()
            .filter_map(|test| {
                let clock = self.clocks.of(test)?;
                let red = clock.first_red()?;
                let green = clock.last_green.as_ref();
                let from = clock.from().map_or(0, |g| g.head);
                let of = (test.clone(), red.commit.clone());
                // A hunt asks older heads too, and so finds that the red it began with is older: its end is this red's end. Green
                // since then, and the first red stands behind the head it hunted from: that is another red.
                let same = |c: &Oid| *c == red.commit || self.landed.iter().any(|(seq, commit, _)| commit == c && *seq >= red.head);
                let end = self.ends.iter().filter(|((t, c), _)| t == test && same(c)).max_by_key(|(_, (_, at_ms))| *at_ms);
                Some(OpenRed {
                    test: test.clone(),
                    first_red: red.commit.clone(),
                    // A hunt asks older heads too, and their answers come later: this red began when [Self::red] first saw
                    // it, not when the answer of the head it hunts from came back.
                    since_ms: self.red.get(test).copied().unwrap_or(red.at_ms).min(red.at_ms),
                    last_green: green.map(|g| g.commit.clone()),
                    suspects: self.landed.iter().filter(|(seq, ..)| *seq > from && *seq <= red.head).map(|(.., c)| c.clone()).collect(),
                    job: self.jobs.get(&of).cloned().unwrap_or_default(),
                    ended: end.map(|(_, ended)| *ended),
                    guilty: end.and_then(|(of, _)| self.guilty.get(of).cloned()),
                    kept_by: end.and_then(|(of, _)| self.kept_by.get(of).cloned()),
                    fails: clock.red_fails(),
                })
            })
            .collect()
    }
}

/// What a red's own job says is wrong: the folded `line` people read, and (for a panicked `left == right`) the words
/// that stand on one side only so naming suspects can rank them first without changing `line`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RedWords {
    pub line: String,
    pub diff: BTreeSet<String>,
}

/// What a red's own job says is wrong: its folded human `line` (numbers folded so two reds of one cause read as one)
/// and, for a panicked `left == right`, the words that stand on one side only. None: its words are not to be had there,
/// or they name no single cause. `green`: what [greens] has of that test.
pub fn red_says(words: &str, green: &Green, test: &TestId) -> Option<RedWords> {
    crate::said::common(crate::said::reasons(words, green, test)).map(|reason| RedWords { line: reason.line, diff: reason.diff })
}

/// What each of these tests' newest job printed in which the test passed and nothing failed: what is said there is said when
/// nothing is wrong. A job with a red of another test is none, for the same fault may stand in it. One look at the log and
/// one at each job, however many tests ask. A test without such a job is left out.
pub fn greens(rows: &[Entry], tests: &BTreeSet<TestId>, words: &dyn Fn(&Proof) -> Option<String>) -> HashMap<TestId, Arc<Green>> {
    if tests.is_empty() {
        return HashMap::new();
    }
    let red: HashSet<&str> = rows.iter().filter_map(|e| if let Event::Answered(p) = &e.event { (p.answer == Answer::Failed).then_some(p.job.as_str()) } else { None }).collect();
    let clean = |job: &str| !job.is_empty() && !red.contains(job);
    let mut newest: HashMap<&TestId, Proof> = HashMap::new();
    for e in rows.iter().rev() {
        if newest.len() == tests.len() {
            break;
        }
        match &e.event {
            Event::Answered(p) if p.answer == Answer::Passed && clean(&p.job) => {
                if let Check::Test(t) = &p.check {
                    if let Some(t) = tests.get(t) {
                        newest.entry(t).or_insert_with(|| p.clone());
                    }
                }
            }
            Event::PassedBatch(b) if clean(&b.job) => {
                for t in b.tests.iter().filter_map(|item| tests.get(&item.test)) {
                    if !newest.contains_key(t) {
                        newest.extend(b.proofs().find(|p| matches!(&p.check, Check::Test(own) if own == t)).map(|p| (t, p)));
                    }
                }
            }
            _ => {}
        }
    }
    let mut printed: HashMap<String, Option<Arc<Green>>> = HashMap::new();
    newest
        .into_iter()
        .filter_map(|(t, p)| Some((t.clone(), printed.entry(p.job.clone()).or_insert_with(|| words(&p).map(|w| Arc::new(Green::of(&w)))).clone()?)))
        .collect()
}

/// Up to `few` of these landed changes whose files the folded failure `line` names, the likeliest by the names their changed
/// lines share with it: the ones whose paths it names first, then `first` (the words that differ between `left` and `right`
/// of a panicked equality assert) ahead of the words of `line`, by rarest shared name. Indexes into `suspects`.
pub fn named_by(
    line: &str,
    first: &BTreeSet<String>,
    suspects: &[&Landed],
    trees: &dyn crate::take_out::Trees,
    few: usize,
) -> Vec<usize> {
    use crate::said::{likeliest_first, names_a_file_of, naming_words};
    let all: Vec<usize> = (0..suspects.len()).collect();
    let (touch, rest): (Vec<usize>, Vec<usize>) = all.into_iter().partition(|&n| names_a_file_of(line, &suspects[n].touched.paths));
    let said = naming_words(line);
    let lines = |n: usize| trees.lines(suspects[n]);
    if touch.is_empty() {
        likeliest_first(first, &said, rest.into_iter().map(|n| (n, lines(n))), few, false)
    } else {
        likeliest_first(first, &said, touch.into_iter().map(|n| (n, lines(n))), few, true)
    }
}

/// The file of a landed change that says a red has moved on: one its folded failure `line` names, else the test's own.
/// None: it touched neither, and nothing about the red is answered by it.
pub fn moved_file(line: &str, test: &TestId, l: &Landed) -> Option<String> {
    if let Some(path) = l.touched.paths.iter().find(|p| crate::said::names_path(line, p)) {
        return Some(path.clone());
    }
    own_file(test, &l.touched.paths)
}

/// The test's own file among these paths: a file that looks like a test's under the folder its program names (`./dir` or
/// `dir/sub`, wherever the part keeps it), the file a program names (`tests/<program>.rs`, or the program is its path), or
/// one in the test's part that its name has as a word (a suite of many files: `suite` with `console_listeners::...`).
pub(crate) fn own_file(test: &TestId, paths: &std::collections::BTreeSet<String>) -> Option<String> {
    let [part, program, test_name]: [String; 3] = test.clone().into();
    let prog = program.trim_start_matches("./");
    let testish = |p: &str| {
        p.rsplit('/').next().is_some_and(|n| n.contains("_test") || n.starts_with("test") || n.contains(".test.")) || p.split('/').any(|at| at == "tests")
    };
    paths
        .iter()
        .find(|p| {
            let name = p.rsplit('/').next().unwrap_or(p);
            let stem = crate::choose::stem(p);
            p.as_str() == prog
                || (!["mod", "lib", "main"].contains(&stem) && crate::choose::stands_in(p, &part) && crate::choose::name_words(&test_name).any(|w| w == stem))
                || (prog.contains('/') && (p.starts_with(&format!("{prog}/")) || p.contains(&format!("/{prog}/"))) && testish(p))
                || (!prog.contains('/') && prog.len() > 2 && (name == prog || name.split('.').next() == Some(prog)))
        })
        .cloned()
}

/// What main was from one moment until the next: how many of its tests were red, and its newest commit a test had answered on.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Verdict {
    pub at_ms: u64,
    pub commit: Oid,
    pub red: usize,
}

/// A bad change is out of main, or its red is cured, within this time. After it a person hears of it.
const LATE_MS: u64 = 3_600_000;
const DAY_MS: u64 = 86_400_000;
/// So many of one kind are told one by one; the rest is a number.
const TOLD: usize = 5;

/// What the way out owes for longer than an hour, the oldest first: a red that is open still, with how its hunt ended and what
/// kept it, and a change that was named to go out and is on main.
pub fn late(rows: &[Entry], now_ms: u64) -> Vec<String> {
    let mut bad = Bad::default();
    bad.read(rows);
    let mut reds = Reds::default();
    reds.read(rows);
    late_from(&bad, &reds, now_ms)
}

fn late_from(bad: &Bad, reds: &Reds, now_ms: u64) -> Vec<String> {
    let age = |since_ms: u64| now_ms.saturating_sub(since_ms) / 60_000;
    let owed = |since_ms: u64| now_ms.saturating_sub(since_ms) >= LATE_MS;
    let named = bad.named().iter().map(|(change, (by, since_ms, why))| (*since_ms, format!("{} was named to go out by {by} {} min ago and is on main: {why}", change.0, age(*since_ms))));
    let reds = reds.open().into_iter().filter(|r| !matches!(r.ended, Some((Ending::Unsteady, _)))).map(|r| {
        let named = r.guilty.is_some();
        let why = hunted(r.ended.map(|(end, _)| end), named, r.kept_by.as_deref());
        let kept = [r.guilty.map(|c| c.0), r.kept_by].into_iter().flatten().map(|s| format!(": {s}")).collect::<String>();
        (r.since_ms, format!("{} is red on main for {} min since {}, {why}{kept}", r.test, age(r.since_ms), short(&r.first_red)))
    });
    let told = |mut all: Vec<(u64, String)>, what: &str| {
        all.retain(|(since_ms, _)| owed(*since_ms));
        all.sort();
        let more = all.len().saturating_sub(TOLD);
        let more = (more > 0).then(|| format!("LATE: and {more} more {what}"));
        all.into_iter().take(TOLD).map(|(_, said)| format!("LATE: {said}")).chain(more).collect::<Vec<_>>()
    };
    [told(named.collect(), "named ones"), told(reds.collect(), "reds")].concat()
}

pub fn hunted(end: Option<Ending>, named: bool, why: Option<&str>) -> &'static str {
    match end {
        None => "still hunted",
        Some(Ending::TookOut) => "a change went out for it",
        Some(Ending::Cured) => "it passed again when it was hunted",
        Some(Ending::Unsteady) => "shaky: red and green on one head, nobody is accused",
        Some(Ending::NoChange) => "a true red, and no change turns it green",
        Some(Ending::Held) if crate::take_out::engine_still_proving(Ending::Held, why) => {
            "the engine is still proving it and takes it out by itself if it is proven"
        }
        Some(Ending::Held) if !named => "another red hides whose change it is, and nobody is named: a person looks",
        Some(Ending::Held) => "its change is known and stays on main: its author and the lead decide",
        Some(Ending::NoAnswer) => "the last hunt got no answer",
    }
}

fn short(o: &Oid) -> &str {
    o.as_str().get(..10).unwrap_or_default()
}

/// The first row's time; rows are a second apart, with one quiet gap [`SAMPLE_QUIET_MS`] wide past
/// [`SAMPLE_GAP_AT`] so the watch fold's quiet list gets a row too.
const SAMPLE_AT: u64 = 1_700_000_000_000;
const SAMPLE_GAP_AT: usize = 30;
const SAMPLE_QUIET_MS: u64 = 700_000;

fn sample_at(i: usize) -> u64 {
    SAMPLE_AT + i as u64 * 1000 + if i >= SAMPLE_GAP_AT { SAMPLE_QUIET_MS } else { 0 }
}

fn sample_oid(n: u64) -> Oid {
    Oid::try_from(format!("{n:040x}")).expect("a sample oid is lower-case hex")
}

fn sample_place(commit: u64, parent: u64) -> crate::kinds::Place {
    crate::kinds::Place { commit: sample_oid(commit), tree: sample_oid(commit + 1_000), parent: sample_oid(parent) }
}

fn sample_test(name: &str) -> TestId {
    TestId::try_from(["crate-a".to_owned(), "prog".to_owned(), name.to_owned()]).expect("a sample test")
}

fn sample_names(names: &[&str]) -> crate::kinds::Names {
    crate::kinds::Names::from(names.iter().map(|n| n.to_string()).collect::<std::collections::BTreeSet<_>>())
}

fn sample_digest(s: &str) -> crate::kinds::Digest {
    crate::kinds::Digest::from(s.to_owned())
}

fn sample_change(id: &str, tip: u64, base: u64) -> Change {
    Change {
        id: ChangeId(id.to_owned()),
        project: "demo".to_owned(),
        author: "seat-a".to_owned(),
        author_family: "fam-a".to_owned(),
        tip: sample_oid(tip),
        base: sample_oid(base),
        asked_at_ms: SAMPLE_AT,
        read: None,
        through: None,
        message: None,
        because: None,
        request: None,
        read_first: false, reader: None,
    }
}

fn sample_proof(check: Check, place: crate::kinds::Place, answer: Answer, inputs: Option<crate::kinds::Digest>, job: &str, ended_ms: u64) -> Proof {
    Proof { check, place, answer, inputs, runner: "fab".to_owned(), job: job.to_owned(), started_ms: ended_ms - 500, ended_ms, core_ms: 10, tests_ms: 0 }
}

fn sample_landed(change: &str, author: &str, commit: u64, parent: u64) -> Landed {
    let mut l = Landed::plain(ChangeId(change.to_owned()), author.to_owned(), sample_place(commit, parent), SAMPLE_AT);
    l.touched.paths = sample_names(&["src/main.rs"]);
    l.touched.parts = sample_names(&["crate-a"]);
    l
}

/// The rows the checkpoint stamp's sample folds: every kind the two checkpointed folds — the watch's
/// ([`WatchHeads`]) and the unread's ([`CachedUnread`]'s selection) — tell apart, with the branches of their
/// `take`s the rows reach: asks with and without a first read, landings plain, by hand, undoing another and
/// flagged unread, a take-out, a stay, a through that rewrites to an asked-with-through, reads of every shape,
/// refusals, the answers a round leaves (single, batched, secrets, types, lints, not answered, and one whose
/// commit lands after it), listings with reads, guards and gone, hunts and their ends, beats of every part and
/// word the folds parse (round tallies whole and cut, a parts-listing spell begun and ended, a wait, the
/// own-tests words, an awaited hunt, a clean word, new words, a give-up), engine heads of the old line, and —
/// written beside them in [`sample_lines`] — one kind this version does not know. Fixed ids and times, so the
/// fold's answer is the same in every process; a change to what any of it makes of these rows moves
/// [`crate::log::fold_stamp`], as a change to the fold's own files does.
fn sample_events() -> Vec<Event> {
    let t1 = sample_test("one");
    let t2 = sample_test("two");
    let t3 = sample_test("three");
    let t4 = sample_test("four");
    let t5 = sample_test("five");
    let t6 = sample_test("six");
    let t7 = sample_test("seven");
    let mut alpha = sample_change("lane/alpha", 11, 1);
    alpha.read = Some(crate::kinds::ReadFirst { family: "fam-a".to_owned(), tip: sample_oid(11) });
    let alpha_landed = {
        let mut l = sample_landed("lane/alpha", "seat-a", 31, 30);
        l.touched.dangers = BTreeSet::from([crate::kinds::Danger::Money]);
        l.touched.danger_where = BTreeMap::from([(crate::kinds::Danger::Money, "src/main.rs:9".to_owned())]);
        l.chosen = vec![t1.clone()];
        l.waited = vec![crate::kinds::Waited { on: crate::kinds::WaitedOn::Secrets, ms: 120, take_out_ms: 0 }];
        l.lines = Some(crate::kinds::LineCounts { tests: (3, 1), code: (10, 2) });
        l.reader_ms = 50;
        l
    };
    let beta_landed = {
        let mut l = sample_landed("lane/beta", "seat-d", 34, 31);
        l.chosen = vec![t1.clone()];
        l
    };
    let zeta_landed = {
        let mut l = sample_landed("lane/zeta", "seat-e", 41, 40);
        l.chosen = vec![t2.clone()];
        l.undoes = Some(ChangeId("lane/beta".to_owned()));
        l
    };
    let by_hand = {
        let mut l = Landed::plain(ChangeId(sample_oid(35).to_string()), "seat-e".to_owned(), sample_place(35, 34), SAMPLE_AT);
        l.none_owed = Some(crate::kinds::NoneOwed::NoTest);
        l
    };
    let epsilon_landed = {
        let mut l = sample_landed("lane/epsilon", "seat-g", 40, 39);
        l.chosen = vec![t5.clone()];
        l
    };
    let no = crate::words::No { tip: sample_oid(31), by: "seat-b".to_owned(), family: "fam-b".to_owned(), why: "the guard is gone".to_owned(), hand: None };
    let giveup = crate::words::GivenUp { lane: "lane/beta".to_owned(), by: "seat-d".to_owned(), why: "not worth it".to_owned() };
    vec![
        Event::Asked(alpha),
        Event::Asked(sample_change("lane/beta", 12, 1)),
        Event::Beat { tally: None, part: "engine".to_owned(), round: 0, did: format!("begins, built from {}", sample_oid(1)), ended: None },
        Event::Beat { tally: None, part: "behind".to_owned(), round: 0, did: "its tests are not run here: this project runs them itself after each landing".to_owned(), ended: None },
        Event::Beat { tally: None, part: "behind".to_owned(), round: 0, did: "tests: the project's own".to_owned(), ended: None },
        Event::Beat { tally: None, part: "behind".to_owned(), round: 1, did: format!("begins, built from {}", sample_oid(1)), ended: None },
        Event::Beat { tally: None, part: "behind".to_owned(), round: 1, did: format!("head {}: 9 passed, 0 carried, 0 failed, 0 not answered in 10 core s; 0 due, 0 late, 0 red", sample_oid(21)), ended: Some(Ended { asked: 9, answered: 9 }) },
        Event::Beat { tally: None, part: "behind".to_owned(), round: 2, did: format!("parts listing incomplete on {} (job ended early); falling back", sample_oid(22)), ended: None },
        Event::Beat { tally: None, part: "behind".to_owned(), round: 2, did: "next round at the earliest 2026-01-02T03:04:05Z, nothing is red".to_owned(), ended: None },
        Event::Beat { tally: None, part: "behind".to_owned(), round: 3, did: format!("head {}: 8 passed, 0 carried, 1 failed, 0 not answered in 10 core s; 1 due, 0 late, 0 red", sample_oid(23)), ended: Some(Ended { asked: 9, answered: 5 }) },
        Event::Beat { tally: None, part: watch::TAKE_OUT.to_owned(), round: 0, did: format!("{}: 2 jobs", watch::AWAITED), ended: None },
        Event::Beat { tally: None, part: "engine".to_owned(), round: 0, did: format!("{} {}: connection refused", watch::NOT_READ, sample_oid(24)), ended: None },
        Event::Beat { tally: None, part: "behind".to_owned(), round: 4, did: format!("head {}: still asking, no answer yet", sample_oid(25)), ended: None },
        Event::Beat { tally: None, part: watch::LINTS.to_owned(), round: 0, did: format!("begins, built from {}", sample_oid(1)), ended: None },
        Event::Landed(alpha_landed),
        Event::Answered(sample_proof(Check::Test(t1.clone()), sample_place(31, 30), Answer::Passed, Some(sample_digest("d1")), "job-1", SAMPLE_AT + 2_000)),
        Event::Answered(sample_proof(Check::Test(t1.clone()), sample_place(31, 30), Answer::Failed, Some(sample_digest("d1")), "job-1", SAMPLE_AT + 3_000)),
        Event::Answered(sample_proof(Check::Secrets, sample_place(31, 30), Answer::Passed, None, "job-1", SAMPLE_AT + 3_500)),
        Event::Answered(sample_proof(Check::Types(sample_names(&["crate-a"])), sample_place(31, 30), Answer::NotAnswered("the box was lost".to_owned()), None, "job-1", SAMPLE_AT + 3_800)),
        Event::PassedBatch(log::PassedBatch {
            place: sample_place(31, 30),
            runner: "fab".to_owned(),
            job: "job-2".to_owned(),
            started_ms: SAMPLE_AT + 4_000,
            ended_ms: SAMPLE_AT + 5_000,
            core_ms: 50,
            tests: vec![
                log::PassedTest { test: t2.clone(), inputs: Some(sample_digest("d2")), core_ms: None },
                log::PassedTest { test: t3.clone(), inputs: None, core_ms: Some(7) },
            ],
        }),
        Event::Listed { place: sample_place(31, 30), reads: vec![(t1.clone(), Some(sample_digest("d1"))), (t2.clone(), Some(sample_digest("d2"))), (t3.clone(), None)], guards: vec![(t1.clone(), true), (t2.clone(), false)], gone: vec![t4.clone()] },
        Event::Beat { tally: None, part: "behind".to_owned(), round: 4, did: format!("head {}: 3 passed, 0 carried, 0 failed, 0 not answered in 5 core s; 0 due, 0 late, 0 red", sample_oid(26)), ended: Some(Ended { asked: 3, answered: 3 }) },
        Event::Read { tip: sample_oid(31), by: "seat-b".to_owned(), family: "fam-b".to_owned(), said: Some(crate::unread::Said { room: "demo".to_owned(), file: true }), why: Some("read the diff".to_owned()) },
        Event::ReadAfter { change: sample_oid(31), commits: vec![sample_oid(32)], by: "seat-c".to_owned(), family: "fam-c".to_owned(), fix: Some(sample_oid(33)), why: "found a bug".to_owned() },
        Event::Refused { change: ChangeId("lane/beta".to_owned()), author: "seat-d".to_owned(), why: Refusal::ReadFirst(BTreeSet::from([crate::kinds::Danger::Money])), legs: vec!["types".to_owned()] },
        Event::Landed(beta_landed),
        Event::TakenOut { change: ChangeId("lane/beta".to_owned()), commit: sample_oid(34), because: crate::kinds::Because::Test(t1.clone()), reds: vec![t1.clone()] },
        Event::Stays { change: ChangeId("lane/alpha".to_owned()), by: "seat-b".to_owned(), since_ms: SAMPLE_AT + 5_000, why: "still on main after its round".to_owned(), read_first: false },
        Event::Landed(zeta_landed),
        Event::Landed(by_hand),
        Event::Asked(sample_change("lane/delta", 13, 1)),
        Event::Through { change: ChangeId("lane/delta".to_owned()), commit: sample_oid(31) },
        Event::Hunted { test: t1.clone(), first_red: sample_oid(31), end: Ending::Held, guilty: Some(ChangeId("lane/alpha".to_owned())), why: Some(format!("it has never been green on {}", sample_oid(31))) },
        Event::Hunted { test: t2.clone(), first_red: sample_oid(31), end: Ending::Cured, guilty: None, why: Some(format!("green once on {}", sample_oid(31))) },
        Event::Shaky { test: t3.clone(), commit: sample_oid(31) },
        Event::Line(log::Line::Made { place: sample_place(37, 36), of: sample_oid(36), left_out: vec![log::LeftOut { change: ChangeId("lane/alpha".to_owned()), landed: sample_oid(31), why: log::Why::Goes }] }),
        Event::Line(log::Line::Dropped { commit: sample_oid(38), why: "the step built nothing".to_owned() }),
        Event::Beat { tally: None, part: "behind".to_owned(), round: 5, did: format!("no: {}", serde_json::to_string(&no).expect("a sample no")), ended: None },
        Event::Beat { tally: None, part: "behind".to_owned(), round: 6, did: format!("given up: {}", serde_json::to_string(&giveup).expect("a sample give-up")), ended: None },
        Event::Beat { tally: None, part: "behind".to_owned(), round: 7, did: format!("new words: {}", serde_json::json!([t1, sample_oid(31), "the test was renamed"])), ended: None },
        Event::Asked(sample_change("lane/epsilon", 14, 1)),
        Event::Answered(sample_proof(Check::Test(t5.clone()), sample_place(40, 39), Answer::Passed, None, "job-3", SAMPLE_AT + 41_000)),
        Event::Landed(epsilon_landed),
        Event::Reread { area: "src".to_owned(), commit: sample_oid(31), by: "seat-h".to_owned() },
        Event::Found { change: ChangeId("lane/alpha".to_owned()), landed: sample_oid(31), test: t1.clone() },
        Event::Judged { change: ChangeId("lane/alpha".to_owned()), landed: sample_oid(31), by: "seat-i".to_owned(), right: true, why: "the red was its own".to_owned() },
        Event::LiveMayFollow { commit: sample_oid(42) },
        Event::Reading { change: sample_oid(31), by: "seat-b".to_owned(), family: "fam-b".to_owned(), until_ms: SAMPLE_AT + 999_999 },
        Event::ReadingOver { change: sample_oid(31), by: "seat-b".to_owned() },
        // The engine's still-unread tally: beats close together keep the first's since and count up
        // (the `kept` arm of `Still::take`), a landing by the door clears it, a landing by hand does
        // not, and a part begun twice keeps the first begin (`goes_on`).
        Event::Beat { tally: None, part: "engine".to_owned(), round: 0, did: format!("{} {}: connection refused", watch::NOT_READ, sample_oid(43)), ended: None },
        Event::Beat { tally: None, part: "engine".to_owned(), round: 0, did: format!("{} {}", watch::NOT_IN, sample_oid(44)), ended: None },
        Event::Beat { tally: None, part: "engine".to_owned(), round: 0, did: format!("{} {}: connection refused", watch::NOT_READ, sample_oid(45)), ended: None },
        Event::Asked(sample_change("lane/gamma", 15, 1)),
        Event::Landed(sample_landed("lane/gamma", "seat-j", 43, 42)),
        Event::Beat { tally: None, part: "engine".to_owned(), round: 0, did: format!("{} {}: connection refused", watch::NOT_READ, sample_oid(46)), ended: None },
        Event::Landed(Landed::plain(ChangeId(sample_oid(47).to_string()), "seat-k".to_owned(), sample_place(47, 46), SAMPLE_AT)),
        Event::Beat { tally: None, part: "engine".to_owned(), round: 0, did: format!("begins, built from {}", sample_oid(1)), ended: None },
        Event::Beat { tally: None, part: "engine".to_owned(), round: 0, did: format!("begins, built from {}", sample_oid(2)), ended: None },
        // Words the fold compares by value, written out so a changed constant cannot follow the sample:
        // the machine's own names (never a person's word), a take-out by hand, a refusal that lands
        // nothing, and every reason a hunt may end having said all there is.
        Event::Stays { change: ChangeId("lane/alpha".to_owned()), by: "the type check of main".to_owned(), since_ms: SAMPLE_AT + 6_000, why: "the machine names it".to_owned(), read_first: false },
        Event::Stays { change: ChangeId("lane/alpha".to_owned()), by: "the landing system".to_owned(), since_ms: SAMPLE_AT + 7_000, why: "withdrawn by the landing system: the tests passed".to_owned(), read_first: false },
        Event::Refused { change: ChangeId("lane/gamma".to_owned()), author: "seat-j".to_owned(), why: Refusal::NotAllowed("it brings nothing that main lacks, so nothing was landed".to_owned()), legs: vec![] },
        Event::Read { tip: sample_oid(31), by: "seat-j (by hand, the name is not proved)".to_owned(), family: "fam-j".to_owned(), said: None, why: None },
        Event::Answered(sample_proof(Check::Types(sample_names(&["crate-b"])), sample_place(43, 42), Answer::NotAnswered("the project has no command for this check".to_owned()), None, "job-9", SAMPLE_AT + 50_000)),
        Event::Hunted { test: t3.clone(), first_red: sample_oid(31), end: Ending::Held, guilty: None, why: Some("it goes out only by somebody's word; the tests disagree".to_owned()) },
        Event::Hunted { test: t4.clone(), first_red: sample_oid(31), end: Ending::Held, guilty: None, why: Some("red for a reason nobody named".to_owned()) },
        Event::Hunted { test: t6.clone(), first_red: sample_oid(31), end: Ending::Held, guilty: None, why: Some(format!("main does not build without it on {}", sample_oid(31))) },
        Event::Hunted { test: t7.clone(), first_red: sample_oid(31), end: Ending::Held, guilty: None, why: Some(format!("main was red for another reason before on {}", sample_oid(31))) },
        Event::Hunted { test: t5.clone(), first_red: sample_oid(40), end: Ending::Cured, guilty: None, why: Some(format!("green once on {}; one red with {}", sample_oid(99), "the renamed test")) },
    ]
}

/// The sample's rows as the log would hold them, one JSON row a line, seqs from 1 — plus one kind this
/// version does not know, which both folds count as strange and pass over.
fn sample_lines() -> Vec<String> {
    let rows = sample_events();
    let n = rows.len();
    let mut lines: Vec<String> = rows
        .into_iter()
        .enumerate()
        .map(|(i, e)| serde_json::to_string(&Entry::new(i as u64 + 1, sample_at(i), e)).expect("a sample row"))
        .collect();
    let strange = serde_json::json!({ "seq": n + 1, "at_ms": sample_at(n), "event": { "mystery_kind": { "x": 1 } } });
    lines.push(String::from_utf8(fleetd_infra::json::encode(&strange).expect("a sample row")).expect("a sample row is utf8"));
    lines
}

/// [`scan_delta`] over the sample's lines, starting cold as a checkpoint miss does.
fn sample_watch(lines: &[String]) -> WatchHeads {
    let mut state = WatchHeads::default();
    for line in lines {
        let n = state.next_seq();
        let mut saw_strange = false;
        let (catalog, passed) = state.catalog_and_passed_mut();
        let (seq, entry) = log::whole(line.as_bytes(), catalog, &mut |kind| {
            saw_strange = true;
            log::pass(passed, kind)
        })
        .expect("a sample line decodes");
        assert_eq!(seq, n, "a sample line's seq is its place");
        if saw_strange {
            state.note_strange(seq);
        }
        if let Some(entry) = entry {
            if let Event::Listed { reads, gone, .. } = &entry.event {
                state.catalog_mut().observe_listed(reads, gone);
            }
            state.take_entry(entry);
        }
        state.bump_seq();
    }
    state.flush_reds();
    state
}

/// [`scan_unread`]'s selection over the sample's lines: the same head sniff, the same passes, the same
/// wanted rows — without a file, a checkpoint or a cursor.
fn sample_unread(lines: &[String]) -> (Vec<Entry>, u64, u64, Strange) {
    let (mut rows, mut decoded, mut passed) = (Vec::new(), 0, Strange::new());
    let none = Catalog::default();
    for (i, line) in lines.iter().enumerate() {
        let n = i as u64 + 1;
        let head = head_of(line.as_bytes()).filter(|_| !line.as_bytes().contains(&0));
        let (seq, entry) = match head {
            Some((seq, kind)) if UNREAD_PASSES.contains(&kind) => (seq, None),
            _ => {
                decoded += 1;
                match head {
                    Some((_, "landed")) => landed_of(line.as_bytes()),
                    _ => log::whole(line.as_bytes(), &none, &mut |kind| log::pass(&mut passed, kind)),
                }
                .expect("a sample line decodes")
            }
        };
        assert_eq!(seq, n, "a sample line's seq is its place");
        rows.extend(entry.filter(|e| wanted_unread(&e.event)));
    }
    (rows, lines.len() as u64, decoded, passed)
}

/// `v` as one canonical text: `to_value` then a sorted compact encode, so no `HashMap` or `HashSet` order —
/// and no map's own spelling — can move it.
fn canonical<T: serde::Serialize>(v: &T) -> String {
    serde_json::to_value(v).ok().and_then(|v| fleetd_infra::json::encode_compact_sorted(&v).ok()).unwrap_or_default()
}

/// [`scan_landings`]'s selection over the sample's lines: the same head sniff and decode without a file or cursor.
fn sample_landings(lines: &[String]) -> Vec<Entry> {
    let (mut rows, mut passed, none) = (Vec::new(), Strange::new(), Catalog::default());
    for line in lines {
        rows.extend(decode_landings_line(line.as_bytes(), &none, &mut passed).expect("a sample line decodes"));
    }
    rows
}

/// What the checkpointed folds make of [`sample_lines`], as one canonical text: the watch state, the
/// unread selection, and the landings selection, each through [`canonical`], so no `HashMap` or `HashSet`
/// order can move it ([`crate::log::fold_code`] digests this beside the fold's own files). Two runs of it
/// in one process already differ if any unordered collection leaks into the serialization.
pub(crate) fn sample_fold() -> String {
    let lines = sample_lines();
    let watch = canonical(&sample_watch(&lines));
    let (rows, n, decoded, passed) = sample_unread(&lines);
    let unread = canonical(&serde_json::json!({ "rows": rows, "lines": n, "decoded": decoded, "passed": passed }));
    let landings_text = canonical(&sample_landings(&lines));
    format!("{watch}\n{unread}\n{landings_text}")
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::kinds::{Landed, Place, Touched};

    /// The stamp's sample is the same text every time it is folded: two runs in one process already order a
    /// `HashMap` or `HashSet` differently, so an unordered collection leaking into the fold's serialization
    /// shows here before it can move a checkpoint's stamp.
    #[test]
    fn fold_stamp_sample_is_deterministic() {
        assert_eq!(sample_fold(), sample_fold(), "the sample fold moved between two runs of one process");
        assert!(log::fold_stamp("heads::watch").starts_with("fleetd-land::heads::watch "));
        assert_eq!(log::fold_stamp("heads::watch"), log::fold_stamp("heads::watch"));
        assert_ne!(log::fold_stamp("heads::watch"), log::fold_stamp("heads::unread"));
    }

    /// The sample is not a second implementation of the scans: it is the same lines through the same
    /// per-line steps, so what it holds is what a cold scan of them holds. A change to `scan_delta` or
    /// `scan_unread`'s selection that the sample does not mirror fails here.
    #[test]
    fn sample_fold_matches_the_scans_it_mirrors() {
        use std::io::Write as _;
        let dir = std::env::temp_dir().join(format!("heads-sample-fold-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let log_path = dir.join("proj.jsonl");
        {
            let mut f = std::fs::File::create(&log_path).unwrap();
            for line in sample_lines() {
                writeln!(f, "{line}").unwrap();
            }
        }
        let lines = sample_lines();

        let mut file = std::fs::File::open(&log_path).unwrap();
        let mut read_to = 0u64;
        let mut state = WatchHeads::default();
        scan_delta(&log_path, &mut file, &mut read_to, &mut state).unwrap();
        state.flush_reds();
        assert_eq!(canonical(&state), canonical(&sample_watch(&lines)), "sample_watch is not scan_delta over the same rows");

        let mut file = std::fs::File::open(&log_path).unwrap();
        let mut read_to = 0u64;
        let mut unread = CachedUnread::default();
        scan_unread(&log_path, &mut file, &mut read_to, &mut unread).unwrap();
        let real = serde_json::json!({ "rows": unread.rows, "lines": unread.lines, "decoded": unread.decoded, "passed": unread.passed });
        let (rows, n, decoded, passed) = sample_unread(&lines);
        let sample = serde_json::json!({ "rows": rows, "lines": n, "decoded": decoded, "passed": passed });
        assert_eq!(canonical(&real), canonical(&sample), "sample_unread is not scan_unread over the same rows");

        let mut file = std::fs::File::open(&log_path).unwrap();
        let mut read_to = 0u64;
        let mut land_state = CachedLandings::default();
        scan_landings(&log_path, &mut file, &mut read_to, &mut land_state).unwrap();
        assert_eq!(canonical(&*land_state.rows), canonical(&sample_landings(&lines)), "sample_landings is not scan_landings over the same rows");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_through_rewrites_the_same_for_every_reader() {
        use std::io::Write as _;
        let dir = std::env::temp_dir().join(format!("heads-through-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let log_path = dir.join("proj.jsonl");
        let rows = vec![
            Entry::new(1, 1_000, Event::Asked(sample_change("lane/x", 11, 1))),
            Entry::new(2, 2_000, Event::Landed(sample_landed("lane/y", "seat-a", 31, 30))),
            Entry::new(3, 3_000, Event::Through { change: ChangeId("lane/x".to_owned()), commit: sample_oid(31) }),
            Entry::new(4, 4_000, Event::Through { change: ChangeId("lane/ghost".to_owned()), commit: sample_oid(31) }),
            Entry::new(5, 5_000, Event::Through { change: ChangeId("lane/x".to_owned()), commit: sample_oid(99) }),
        ];
        {
            let mut f = std::fs::File::create(&log_path).unwrap();
            for e in &rows {
                writeln!(f, "{}", serde_json::to_string(e).unwrap()).unwrap();
            }
        }

        let events = |rows: &[Entry]| rows.iter().map(|e| e.event.clone()).collect::<Vec<_>>();
        let full = events(&log::read(&log_path).unwrap());
        let mut life = log::Lifecycle::default();
        let kept = events(life.read(&log_path, true).unwrap());
        let via_heads = with_lifecycle(&log_path, true, |rows| events(rows)).unwrap();

        assert_eq!(full, via_heads, "the full read and the heads fold disagree on a through");
        assert_eq!(full, kept, "the full read and the Lifecycle fold disagree on a through");
        let Event::Asked(said) = &full[2] else { panic!("the through with its facts rewrites to an asked: {:?}", full[2]) };
        assert_eq!(said.id, ChangeId("lane/x".to_owned()));
        let through = said.through.as_ref().expect("the rewrite names who landed the commit");
        assert_eq!(through.change, ChangeId("lane/y".to_owned()));
        assert_eq!(through.commit, sample_oid(31));
        assert!(matches!(&full[3], Event::Through { change, .. } if *change == ChangeId("lane/ghost".to_owned())), "no asked, stays a through: {:?}", full[3]);
        assert!(matches!(&full[4], Event::Through { commit, .. } if *commit == sample_oid(99)), "no landed, stays a through: {:?}", full[4]);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_beats_tally_is_kept_as_written_and_old_words_still_read() {
        let mut heads = WatchHeads::default();
        let typed = behind::Tally { head: sample_oid(8), passed: 4, carried: 1, failed: 0, unanswered: 0, due: 0, late: 0, red: 0, skipped: 0, unread: 0 };
        // Words that would read as something else entirely: the numbers ride the beat, not the sentence.
        heads.take(Entry::new(1, 1_000, Event::Beat {
            part: behind::PART.into(),
            round: 1,
            did: "the round ended in its own good time".into(),
            ended: Some(Ended { asked: 5, answered: 5 }),
            tally: Some(typed.clone()),
        }));
        let (_, kept, _) = heads.behind_round.clone().expect("an ended behind beat is a round");
        assert_eq!(kept, typed);
        assert!(kept.whole());
        // A row from before the field has none: its words are read as they always were.
        heads.take(Entry::new(2, 2_000, Event::Beat {
            part: behind::PART.into(),
            round: 2,
            did: format!("head {}: 7 passed, 2 carried, 1 failed, 0 not answered in 3 core s; 1 due, 0 late, 0 red twice, 0 failed once, 9 not read at this head", sample_oid(9)),
            ended: Some(Ended { asked: 10, answered: 10 }),
            tally: None,
        }));
        let (_, kept, _) = heads.behind_round.clone().unwrap();
        assert_eq!(kept.head, sample_oid(9));
        assert_eq!((kept.passed, kept.carried, kept.failed, kept.unanswered, kept.due, kept.late, kept.red, kept.skipped, kept.unread), (7, 2, 1, 0, 1, 0, 0, 0, 9));
        assert!(!kept.whole());
        // Nothing asked, every answer carried: the head counts as tested. One test due, and it does not.
        for (seq, due, head) in [(3, 1, 9), (4, 0, 10)] {
            let tally = behind::Tally { head: sample_oid(10), passed: 0, carried: 5, due, ..typed.clone() };
            heads.take(Entry::new(seq, 3_000, Event::Beat { part: behind::PART.into(), round: 3, did: "none asked".into(), ended: None, tally: Some(tally) }));
            assert_eq!(heads.round_lag().since, Some(sample_oid(head)));
        }
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn main_snapshot_matches_full_read_and_scans_incrementally() {
        use std::io::Write as _;
        let dir = std::env::temp_dir().join(format!("g5-heads-mainsnap-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let log_path = dir.join("proj.jsonl");

        let place = |commit: &str, parent: &str| Place {
            commit: Oid::try_from(commit.to_owned()).unwrap(),
            tree: Oid::try_from("2222222222222222222222222222222222222222".to_owned()).unwrap(),
            parent: Oid::try_from(parent.to_owned()).unwrap(),
        };
        let test_id = TestId::try_from(["part".into(), "prog".into(), "unit".into()]).unwrap();
        let write_land = |f: &mut std::fs::File, seq: u64, at_ms: u64, lane: &str, commit: &str, parent: &str| {
            let e = Entry::new(seq, at_ms, Event::Landed(Landed { chosen: Vec::new(), waited: Vec::new(), ..Landed::plain(ChangeId(lane.into()), "seat-a".into(), place(commit, parent), at_ms - 500) }));
            writeln!(f, "{}", serde_json::to_string(&e).unwrap()).unwrap();
        };
        let write_ans = |f: &mut std::fs::File, seq: u64, at_ms: u64, commit: &str, parent: &str, answer: Answer| {
            let e = Entry::new(seq, at_ms, Event::Answered(Proof {
                check: Check::Test(test_id.clone()),
                answer,
                place: place(commit, parent),
                inputs: None,
                job: format!("job_{seq}"),
                runner: "node-a".into(),
                started_ms: at_ms - 100,
                ended_ms: at_ms,
                core_ms: 100, tests_ms: 0 }));
            writeln!(f, "{}", serde_json::to_string(&e).unwrap()).unwrap();
        };

        let pad = "q".repeat(1400);
        {
            let mut f = std::fs::File::create(&log_path).unwrap();
            for seq in 1..=2000u64 {
                writeln!(
                    f,
                    "{}",
                    serde_json::to_string(&Entry::new(
                        seq,
                        1_798_000_000_000 + seq * 1000,
                        Event::Beat { tally: None, part: "behind".into(), round: seq, did: pad.clone(), ended: None },
                    ))
                    .unwrap()
                )
                .unwrap();
            }
            write_land(&mut f, 2001, 1_798_003_000_000, "lane/a", "1111111111111111111111111111111111111111", "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa");
            write_ans(&mut f, 2002, 1_798_003_001_000, "1111111111111111111111111111111111111111", "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa", Answer::Passed);
        }
        let len = std::fs::metadata(&log_path).unwrap().len();
        assert!(len > 2_800_000, "fixture too small: {len}");

        let snap0 = main_snapshot(&log_path).expect("cold snapshot");
        assert_eq!(snap0.landed.len(), 1);
        assert_eq!(snap0.verdicts.len(), 1);

        let r0 = fleetd_infra::proc::thread_read_bytes().expect("rchar");
        for step in 1..=3u64 {
            let commit = format!("{:040x}", step + 10);
            let seq_l = 2002 + step * 2 - 1;
            let seq_a = seq_l + 1;
            {
                let mut f = std::fs::OpenOptions::new().append(true).open(&log_path).unwrap();
                write_land(&mut f, seq_l, 1_798_003_000_000 + step * 10_000, &format!("lane/b-{step}"), &commit, "1111111111111111111111111111111111111111");
                write_ans(&mut f, seq_a, 1_798_003_000_000 + step * 10_000 + 1000, &commit, "1111111111111111111111111111111111111111", if step == 2 { Answer::Failed } else { Answer::Passed });
            }
            let snap = main_snapshot(&log_path).expect("warm snapshot");
            assert_eq!(snap.landed.len(), (1 + step) as usize);
        }
        let warm_rchar = fleetd_infra::proc::thread_read_bytes().expect("rchar").saturating_sub(r0);
        assert!(
            warm_rchar < 256 * 1024,
            "3 incremental main_snapshot reads over {len}-byte log read {warm_rchar} B (must be < 256 KiB)"
        );

        let rows = log::read(&log_path).expect("full read");
        let mut expected_lands = crate::lands::Lands::default();
        expected_lands.add(rows.clone());
        let snap = main_snapshot(&log_path).expect("final snapshot");
        assert_eq!(snap.last_at_ms, rows.last().map(|e| e.at_ms));
        // One verdict per head a test answered on: the first pass, then each later head — red on the failed
        // one, green again on the last.
        let oid = |s: &str| Oid::try_from(s.to_owned()).unwrap();
        assert_eq!(
            snap.verdicts,
            vec![
                Verdict { at_ms: 1_798_003_001_000, commit: oid("1111111111111111111111111111111111111111"), red: 0 },
                Verdict { at_ms: 1_798_003_011_000, commit: oid("000000000000000000000000000000000000000b"), red: 0 },
                Verdict { at_ms: 1_798_003_021_000, commit: oid("000000000000000000000000000000000000000c"), red: 1 },
                Verdict { at_ms: 1_798_003_031_000, commit: oid("000000000000000000000000000000000000000d"), red: 0 },
            ]
        );
        assert_eq!(snap.landed, expected_lands.landed);

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn verdicts_and_main_snapshot_advance_on_passed_batch_in_mixed_log() {
        use crate::kinds::{ChangeId, Landed, Place};
        use crate::log::{Log, PassedBatch, PassedTest, Rows};
        use std::io::Write;

        let dir = std::env::temp_dir().join(format!("heads-mixed-verdict-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let log_path = dir.join("mixed.jsonl");

        let oid = |s: &str| Oid::try_from(s.to_owned()).unwrap();
        let place = |c: &str, p: &str| Place { commit: oid(c), tree: oid(c), parent: oid(p) };
        let t1 = TestId::try_from(["crate-a".to_string(), "suite".into(), "t_one".into()]).unwrap();
        let t2 = TestId::try_from(["crate-a".to_string(), "suite".into(), "t_two".into()]).unwrap();
        let (c0, c1, c2) = (
            "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
            "1111111111111111111111111111111111111111",
            "2222222222222222222222222222222222222222",
        );

        // Legacy head 1 with individual Answered rows.
        {
            let mut f = std::fs::File::create(&log_path).unwrap();
            let seed = [
                Entry::new(1, 1000, Event::Listed { place: place(c1, c0), reads: vec![(t1.clone(), Some("d1".into())), (t2.clone(), Some("d2".into()))], guards: vec![], gone: vec![] }),

                Entry::new(2, 1001, Event::Landed(Landed { chosen: vec![t1.clone()], ..Landed::plain(ChangeId("lane/legacy".into()), "a".into(), place(c1, c0), 900) })),
                Entry::new(3, 1002, Event::Answered(Proof { check: Check::Test(t1.clone()), place: place(c1, c0), answer: Answer::Passed, inputs: Some("d1".into()), runner: "box".into(), job: "j1".into(), started_ms: 1001, ended_ms: 1002, core_ms: 10 , tests_ms: 0 })),
            ];
            for e in &seed {
                writeln!(f, "{}", serde_json::to_string(e).unwrap()).unwrap();
            }
        }

        // Compact head 2 written via default Rows::open: Landed with catalog-indexed chosen + PassedBatch only (no Event::Answered).
        {
            let log = Rows::open(&log_path).unwrap();
            log.append_all(
                2000,
                vec![
                    Event::Landed(Landed { chosen: vec![t1.clone(), t2.clone()], ..Landed::plain(ChangeId("lane/compact".into()), "b".into(), place(c2, c1), 1900) }),
                    Event::PassedBatch(PassedBatch {
                        place: place(c2, c1),
                        runner: "box".into(),
                        job: "j2".into(),
                        started_ms: 2000,
                        ended_ms: 2010,
                        core_ms: 10,
                        tests: vec![
                            PassedTest { test: t1.clone(), inputs: Some("d1".into()), core_ms: None },
                            PassedTest { test: t2.clone(), inputs: Some("d2".into()), core_ms: None },
                        ],
                    }),
                ],
            )
            .unwrap();
        }
        assert!(std::fs::read_to_string(&log_path).unwrap().contains("\"passed_batch\""));

        let snap = main_snapshot(&log_path).unwrap();
        // head 2 must produce a verdict on PassedBatch
        assert_eq!(snap.verdicts.len(), 2, "head 2 must produce a verdict on PassedBatch: {:?}", snap.verdicts);
        assert_eq!(snap.verdicts[0].commit, oid(c1));
        assert_eq!(snap.verdicts[1].commit, oid(c2));
        assert_eq!(snap.verdicts[1].red, 0);
        assert_eq!(snap.landed.len(), 2);

        let _ = std::fs::remove_dir_all(&dir);
    }

    /// danger: revert: a red whose own line is a heading that ends in ':' is told the line below it too, so the file that
    /// line names picks its one suspect of six (job_9e6bec67330539073fed5bf6 named six, only one of them right).
    #[test]
    fn a_red_whose_own_line_is_a_heading_takes_the_line_below_it() {
        struct Lines(BTreeMap<String, String>);
        impl crate::take_out::Trees for Lines {
            fn place(&self, _: &Oid) -> Result<Place, Fault> {
                Err(Fault("no trees here".into()))
            }
            fn without(&self, _: &Place, _: &[&Landed]) -> Result<crate::take_out::Made, Fault> {
                Err(Fault("no trees here".into()))
            }
            fn tests_alone(&self, _: &Landed, _: &[String]) -> Result<Option<Place>, Fault> {
                Err(Fault("no trees here".into()))
            }
            fn lines(&self, change: &Landed) -> Option<String> {
                self.0.get(&change.change.0).cloned()
            }
        }
        // The shape of job_9e6bec67330539073fed5bf6: the panic's own line only announces, and the line below names the file.
        let test = TestId::try_from(
            [
                "fleetd-front".to_owned(),
                "suite".to_owned(),
                "refusals_teach_live_commands::every_command_a_commit_refusal_teaches_is_one_its_verb_accepts".to_owned(),
            ],
        )
        .unwrap();
        let words = "crate: fleetd-front\n---- refusals_teach_live_commands::every_command_a_commit_refusal_teaches_is_one_its_verb_accepts stdout ----\n\nthread 'refusals_teach_live_commands::every_command_a_commit_refusal_teaches_is_one_its_verb_accepts' (17118) panicked at crates/fleetd-front/tests/refusals_teach_live_commands.rs:194:5:\na refusal teaches a command its verb refuses:\n/tmp/fab-checkout/src/rust/crates/fleetd-front/../../../rust/crates/fleetd-gates/src/commitguard/hooks.rs: `fab work install-guard --apply here, then $fab_way`: exit Some(2): fab work install-guard: here, is not a word of this verb, REFUSED rather than dropped\n\nnote: run with `RUST_BACKTRACE=1` environment variable to display a backtrace\n\ntest result: FAILED. 13 passed; 1 failed\n";
        let said = red_says(words, &Green::default(), &test).expect("the red says its line");
        let line = said.line;
        assert!(line.contains("a refusal teaches a command its verb refuses:") && line.contains("commitguard/hooks.rs"), "{line}");
        assert!(line.chars().count() <= crate::said::MAX_LINE_CHARS, "{line}");
        // Six suspects landed since the last green; only one touched the file the line below names, and every diff
        // says words of the heading, so the heading alone cannot pick one.
        let oid = |n: u8| Oid::try_from(format!("{n:02x}").repeat(20)).unwrap();
        let parent = Oid::try_from("a".repeat(40)).unwrap();
        let suspect = |lane: &str, n: u8, path: &str| Landed { touched: Touched { paths: [path.to_owned()].into(), ..Touched::default() }, ..Landed::plain(ChangeId(lane.into()), "seat".into(), Place { commit: oid(n), tree: oid(n), parent: parent.clone() }, 0) };
        let suspects = vec![
            suspect("lane/one", 1, "rust/crates/fleetd-land/src/one.rs"),
            suspect("lane/two", 2, "rust/crates/fleetd-land/src/two.rs"),
            suspect("lane/three", 3, "rust/crates/fleetd-land/src/three.rs"),
            suspect("lane/hooks", 4, "rust/crates/fleetd-gates/src/commitguard/hooks.rs"),
            suspect("lane/five", 5, "rust/crates/fleetd-land/src/five.rs"),
            suspect("lane/six", 6, "rust/crates/fleetd-land/src/six.rs"),
        ];
        let mut diffs = BTreeMap::new();
        for s in &suspects {
            diffs.insert(s.change.0.clone(), "+ // a refusal teaches a command its verb refuses\n".to_owned());
        }
        diffs.insert("lane/hooks".into(), "+ // install-guard teaches its verb the words it refuses\n".to_owned());
        let trees = Lines(diffs);
        let refs: Vec<&Landed> = suspects.iter().collect();
        assert_eq!(named_by(&line, &said.diff, &refs, &trees, 6), vec![3], "{line}");

        let notary_test = TestId::try_from(["fleetd-front".to_owned(), "suite".to_owned(), "notary::status_and_digest".to_owned()]).unwrap();
        let notary_words = "thread 'notary::status_and_digest' (281821) panicked at crates/fleetd-front/tests/notary.rs:657:9:\nassertion `left == right` failed: status_clean_json\n  left: [\"{\\\"seat\\\": \\\"seat-a\\\", \\\"standing_gap\\\": null}\"]\n right: [\"{\\\"seat\\\": \\\"seat-a\\\"}\"]\nnote: run with `RUST_BACKTRACE=1`\n";
        let rw = red_says(notary_words, &Green::default(), &notary_test).expect("notary red_says");
        assert_eq!(rw.line, "assertion `left == right` failed: status_clean_json");
        let n_suspects = [
            suspect("lane/stop-by-hand", 1, "rust/crates/fleetd-seats/src/stop.rs"),
            suspect("lane/owed-ask", 2, "rust/crates/fleetd-land/src/ask.rs"),
            suspect("lane/helper-notary", 3, "rust/crates/fleetd-front/src/notary.rs"),
            suspect("lane/red-sign", 4, "rust/crates/fleetd-console/src/sign.rs"),
        ];
        let n_trees = Lines(BTreeMap::from([
            ("lane/stop-by-hand".into(), "+// assertion right failed\n".to_owned()),
            ("lane/owed-ask".into(), "+// unrelated\n".to_owned()),
            ("lane/helper-notary".into(), "+pub standing_gap: Option<u64>,\n".to_owned()),
            ("lane/red-sign".into(), "+// left failed\n".to_owned()),
        ]));
        let n_refs: Vec<&Landed> = n_suspects.iter().collect();
        assert_eq!(named_by(&rw.line, &rw.diff, &n_refs, &n_trees, 6), vec![2]);
    }

    #[test]
    #[cfg(target_os = "linux")]
    fn shared_heads_cache_serves_pace_without_rescanning_log() {
        use std::io::Write as _;
        let log_dir = std::env::temp_dir().join(format!(
            "fleetd-land-shared-cache-{}-{}",
            std::process::id(),
            std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_nanos()
        ));
        std::fs::create_dir_all(&log_dir).unwrap();
        let log_path = log_dir.join("shared.jsonl");
        let oid = |ch: char| Oid::try_from(ch.to_string().repeat(40)).unwrap();
        let base = oid('a');
        let c1 = oid('b');
        let t1 = oid('c');
        let now_ms = 1_798_000_000_000u64;
        {
            let mut f = std::fs::File::create(&log_path).unwrap();
            let ask = Entry::new(1, now_ms, Event::Asked(Change {
                id: ChangeId("lane/shared-one".into()),
                project: "shared".into(),
                author: "alice".into(),
                author_family: "x".into(),
                tip: c1.clone(),
                base: base.clone(),
                asked_at_ms: now_ms,
                read: None,
                through: None,
                message: None,
                because: None,
                request: None,
                read_first: false, reader: None,
            }));
            let landed = Entry::new(2, now_ms + 1000, Event::Landed(Landed::plain(ChangeId("lane/shared-one".into()), "alice".into(), Place { commit: c1, tree: t1, parent: base }, now_ms)));
            writeln!(f, "{}", serde_json::to_string(&ask).unwrap()).unwrap();
            writeln!(f, "{}", serde_json::to_string(&landed).unwrap()).unwrap();
            let pad = "p".repeat(1024);
            for seq in 3..=1500u64 {
                let beat = Entry::new(seq, now_ms + seq * 10, Event::Beat {
                    tally: None,
                    part: "behind".into(),
                    round: seq,
                    did: pad.clone(),
                    ended: None,
                });
                writeln!(f, "{}", serde_json::to_string(&beat).unwrap()).unwrap();
            }
        }
        let file_len = std::fs::metadata(&log_path).unwrap().len();
        assert!(file_len > 1_400_000, "fixture must exceed 1.4 MiB, got {file_len}");
        let query_ms = now_ms + 50_000;

        // Warm heads_cache via heads::say.
        let said = say(&log_path, query_ms).unwrap();
        assert!(said.first().is_some_and(|l| l.contains("1 landed")), "{said:?}");

        let r0 = fleetd_infra::proc::thread_read_bytes().unwrap();
        let pace = crate::pace::Reader::default().read(&log_path, query_ms).unwrap();
        let delta = fleetd_infra::proc::thread_read_bytes().unwrap().saturating_sub(r0);
        assert_eq!(pace.landed_1h, 1, "pace::Reader must see the Landed row");
        assert!(
            delta < 65_536,
            "pace::Reader read {delta} B after heads::say warmed {file_len} B log (expected < 64 KiB shared cache)"
        );

        let _ = std::fs::remove_dir_all(&log_dir);
    }

    /// A log in a new folder of its own.
    fn scratch(tag: &str) -> (PathBuf, PathBuf) {
        let dir = std::env::temp_dir().join(format!("fleetd-land-heads-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let log = dir.join("p.jsonl");
        (dir, log)
    }

    /// Rows of the kinds and numbers of a real log of 107,800, short ones: answers most of all, then batches, landings, lists.
    fn a_long_log(path: &Path) -> u64 {
        use std::io::Write as _;
        // The number first, as the writer of a log puts it: a map would sort it last.
        #[derive(serde::Serialize)]
        struct Line {
            seq: u64,
            at_ms: u64,
            event: serde_json::Value,
        }
        let oid = |n: u64| format!("{n:040x}");
        let mut f = std::io::BufWriter::new(std::fs::File::create(path).unwrap());
        let mut landed = 0u64;
        for i in 0..107_800u64 {
            let event = if i % 46 == 0 {
                landed += 1;
                // The names of the chosen tests are references into lists, as the short form writes them.
                let place = serde_json::json!({"commit": oid(i + 2), "tree": oid(i + 3), "parent": oid(i + 1)});
                serde_json::json!({"landed": {"change": format!("c{i}"), "author": "ann", "place": place, "touched": crate::kinds::Touched::default(), "chosen": [1, 2, 3], "asked_at_ms": 1}})
            } else if i % 23 == 0 {
                serde_json::json!({"passed_batch": {"of": "not decoded"}})
            } else if i % 455 == 0 {
                serde_json::json!({"listed": {"reads": "not decoded"}})
            } else {
                serde_json::json!({"answered": {"check": "not decoded"}})
            };
            writeln!(f, "{}", serde_json::to_string(&Line { seq: i + 1, at_ms: i + 1, event }).unwrap()).unwrap();
        }
        f.flush().unwrap();
        landed
    }

    /// The wanted rows counted and the lines the scan decoded for them, both out of ONE hold of the shared
    /// unread cache. Two reads would let a parallel test's evictions split the pair: the count's read stands,
    /// the probe's finds the log gone and counts nothing (the flake this cures).
    fn counted(log: &Path) -> (u64, u64) {
        unread_cache()
            .read(
                log,
                |file, read_to, state| scan_unread(log, file, read_to, state),
                |state| (state.rows.len() as u64, state.decoded),
            )
            .unwrap()
    }

    // danger: reached-people: one count decoded every list and answer of a 509 MB log, held the reading the whole fleet shares for
    // half a minute, and the pages, the alarms' look and the door stood behind it
    #[test]
    fn a_count_decodes_only_the_rows_it_counts() {
        use std::io::Write as _;
        let (dir, path) = scratch("decodes");
        let landed = a_long_log(&path);
        assert_eq!(counted(&path), (landed, landed));
        let read = Entry::new(107_801, 9, Event::Read { tip: Oid::try_from("a".repeat(40)).unwrap(), by: "bob".into(), family: "b".into() , said: None , why: None});
        writeln!(std::fs::OpenOptions::new().append(true).open(&path).unwrap(), "{}", serde_json::to_string(&read).unwrap()).unwrap();
        assert_eq!(counted(&path), (landed + 1, landed + 1), "a second count reads what is new");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn the_watch_waits_for_no_reader() {
        let (dir, path) = scratch("watch");
        log::Log::append(&log::Rows::open(&path).unwrap(), 1, Event::Beat { tally: None, part: "behind".into(), round: 1, did: "begins".into(), ended: None }).unwrap();
        // A reader holds the shared reading for as long as its closure runs.
        with_lifecycle(&path, false, |_| {
            let (done, waited) = std::sync::mpsc::channel();
            let log = path.clone();
            std::thread::spawn(move || done.send(show_watch(&log, &mut WatchShown::default(), 2, true, 1, None).is_ok()));
            assert_eq!(waited.recv_timeout(std::time::Duration::from_secs(20)), Ok(true), "the watch stood behind a reader");
        })
        .unwrap();
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// danger: reached-people: hundreds of reds of one job each read the whole log and fetch that job's output anew, and the round waits
    #[test]
    fn the_green_run_of_many_tests_is_read_once_and_holds_no_red() {
        let log = log::Rows::default();
        let id = |name: &str| TestId::try_from(["app", "front", name].map(String::from)).unwrap();
        let commit = Oid::try_from("a".repeat(40)).unwrap();
        let say = |name: &str, job: &str, answer: Answer| {
            let place = crate::kinds::Place { commit: commit.clone(), tree: commit.clone(), parent: commit.clone() };
            log::Log::append(&log, 1, Event::Answered(Proof { check: Check::Test(id(name)), place, answer, inputs: None, runner: "box".into(), job: job.into(), started_ms: 1, ended_ms: 2, core_ms: 1 , tests_ms: 0 })).unwrap();
        };
        for (name, job, answer) in [("a", "whole", Answer::Passed), ("b", "whole", Answer::Passed), ("a", "part", Answer::Passed), ("c", "part", Answer::Failed)] {
            say(name, job, answer);
        }
        let asked = std::cell::RefCell::new(Vec::new());
        let words = |p: &Proof| {
            asked.borrow_mut().push(p.job.clone());
            Some("the front did not start".to_owned())
        };
        let tests: BTreeSet<TestId> = ["a", "b", "c"].map(id).into();
        let got = greens(&log::Log::after(&log, 0, usize::MAX).unwrap(), &tests, &words);
        assert_eq!(*asked.borrow(), ["whole"], "the job with a red is none, and the other is read once");
        assert!(Arc::ptr_eq(&got[&id("a")], &got[&id("b")]) && !got.contains_key(&id("c")));
    }

    #[test]
    fn reds_that_are_one_are_counted_once_among_those_without_a_cause() {
        let log = log::Rows::default();
        let hunted = |name: &str, why: String| {
            let test = TestId::try_from(["app", "front", name].map(String::from)).unwrap();
            let first_red = Oid::try_from("a".repeat(40)).unwrap();
            log::Log::append(&log, 1, Event::Hunted { test, first_red, end: Ending::Cured, guilty: None, why: Some(why) }).unwrap();
        };
        hunted("a", format!("{GREEN_ON}{}, so it was not hunted", "b".repeat(40)));
        hunted("b", format!("{GREEN_ON}{}, so it was not hunted{ONE_RED}a", "b".repeat(40)));
        let mut reds = Reds::default();
        reds.read(&log::Log::after(&log, 0, usize::MAX).unwrap());
        assert_eq!(reds.causeless(2).len(), 1);

        let (dir, path) = scratch("heads-15537");
        let oid = |c: char| Oid::try_from(c.to_string().repeat(40)).unwrap();
        let pl = |c: char, p: char| crate::kinds::Place { commit: oid(c), tree: oid(c), parent: oid(p) };
        let tid = |n: &str| TestId::try_from(["demo", "tests", n].map(String::from)).unwrap();
        let put = |log: &log::Rows, at: u64, ev: Event| log::Log::append(log, at, ev).unwrap();
        let land = |id: &str, c: char, p: char, undoes: Option<&str>, unread: bool, dangers: BTreeSet<crate::kinds::Danger>| Event::Landed(Landed { touched: crate::kinds::Touched { dangers, ..Default::default() }, undoes: undoes.map(|u| ChangeId(u.into())), unread, ..Landed::plain(ChangeId(id.into()), "ann".into(), pl(c, p), 1) });
        let ans = |t: &TestId, c: char, p: char, answer: Answer, at: u64| Event::Answered(Proof {
            check: Check::Test(t.clone()), place: pl(c, p), answer, inputs: None, runner: "local".into(), job: format!("j{at}"), started_ms: at, ended_ms: at, core_ms: 1, tests_ms: 0 });
        let (log, t_out, t_cure, t_flk) = (log::Rows::open(&path).unwrap(), tid("all"), tid("cured"), tid("flake"));
        put(&log, 10, land("init", '1', '1', None, false, BTreeSet::new()));
        put(&log, 11, Event::Listed { place: pl('1', '1'), reads: vec![(t_out.clone(), None), (t_cure.clone(), None), (t_flk.clone(), None)], guards: vec![], gone: vec![] });
        for t in [&t_out, &t_cure, &t_flk] { put(&log, 12, ans(t, '1', '1', Answer::Passed, 12)); }
        let s0 = say(&path, 20).unwrap();
        assert!(!s0.iter().any(|l| l.contains("RED: what is unread was never counted")), "{s0:?}");

        put(&log, 30, land("break-tax", '2', '1', None, false, BTreeSet::new()));
        put(&log, 31, ans(&t_out, '2', '1', Answer::Failed, 31));
        put(&log, 32, Event::Hunted { test: t_out.clone(), first_red: oid('2'), end: Ending::Held, guilty: Some(ChangeId("break-tax".into())), why: Some("red at one time only, it is asked again. The test says: FAIL".into()) });
        put(&log, 33, ans(&t_cure, '2', '1', Answer::Failed, 33));
        put(&log, 34, Event::Hunted { test: t_cure.clone(), first_red: oid('2'), end: Ending::Held, guilty: Some(ChangeId("break-tax".into())), why: Some("main does not build without it: x".into()) });
        let s1 = say(&path, 40).unwrap();
        let r_out = s1.iter().find(|l| l.starts_with("RED demo tests all:")).unwrap();
        assert!(r_out.contains("the engine is still proving it and takes it out by itself if it is proven") && !r_out.contains("author and the lead decide"), "{r_out}");
        let r_cure = s1.iter().find(|l| l.starts_with("RED demo tests cured:")).unwrap();
        assert!(r_cure.contains("its change is known and stays on main: its author and the lead decide"), "{r_cure}");

        put(&log, 50, land("undo break-tax", '3', '2', Some("break-tax"), false, BTreeSet::new()));
        put(&log, 51, Event::TakenOut { change: ChangeId("break-tax".into()), commit: oid('3'), because: crate::kinds::Because::Test(t_out.clone()), reds: vec![] });
        put(&log, 52, Event::Hunted { test: t_out.clone(), first_red: oid('2'), end: Ending::TookOut, guilty: None, why: None });
        put(&log, 55, ans(&t_out, '3', '2', Answer::Passed, 55));
        put(&log, 56, Event::Hunted { test: t_out.clone(), first_red: oid('2'), end: Ending::Cured, guilty: None, why: Some(format!("{GREEN_ON}{}, and again when asked at once: it is closed, and no cause was found", oid('3'))) });
        put(&log, 60, land("cure-it", '4', '3', None, false, BTreeSet::new()));
        put(&log, 61, ans(&t_cure, '4', '3', Answer::Passed, 61));
        put(&log, 62, Event::Hunted { test: t_cure.clone(), first_red: oid('2'), end: Ending::Cured, guilty: None, why: Some(format!("{GREEN_ON}{}, and again when asked at once: it is closed, and no cause was found", oid('4'))) });
        put(&log, 70, ans(&t_flk, '4', '3', Answer::Failed, 70));
        put(&log, 71, ans(&t_flk, '4', '3', Answer::Passed, 71));
        put(&log, 72, Event::Hunted { test: t_flk.clone(), first_red: oid('4'), end: Ending::Cured, guilty: None, why: Some(format!("{GREEN_ON}{}, and again when asked at once: it is closed, and no cause was found", oid('4'))) });
        let s2 = say(&path, 80).unwrap();
        assert!(!s2.iter().any(|l| l.contains("went red without a cause found: demo tests all") || l.contains("went red without a cause found: demo tests cured")), "{s2:?}");
        assert!(s2.iter().any(|l| l.contains("went red without a cause found: demo tests flake, 1 times within a day")), "{s2:?}");

        put(&log, 90, land("flagged", '5', '4', None, true, BTreeSet::from([crate::kinds::Danger::Deletes])));
        let s3 = say(&path, 100).unwrap();
        assert!(s3.iter().any(|l| l.contains("RED: what is unread was never counted")), "{s3:?}");

        let t_late = tid("late");
        put(&log, 110, land("late-cause", '6', '5', None, false, BTreeSet::new()));
        put(&log, 111, Event::Listed { place: pl('6', '5'), reads: vec![(t_late.clone(), None)], guards: vec![], gone: vec![] });
        put(&log, 112, ans(&t_late, '6', '5', Answer::Failed, 112));
        put(&log, 113, Event::Hunted { test: t_late.clone(), first_red: oid('6'), end: Ending::NoAnswer, guilty: None, why: None });
        put(&log, 900, ans(&t_late, '5', '4', Answer::Failed, 900));
        let mut late = Reds::default();
        late.read(&log::Log::after(&log, 0, usize::MAX).unwrap());
        assert_eq!(late.open()[0].since_ms, 112, "a hunt that asked an older head made the red look younger than it is");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn told_skips_recompute_when_only_non_red_beats_are_appended() {
        let dir = std::env::temp_dir().join(format!("told-beats-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let log_path = dir.join("proj.jsonl");
        let commit = Oid::try_from("a".repeat(40)).unwrap();
        let landed = Entry::new(
            1,
            1_700_000_000_000,
            Event::Landed(Landed { touched: crate::kinds::Touched::default(), chosen: Vec::new(), waited: Vec::new(), ..Landed::plain(ChangeId("lane/init".into()), "author-a".into(), crate::kinds::Place { commit: commit.clone(), tree: commit.clone(), parent: commit.clone() }, 1_700_000_000_000) }),
        );
        std::fs::write(&log_path, format!("{}\n", serde_json::to_string(&landed).unwrap())).unwrap();

        let first = told(&log_path, None).unwrap().expect("initial told returns Some");
        assert_eq!(first.rows.len(), 1);

        // Append 20 plain engine beats: no red, no lifecycle, no failed entry changed.
        {
            use std::io::Write;
            let mut f = std::fs::OpenOptions::new().append(true).open(&log_path).unwrap();
            for seq in 2..=21u64 {
                let beat = Entry::new(seq, 1_700_000_000_000 + seq * 1000, Event::Beat { tally: None, part: "engine".into(), round: seq, did: "tick".into(), ended: None });
                writeln!(f, "{}", serde_json::to_string(&beat).unwrap()).unwrap();
            }
        }
        assert!(
            told(&log_path, Some(first.next_seq)).unwrap().is_none(),
            "appending plain Beat rows must not force told() to clone and sort all lifecycle+failed rows"
        );

        // Appending a new Landed row MUST make told() return Some again.
        {
            use std::io::Write;
            let mut f = std::fs::OpenOptions::new().append(true).open(&log_path).unwrap();
            let landed2 = Entry::new(
                22,
                1_700_000_030_000,
                Event::Landed(Landed { touched: crate::kinds::Touched::default(), chosen: Vec::new(), waited: Vec::new(), ..Landed::plain(ChangeId("lane/next".into()), "author-a".into(), crate::kinds::Place { commit: Oid::try_from("b".repeat(40)).unwrap(), tree: commit.clone(), parent: commit }, 1_700_000_029_000) }),
            );
            writeln!(f, "{}", serde_json::to_string(&landed2).unwrap()).unwrap();
        }
        let next = told(&log_path, Some(first.next_seq)).unwrap().expect("new Landed row must invalidate told()");
        assert_eq!(next.rows.len(), 2);

        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A `Read` entry as the unread-count tests write them.
    fn unread_read(seq: u64, tip: u64) -> Entry {
        Entry::new(seq, seq, Event::Read { tip: Oid::try_from(format!("{tip:040x}")).unwrap(), by: "ann".into(), family: "f".into(), said: None , why: None})
    }

    /// Past UNREAD_CKPT_MIN of rows no reader wants, two reads among them (seq 100 and 2000).
    fn write_unread_log(log_path: &Path) {
        use std::io::Write as _;
        let mut f = std::fs::File::create(log_path).unwrap();
        let pad = "q".repeat(1400);
        for seq in 1..=3200u64 {
            let e = match seq {
                100 => unread_read(seq, 100),
                2000 => unread_read(seq, 200),
                _ => Entry::new(seq, seq, Event::Beat { tally: None, part: "behind".into(), round: seq, did: pad.clone(), ended: None }),
            };
            writeln!(f, "{}", serde_json::to_string(&e).unwrap()).unwrap();
        }
    }

    // danger: lost-data: a scan checkpoint that stales or drops wanted rows leaves the unread count short,
    // and the seats it nudges never hear what is owed
    #[cfg(target_os = "linux")]
    #[test]
    fn unread_entries_resumes_from_its_scan_checkpoint() {
        use std::io::Write as _;
        let dir = std::env::temp_dir().join(format!("heads-unread-ckpt-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let log_path = dir.join("proj.jsonl");

        write_unread_log(&log_path);
        assert!(std::fs::metadata(&log_path).unwrap().len() > UNREAD_CKPT_MIN);
        assert_eq!(unread_entries(&log_path).unwrap().len(), 2);
        assert!(log::scan_checkpoint(&log_path).is_file(), "the scan wrote no checkpoint");

        // One more read lands after the checkpoint.
        {
            let mut f = std::fs::OpenOptions::new().append(true).open(&log_path).unwrap();
            writeln!(f, "{}", serde_json::to_string(&unread_read(3201, 300)).unwrap()).unwrap();
        }

        // Evict the path from the shared cache: HEADS_CACHE_CAP other paths pushed through it after it.
        for i in 0..HEADS_CACHE_CAP {
            let _ = unread_entries(&dir.join(format!("gone-{i}.jsonl")));
        }
        let r0 = fleetd_infra::proc::thread_read_bytes().expect("rchar");
        let second = unread_entries(&log_path).unwrap();
        let spent = fleetd_infra::proc::thread_read_bytes().expect("rchar").saturating_sub(r0);
        assert_eq!(second.len(), 3, "the checkpoint's rows plus the delta's: {second:?}");
        assert!(second.iter().any(|e| e.seq == 3201), "the appended read was not scanned: {second:?}");
        assert!(spent < 512 * 1024, "a warm start of a multi-MiB log read {spent} B (must be < 512 KiB)");

        // A rewritten log is shorter than the offset the checkpoint names, so it refuses it and the scan
        // fails closed on the line it cannot read.
        std::fs::write(&log_path, "not the log it checkpointed\n").unwrap();
        assert!(unread_entries(&log_path).is_err());
        let _ = std::fs::remove_dir_all(&dir);
    }

    // danger: lost-data: a checkpoint carrying kinds this version cannot name would fail unread_entries closed
    // on every call after an upgrade that knows them, until the checkpoint file is deleted
    #[test]
    fn unread_ckpt_is_never_written_or_read_over_strange_kinds() {
        use std::io::Write as _;
        let dir = std::env::temp_dir().join(format!("heads-unread-ckpt-strange-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let log_path = dir.join("proj.jsonl");
        {
            let mut f = std::fs::File::create(&log_path).unwrap();
            let pad = "q".repeat(1400);
            for seq in 1..=3200u64 {
                let line = if seq == 7 {
                    serde_json::json!({"seq": seq, "at_ms": seq, "event": {"mystery_kind": {"x": 1}}}).to_string()
                } else {
                    serde_json::to_string(&Entry::new(seq, seq, Event::Beat { tally: None, part: "behind".into(), round: seq, did: pad.clone(), ended: None })).unwrap()
                };
                writeln!(f, "{line}").unwrap();
            }
        }
        assert!(std::fs::metadata(&log_path).unwrap().len() > UNREAD_CKPT_MIN);

        // The scan meets a kind it cannot name: the read fails closed on it, and no checkpoint is written.
        assert!(unread_entries(&log_path).is_err());
        assert!(!log::scan_checkpoint(&log_path).is_file(), "a scan over strange kinds wrote a checkpoint");

        // And a checkpoint that does carry them — written by hand, as a buggy or older build might — is refused.
        let read_to = std::fs::metadata(&log_path).unwrap().len();
        let mut file = std::fs::File::open(&log_path).unwrap();
        let (probes_head, probes_tail) = log::read_probes(&mut file, read_to).unwrap();
        let head = UnreadCkptHead {
            v: 1,
            head: probes_head,
            tail: probes_tail,
            lines: 3200,
            decoded: 0,
            passed: log::Strange::from([("mystery_kind".to_string(), 1)]),
        };
        let payload = log::scan_ckpt_payload(&head, &Vec::<Entry>::new()).unwrap();
        log::save_scan_ckpt(&log_path, &mut file, read_to, &log::fold_stamp("heads::unread"), &payload).unwrap();
        assert!(load_unread_ckpt(&log_path, &mut file).is_none(), "a checkpoint carrying strange kinds loaded");
        let _ = std::fs::remove_dir_all(&dir);
    }

    // danger: lost-data: an unread checkpoint resumed under another build would keep that build's row
    // selection — `wanted_unread`/`UNREAD_PASSES` are version-dependent — so one of other sources is refused
    #[test]
    fn unread_ckpt_names_its_build() {
        let dir = std::env::temp_dir().join(format!("heads-unread-ckpt-built-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let log_path = dir.join("proj.jsonl");

        write_unread_log(&log_path);
        assert!(std::fs::metadata(&log_path).unwrap().len() > UNREAD_CKPT_MIN);
        let whole = unread_entries(&log_path).unwrap();
        assert_eq!(whole.len(), 2);
        assert!(log::scan_checkpoint(&log_path).is_file(), "the scan wrote no checkpoint");

        // The same checkpoint under the stamp of other sources is refused, and the whole read lands on the same rows.
        let mut file = std::fs::File::open(&log_path).unwrap();
        let (offset, payload) = log::scan_ckpt(&log_path, &mut file, &log::fold_stamp("heads::unread")).unwrap();
        log::save_scan_ckpt(&log_path, &mut file, offset, "fleetd-land::heads::unread 0123456789abcdef", &payload).unwrap();
        assert!(load_unread_ckpt(&log_path, &mut file).is_none(), "a checkpoint of another program's rows loaded");
        let mut cold = 0;
        let mut rescan = CachedUnread::default();
        scan_unread(&log_path, &mut file, &mut cold, &mut rescan).unwrap();
        assert_eq!(rescan.rows, whole, "a refused checkpoint's whole read differs");

        let _ = std::fs::remove_dir_all(&dir);
    }

    // danger: lost-data: a watch resumed from a stale or torn checkpoint would say of main what it never read
    #[test]
    fn watch_resumes_from_its_scan_checkpoint() {
        use std::io::Write as _;
        let dir = std::env::temp_dir().join(format!("heads-watch-ckpt-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let log_path = dir.join("proj.jsonl");
        let oid = |s: &str| Oid::try_from(s.to_owned()).unwrap();
        let place = |commit: &str, parent: &str| Place {
            commit: oid(commit),
            tree: oid("2222222222222222222222222222222222222222"),
            parent: oid(parent),
        };
        let test_id = TestId::try_from(["part".into(), "prog".into(), "unit".into()]).unwrap();
        let write_land = |f: &mut std::fs::File, seq: u64, at_ms: u64, lane: &str, commit: &str, parent: &str| {
            let e = Entry::new(seq, at_ms, Event::Landed(Landed { chosen: Vec::new(), waited: Vec::new(), ..Landed::plain(ChangeId(lane.into()), "seat-a".into(), place(commit, parent), at_ms - 500) }));
            writeln!(f, "{}", serde_json::to_string(&e).unwrap()).unwrap();
        };
        let write_ans = |f: &mut std::fs::File, seq: u64, at_ms: u64, commit: &str, parent: &str, answer: Answer| {
            let e = Entry::new(seq, at_ms, Event::Answered(Proof {
                check: Check::Test(test_id.clone()),
                answer,
                place: place(commit, parent),
                inputs: None,
                job: format!("job_{seq}"),
                runner: "node-a".into(),
                started_ms: at_ms - 100,
                ended_ms: at_ms,
                core_ms: 100, tests_ms: 0 }));
            writeln!(f, "{}", serde_json::to_string(&e).unwrap()).unwrap();
        };
        let (c1, c2, c3, c4, p0) = (
            "1111111111111111111111111111111111111111",
            "2222222222222222222222222222222222222222",
            "3333333333333333333333333333333333333333",
            "4444444444444444444444444444444444444444",
            "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
        );
        {
            let mut f = std::fs::File::create(&log_path).unwrap();
            let pad = "q".repeat(1400);
            for seq in 1..=12000u64 {
                match seq {
                    4000 => write_land(&mut f, seq, seq * 1000, "lane/a", c1, p0),
                    4001 => write_ans(&mut f, seq, seq * 1000, c1, p0, Answer::Passed),
                    8000 => write_land(&mut f, seq, seq * 1000, "lane/b", c2, c1),
                    8001 => write_ans(&mut f, seq, seq * 1000, c2, c1, Answer::Failed),
                    11000 => write_land(&mut f, seq, seq * 1000, "lane/c", c3, c2),
                    11001 => write_ans(&mut f, seq, seq * 1000, c3, c2, Answer::Failed),
                    _ => writeln!(f, "{}", serde_json::to_string(&Entry::new(seq, seq * 1000, Event::Beat { tally: None, part: "behind".into(), round: seq, did: pad.clone(), ended: None })).unwrap()).unwrap(),
                }
            }
        }
        assert!(std::fs::metadata(&log_path).unwrap().len() > WATCH_CKPT_MIN, "fixture too small");

        // The cold read folds the whole log and leaves its checkpoint beside it, its fold ending RED: the
        // newest head's test failed and nothing has passed it since.
        let mut shown = WatchShown::default();
        show_watch(&log_path, &mut shown, 12_000_000, false, 0, None).unwrap();
        assert_eq!(shown.landed.len(), 3);
        assert_eq!(shown.head_commit, Some(oid(c3)));
        assert!(log::watch_checkpoint(&log_path).is_file(), "the watch scan wrote no checkpoint");
        assert!(!shown.reds.open.is_empty(), "the kept point did not end red");

        // The resumed fold says exactly what a fold of the whole log says.
        let fp = |s: &WatchHeads| {
            (
                s.next_seq,
                s.first_at_ms,
                s.last_at_ms,
                s.lands.landed.iter().map(|l| (l.change.clone(), l.commit.clone(), l.at_ms)).collect::<Vec<_>>(),
                s.past_pushes.clone(),
                s.behind_due_streak,
                s.reds.open(),
                s.now.commit().cloned(),
                s.behind_wait.clone(),
                s.behind_round.clone(),
                s.behind_own,
            )
        };
        let whole_fp = |file: &mut std::fs::File| {
            let mut read_to = 0;
            let mut fresh = WatchHeads::default();
            scan_delta(&log_path, file, &mut read_to, &mut fresh).unwrap();
            fp(&fresh)
        };

        // A restart resumes the checkpoint's fold: the red stays red, and only the delta's bytes are read.
        // A restart after the cache let this log go: the reading resumes from the checkpoint beside it.
        let mut file = std::fs::File::open(&log_path).unwrap();
        let r0 = fleetd_infra::proc::thread_read_bytes().expect("rchar");
        let mut shown2 = WatchShown::default();
        show_watch(&log_path, &mut shown2, 12_001_000, false, 0, None).unwrap();
        let spent = fleetd_infra::proc::thread_read_bytes().expect("rchar").saturating_sub(r0);
        assert!(spent < 512 * 1024, "a warm start of a multi-MiB log read {spent} B (must be < 512 KiB)");
        assert_eq!(shown2.landed.len(), 3, "the checkpoint's landings");
        assert_eq!(shown2.head_commit, Some(oid(c3)));
        assert!(!shown2.reds.open.is_empty(), "the resumed fold lost the red");
        let resumed = watch_cache()
            .read(&log_path, |file, read_to, state| scan_watch(&log_path, file, read_to, state), |s| fp(s))
            .unwrap();
        assert_eq!(resumed, whole_fp(&mut file), "the checkpoint's fold differs from a whole scan's");

        // One more landing and its answer land after the checkpoint: the pass greens the red, and a second
        // restart's resumed fold still says what the whole log says.
        {
            let mut f = std::fs::OpenOptions::new().append(true).open(&log_path).unwrap();
            write_land(&mut f, 12001, 12_001_000, "lane/d", c4, c3);
            write_ans(&mut f, 12002, 12_001_100, c4, c3, Answer::Passed);
        }
        // A second restart, after the cache let this log go again.
        let r0 = fleetd_infra::proc::thread_read_bytes().expect("rchar");
        let mut shown3 = WatchShown::default();
        show_watch(&log_path, &mut shown3, 12_002_000, false, 0, None).unwrap();
        let spent = fleetd_infra::proc::thread_read_bytes().expect("rchar").saturating_sub(r0);
        assert!(spent < 512 * 1024, "a warm start of a multi-MiB log read {spent} B (must be < 512 KiB)");
        assert_eq!(shown3.landed.len(), 4, "the checkpoint's landings plus the delta's");
        assert_eq!(shown3.head_commit, Some(oid(c4)), "the appended landing was not folded");
        assert!(shown3.reds.open.is_empty(), "the resumed fold kept a red the log answered");
        let resumed = watch_cache()
            .read(&log_path, |file, read_to, state| scan_watch(&log_path, file, read_to, state), |s| fp(s))
            .unwrap();
        assert_eq!(resumed, whole_fp(&mut file), "the checkpoint's fold differs from a whole scan's");

        let ckpt = log::watch_checkpoint(&log_path);
        let (offset, mut payload) = log::scan_ckpt_at(&ckpt, &log_path, &mut file, &log::fold_stamp("heads::watch")).unwrap();
        let row: &[u8] = br#""event":{"landed":{"change":"lane/a""#;
        let line = payload.iter().position(|b| *b == b'\n').unwrap() + 1;
        let plain = unpacked(&payload[line..]).expect("the state is a zstd frame");
        assert_eq!(plain.windows(row.len()).filter(|w| *w == row).count(), 1, "a landing's row is written once");
        assert!(payload.len() - line < plain.len() / 2, "the state is kept unpacked");
        payload.resize(payload.len() + (4 << 20), b' ');
        log::save_scan_ckpt_at(&ckpt, &log_path, &mut file, offset, "fleetd-land::heads::watch 0123456789abcdef", &payload).unwrap();
        assert!(std::fs::metadata(&ckpt).unwrap().len() > 4 << 20);
        let r0 = fleetd_infra::proc::thread_read_bytes().expect("rchar");
        assert!(load_watch_ckpt(&log_path, &mut file).is_none(), "a checkpoint of another program's fold loaded");
        let spent = fleetd_infra::proc::thread_read_bytes().expect("rchar").saturating_sub(r0);
        assert!(spent < 64 * 1024, "a refused checkpoint of 4 MiB was read: {spent} B");
        let mut cold = 0;
        let mut whole = WatchHeads::default();
        scan_watch(&log_path, &mut file, &mut cold, &mut whole).unwrap();
        assert_eq!(whole.lands.landed.len(), 4, "a refused checkpoint still folds the whole log");

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_whole_round_of_a_new_resident_ends_the_spell() {
        use crate::log::Log as _;
        let dir = std::env::temp_dir().join(format!("g5-heads-new-resident-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("proj.jsonl");
        let log = crate::log::Rows::open(&path).unwrap();
        let head = "b".repeat(40);
        let bad = format!("{}{head} (job ended early); falling back", behind::INCOMPLETE);
        log.append(1, Event::Beat { tally: None, part: behind::PART.into(), round: 500, did: bad, ended: None }).unwrap();
        // The resident is restarted: its rounds count from 0 again, and this one lists and ends whole.
        let did = format!("head {head}: 9 passed, 0 carried, 0 failed, 0 not answered in 10 core s; 0 due, 0 late, 0 red");
        log.append(2, Event::Beat { tally: None, part: behind::PART.into(), round: 1, did, ended: Some(crate::log::Ended { asked: 9, answered: 9 }) }).unwrap();
        drop(log);
        let mut shown = WatchShown::default();
        show_watch(&path, &mut shown, 3, false, 1, None).unwrap();
        assert!(shown.round.is_some(), "the whole round was read");
        assert_eq!(shown.round_parts_incomplete, None, "the old spell stands over a whole round");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn the_round_that_wrote_the_incomplete_beat_does_not_end_its_own_spell() {
        use crate::log::Log as _;
        let dir = std::env::temp_dir().join(format!("g5-heads-own-round-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("proj.jsonl");
        let log = crate::log::Rows::open(&path).unwrap();
        let head = "b".repeat(40);
        let bad = format!("{}{head} (job ended early); falling back", behind::INCOMPLETE);
        // The round that could not list its parts falls back, lists and ends whole inside itself.
        let did = format!("head {head}: 9 passed, 0 carried, 0 failed, 0 not answered in 10 core s; 0 due, 0 late, 0 red");
        log.append(1, Event::Beat { tally: None, part: behind::PART.into(), round: 5, did: bad, ended: None }).unwrap();
        let place = Place { commit: Oid::try_from(head.clone()).unwrap(), tree: Oid::try_from("c".repeat(40)).unwrap(), parent: Oid::try_from("d".repeat(40)).unwrap() };
        log.append(2, Event::Listed { place, reads: vec![], guards: vec![], gone: vec![] }).unwrap();
        log.append(2, Event::Beat { tally: None, part: behind::PART.into(), round: 5, did, ended: Some(crate::log::Ended { asked: 9, answered: 9 }) }).unwrap();
        drop(log);
        let mut shown = WatchShown::default();
        show_watch(&path, &mut shown, 3, false, 1, None).unwrap();
        assert!(shown.round.is_some(), "the whole round was read");
        assert_eq!(shown.round_parts_incomplete, Some((1, 1, format!("parts listing incomplete on {head} (job ended early); falling back"))), "the spell's own round does not end its spell");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn an_incomplete_beat_read_again_in_its_round_counts_no_new_round() {
        use crate::log::Log as _;
        let dir = std::env::temp_dir().join(format!("g5-heads-same-round-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("proj.jsonl");
        let log = crate::log::Rows::open(&path).unwrap();
        let head = "b".repeat(40);
        let bad = format!("{}{head} (job ended early); falling back", behind::INCOMPLETE);
        log.append(1, Event::Beat { tally: None, part: behind::PART.into(), round: 5, did: bad.clone(), ended: None }).unwrap();
        log.append(2, Event::Beat { tally: None, part: behind::PART.into(), round: 5, did: bad, ended: None }).unwrap();
        let newer = "e".repeat(40);
        let bad = format!("{}{newer} (job ended early); falling back", behind::INCOMPLETE);
        log.append(3, Event::Beat { tally: None, part: behind::PART.into(), round: 6, did: bad.clone(), ended: None }).unwrap();
        log.append(4, Event::Beat { tally: None, part: behind::PART.into(), round: 6, did: bad.clone(), ended: None }).unwrap();
        drop(log);
        let mut shown = WatchShown::default();
        show_watch(&path, &mut shown, 5, false, 1, None).unwrap();
        assert_eq!(shown.round_parts_incomplete, Some((1, 2, bad)), "two rounds in a row, each round's beat read twice");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_whole_round_on_the_old_round_number_of_a_new_resident_ends_the_spell() {
        use crate::log::Log as _;
        let dir = std::env::temp_dir().join(format!("g5-heads-epoch-whole-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("proj.jsonl");
        let log = crate::log::Rows::open(&path).unwrap();
        let head = "b".repeat(40);
        let bad = format!("{}{head} (job ended early); falling back", behind::INCOMPLETE);
        // The spell's round is kept in the checkpoint across a restart while the resident's rounds
        // count from 0 again (behind.rs `Standing::new`): a smaller round is a new start, so the new
        // resident's round that lands on the old number is never the round that wrote the beat.
        log.append(1, Event::Beat { tally: None, part: behind::PART.into(), round: 500, did: bad, ended: None }).unwrap();
        log.append(2, Event::Beat { tally: None, part: behind::PART.into(), round: 1, did: format!("{} 3", behind::WAIT), ended: None }).unwrap();
        let did = format!("head {head}: 9 passed, 0 carried, 0 failed, 0 not answered in 10 core s; 0 due, 0 late, 0 red");
        log.append(3, Event::Beat { tally: None, part: behind::PART.into(), round: 500, did, ended: Some(crate::log::Ended { asked: 9, answered: 9 }) }).unwrap();
        drop(log);
        let mut shown = WatchShown::default();
        show_watch(&path, &mut shown, 4, false, 1, None).unwrap();
        assert!(shown.round.is_some(), "the whole round was read");
        assert_eq!(shown.round_parts_incomplete, None, "a whole round of the new resident ends the spell even on the old round's number");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn an_incomplete_beat_on_the_old_round_number_of_a_new_resident_counts_a_round() {
        use crate::log::Log as _;
        let dir = std::env::temp_dir().join(format!("g5-heads-epoch-incomplete-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("proj.jsonl");
        let log = crate::log::Rows::open(&path).unwrap();
        let head = "b".repeat(40);
        let bad = format!("{}{head} (job ended early); falling back", behind::INCOMPLETE);
        log.append(1, Event::Beat { tally: None, part: behind::PART.into(), round: 500, did: bad, ended: None }).unwrap();
        // Restarted: the counter began again, so round 500 of the new resident is not the round that
        // wrote the held beat — its incomplete beat is the spell's next round, not a restatement.
        log.append(2, Event::Beat { tally: None, part: behind::PART.into(), round: 1, did: format!("{} 3", behind::WAIT), ended: None }).unwrap();
        let newer = "e".repeat(40);
        let bad = format!("{}{newer} (job ended early); falling back", behind::INCOMPLETE);
        log.append(3, Event::Beat { tally: None, part: behind::PART.into(), round: 500, did: bad.clone(), ended: None }).unwrap();
        drop(log);
        let mut shown = WatchShown::default();
        show_watch(&path, &mut shown, 4, false, 1, None).unwrap();
        assert_eq!(shown.round_parts_incomplete, Some((1, 2, bad)), "the new resident's round on the old number counts as the spell's next round");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn landings_caches_unchanged_and_appended_reads() {
        use std::io::Write as _;
        let dir = std::env::temp_dir().join(format!("heads-landings-cache-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let log_path = dir.join("proj.jsonl");

        let oid = |n: u64| Oid::try_from(format!("{n:040x}")).unwrap();
        let landed_row = |seq: u64, n: u64, name: &str| {
            Entry::new(
                seq,
                seq * 1000,
                Event::Landed(Landed {
                    touched: Touched::default(),
                    chosen: Vec::new(),
                    waited: Vec::new(),
                    ..Landed::plain(
                        ChangeId(name.into()),
                        "ann".into(),
                        Place { commit: oid(n), tree: oid(n + 1000), parent: oid(n - 1) },
                        seq * 1000,
                    )
                }),
            )
        };
        let asked_row = |seq: u64, n: u64, name: &str| {
            Entry::new(
                seq,
                seq * 1000,
                Event::Asked(crate::kinds::Change {
                    id: ChangeId(name.into()),
                    project: "proj".into(),
                    author: "ann".into(),
                    author_family: "f".into(),
                    tip: oid(n),
                    base: oid(n - 1),
                    asked_at_ms: seq * 1000,
                    read: None,
                    through: None,
                    message: None,
                    because: None,
                    request: None,
                    read_first: false, reader: None,
                }),
            )
        };

        {
            let mut f = std::fs::File::create(&log_path).unwrap();
            let pad = "p".repeat(1400);
            for seq in 1..=3200u64 {
                let e = match seq {
                    50 => asked_row(seq, 10, "lane/one"),
                    100 => landed_row(seq, 10, "lane/one"),
                    2000 => Entry::new(
                        seq,
                        seq * 1000,
                        Event::TakenOut {
                            change: ChangeId("lane/one".into()),
                            commit: oid(20),
                            because: crate::kinds::Because::Word { by: "ann".into(), why: "red".into() },
                            reds: Vec::new(),
                        },
                    ),
                    2100 => Entry::new(
                        seq,
                        seq * 1000,
                        Event::Refused { change: ChangeId("lane/two".into()), author: "dee".into(), why: Refusal::NotAllowed("its own fault".into()), legs: vec![] },
                    ),
                    _ => Entry::new(seq, seq, Event::Beat { tally: None, part: "behind".into(), round: seq, did: pad.clone(), ended: None }),
                };
                writeln!(f, "{}", serde_json::to_string(&e).unwrap()).unwrap();
            }
        }
        assert!(std::fs::metadata(&log_path).unwrap().len() > LANDINGS_CKPT_MIN);

        let first = landings(&log_path).unwrap();
        assert_eq!(first.len(), 4, "Asked + Landed + TakenOut + Refused");
        assert!(log::landings_checkpoint(&log_path).is_file(), "the scan wrote no landings checkpoint");

        // Second call on the UNCHANGED >4 MiB log must not re-read the whole file.
        let r0 = fleetd_infra::proc::thread_read_bytes().expect("rchar");
        let second = landings(&log_path).unwrap();
        let spent_unchanged = fleetd_infra::proc::thread_read_bytes().expect("rchar").saturating_sub(r0);
        assert_eq!(second, first);
        assert!(
            spent_unchanged < 64 * 1024,
            "unchanged landings() re-read {spent_unchanged} B of a >4 MiB log (must be < 64 KiB)"
        );

        // A torn trailing line without '\n' must not advance the cursor; once '\n' arrives, delta scan picks it up.
        let line_3201 = serde_json::to_string(&landed_row(3201, 30, "lane/two")).unwrap();
        {
            let mut f = std::fs::OpenOptions::new().append(true).open(&log_path).unwrap();
            write!(f, "{}", &line_3201[..line_3201.len() / 2]).unwrap();
        }
        assert_eq!(landings(&log_path).unwrap().len(), 4, "torn trailing line must not emit partial row");
        {
            let mut f = std::fs::OpenOptions::new().append(true).open(&log_path).unwrap();
            writeln!(f, "{}", &line_3201[line_3201.len() / 2..]).unwrap();
        }
        let r1 = fleetd_infra::proc::thread_read_bytes().expect("rchar");
        let third = landings(&log_path).unwrap();
        let spent_append = fleetd_infra::proc::thread_read_bytes().expect("rchar").saturating_sub(r1);
        assert_eq!(third.len(), 5, "delta scan must pick up the completed Landed row");
        assert_eq!(third[4].seq, 3201);
        assert!(
            spent_append < 64 * 1024,
            "delta landings() re-read {spent_append} B after a 1-line append (must be < 64 KiB)"
        );

        // Evict from the in-memory LRU cache to simulate a cold process restart: must resume from .landings.ckpt.
        for i in 0..HEADS_CACHE_CAP {
            let _ = landings(&dir.join(format!("gone-{i}.jsonl")));
        }
        let r2 = fleetd_infra::proc::thread_read_bytes().expect("rchar");
        let warm = landings_shared(&log_path).unwrap();
        let spent_ckpt = fleetd_infra::proc::thread_read_bytes().expect("rchar").saturating_sub(r2);
        assert_eq!(*warm, third, "checkpoint + delta must equal in-memory scan");
        assert!(
            spent_ckpt < 512 * 1024,
            "cold-cache landings() with checkpoint read {spent_ckpt} B (must be < 512 KiB)"
        );

        // A checkpoint stamped by another build is refused by its header without reading its payload.
        let ckpt = log::landings_checkpoint(&log_path);
        let mut file = std::fs::File::open(&log_path).unwrap();
        let (offset, mut payload) = log::scan_ckpt_at(&ckpt, &log_path, &mut file, &log::fold_stamp("heads::landings")).unwrap();
        payload.resize(payload.len() + (4 << 20), b' ');
        log::save_scan_ckpt_at(&ckpt, &log_path, &mut file, offset, "fleetd-land::heads::landings 0123456789abcdef", &payload).unwrap();
        let r3 = fleetd_infra::proc::thread_read_bytes().expect("rchar");
        assert!(load_landings_ckpt(&log_path, &mut file).is_none(), "checkpoint with foreign stamp must be refused");
        let spent_refused = fleetd_infra::proc::thread_read_bytes().expect("rchar").saturating_sub(r3);
        assert!(spent_refused < 64 * 1024, "refused checkpoint read {spent_refused} B");

        // A truncated/rewritten log with a corrupt landed row must rescan from byte 0 and fail closed.
        std::fs::write(&log_path, "{\"seq\":1,\"at_ms\":1,\"event\":{\"landed\":\"corrupt\"}}\n").unwrap();
        assert!(landings(&log_path).is_err(), "rewritten corrupt log must fail closed");

        let _ = std::fs::remove_dir_all(&dir);
    }

    // danger: money: a number read as another test's name would take the wrong change out of main; two names in a mixed order come back as they were, and a number that names nothing is no checkpoint.
    #[test]
    fn a_name_number_in_a_checkpoint_is_that_test_or_no_checkpoint() {
        let t = |name: &str| TestId::try_from(["part".to_owned(), "prog".into(), name.into()]).unwrap();
        let (a, b) = (t("one"), t("two"));
        let held = vec![(b.clone(), vec![a.clone(), b.clone()]), (a.clone(), vec![t("three"), b, a])];
        let written = log::names_once(|| serde_json::to_vec(&held)).unwrap();
        assert_eq!(String::from_utf8_lossy(&written).matches("two").count(), 1);
        let read = |bytes: &[u8]| log::names_once(|| serde_json::from_slice::<Vec<(TestId, Vec<TestId>)>>(bytes));
        assert_eq!(read(&written).unwrap(), held);
        assert!(read(br#"[[["part","prog","one"],[7]]]"#).is_err());
        assert!(serde_json::from_slice::<Vec<(TestId, Vec<TestId>)>>(&written).is_err(), "numbers read outside a checkpoint");
    }
}
