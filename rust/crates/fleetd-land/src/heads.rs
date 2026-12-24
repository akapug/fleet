//! `fleet land heads [PROJECT|LOG]`: what the landing system knows now of one project, read from its log.

use crate::bad::Bad;
use crate::behind;
use crate::clocks::Clocks;
use crate::joined::Builds;
use crate::kinds::{Answer, Change, ChangeId, Check, Fault, Landed, Oid, Proof, TestId, Through};
use crate::log::{self, Catalog, Ending, Entry, Event, IncrementalCache, Strange};
use crate::names::Names;
use crate::project::Kept;
use crate::watch;
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::fs::File;
use std::io::{BufRead, BufReader, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::sync::OnceLock;

/// Bounded resident cache of folded `heads::say` state per landing log path.
const HEADS_CACHE_CAP: usize = 16;

struct CachedHeads {
    next_seq: u64,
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
    open: BTreeMap<ChangeId, Change>,
    head: Option<(u64, Oid)>,
    landed: u32,
    refused: u32,
    behind_beat: Option<String>,
    builds: Builds,
    last_at_ms: Option<u64>,
    verdict_landed: BTreeMap<Oid, u64>,
    verdict_head: Option<(u64, Oid)>,
    verdicts: Vec<Verdict>,
    lands: crate::lands::Lands,
}

impl Default for CachedHeads {
    fn default() -> Self {
        Self {
            next_seq: 1,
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
            open: BTreeMap::new(),
            head: None,
            landed: 0,
            refused: 0,
            behind_beat: None,
            builds: Builds::default(),
            last_at_ms: None,
            verdict_landed: BTreeMap::new(),
            verdict_head: None,
            verdicts: Vec::new(),
            lands: crate::lands::Lands::default(),
        }
    }
}

impl CachedHeads {
    fn take(&mut self, mut entry: Entry) {
        if let Event::Through { change, commit } = &entry.event {
            if let (Some(asked), Some(by)) = (self.asked_by_id.get(change), self.first_landed_by_commit.get(commit)) {
                entry.event = Event::Asked(Change {
                    through: Some(Through { change: by.clone(), commit: commit.clone() }),
                    ..asked.clone()
                });
            }
        }
        if let Event::Asked(c) = &entry.event {
            self.asked_by_id.insert(c.id.clone(), c.clone());
        }
        if let Event::Landed(l) = &entry.event {
            self.first_landed_by_commit.entry(l.place.commit.clone()).or_insert_with(|| l.change.clone());
        }
        let one = std::slice::from_ref(&entry);
        self.last_at_ms = Some(entry.at_ms);
        self.bad.read(one);
        self.builds.read(one);
        self.still.take(&entry);
        self.names.take(&entry);
        self.reds.read(one);
        self.record_verdict(&entry);
        self.lands.take(entry.clone());
        self.silent.take(&entry);
        self.unanswered.take(&entry);
        if let Some(id) = entry.event.answers() {
            self.open.remove(id);
        } else if let Event::Asked(c) = &entry.event {
            self.open.insert(c.id.clone(), c.clone());
        }
        match &entry.event {
            Event::Landed(l) => {
                self.landed += 1;
                self.head = Some((entry.seq, l.place.commit.clone()));
            }
            Event::Refused { .. } => self.refused += 1,
            Event::Beat { part, did, .. } if part == behind::PART => self.behind_beat = Some(did.clone()),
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
        out.extend(self.builds.note(now_ms, kept.map_or_else(Default::default, |k| k.door.red_flows)));
        out.extend(self.still.lines(now_ms));
        out.extend(late_from(&self.bad, &self.reds, now_ms));
        out.push(crate::unread_book::last(log, now_ms));
        out.extend(self.names.say());
        out.extend(kept.map(|k| match k.engine.out.tests_at.as_slice() {
            [] => "tests_at: not said, so a change that brings its own red test is only named".to_string(),
            at => format!("tests_at: {}", at.join(" ")),
        }));
        out.extend(
            self.behind_beat
                .as_deref()
                .filter(|did| did.starts_with(behind::NO_ROUND))
                .map(|did| format!("RED the tests behind stand still: {did}")),
        );
        out.extend(self.unanswered.say(now_ms));
        out.extend(self.bad.say(now_ms));
        let now = crate::desk::waits_on(log);
        out.extend(self.open.values().map(|c| {
            let at = now.get(&c.id.0).map_or("if nobody waits for it, enter it again".into(), |(what, since)| format!("{what}, {} s so far", now_ms.saturating_sub(*since) / 1000));
            format!("ASKED {} ({}) by {}: no answer yet; {at}", c.id.0, c.tip, c.author)
        }));
        out.extend(self.silent.lines(self.reds.clocks(), now_ms, watch::SILENT_MS).iter().map(|s| format!("SILENT {}: for {} min: {}", s.part, now_ms.saturating_sub(s.since_ms) / 60_000, s.why)));
        for red in self.reds.open() {
            let green = red.last_green.as_ref().map_or("never", short);
            let suspects: Vec<&str> = red.suspects.iter().map(|c| c.0.as_str()).collect();
            let ended = hunted(red.ended.map(|(end, _)| end), red.guilty.is_some());
            out.push(format!("RED {}: last green {green}, first red {}, suspects {}, {ended}", red.test, short(&red.first_red), suspects.join(" ")));
        }
        out
    }

    fn approx_bytes(&self) -> u64 {
        std::mem::size_of::<Self>() as u64
            + self.catalog.approx_bytes()
            + (self.asked_by_id.capacity() * std::mem::size_of::<(ChangeId, Change)>()) as u64
            + (self.first_landed_by_commit.capacity() * std::mem::size_of::<(Oid, ChangeId)>()) as u64
            + (self.open.len() * std::mem::size_of::<(ChangeId, Change)>()) as u64
            + self.names.approx_bytes()
            + self.silent.approx_bytes()
            + self.reds.approx_bytes()
            + (self.builds.line.capacity() * std::mem::size_of::<crate::log::LandedRef>()) as u64
            + (self.verdict_landed.len() * std::mem::size_of::<(Oid, u64)>()) as u64
            + (self.verdicts.capacity() * std::mem::size_of::<Verdict>()) as u64
            + self.lands.approx_bytes()
    }
}

fn heads_cache() -> &'static IncrementalCache<CachedHeads> {
    static CACHE: OnceLock<IncrementalCache<CachedHeads>> = OnceLock::new();
    CACHE.get_or_init(|| IncrementalCache::new(HEADS_CACHE_CAP, "land.heads.cache", "heads.rs:HEADS_CACHE", "heads.rs:HEADS_CACHE_CAP", CachedHeads::approx_bytes))
}

fn scan_delta(path: &Path, file: &mut File, read_to: &mut u64, state: &mut CachedHeads) -> Result<(), Fault> {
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
        let n = state.next_seq;
        let (seq, entry) = match log::whole(&line, &state.catalog, &mut |kind| log::pass(&mut state.passed, kind)) {
            Err(_) if line.contains(&0) && log::in_one_write(&mut from) => break,
            read => read.map_err(|e| fault(format!("line {n}: {e}")))?,
        };
        if seq != n {
            return Err(fault(format!("line {n} holds entry {seq}")));
        }
        if let Some(entry) = entry {
            if let Event::Listed { reads, gone, .. } = &entry.event {
                state.catalog.observe_listed(reads, gone);
            }
            state.take(entry);
        }
        state.next_seq += 1;
        *read_to += read as u64;
    }
    Ok(())
}

