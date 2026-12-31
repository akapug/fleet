//! The reds that are open now, read from the log row by row while the tests run, so that no hunt waits for the end of a round.

use crate::clocks::{Clocks, LastRed};
use crate::kinds::{Answer, ChangeId, Check, Fault, Landed, Oid, Proof, TestId};
use crate::desk::branch_of;
use crate::log::{Ending, Entry, Event, Log};
use crate::said::{common, plain, reasons, Green, Reason};
use crate::seams::Red;
use crate::take_out::{has_said_all, BORN_RED, GREEN_ON, ONE_RED};
use std::cell::RefCell;
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::sync::Arc;

/// So many causes one open red is searched anew for. More, and its words are not steady enough to tell them apart.
const MOST_CAUSES: usize = 4;
/// So often the words of a head are asked for before it is left as it is.
const TRIES: u8 = 5;

/// The green lines a set of test ids holds: [Reds::new_words]'s green-side reading answers this.
type GreenLines = HashMap<TestId, Arc<Green>>;

/// What one open red has said.
#[derive(Default)]
struct Spoke {
    /// The reason of each cause it has been red for: a red that flickers between two of them is not new again.
    seen: Vec<Reason>,
    /// The newest head that was held against them.
    judged: u64,
    tries: u8,
    /// What its green run printed, asked once: words held against each other are cut by the same one.
    green: Option<Arc<Green>>,
}

/// How the last hunt of a test ended.
struct Ended {
    seq: u64,
    at_ms: u64,
    first_red: Oid,
    how: Ending,
    /// Named by it, and left on main.
    guilty: Option<ChangeId>,
    /// The last landing before it that took a change out.
    out: u64,
    /// Main does not build without the guilty one, and its author was asked for a cure. Until its branch lands again, or any
    /// change goes out, another hunt would come to the same.
    asked: bool,
    /// The head it ended on a pass of.
    passed: Option<Oid>,
    /// The test came red with its change: that says nothing of another red.
    born_red: bool,
    /// What the hunt that ended said of it.
    why: Option<String>,
}

#[derive(Default)]
pub(crate) struct Reds {
    clocks: Clocks,
    ended: HashMap<TestId, Ended>,
    out: u64,
    /// The head listed last.
    listed: Option<Oid>,
    /// The log number of main's newest head.
    newest: u64,
    /// The reds by test and commit, for their words.
    failed: HashMap<TestId, HashMap<Oid, Vec<Proof>>>,
    spoke: HashMap<TestId, Spoke>,
}

impl Reds {
    pub fn read_to(&self) -> u64 {
        self.clocks.read_to()
    }

    /// A hunt of it that began after this log number has written its end.
    pub fn ended_since(&self, test: &TestId, since: Option<u64>) -> bool {
        self.ended.get(test).is_some_and(|e| Some(e.seq) > since)
    }

    pub fn follow(&mut self, log: &dyn Log) -> Result<(), Fault> {
        self.read(&log.after(self.clocks.read_to(), usize::MAX)?);
        Ok(())
    }

    fn read(&mut self, rows: &[Entry]) {
        self.clocks.read(rows);
        for e in rows {
            if let Event::Landed(l) = &e.event {
                self.newest = self.clocks.head(&l.place.commit).unwrap_or(self.newest);
                let news = |e: &Ended| l.undoes.is_some() || e.guilty.as_ref().is_some_and(|g| branch_of(g) == branch_of(&l.change));
                self.ended.values_mut().filter(|e| e.asked && news(e)).for_each(|e| e.asked = false);
            }
            match &e.event {
                Event::Answered(p) if p.answer == Answer::Failed && !p.job.is_empty() => {
                    if let Check::Test(test) = &p.check {
                        self.failed.entry(test.clone()).or_default().entry(p.place.commit.clone()).or_default().push(p.clone());
                    }
                }
                Event::Beat { did, .. } => {
                    if let Some((test, _)) = crate::words::new_words(did) {
                        // What the hunts found so far was found for the old words.
                        self.ended.remove(&test);
                    }
                }
                Event::Landed(l) if l.undoes.is_some() => self.out = e.seq,
                Event::Listed { place, .. } => self.listed = Some(place.commit.clone()),
                Event::Hunted { test, first_red, end, guilty, why } => {
                    let asked = has_said_all(*end, why.as_deref());
                    let passed = why.as_deref().and_then(|w| w.strip_prefix(GREEN_ON)).and_then(|w| Oid::try_from(w.split(',').next()?.to_owned()).ok());
                    let ended = Ended { seq: e.seq, at_ms: e.at_ms, first_red: first_red.clone(), how: *end, out: self.out, guilty: guilty.clone(), asked, passed, born_red: why.as_deref().is_some_and(|w| w.starts_with(BORN_RED)), why: why.clone() };
                    self.ended.insert(test.clone(), ended);
                }
                _ => {}
            }
        }
    }