pub const USAGE: &str = "usage: fleet land heads [PROJECT|LOG|SETTINGS.json]\nThe head; who was named to go out and is still on main; the changes asked and not answered; every red test with the changes that can be behind it. PROJECT is this folder's when none is named; SETTINGS.json is the standing runner's: it names the log. Reads only.";

/// What `fleet land heads` reads where nothing is named: the settings of a project there, else its log alone.
pub fn of(dir: &Path, project: &str) -> PathBuf {
    let settings = dir.join(format!("{project}.json"));
    if settings.is_file() { settings } else { dir.join(format!("{project}.jsonl")) }
}

pub fn say(from: &Path, now_ms: u64) -> Result<Vec<String>, Fault> {
    let kept = if from.extension().is_some_and(|x| x == "json") { Some(Kept::read(from)?) } else { None };
    let log = kept.as_ref().map_or(from, |k| k.log.as_path());
    if !log.is_file() {
        return Err(Fault(format!("no log at {}: nothing has entered by the new landing system", log.display())));
    }
    if log.extension().is_some_and(|x| x == "zst") {
        let (rows, strange) = log::look(log)?;
        let mut state = CachedHeads::default();
        for e in rows {
            state.take(e);
        }
        return Ok(state.format(log, kept.as_ref(), now_ms, strange));
    }
    heads_cache().read(
        log,
        |file, read_to, state| scan_delta(log, file, read_to, state),
        |state| state.format(log, kept.as_ref(), now_ms, None),
    )
}