    /// Every test that main still has and that is red now, the ones with the fewest suspects first.
    ///
    /// Read off the clocks' own set of red tests, not off the newest listing: a round that goes in parts writes its
    /// `Event::Listed` row only after its last part (behind.rs:1167), and so a test red on a part that has already
    /// answered was left out until the round ended. A test main no longer has is out of that set too
    /// (clocks.rs:302-331), so nothing is gained by the listing here.
    pub fn open(&self) -> Vec<Red> {
        let mut open: Vec<Red> = self.clocks.red_tests().iter().filter_map(|t| self.clocks.red(t)).collect();
        open.sort_by(|a, b| (a.between.len(), &a.test).cmp(&(b.between.len(), &b.test)));
        open
    }

    /// A job that failed on the head where this red began.
    pub fn first_proof(&self, red: &Red) -> Option<&Proof> {
        self.failed.get(&red.test)?.get(&red.first_red.commit)?.first()
    }

    /// The open reds that say something else now than they did: the test, the last commit on which it was red for the old
    /// words alone, and the line it says now. Words are those of [reasons]: numbers, times, whole paths and ids are none.
    /// Only a head on which two jobs were red counts, so one odd answer starts no search.
    pub fn new_words(&mut self, words: &dyn Fn(&Proof) -> Option<String>, green: &dyn Fn(&BTreeSet<TestId>) -> GreenLines) -> Vec<(TestId, Oid, String)> {
        let open: Vec<Red> = self.open();
        let is_open: BTreeSet<&TestId> = open.iter().map(|r| &r.test).collect();
        self.failed.retain(|t, _| is_open.contains(t));
        self.spoke.retain(|t, _| is_open.contains(t));
        let mut out = Vec::new();
        // One job may hold hundreds of these: it is read once, and so is each green run.
        let printed: RefCell<HashMap<String, Option<Arc<str>>>> = RefCell::default();
        let words = |p: &Proof| printed.borrow_mut().entry(p.job.clone()).or_insert_with(|| words(p).map(|w| plain(&w).as_ref().into())).clone();
        let mut asked: Option<HashMap<TestId, Arc<Green>>> = None;
        for red in &open {
            let Some(clock) = self.clocks.of(&red.test) else { continue };
            let Some(by_commit) = self.failed.get(&red.test) else { continue };
            let oldest = clock.cuts.first().map_or(red.first_red.head, |c| c.head);
            let heads: BTreeMap<u64, &Vec<Proof>> = by_commit.iter().filter_map(|(c, p)| Some((self.clocks.head(c)?, p))).filter(|(h, _)| *h >= oldest).collect();
            let two = |p: &Vec<Proof>| p.iter().map(|p| p.job.as_str()).collect::<BTreeSet<_>>().len() > 1;
            let Some((&newest, proofs)) = heads.range(red.first_red.head + 1..).rev().find(|(_, p)| two(p)) else { continue };
            let spoke = self.spoke.entry(red.test.clone()).or_default();
            if newest <= spoke.judged {
                continue;
            }
            let green = spoke.green.get_or_insert_with(|| {
                let all = asked.get_or_insert_with(|| green(&open.iter().map(|r| r.test.clone()).collect()));
                all.get(&red.test).cloned().unwrap_or_default()
            });
            let said = |proofs: &[Proof]| {
                let jobs: BTreeMap<&str, &Proof> = proofs.iter().map(|p| (p.job.as_str(), p)).collect();
                common(jobs.into_values().take(2).filter_map(&words).flat_map(|log| reasons(&log, green, &red.test)).collect())
            };
            if spoke.seen.is_empty() {
                let began = std::iter::once(red.first_red.head).chain(clock.cuts.iter().map(|c| c.head));
                spoke.seen = began.filter_map(|h| heads.get(&h)).filter_map(|p| said(p)).collect();
            }
            let now = said(proofs).filter(|_| !spoke.seen.is_empty());
            let Some(now) = now else {
                spoke.tries += 1;
                if spoke.tries >= TRIES {
                    (spoke.judged, spoke.tries) = (newest, 0);
                }
                continue;
            };
            (spoke.judged, spoke.tries) = (newest, 0);
            // Part of what it said, or all of it and more, is no other cause.
            if spoke.seen.len() > MOST_CAUSES || spoke.seen.iter().any(|s| s.words.is_subset(&now.words) || now.words.is_subset(&s.words)) {
                continue;
            }
            let old = |p: &[Proof]| said(p).is_some_and(|r| !now.words.is_subset(&r.words));
            let Some(until) = heads.range(..newest).rev().find(|(_, p)| old(p)).and_then(|(_, p)| p.first()) else { continue };
            out.push((red.test.clone(), until.place.commit.clone(), now.line.clone()));
            spoke.seen.push(now);
        }
        out
    }

    /// Found guilty for another red of the same part, and one of the suspects of this red too: one round says whether it is the same
    /// cause, and whoever asks looks first whether it is still on main. The newest word first.
    pub fn known(&self, red: &Red, but: impl Fn(&Landed) -> bool) -> Option<Landed> {
        let others = self.ended.iter().filter(|(t, _)| **t != red.test && t.part() == red.test.part() && self.clocks.red(t).is_some());
        let mut found: Vec<(u64, &Landed)> = others.filter_map(|(_, e)| {
            let guilty = e.guilty.as_ref().filter(|_| !e.born_red)?;
            Some((e.seq, red.between.iter().rfind(|l| l.change == *guilty)?))
        }).collect();
        found.sort_by_key(|(seq, _)| std::cmp::Reverse(*seq));
        found.into_iter().map(|(_, l)| l).find(|l| !but(l)).cloned()
    }

    /// By part, the newest still-open red a hunt held for a change that said all there is, with the test it was and what
    /// it was told: another red whose one suspect is that change is the same cause, told of it with no run of its own.
    pub fn held_guilty(&self) -> HashMap<String, (TestId, ChangeId, String)> {
        let mut held: HashMap<String, (u64, TestId, ChangeId, String)> = HashMap::new();
        for (test, e) in &self.ended {
            let (Some(guilty), Some(why)) = (e.guilty.clone(), e.why.clone()) else { continue };
            if e.how != Ending::Held || !e.asked || e.born_red || !self.clocks.red(test).is_some() {
                continue;
            }
            let said = format!("{why}{}{test}", ONE_RED);
            held.entry(test.part().to_owned())
                .and_modify(|cur| {
                    if e.seq > cur.0 {
                        *cur = (e.seq, test.clone(), guilty.clone(), said.clone());
                    }
                })
                .or_insert_with(|| (e.seq, test.clone(), guilty, said));
        }
        held.into_iter().map(|(part, (_, test, guilty, said))| (part, (test, guilty, said))).collect()
    }

    pub fn last(&self, test: &TestId) -> Option<&LastRed> {
        self.clocks.of(test)?.last_red.as_deref()
    }

    /// How often it was red since its last pass, on whichever heads: one landing after the other does not begin the count anew.
    pub fn fails(&self, test: &TestId) -> u32 {
        self.clocks.of(test).map_or(0, |c| c.red_fails())
    }

    /// Whether it was red on the very head where a hunt of it proves: a pass there by luck is no cure. On a newer one it would
    /// close the red.
    pub fn is_red_where_proven(&self, red: &Red) -> bool {
        let listed = self.listed.as_ref().and_then(|c| self.clocks.head(c)).filter(|h| *h >= red.first_red.head);
        self.last(&red.test).is_some_and(|last| last.head >= listed.unwrap_or(self.newest))
    }