pub fn late_and_silent(log: &Path, now_ms: u64, limit_ms: u64) -> Result<(Vec<String>, Vec<watch::Silent>), Fault> {
    if log.extension().is_some_and(|x| x == "zst") {
        let (rows, _) = log::look(log)?;
        let mut state = CachedHeads::default();
        for e in rows {
            state.take(e);
        }
        return Ok((late_from(&state.bad, &state.reds, now_ms), state.silent.lines(state.reds.clocks(), now_ms, limit_ms)));
    }
    heads_cache().read(
        log,
        |file, read_to, state| scan_delta(log, file, read_to, state),
        |state| (late_from(&state.bad, &state.reds, now_ms), state.silent.lines(state.reds.clocks(), now_ms, limit_ms)),
    )
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MainSnapshot {
    pub last_at_ms: Option<u64>,
    pub verdicts: Vec<Verdict>,
    pub landed: Vec<crate::lands::Land>,
}

/// Reads main's latest timestamp, verdicts, and landings incrementally through [`heads_cache`].
/// Fails closed if the log holds an unknown event kind, matching [`log::read`].
pub fn main_snapshot(log: &Path) -> Result<MainSnapshot, Fault> {
    if log.extension().is_some_and(|x| x == "zst") {
        let rows = log::read(log)?;
        let mut state = CachedHeads::default();
        for e in rows {
            state.take(e);
        }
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

/// A test that is red now.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OpenRed {
    pub test: TestId,
    pub first_red: Oid,
    /// When that run ended.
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
    /// Failed answers on the newest head it is red on: the second, with no pass since, is a red confirmed.
    pub fails: u32,
}

#[cfg(test)]
pub(crate) fn open_reds(rows: &[Entry]) -> Vec<OpenRed> {
    let mut reds = Reds::default();
    reds.read(rows);
    reds.open()
}

/// The reds of a log, for whoever follows it: each look gives it only the new rows.
#[derive(Debug, Default)]
pub struct Reds {
    clocks: Clocks,
    /// Every red seen, by its test and first red commit: when its hunt ended last, and how.
    ends: BTreeMap<(TestId, Oid), (Ending, u64)>,
    /// The change the last hunt found guilty of a red.
    guilty: BTreeMap<(TestId, Oid), ChangeId>,
    /// What kept it on main.
    kept_by: BTreeMap<(TestId, Oid), String>,
    jobs: BTreeMap<(TestId, Oid), String>,
    landed: Vec<(u64, Oid, ChangeId)>,
    /// The commits a test gave an answer on.
    judged: BTreeSet<Oid>,
    /// When a test that is red now went red.
    red: BTreeMap<TestId, u64>,
    mended: Vec<(u64, u64)>,
}

impl Reds {
    pub fn read(&mut self, rows: &[Entry]) {
        for e in rows {
            self.clocks.read(std::slice::from_ref(e));
            match &e.event {
                Event::Hunted { test, first_red, end, guilty, why } => {
                    let of = (test.clone(), first_red.clone());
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
                Event::Shaky { test, commit } => drop(self.ends.entry((test.clone(), commit.clone())).or_insert((Ending::Unsteady, e.at_ms))),
                Event::Answered(_) | Event::PassedBatch(_) => e.event.for_each_proof(|Proof { check, answer, place, job, .. }| {
                    let Check::Test(test) = check else { return };
                    if answer == Answer::Failed {
                        self.jobs.entry((test.clone(), place.commit.clone())).or_insert(job);
                    }
                    if matches!(answer, Answer::Passed | Answer::Failed) {
                        self.judged.insert(place.commit);
                    }
                    self.turned(&[test], e.at_ms);
                }),
                // An answer that came before its commit counts from here on, and a pass moves on to a head by itself.
                Event::Landed(_) | Event::Listed { .. } => {
                    if let Event::Landed(l) = &e.event {
                        self.landed.push((e.seq, l.place.commit.clone(), l.change.clone()));
                    }
                    let all: Vec<TestId> = self.clocks.all().filter(|(t, c)| c.first_red().is_some() != self.red.contains_key(*t)).map(|(t, _)| t.clone()).collect();
                    self.turned(&all, e.at_ms);
                }
                _ => {}
            }
        }
    }

    /// Keeps when each test went red, and what a red that is over lasted.
    fn turned(&mut self, tests: &[TestId], at_ms: u64) {
        for test in tests {
            match (self.clocks.of(test).and_then(|c| c.first_red()), self.red.contains_key(test)) {
                (Some(red), false) => drop(self.red.insert(test.clone(), red.at_ms)),
                (None, true) => self.mended.extend(self.red.remove(test).map(|since| (since, at_ms))),
                _ => {}
            }
        }
    }

    /// The tests that were red and green on one commit: that commit, and when that was found.
    pub fn shaky(&self) -> impl Iterator<Item = (&TestId, &Oid, u64)> {
        self.ends.iter().filter(|(_, (end, _))| *end == Ending::Unsteady).map(|((test, commit), (_, at))| (test, commit, *at))
    }

    /// Whether a test gave its answer on this commit.
    pub fn judged(&self, commit: &Oid) -> bool {
        self.judged.contains(commit)
    }

    /// Every red that is over: from when to when.
    pub fn mended(&self) -> &[(u64, u64)] {
        &self.mended
    }

    pub(crate) fn clocks(&self) -> &Clocks {
        &self.clocks
    }

    pub(crate) fn approx_bytes(&self) -> u64 {
        (self.ends.len() * std::mem::size_of::<((TestId, Oid), (Ending, u64))>()
            + self.guilty.len() * std::mem::size_of::<((TestId, Oid), ChangeId)>()
            + self.kept_by.len() * std::mem::size_of::<((TestId, Oid), String)>()
            + self.jobs.len() * std::mem::size_of::<((TestId, Oid), String)>()
            + self.landed.capacity() * std::mem::size_of::<(u64, Oid, ChangeId)>()
            + self.judged.len() * std::mem::size_of::<Oid>()
            + self.red.len() * std::mem::size_of::<(TestId, u64)>()
            + self.mended.capacity() * std::mem::size_of::<(u64, u64)>()) as u64
    }

    pub fn open(&self) -> Vec<OpenRed> {
        let open = self.clocks.all().filter_map(|(test, clock)| {
            let red = clock.first_red()?;
            let green = clock.last_green.as_ref();
            let from = green.map_or(0, |g| g.head);
            let of = (test.clone(), red.commit.clone());
            // A hunt asks older heads too, and so finds that the red it began with is older: its end is this red's end. Green
            // since then, and the first red stands behind the head it hunted from: that is another red.
            let same = |c: &Oid| *c == red.commit || self.landed.iter().any(|(seq, commit, _)| commit == c && *seq >= red.head);
            let end = self.ends.iter().filter(|((t, c), _)| t == test && same(c)).max_by_key(|(_, (_, at_ms))| *at_ms);
            Some(OpenRed {
                test: test.clone(),
                first_red: red.commit.clone(),
                since_ms: red.at_ms,
                last_green: green.map(|g| g.commit.clone()),
                suspects: self.landed.iter().filter(|(seq, ..)| *seq > from && *seq <= red.head).map(|(.., c)| c.clone()).collect(),
                job: self.jobs.get(&of).cloned().unwrap_or_default(),
                ended: end.map(|(_, ended)| *ended),
                guilty: end.and_then(|(of, _)| self.guilty.get(of).cloned()),
                kept_by: end.and_then(|(of, _)| self.kept_by.get(of).cloned()),
                fails: clock.red_fails(),
            })
        });
        open.collect()
    }
}

/// The one line a red's own job says is wrong, its numbers folded so two reds of one cause read as one. None: its words are
/// not to be had there, or they name no single cause.
pub fn red_says(words: &str, test: &TestId) -> Option<String> {
    crate::said::common(crate::said::reasons(words, test)).map(|reason| reason.line)
}

/// Up to `few` of these landed changes whose files the folded failure `line` names, the likeliest by the names their changed
/// lines share with it: the ones whose paths it names first, then by rarest shared name. Indexes into `suspects`.
pub fn named_by(line: &str, suspects: &[&Landed], trees: &dyn crate::take_out::Trees, few: usize) -> Vec<usize> {
    use crate::said::{faults, likeliest, names, names_a_file_of};
    let all: Vec<usize> = (0..suspects.len()).collect();
    let (touch, rest): (Vec<usize>, Vec<usize>) = all.into_iter().partition(|&n| names_a_file_of(line, &suspects[n].touched.paths));
    let said = names(&faults(line));
    let lines = |n: usize| trees.lines(suspects[n]);
    if touch.is_empty() {
        likeliest(&said, rest.into_iter().map(|n| (n, lines(n))), few, false)
    } else {
        likeliest(&said, touch.into_iter().map(|n| (n, lines(n))), few, true)
    }
}

/// What main was from one moment until the next: how many of its tests were red, and its newest commit a test had answered on.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Verdict {
    pub at_ms: u64,
    pub commit: Oid,
    pub red: usize,
}

/// Every verdict on main that a log holds, the oldest first.
pub fn verdicts(rows: &[Entry]) -> Vec<Verdict> {
    let (mut reds, mut landed) = (Reds::default(), BTreeMap::new());
    let mut head: Option<(u64, &Oid)> = None;
    let mut out: Vec<Verdict> = Vec::new();
    for e in rows {
        reds.read(std::slice::from_ref(e));
        let of = match &e.event {
            Event::Landed(l) => {
                landed.insert(&l.place.commit, e.seq);
                &l.place.commit
            }
            Event::Answered(proof) => &proof.place.commit,
            Event::PassedBatch(batch) => &batch.place.commit,
            _ => continue,
        };
        if reds.judged(of) {
            head = head.max(landed.get(of).map(|seq| (*seq, of)));
        }
        let Some((_, commit)) = head else { continue };
        if out.last().is_none_or(|v| v.commit != *commit || v.red != reds.red.len()) {
            out.push(Verdict { at_ms: e.at_ms, commit: commit.clone(), red: reds.red.len() });
        }
    }
    out
}

/// A bad change is out of main, or its red is cured, within this time. After it a person hears of it.
const LATE_MS: u64 = 3_600_000;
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
        let kept = [r.guilty.map(|c| c.0), r.kept_by].into_iter().flatten().map(|s| format!(": {s}")).collect::<String>();
        (r.since_ms, format!("{} is red on main for {} min since {}, {}{kept}", r.test, age(r.since_ms), short(&r.first_red), hunted(r.ended.map(|(end, _)| end), named)))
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

pub fn hunted(end: Option<Ending>, named: bool) -> &'static str {
    match end {
        None => "still hunted",
        Some(Ending::TookOut) => "a change went out for it",
        Some(Ending::Cured) => "it passed again when it was hunted",
        Some(Ending::Unsteady) => "shaky: red and green on one head, nobody is accused",
        Some(Ending::NoChange) => "a true red, and no change turns it green",
        Some(Ending::Held) if !named => "another red hides whose change it is, and nobody is named: a person looks",
        Some(Ending::Held) => "its change is known and stays on main: its author and the lead decide",
        Some(Ending::NoAnswer) => "the last hunt got no answer",
    }
}

fn short(o: &Oid) -> &str {
    o.as_str().get(..10).unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::kinds::{Landed, Place, Touched};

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
            let e = Entry::new(seq, at_ms, Event::Landed(Landed {
                change: ChangeId(lane.into()),
                author: "seat-a".into(),
                place: place(commit, parent),
                touched: Touched::default(),
                chosen: Vec::new(),
                asked_at_ms: at_ms - 500,
                waited: Vec::new(),
                undoes: None,
            }));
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
                core_ms: 100,
            }));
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
                        Event::Beat { part: "behind".into(), round: seq, did: pad.clone(), ended: None },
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
        let expected_verdicts = verdicts(&rows);
        let snap = main_snapshot(&log_path).expect("final snapshot");
        assert_eq!(snap.last_at_ms, rows.last().map(|e| e.at_ms));
        assert_eq!(snap.verdicts, expected_verdicts);
        assert_eq!(snap.landed, expected_lands.landed);

        let _ = std::fs::remove_dir_all(&dir);
    }

    // danger: false-green: verdicts() and main_snapshot() miss a head turning judged when its passing tests arrive in PassedBatch
    #[test]
    fn verdicts_and_main_snapshot_advance_on_passed_batch_in_mixed_log() {
        use crate::kinds::{ChangeId, Landed, Place, Touched};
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
                Entry::new(2, 1001, Event::Landed(Landed { change: ChangeId("lane/legacy".into()), author: "a".into(), place: place(c1, c0), touched: Touched::default(), chosen: vec![t1.clone()], asked_at_ms: 900, waited: vec![], undoes: None })),
                Entry::new(3, 1002, Event::Answered(Proof { check: Check::Test(t1.clone()), place: place(c1, c0), answer: Answer::Passed, inputs: Some("d1".into()), runner: "box".into(), job: "j1".into(), started_ms: 1001, ended_ms: 1002, core_ms: 10 })),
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
                    Event::Landed(Landed { change: ChangeId("lane/compact".into()), author: "b".into(), place: place(c2, c1), touched: Touched::default(), chosen: vec![t1.clone(), t2.clone()], asked_at_ms: 1900, waited: vec![], undoes: None }),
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

        let rows = log::read(&log_path).unwrap();
        let vs = verdicts(&rows);
        assert_eq!(vs.len(), 2, "head 2 must produce a verdict on PassedBatch: {vs:?}");
        assert_eq!(vs[0].commit, oid(c1));
        assert_eq!(vs[1].commit, oid(c2));
        assert_eq!(vs[1].red, 0);

        let snap = main_snapshot(&log_path).unwrap();
        assert_eq!(snap.verdicts, vs, "main_snapshot must match verdicts() on mixed long+short log");
        assert_eq!(snap.landed.len(), 2);

        let _ = std::fs::remove_dir_all(&dir);
    }
}