    /// Whether main's newest head is asked before a hunt. Not where it was red there already, nor when it passed there and came
    /// back red, nor when its change is known and stays on main.
    pub fn asks_main_first(&self, red: &Red) -> bool {
        let Some(last) = self.last(&red.test) else { return false };
        let ended = self.ended.get(&red.test).filter(|e| e.first_red == red.first_red.commit);
        last.head < self.newest && ended.is_none_or(|e| match e.how {
            Ending::Held => false,
            Ending::Cured => last.seq < e.seq,
            _ => true,
        })
    }

    /// The last hunt has said all there is to say of this red so far.
    pub fn is_told(&self, red: &Red, now_ms: u64, again_ms: u64) -> bool {
        let Some(ended) = self.ended.get(&red.test) else { return false };
        match ended.how {
            // A shaky test is named, not hunted for ever. One wrong answer makes a steady red look shaky too: where it was red
            // again and never green for so long, it is searched once more.
            Ending::Unsteady => {
                let steady = now_ms >= ended.at_ms.saturating_add(again_ms) && self.last(&red.test).is_some_and(|r| r.seq > ended.seq);
                ended.first_red == red.first_red.commit && !steady
            }
            // Its change is out, and only a head without it can say whether it is red still: a red there counts at once.
            Ending::TookOut | Ending::Cured => {
                let listed = self.listed.as_ref().and_then(|c| self.clocks.head(c)).unwrap_or(0);
                // Nor does one of a head older than the one that passed: a run of it may answer after that pass.
                let passed = ended.passed.as_ref().and_then(|c| self.clocks.head(c)).unwrap_or(0);
                let red_again = self.last(&red.test).is_some_and(|r| r.seq > ended.seq && r.head > ended.out && r.head >= passed);
                listed < ended.out || !red_again && now_ms < ended.at_ms.saturating_add(again_ms)
            }
            Ending::Held => ended.asked && ended.first_red == red.first_red.commit,
            // Red before the first change that Fleet knows, and never green since: whoever looks again finds the same.
            Ending::NoChange => red.last_green.is_none() && red.old_words.is_none() && ended.first_red == red.first_red.commit,
            _ => false,
        }
    }

    /// Its last hunt ended with no change to take out and it was never green on main since: a pass on the newest head
    /// still owes the log the row that closes it ([Engine::main_first]), or nothing ever says it is over.
    pub fn told_no_change(&self, red: &Red) -> bool {
        red.last_green.is_none()
            && red.old_words.is_none()
            && self.ended.get(&red.test).is_some_and(|e| e.how == Ending::NoChange && e.first_red == red.first_red.commit)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::kinds::{Landed, Place, Touched};
    use crate::log::Rows;

    fn oid(n: u64) -> Oid {
        Oid::try_from(format!("{:040x}", n + 1)).unwrap()
    }

    fn place(n: u64) -> Place {
        Place { commit: oid(n), tree: oid(n + 100), parent: oid(n - 1) }
    }

    /// Heads c1..c6 of main, a red of two jobs on those named, each saying `said`. The open red after the new words were
    /// looked for after each of them, and how often a new one began.
    fn told_apart(reds_at: &[(u64, &str)]) -> (Vec<String>, Oid, usize) {
        let test = serde_json::from_value::<TestId>(serde_json::json!(["app", "suite", "one_copy"])).unwrap();
        let log = Rows::default();
        let say = |e: Event| log.append(1, e).unwrap();
        for n in 1..=6 {
            let touched = Touched::default();
            say(Event::Landed(Landed { change: ChangeId(format!("c{n}")), author: "ann".into(), place: place(n), touched, chosen: vec![], asked_at_ms: 0, waited: vec![], undoes: None, unread: false, none_owed: None, reader_ms: 0, lines: None, looked_at: None }));
        }
        say(Event::Listed { place: place(6), reads: vec![(test.clone(), None)], guards: vec![], gone: vec![] });
        let words = |p: &Proof| {
            let said = reds_at.iter().find(|(n, _)| oid(*n) == p.place.commit)?.1;
            Some(format!("thread 'one_copy' (1) panicked at tests/one.rs:9:5:\n{}\n\n", said.replace("{job}", &p.job)))
        };
        let (mut reds, mut news) = (Reds::default(), 0);
        for (n, _) in reds_at {
            for job in ["a1", "b2"] {
                let job = format!("job_0123456789abcde{n}{job}");
                say(Event::Answered(Proof { check: Check::Test(test.clone()), place: place(*n), answer: Answer::Failed, inputs: None, runner: "box".into(), job, started_ms: 1, ended_ms: *n, core_ms: 1 , tests_ms: 0 }));
            }
            reds.follow(&log).unwrap();
            for (test, until, line) in reds.new_words(&words, &|_| HashMap::new()) {
                news += 1;
                say(Event::Beat { tally: None, part: "take_out".into(), round: 1, did: crate::words::say_new_words(&test, &until, &line), ended: None });
            }
            reds.follow(&log).unwrap();
        }
        let red = reds.open().remove(0);
        (red.between.iter().map(|l| l.change.0.clone()).collect(), red.first_red.commit, news)
    }

    const SEATS: &str = "copies of truthy:\n  seats/audit.rs: {job} fn truthy";
    const GATES: &str = "copies of truthy:\n  gates/alone.rs: {job} fn is_truthy";

    /// danger: revert: the red names the first culprit and its words for as long as it stays red, whatever it says later
    #[test]
    fn another_cause_is_a_new_red_with_suspects_of_its_own() {
        let (suspects, first_red, news) = told_apart(&[(2, SEATS), (3, SEATS), (5, GATES)]);
        assert_eq!((suspects, first_red, news), (vec!["c4".into(), "c5".into()], oid(5), 1));
    }

    /// danger: revert: a red that differs in a number alone starts a new search and accuses somebody else
    #[test]
    fn the_same_cause_with_other_numbers_and_ids_is_the_same_red() {
        let (suspects, _, news) = told_apart(&[(2, "3 copies after 12 ms in {job}"), (5, "4 copies after 907 ms in {job}")]);
        assert_eq!((suspects, news), (vec!["c1".into(), "c2".into()], 0));
    }

    /// danger: stuck: each flicker starts a search, and none of them ends
    #[test]
    fn a_red_that_flickers_between_two_texts_is_new_once() {
        let (_, _, news) = told_apart(&[(2, SEATS), (3, GATES), (4, SEATS), (5, GATES), (6, SEATS)]);
        assert_eq!(news, 1);
    }

    /// danger: stuck: a red of a head older than the one that passed answers late, and the cured test is searched a second time
    #[test]
    fn a_late_red_of_a_head_older_than_the_cure_is_not_red_again() {
        let test = serde_json::from_value::<TestId>(serde_json::json!(["app", "suite", "bad"])).unwrap();
        let log = Rows::default();
        let say = |e: Event| log.append(1, e).unwrap();
        for n in 1..=3 {
            let touched = Touched::default();
            say(Event::Landed(Landed { change: ChangeId(format!("c{n}")), author: "ann".into(), place: place(n), touched, chosen: vec![], asked_at_ms: 0, waited: vec![], undoes: None, unread: false, none_owed: None, reader_ms: 0, lines: None, looked_at: None }));
        }
        say(Event::Listed { place: place(3), reads: vec![(test.clone(), None)], guards: vec![], gone: vec![] });
        let red = |n: u64| {
            let check = Check::Test(test.clone());
            say(Event::Answered(Proof { check, place: place(n), answer: Answer::Failed, inputs: None, runner: "box".into(), job: "j".into(), started_ms: 1, ended_ms: 1, core_ms: 1 , tests_ms: 0 }))
        };
        red(1);
        let why = Some(format!("green once on {}, so it was not hunted", oid(3)));
        say(Event::Hunted { test: test.clone(), first_red: oid(1), end: Ending::Cured, guilty: None, why });
        let told = || {
            let mut reds = Reds::default();
            reds.follow(&log).unwrap();
            reds.is_told(&reds.open()[0], 2, 1000)
        };
        red(2);
        assert!(told(), "a red of an older head counted as red again");
        red(3);
        assert!(!told(), "red on the head it passed on, or after it, counts");
    }

    /// A head landed on main, and one of its tests answered red on it.
    fn landed_and_answered(log: &mut Rows, n: u64, test: &TestId, job: &str) {
        let touched = Touched::default();
        log.append(1, Event::Landed(Landed { change: ChangeId(format!("c{n}")), author: "ann".into(), place: place(n), touched, chosen: vec![], asked_at_ms: 0, waited: vec![], undoes: None, unread: false, none_owed: None, reader_ms: 0, lines: None, looked_at: None })).unwrap();
        let check = Check::Test(test.clone());
        log.append(1, Event::Answered(Proof { check, place: place(n), answer: Answer::Failed, inputs: None, runner: "box".into(), job: job.into(), started_ms: 1, ended_ms: 1, core_ms: 1, tests_ms: 0 })).unwrap();
    }

    /// danger: revert: a red of a round that goes in parts is hunted at once, and not when its last part ends
    #[test]
    fn a_red_of_a_head_whose_listing_has_not_come_is_hunted_at_once() {
        let test = serde_json::from_value::<TestId>(serde_json::json!(["app", "suite", "parts"])).unwrap();
        let mut log = Rows::default();
        // No `Event::Listed` row holds it: a round that goes in parts writes that row only after its last part
        // (behind.rs:1167), so the answers of the parts that came before it are the first of its reds to be read.
        landed_and_answered(&mut log, 1, &test, "job_1");
        let mut reds = Reds::default();
        reds.follow(&log).unwrap();
        let open: Vec<TestId> = reds.open().into_iter().map(|r| r.test).collect();
        assert_eq!(open, vec![test], "a red that no Listed row holds is left for the end of the round");
    }

    /// danger: revert: a test main no longer has is counted as an open red, and a hunt of it takes a landing out
    #[test]
    fn a_test_that_main_no_longer_has_is_not_counted() {
        let test = serde_json::from_value::<TestId>(serde_json::json!(["app", "suite", "gone"])).unwrap();
        let mut log = Rows::default();
        landed_and_answered(&mut log, 1, &test, "job_1");
        log.append(1, Event::Listed { place: place(1), reads: vec![(test.clone(), None)], guards: vec![], gone: vec![] }).unwrap();
        for n in 2..=4 {
            let touched = Touched::default();
            log.append(1, Event::Landed(Landed { change: ChangeId(format!("c{n}")), author: "ann".into(), place: place(n), touched, chosen: vec![], asked_at_ms: 0, waited: vec![], undoes: None, unread: false, none_owed: None, reader_ms: 0, lines: None, looked_at: None })).unwrap();
        }
        // The listing of c2 no longer holds it: it is gone from main, and an answer that came after is no red of main.
        log.append(1, Event::Listed { place: place(2), reads: vec![], guards: vec![], gone: vec![test.clone()] }).unwrap();
        let check = Check::Test(test.clone());
        log.append(1, Event::Answered(Proof { check, place: place(2), answer: Answer::Failed, inputs: None, runner: "box".into(), job: "job_2".into(), started_ms: 1, ended_ms: 1, core_ms: 1, tests_ms: 0 })).unwrap();
        let mut reds = Reds::default();
        reds.follow(&log).unwrap();
        let open: Vec<TestId> = reds.open().into_iter().map(|r| r.test).collect();
        assert!(open.is_empty(), "a test main no longer has was counted: {open:?}");
        // It came back with c3, and its listing has not come yet: it is a test of main again, and its red counts. Its
        // answer is an early one until then, held for the landing (clocks.rs:214), which is what takes it out of `gone`.
        let check = Check::Test(test.clone());
        log.append(1, Event::Answered(Proof { check, place: place(3), answer: Answer::Failed, inputs: None, runner: "box".into(), job: "job_3".into(), started_ms: 1, ended_ms: 1, core_ms: 1, tests_ms: 0 })).unwrap();
        let mut reds = Reds::default();
        reds.follow(&log).unwrap();
        let open: Vec<TestId> = reds.open().into_iter().map(|r| r.test).collect();
        assert_eq!(open, vec![test], "a test that came back was left out of the reds until its listing came");
    }
    /// danger: revert: a first complete empty listing is read as no listing at all, so a test main no longer has is
    /// still hunted, and a late answer of the head that went out opens a red of main again
    #[test]
    fn no_first_listing_then_removed() {
        let test = serde_json::from_value::<TestId>(serde_json::json!(["app", "suite", "part"])).unwrap();
        let mut log = Rows::default();
        landed_and_answered(&mut log, 1, &test, "job_1");
        let mut reds = Reds::default();
        reds.follow(&log).unwrap();
        assert_eq!(reds.open().len(), 1);
        log.append(2, Event::Landed(Landed { change: ChangeId("c2".into()), author: "ann".into(), place: place(2), touched: Touched::default(), chosen: vec![], asked_at_ms: 0, waited: vec![], undoes: None, unread: false, none_owed: None, reader_ms: 0, lines: None, looked_at: None })).unwrap();
        // behind.rs computes gone only from previously listed names, and there were none.
        log.append(3, Event::Listed { place: place(2), reads: vec![], guards: vec![], gone: vec![] }).unwrap();
        reds.follow(&log).unwrap();
        assert!(reds.open().is_empty(), "the first complete empty listing still hunts a vanished test");
        // A late red answer of the head that went out (place 1) opens nothing: main no longer has the test.
        let check = Check::Test(test.clone());
        log.append(4, Event::Answered(Proof { check, place: place(1), answer: Answer::Failed, inputs: None, runner: "box".into(), job: "job_4".into(), started_ms: 0, ended_ms: 0, core_ms: 0, tests_ms: 0 })).unwrap();
        reds.follow(&log).unwrap();
        assert!(reds.open().is_empty(), "a late red answer on the old head opened a red of main");
    }

    /// danger: revert: a slow listing must neither hide the failure on the newer landing nor blame the older one.
    #[test]
    fn a_listing_between_two_failures_keeps_only_the_newer_failure() {
        let t: TestId = serde_json::from_value(serde_json::json!(["app", "suite", "back"])).unwrap();
        for listed in [false, true] {
            let mut log = Rows::default();
            landed_and_answered(&mut log, 1, &t, "old");
            let reads = || vec![(t.clone(), None)];
            if listed {
                log.append(1, Event::Listed { place: place(1), reads: reads(), guards: vec![], gone: vec![] }).unwrap();
            }
            log.append(2, Event::Landed(Landed { change: ChangeId("c2".into()), author: "ann".into(), place: place(2), touched: Touched::default(), chosen: vec![], asked_at_ms: 0, waited: vec![], undoes: None, unread: false, none_owed: None, reader_ms: 0, lines: None, looked_at: None })).unwrap();
            landed_and_answered(&mut log, 3, &t, "new");
            let gone = if listed { vec![t.clone()] } else { vec![] };
            log.append(4, Event::Listed { place: place(2), reads: vec![], guards: vec![], gone }).unwrap();
            let mut reds = Reds::default();
            reds.follow(&log).unwrap();
            assert_eq!(reds.open().into_iter().map(|r| (r.test, r.first_red.commit)).collect::<Vec<_>>(), vec![(t.clone(), oid(3))]);
            log.append(5, Event::Listed { place: place(3), reads: reads(), guards: vec![], gone: vec![] }).unwrap();
            let check = Check::Test(t.clone());
            log.append(6, Event::Answered(Proof { check, place: place(1), answer: Answer::Failed, inputs: None, runner: "box".into(), job: "late".into(), started_ms: 1, ended_ms: 6, core_ms: 1, tests_ms: 0 })).unwrap();
            reds.follow(&log).unwrap();
            assert_eq!(reds.open().into_iter().map(|r| (r.test, r.first_red.commit)).collect::<Vec<_>>(), vec![(t.clone(), oid(3))]);
        }
    }

}
