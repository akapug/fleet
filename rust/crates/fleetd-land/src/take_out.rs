//! D. One red test, few suspects: the change behind it goes out alone, and nobody else.
//!
//! It starts on the red itself, never on a timer, and it runs ONE test, always fresh:
//!   1. The same test again on the same commit, and on its last green. A pass on the first is an unsteady test and accuses
//!      nobody; that is the most frequent end, so it is asked before any search is paid for.
//!      The same round asks the head without each change that the red's own words name ([NAMED_FIRST]), and main right after
//!      each of them landed (on a head newer than the first red also right before it, and some commits since): where that
//!      alone is the proof, nothing is searched. A name is no proof, and a wrong one costs its runs and no round.
//!   2. The search. With few suspects, the head without each of them, all at once: one round, and each pass already is the
//!      evidence a take-out needs. With many, the commits main itself had, some at a time: fewer builds, more rounds. What
//!      costs is a build, not a run: so every hunt works on the head the standing runner built last, and of the heads that
//!      tell two suspects apart it asks a built one, else the one that the other hunts ask as well.
//!      What the test can reach orders the suspects. It never clears a change: when no suspect answers, every change is one.
//!      One suspect, as when a change's own chosen test is red, needs no search at all.
//!   3. With `own_heads`, the main heads can finish first: all passes on two boxes right before a single break,
//!      the same red from there on, and no later landing named as a possible cure. Otherwise the trial decides.
//!      The confirmation on that head: red as it is, green without the guilty change. Red without it as well: something
//!      else breaks the test too, also when it landed after this red. Then the search goes on up to the newest head with
//!      the first one away, and they go out together: green without all of them, still red without any smaller lot of them.
//!      Only that makes a [Guilt], and only a [Guilt] takes a change out. When there are more causes than one red may take
//!      out, nobody goes and those that were found are named.
//!
//! Most bad landings had no test that could see them. So there is a second door, [by_word_read_first]: a person, a seat or an alarm names
//! the change and says why. No search and no test; the same way out of main and the same row to its author.
//!
//! An answer that is missing accuses nobody. A take-out is never taken out. Every number is the project's ([Settings]).

use crate::danger::Pattern;
use crate::engine::Named;
use crate::enter_merge::Merger;
use crate::joined::{wait_confirm_head, Builds, Confirm};
use crate::kinds::{Answer, Because, ChangeId, Check, Entered, Fault, Landed, Oid, Place, Proof, Refusal, TestId, Touched};
use crate::log::{Ending, Entry, Event, Log, Rows};
use crate::said::{common, reasons, wrote, Green, Reason};
use crate::seams::{Ask, Cure, Enter, For, Listed, Red, Run, Since, Time};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::path::Path;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

const HOUR_MS: u64 = 3_600_000;

/// A row from further ahead was written by a clock that stood wrong: it holds nothing until that time comes by itself.
fn in_the_hour(at_ms: u64, now_ms: u64) -> bool {
    at_ms.abs_diff(now_ms) < HOUR_MS
}

/// The project's numbers. There is no default here: they come from its settings or the part does not start.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Settings {
    /// Fresh runs that must all be red on a head, before the search and again at the confirmation.
    pub red_runs: usize,
    /// Fresh runs that must all pass on the last green commit.
    pub green_runs: usize,
    /// Fresh runs that must all pass on the newest head without the guilty change.
    pub cure_runs: usize,
    /// Race the trial tree against the actual heads bracketing a landing. Off on older project files.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub own_heads: bool,
    /// Up to this many suspects, the head without each of them is asked at once.
    pub each_at_once: usize,
    /// Above it, this many of main's own commits are asked in one round.
    pub commits_a_round: usize,
    /// How often an ask nobody answered is asked again.
    pub ask_again: usize,
    /// The most changes one red may take out (each breaks the test by itself).
    pub guilty_a_red: usize,
    /// The most changes taken out in an hour. Over it the lead decides.
    pub out_an_hour: usize,
    /// The most test time one red may cost.
    pub core_ms_a_red: u64,
    /// Over this one run is stopped and has no answer.
    pub wall_ms: u64,
    /// The paths that hold the project's tests and nothing of its product. A change that brought a red test goes out only when the
    /// test passes with its own product files taken back, so without these none goes out that way.
    #[serde(default)]
    pub tests_at: Vec<String>,
    /// The two reds of every proof began at least this long after each other.
    #[serde(default = "ten_minutes")]
    pub apart_ms: u64,
    /// Paths under which no machine takes a change out: what adds or edits a file there may have run in production.
    #[serde(default)]
    pub leave: Vec<Pattern>,
    /// By itself it takes out only what came in by `fleet land enter`. What came onto main another way is named and stays.
    #[serde(default)]
    pub only_asked: bool,
    /// The project's command that prints the commit that is live, asked when a take-out is told. Empty: nothing is said of it.
    #[serde(default)]
    pub live_at: Vec<String>,
}

fn ten_minutes() -> u64 {
    600_000
}

/// Commits D needs that main never had.
pub trait Trees: Send + Sync {
    fn place(&self, commit: &Oid) -> Result<Place, Fault>;
    /// The commit head with these landed changes taken back, the newest first.
    fn without(&self, head: &Place, out: &[&Landed]) -> Result<Made, Fault>;
    /// The commit `older` with `one` laid over it (the mirror of [Self::without]).
    fn with(&self, _older: &Place, _one: &Landed) -> Result<Made, Fault> {
        Ok(Made::Clash(Vec::new()))
    }
    /// The commit of this change with every file it touched as before it, but for those at these paths. None: it touched no other
    /// file, or none of these.
    fn tests_alone(&self, one: &Landed, tests_at: &[String]) -> Result<Option<Place>, Fault>;
    /// Whether this change touched at least one file under `tests_at` and no product files outside it.
    fn only_tests(&self, _one: &Landed, _tests_at: &[String]) -> Result<bool, Fault> {
        Ok(false)
    }
    /// The lines this change added and took away. None: not known here.
    fn lines(&self, _change: &Landed) -> Option<String> {
        None
    }
    /// A guess from the trees alone at which of these landings, oldest first, was the first to hold this test. It names
    /// nobody: it only says which heads are listed first. None: they do not tell.
    fn born(&self, _came: &[Landed], _test: &TestId) -> Option<usize> {
        None
    }
}

type One = Arc<Mutex<Option<Arc<HashSet<TestId>>>>>;
const KEPT: usize = 32;

/// The lists of tests that searches asked for, by commit. One list is a build of the whole project, and its answer does not
/// change, so it is asked once for all searches. A search that wants one that is on its way waits for it.
#[derive(Default)]
pub struct Lists(Mutex<HashMap<Oid, One>>);

impl Lists {
    pub fn has(&self, commit: &Oid, test: &TestId, list: impl FnOnce() -> Result<Vec<Listed>, Fault>) -> Result<bool, Fault> {
        let one = {
            let mut all = self.0.lock().unwrap_or_else(PoisonError::into_inner);
            // An engine runs for days and one list is some MB: the lot is dropped, and the trees make it cheap to ask again.
            if all.len() >= KEPT && !all.contains_key(commit) {
                all.clear();
            }
            all.entry(commit.clone()).or_default().clone()
        };
        let mut one = one.lock().unwrap_or_else(PoisonError::into_inner);
        if let Some(tests) = &*one {
            return Ok(tests.contains(test));
        }
        let tests: HashSet<TestId> = list()?.into_iter().map(|l| l.test).collect();
        Ok(one.insert(Arc::new(tests)).contains(test))
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Made {
    Place(Place),
    /// Later changes stand on it: these paths do not come apart.
    Clash(Vec<String>),
}

/// Whether a test can reach what a change touched. None is "unknown", and then the change is a suspect.
pub trait Reach: Send + Sync {
    fn reaches(&self, test: &TestId, touched: &Touched) -> Option<bool>;
}

/// The evidence that lets a change go out: on ONE head, the test failed every time, and on that head without these changes it
/// passed every time; and main was red with them in two jobs, on two boxes, at two times. It can not be built from anything less.
#[derive(Debug)]
pub struct Guilt {
    out: Vec<Landed>,
    test: TestId,
    /// The head of those red proofs.
    red_on: Oid,
}

impl Guilt {
    fn proven(test: &TestId, out: Vec<Landed>, as_it_is: &[Proof], without: &[Proof], twice: &Twice, one_place: bool) -> Option<Self> {
        let all = |ps: &[Proof], a: Answer| !ps.is_empty() && ps.iter().all(|p| p.answer == a && p.place == ps[0].place && p.check == Check::Test(test.clone()));
        let two_jobs = |ps: &[Proof]| ps.iter().filter(|p| !p.job.is_empty()).map(|p| p.job.as_str()).collect::<BTreeSet<_>>().len() >= 2;
        let takes_out = out.iter().any(|c| c.undoes.is_some());
        (!out.is_empty() && !takes_out && not_the_box(as_it_is, without) && twice.holds(&out) && all(as_it_is, Answer::Failed) && all(without, Answer::Passed) && (!one_place || two_jobs(without)))
            .then(|| Self { out, test: test.clone(), red_on: as_it_is[0].place.commit.clone() })
    }
}

/// Red with these changes on main in two jobs, on two boxes (or on the sole registered box), one at least so long after the other.
struct Twice(Vec<ChangeId>);

impl Twice {
    fn holds(&self, out: &[Landed]) -> bool {
        self.0.len() == out.len() && out.iter().all(|l| self.0.contains(&l.change))
    }
    fn shown(reds: &[Proof], out: &[Landed], apart_ms: u64, one_place: bool) -> Option<Self> {
        let two = |a: &Proof, b: &Proof| {
            a.job != b.job
                && (one_place || box_of(&a.runner).zip(box_of(&b.runner)).is_some_and(|(a, b)| a != b))
                && a.started_ms.abs_diff(b.started_ms) >= apart_ms
        };
        reds.iter().any(|a| reds.iter().any(|b| two(a, b))).then(|| Self(out.iter().map(|l| l.change.clone()).collect()))
    }
}

/// Where the log has this test red on main with all of these on it. A job without a name can not be told from another one.
fn reds(rows: &[Entry], test: &TestId, out: &[ChangeId]) -> Vec<Proof> {
    let line: BTreeMap<&Oid, usize> = rows.iter().filter_map(|e| if let Event::Landed(l) = &e.event { Some(&l.place.commit) } else { None }).enumerate().map(|(n, c)| (c, n)).collect();
    let came = |c: &ChangeId| landed(rows, c).and_then(|l| line.get(&l.place.commit).copied());
    let Some(from) = out.iter().map(came).collect::<Option<Vec<usize>>>().and_then(|all| all.into_iter().max()) else { return Vec::new() };
    let red = |p: &&Proof| p.answer == Answer::Failed && p.check == Check::Test(test.clone()) && !p.job.is_empty() && line.get(&p.place.commit).is_some_and(|n| *n >= from);
    rows.iter().filter_map(|e| if let Event::Answered(p) = &e.event { Some(p) } else { None }).filter(red).cloned().collect()
}

/// What a runner is called that does not say on which box it ran.
pub(crate) const UNKNOWN_BOX: [&str; 2] = ["fab", "unknown"];

/// The box a runner ran on: "rooms:X" and "X" are one box; an unnamed or unknown runner is none.
pub(crate) fn box_of(runner: &str) -> Option<&str> {
    let on = runner.rsplit(':').next().unwrap_or_default();
    (!on.is_empty() && !UNKNOWN_BOX.contains(&on)).then_some(on)
}

/// All repeats of one head can be one job on one box, so any number of them says no more about the box than one. Red and green
/// on the same box, or red on two boxes, is about the change.
pub(crate) fn not_the_box(red: &[Proof], green: &[Proof]) -> bool {
    let red: BTreeSet<&str> = red.iter().filter_map(|p| box_of(&p.runner)).collect();
    red.len() > 1 || green.iter().filter_map(|p| box_of(&p.runner)).any(|b| red.contains(b))
}

/// How a hunt ended, with what it cost.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Hunt {
    pub end: End,
    pub proofs: Vec<Proof>,
    pub rounds: usize,
    /// The line of the red that was hunted. None: its words were not to be had.
    pub says: Option<String>,
    /// Who it is came from asks of this red alone, and of nobody that follows it.
    pub by_itself: bool,
    /// How many landings back on main a back-probed guilty change lay. None for ordinary hunts.
    pub back: Option<usize>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum End {
    /// Out of main. together: earlier changes without which the test passes as well; it fails only with both.
    Out { changes: Vec<ChangeId>, together: Vec<ChangeId> },
    Unsteady,
    /// The newest head passes: somebody was faster.
    Cured,
    /// Red already at its last green, or no change flips it.
    NoChange,
    /// The guilty change is known and stays on main. Its author and the lead are paged.
    Held { change: ChangeId, why: Hold },
    /// Main was red before for another reason, and that hides whose this one is. It begins with [HIDDEN]. Nobody is named.
    Hidden(String),
    /// Not enough answers. Asked again; nobody is accused.
    Open(String),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Hold {
    /// It takes another change out itself.
    IsATakeOut,
    Clash(Vec<String>),
    /// This many went out in the last hour already.
    HourIsFull(usize),
    /// Main was red with it at one time only. It is asked again after so many ms, and goes when it is red then too.
    RedOnce(u64),
    /// It needs somebody's word ([crate::kinds::Danger::needs_a_word]), or takes one with it that does. It begins with [ASKS_A_WORD].
    AsksAWord(String),
    /// Main does not build without it: later changes stand on it, though the text comes apart. It begins with [NO_BUILD].
    NoBuild(String),
    /// Its change brought the test, and it has never been green: the author is told, and it stays. It begins with [BORN_RED].
    BornRed(String),
}

/// So begins what is said of a test that was red from the change that brought it on.
pub const BORN_RED: &str = "it has never been green";

/// So begins what is said of a guilty change that main does not build without.
pub const NO_BUILD: &str = "main does not build without it";

/// So begins what is said of a guilty change that no machine takes out.
pub const ASKS_A_WORD: &str = "it goes out only by somebody's word";

/// Stands in the reason of a change that a key of the project's row leaves on main.
pub const BY_ROW: &str = "(engine.out.";

impl Settings {
    /// Why this project's row leaves the change on main, whatever a red proves of it. None: the row says nothing of it.
    pub(crate) fn by_row(&self, l: &Landed) -> Option<String> {
        let under = |p: &&String| crate::danger::any(&self.leave, &BTreeSet::from([(*p).clone()]));
        if let Some(path) = l.touched.paths.iter().find(under) {
            return Some(format!("adds or edits {path}, which may have run in production: this project leaves it on main {BY_ROW}leave)"));
        }
        (self.only_asked && l.by_hand()).then(|| format!("was merged by hand, not by fleet land enter, and this project takes out by itself only what came in that way {BY_ROW}only_asked)"))
    }

    /// Why no machine takes the change out.
    pub(crate) fn stays(&self, l: &Landed) -> Option<String> {
        l.touched.needs_a_word().map(str::to_owned).or_else(|| self.by_row(l))
    }
}

/// So begins what is said of a suspect red at one time only, awaiting its second proof before take-out.
pub const RED_ONCE: &str = "red at one time only, it is asked again";

/// So begins what is said of a proven guilty change held only by the hourly take-out bound.
pub const HOUR_IS_FULL: &str = "it waits, ";

/// Whether a held hunt is still waiting on the engine's own next step (the second failure after `apart_ms`, or
/// the hourly take-out window opening) and will take the change out by itself if proven, rather than leaving it
/// on main for its author and the lead.
pub fn engine_still_proving(end: Ending, why: Option<&str>) -> bool {
    end == Ending::Held && why.is_some_and(|w| [RED_ONCE, HOUR_IS_FULL].iter().any(|s| w.starts_with(s)))
}

/// Whether a held hunt actually proved its named change guilty (not a single-run `RedOnce`, pre-proof `Clash`, or `IsATakeOut`).
pub(crate) fn proved_held(end: Ending, why: Option<&str>) -> bool {
    end == Ending::Held && why.is_some_and(|w| [NO_BUILD, ASKS_A_WORD, HOUR_IS_FULL].iter().any(|s| w.starts_with(s)))
}

/// The word that is asked for, where `one` needs it and goes for `guilty`.
pub(crate) fn asks_a_word(guilty: &ChangeId, one: &Landed, why: &str) -> String {
    let who = if one.change == *guilty { guilty.0.clone() } else { format!("{} goes out only with {}, which", guilty.0, one.change.0) };
    format!("{ASKS_A_WORD}: {who} {why}. Next: enter its cure, or fleet land undo {} WHY", guilty.0)
}

/// So begins what is said of a guilty change that later ones stand on, before the files they clash in.
pub const NOT_ALONE: &str = "it does not come out alone: ";

/// What the author of a guilty change that stays is asked for.
pub fn say_repairs(author: &str) -> String {
    format!("So {author} repairs it: a cure on top of main, handed in like any change")
}

/// So begins what is said of a red whose change another red hides.
pub const HIDDEN: &str = "main was red for another reason before";
/// Behind it stands the line of the red that was hunted.
pub const SAYS: &str = " The test says: ";

/// A red that ended on one pass says so with the head it passed on: a red of an older head says nothing new.
pub const GREEN_ON: &str = "green once on ";
/// Ends the why of a red that is one with another of its head: they are counted once, as the one it names.
pub(crate) const ONE_RED: &str = "; one red with ";

/// The hunt that ended so has said all there is: another one would come to the same until a cure is handed in.
pub fn has_said_all(end: Ending, why: Option<&str>) -> bool {
    end == Ending::Held && why.is_some_and(|w| [NO_BUILD, HIDDEN, ASKS_A_WORD, BORN_RED].iter().any(|s| w.starts_with(s)))
}

pub struct Blame<'a> {
    pub set: Settings,
    pub run: &'a dyn Run,
    /// Whether a test is there at all on a place.
    pub has: &'a (dyn Fn(&Place, &TestId) -> Result<bool, Fault> + Sync),
    pub trees: &'a dyn Trees,
    pub reach: &'a dyn Reach,
    pub enter: &'a dyn Enter,
    pub log: &'a dyn Log,
    pub time: &'a dyn Time,
    /// One for all that take changes out of this main.
    pub going: &'a Going,
}

/// The changes that are on their way out of main, the first first. Of two hunts that each found one half of the same pair, the
/// later one proves that its test is red without the change of the earlier one too.
#[derive(Debug, Default)]
pub struct Going {
    now: Mutex<(u64, Vec<(u64, Oid)>)>,
}

/// These changes are on their way out until this is dropped.
pub struct Leaving<'a> {
    going: &'a Going,
    mine: u64,
    /// On their way before these, by landing commit.
    before: BTreeSet<Oid>,
}

impl Going {
    pub fn begin<'l>(&self, out: impl IntoIterator<Item = &'l Landed>) -> Leaving<'_> {
        let mut now = self.held();
        now.0 += 1;
        let mine = now.0;
        let before = now.1.iter().map(|(_, commit)| commit.clone()).collect();
        now.1.extend(out.into_iter().map(|l| (mine, l.place.commit.clone())));
        Leaving { going: self, mine, before }
    }

    fn held(&self) -> MutexGuard<'_, (u64, Vec<(u64, Oid)>)> {
        self.now.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

/// So often main is looked at before one proof goes because others went out behind it. Then the proof is made again.
const LOOKS_FOR_AN_UNDO: u8 = 2;

/// A change after the first red can still be part of the failure on the head we proved.
/// Only a landing known to be later than that proof head was absent from the trial.
fn newer(rows: &[Entry], head: &Oid, l: &Landed) -> bool {
    let at = |commit: &Oid| landings(rows).find(|(_, x)| &x.place.commit == commit).map(|(seq, _)| seq);
    at(head).zip(at(&l.place.commit)).is_some_and(|(proof, landed)| landed > proof)
}

impl Drop for Leaving<'_> {
    fn drop(&mut self) {
        self.going.held().1.retain(|(n, _)| *n != self.mine);
    }
}

/// Why a proof is too old, in words: what went out after its head, or what is on its way.
fn moved(gone: &[Landed], going: &[Landed], one_place: bool) -> String {
    let names = |all: &[Landed]| all.iter().map(|l| l.change.0.as_str()).collect::<Vec<_>>().join(", ");
    match (gone.is_empty(), going.is_empty()) {
        (false, _) => format!("another change went out meanwhile ({})", names(gone)),
        (true, false) => format!("another search was taking a change out ({})", names(going)),
        (true, true) => {
            if one_place {
                "main was not red with it in two jobs, or another search had it by the hand".to_owned()
            } else {
                "main was not red with it on two boxes, or another search had it by the hand".to_owned()
            }
        }
    }
}

/// What the runs of one place say together.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Said {
    Pass,
    Fail,
    Both,
    Nothing,
}

pub(crate) fn said(proofs: &[Proof]) -> Said {
    let has = |a: Answer| proofs.iter().any(|p| p.answer == a);
    match (has(Answer::Passed), has(Answer::Failed)) {
        (true, true) => Said::Both,
        _ if proofs.is_empty() || proofs.iter().any(|p| matches!(p.answer, Answer::NotAnswered(_))) => Said::Nothing,
        (true, false) => Said::Pass,
        _ => Said::Fail,
    }
}

/// What a streaming slice of slots already says, or None while more answers can still change it.
fn group_said(slots: &[Option<Proof>]) -> Option<Said> {
    let has_pass = slots.iter().any(|p| matches!(p, Some(p) if p.answer == Answer::Passed));
    let has_fail = slots.iter().any(|p| matches!(p, Some(p) if p.answer == Answer::Failed));
    if has_pass && has_fail {
        return Some(Said::Both);
    }
    if slots.iter().any(Option::is_none) {
        return None;
    }
    if slots.is_empty() || slots.iter().any(|p| matches!(p, Some(p) if matches!(p.answer, Answer::NotAnswered(_)))) {
        return Some(Said::Nothing);
    }
    Some(if has_pass { Said::Pass } else { Said::Fail })
}

fn any_passed(slots: &[Option<Proof>]) -> bool {
    slots.iter().any(|p| matches!(p, Some(p) if p.answer == Answer::Passed))
}

fn collect_done(slots: &[Option<Proof>]) -> Vec<Proof> {
    slots.iter().filter_map(Clone::clone).collect()
}

pub(crate) enum Stop {
    End(End),
    Fault(Fault),
}
impl From<Fault> for Stop {
    fn from(f: Fault) -> Self {
        Self::Fault(f)
    }
}
impl From<End> for Stop {
    fn from(e: End) -> Self {
        Self::End(e)
    }
}

/// A candidate bisection split point offered to a shared-head coordinator (`BisectPick`).
#[derive(Debug, Clone)]
pub(crate) struct BisectPoint {
    pub index: usize,
    pub place: Place,
    pub liked: (bool, u32),
    pub dist_from_mid: usize,
}

/// Outcome of asking whether main still has a red before a round or before a take-out.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum StillRed {
    /// Still red on the confirmation head (or no newer head to check): proceed. The newest head where a look saw it red alone.
    Red(Option<Oid>),
    /// Passed or disappeared on the confirmation head: cured, stop and do not take out. The head, where it passed.
    Cured(Option<Oid>),
    /// Main needs no search of it, said by the look before a round: cured, and this is what is written down of it.
    Spared(String),
    /// A head at or after `N0` stayed unanswered past the type-check wall: do not take out; leave the red open.
    TimedOut(String),
}

/// Coordinates bisection probes across concurrent hunts so overlapping spans pick a shared head without costing
/// any hunt more than one extra bisection step.
pub(crate) trait BisectPick: Send + Sync {
    /// How many more jobs may run now.
    fn room(&self) -> usize;
    /// What the test said on this head while it followed another search.
    fn known(&self, test: &TestId, commit: &Oid) -> Option<Proof>;
    fn pick(&self, test: &TestId, wall_ms: u64, candidates: Vec<BisectPoint>) -> Result<Vec<(usize, Proof)>, Fault>;
    /// Asked before a further round (`paced = true`) or right before a take-out (`paced = false`), where what landed may have
    /// cured it ([AtPush]) or another change went out behind the proof.
    fn still_red(&self, red: &Red, paced: bool) -> Result<StillRed, Fault>;
    /// The same before a further round, asked while `round` asks its runs and not before them. A look that does not say red
    /// calls off what the round has sent, and one that is still out when the round ends is called off itself. `proves`: a change
    /// may go on what the round says, so the look is asked alone: red there, the push is held against that newer head.
    fn beside(&self, red: &Red, proves: bool, round: &mut dyn FnMut()) -> Result<StillRed, Fault>;
    /// Anchors at the current newest landing index `n0` and waits (bounded by the engine's type-check wall) for a
    /// confirmation head. Returns `Ok(None)` when the log has no landings yet.
    fn wait_confirm_head(&self) -> Result<Option<Confirm>, Fault>;
    /// The newest head from this one on that has built by now. None: none has.
    fn built_since(&self, since: &Oid) -> Result<Option<Confirm>, Fault>;
    /// The last red that a look at this test alone gave, if none has seen it green since.
    fn seen_red(&self, test: &TestId) -> Option<Proof>;
}

/// Smallest integer `k` such that `2^k >= n` (`ceil(log2(n))`), with `0` for `n <= 1`.
pub(crate) fn ceil_log2(n: usize) -> usize {
    if n <= 1 { 0 } else { (usize::BITS - (n - 1).leading_zeros()) as usize }
}

/// Valid split points from sorted `points` that cost this hunt at most one extra bisection step (both locally and
/// over the whole bisection from `initial_points`), staying within the middle half when `points.len() >= 4`.
/// Returns `(point_value, distance_from_optimal_mid_index)`.
pub(crate) fn bisect_window(points: &[usize], initial_points: usize, steps_done: usize) -> Vec<(usize, usize)> {
    let m = points.len();
    if m == 0 {
        return Vec::new();
    }
    let mid = m / 2;
    let opt_total = ceil_log2(initial_points + 1);
    let rem_budget = (opt_total + 1).saturating_sub(steps_done + 1);
    let step_cap = ceil_log2((m + 1).div_ceil(2)) + 1;
    let max_after = rem_budget.min(step_cap);
    let (lo, hi) = if m < 4 { (0, m - 1) } else { (m / 4, m - 1 - m / 4) };
    let mut out: Vec<(usize, usize)> = (lo..=hi)
        .filter(|&idx| {
            let worst_suspects = (idx + 1).max(m - idx);
            ceil_log2(worst_suspects) <= max_after
        })
        .map(|idx| (points[idx], idx.abs_diff(mid)))
        .collect();
    if out.is_empty() {
        out.push((points[mid], 0));
    }
    out
}

/// So many of those that a red's words name are asked in the opening round.
const NAMED_FIRST: usize = 3;

/// Older depths (landings back) probed at once when a test-only landing is red from its first day.
const BACK_DEPTHS: [usize; 4] = [16, 64, 256, 1024];

fn landings_back_words(n: usize) -> String {
    let noun = if n == 1 { "landing" } else { "landings" };
    format!("{n} {noun} back")
}

/// Slots in one streamed round, indexed by the number of landings on main. Never include
/// synthetic trial slots, even when their tree happens to match a head of main.
struct OwnHeads {
    slots: BTreeMap<usize, Vec<usize>>,
    suspects: Vec<usize>,
    blocked: BTreeSet<usize>,
    /// Last parent slot -> earlier slot on that head. The broker runs them on different boxes.
    split: BTreeMap<usize, usize>,
}

/// One red on the bench.
struct Case<'a> {
    part: &'a Blame<'a>,
    red: &'a Red,
    /// Optional shared-head bisection coordinator; None runs the single-red midpoint path.
    picker: Option<&'a dyn BisectPick>,
    /// Who says before a round whether main still has this red; it stays where the picker does not.
    looks: Option<&'a dyn BisectPick>,
    /// Every job holds this red's test and no other.
    alone: bool,
    /// Who it is came from asks of this red alone, and of nobody that follows it.
    by_itself: bool,
    by_heads: bool,
    /// The changes that can be behind it: those of the red, and later ones when something else broke the test after it.
    between: Vec<Landed>,
    /// Main after 0, 1, 2, ... of the changes between.
    heads: Vec<Place>,
    pre_first: Option<Place>,
    /// Where everything is proven: the newest head the standing runner listed, for it is built already and all hunts share it;
    /// before the first listing, the newest one.
    head: Option<Place>,
    /// Heads that are built, and the place of each head of main in its line.
    built: BTreeSet<Oid>,
    line: BTreeMap<Oid, usize>,
    /// Changes whose take-out is between as well: no suspects, and absent from every tree that is asked.
    gone: BTreeSet<ChangeId>,
    proofs: Vec<Proof>,
    rounds: usize,
    /// Heads of main where it was red alone in this hunt: the proofs' own, and those of the looks.
    red_on: BTreeSet<Oid>,
    /// Places already proven `Said::Fail` in a solo round of this hunt (skipped if asked again).
    solo_red: BTreeSet<Oid>,
    /// By tree: the two boxes that say it does not build, or None where nobody can say so.
    unbuilt: BTreeMap<Oid, Option<[Proof; 2]>>,
    /// Why the red that is hunted is red. A red that says something else tells nothing of it. None: its words are not to be had,
    /// and each red counts.
    says: Option<Reason>,
    /// What the hunted test printed where it passed, asked once: every red of this hunt is cut by the same one.
    green: std::sync::OnceLock<Arc<Green>>,
    /// The head on which the look at main passed, where that ended the hunt. The pass itself is no row of the log.
    green_on: Option<Oid>,
    /// What the look beside a round said of a red that it spared, where that ended the hunt.
    spared: Option<String>,
    /// The hunt ended open, and not for want of a good search: a head's type check hit the wall, or others went out each time the
    /// change was to be proven. A search made again alone would only say the same later.
    search_is_good: bool,
    /// Incremental `Builds` reader used only in standalone `Blame::hunt` (when `self.looks` is `None`).
    builds: Option<Builds>,
    /// Test-only landing laid over older heads via `Trees::with` during a back-probed hunt.
    overlay: Option<Landed>,
    /// Synthetic commits produced by `Trees::with` whose answers stay inside this hunt (never logged to main / clocks).
    overlay_commits: BTreeSet<Oid>,
}

impl Blame<'_> {
    /// Finds the guilty change and takes it out.
    pub fn hunt(&self, red: &Red) -> Result<Hunt, Fault> {
        self.hunt_with_picker(red, None)
    }

    /// Finds the guilty change using an optional shared-head bisection coordinator across concurrent reds.
    pub(crate) fn hunt_with_picker(&self, red: &Red, picker: Option<&dyn BisectPick>) -> Result<Hunt, Fault> {
        let settle = |case: &mut Case<'_>| match case.settle() {
            Ok(e) | Err(Stop::End(e)) => Ok(e),
            Err(Stop::Fault(f)) => Err(f),
        };
        let mut case = self.case_with(red, picker);
        let mut end = settle(&mut case)?;
        // A shared search that names nobody may have been led by a neighbour in its jobs: the search is made again with
        // every job this red's alone, and that one says how it ended.
        if picker.is_some() && !case.search_is_good && matches!(end, End::Open(_) | End::Hidden(_) | End::Unsteady) {
            let mut again = self.case_with(red, None);
            again.alone = true;
            again.looks = picker;
            again.solo_red = case.solo_red;
            end = settle(&mut again)?;
            again.proofs.splice(0..0, std::mem::take(&mut case.proofs));
            again.rounds += case.rounds;
            case = again;
        }
        if matches!(end, End::NoChange) {
            case.probe_before_first()?;
        }
        let back = case.back_landings(&end);
        let says = case.says.map(|s| s.line);
        match case.spared.take().filter(|_| end == End::Cured) {
            Some(why) => {
                let row = Event::Hunted { test: red.test.clone(), first_red: red.first_red.commit.clone(), end: Ending::Cured, guilty: None, why: Some(why) };
                self.log.append(self.time.now_ms(), row)?;
            }
            None if case.by_heads && matches!(end, End::Out { .. }) => {
                let why = Some(back.map_or_else(|| BY_HEADS.to_owned(), |n| format!("{BY_HEADS} ({})", landings_back_words(n))));
                self.log.append(self.time.now_ms(), Event::Hunted { test: red.test.clone(), first_red: red.first_red.commit.clone(), end: Ending::TookOut, guilty: None, why })?;
            }
            None => self.ended_on(red, &end, says.as_deref(), case.green_on.as_ref(), back)?,
        }
        Ok(Hunt { end, proofs: case.proofs, rounds: case.rounds, says, by_itself: case.alone || case.by_itself, back })
    }

    /// Writes down how it ended: a red without this row is still hunted.
    pub(crate) fn ended(&self, red: &Red, end: &End, says: Option<&str>) -> Result<(), Fault> {
        self.ended_on(red, end, says, None, None)
    }

    pub(crate) fn ended_on(&self, red: &Red, end: &End, says: Option<&str>, green_on: Option<&Oid>, back: Option<usize>) -> Result<(), Fault> {
        let how = match end {
            End::Out { .. } => Ending::TookOut,
            End::Cured => Ending::Cured,
            End::Unsteady => Ending::Unsteady,
            End::NoChange => Ending::NoChange,
            End::Held { .. } | End::Hidden(_) => Ending::Held,
            End::Open(_) => Ending::NoAnswer,
        };
        let (guilty, why) = match end {
            End::Open(why) | End::Hidden(why) => (None, Some(why.clone())),
            End::Held { change, why } => (Some(change.clone()), Some(match why {
                Hold::IsATakeOut => "it takes another change out itself".to_owned(),
                Hold::Clash(paths) => if paths.is_empty() { "later landings of its lane stand on it".to_owned() } else { format!("{NOT_ALONE}{}", paths.join(" ")) },
                Hold::HourIsFull(n) => format!("{HOUR_IS_FULL}{n} went out within the hour"),
                Hold::RedOnce(_) => RED_ONCE.to_owned(),
                Hold::AsksAWord(why) | Hold::NoBuild(why) | Hold::BornRed(why) => why.clone(),
            })),
            End::Out { .. } => (None, back.map(landings_back_words)),
            End::Cured => (None, green_on.map(|head| format!("{GREEN_ON}{head}"))),
            _ => (None, None),
        };
        // Its author reads for which red it was named, and how many landings back a back-probed change lay.
        let why = if guilty.is_some() {
            why.map(|why| {
                let back = back.map_or_else(String::new, |n| format!(" ({})", landings_back_words(n)));
                let says = says.map_or_else(String::new, |line| format!(".{SAYS}{line}"));
                format!("{why}{back}{says}")
            })
        } else {
            why
        };
        let row = Event::Hunted { test: red.test.clone(), first_red: red.first_red.commit.clone(), end: how, guilty, why };
        self.log.append(self.time.now_ms(), row).map(drop)
    }

    fn case<'a>(&'a self, red: &'a Red) -> Case<'a> {
        self.case_with(red, None)
    }

    fn case_with<'a>(&'a self, red: &'a Red, picker: Option<&'a dyn BisectPick>) -> Case<'a> {
        Case { part: self, red, picker, looks: picker, alone: false, by_itself: false, by_heads: false, between: red.between.clone(), head: None, built: BTreeSet::new(), line: BTreeMap::new(), heads: Vec::new(), pre_first: None, gone: BTreeSet::new(), proofs: Vec::new(), rounds: 0, red_on: BTreeSet::new(), solo_red: BTreeSet::new(), unbuilt: BTreeMap::new(), says: None, green: std::sync::OnceLock::new(), green_on: None, spared: None, search_is_good: false, builds: None, overlay: None, overlay_commits: BTreeSet::new() }
    }

    fn green_runs(&self) -> usize {
        if self.run.one_place() { self.set.green_runs.max(2) } else { self.set.green_runs }
    }

    fn cure_runs(&self) -> usize {
        if self.run.one_place() { self.set.cure_runs.max(2) } else { self.set.cure_runs }
    }

    /// Whether these may go out together for this red, asked now: a guilty change with the later ones that stand on it.
    pub fn may_go(&self, red: &Red, out: &[Landed], head: &Place, without: &Place) -> Result<bool, Fault> {
        let mut case = self.case(red);
        let mut asked = || {
            let mut places = vec![head.clone(); self.set.red_runs];
            places.extend(vec![without.clone(); self.cure_runs()]);
            let proofs = case.ask_solo(&places)?;
            let (as_it_is, cured) = proofs.split_at(self.set.red_runs);
            let as_it_is = case.elsewhere(as_it_is, cured)?;
            let twice = case.twice(out, head)?;
            Ok(Guilt::proven(&red.test, out.to_vec(), &as_it_is, cured, &twice, self.run.one_place()).is_some())
        };
        match asked() {
            Ok(yes) => Ok(yes && self.out_this_hour()? + out.len() <= self.set.out_an_hour),
            Err(Stop::End(_)) => Ok(false),
            Err(Stop::Fault(f)) => Err(f),
        }
    }

    /// What makes a proof on the head `since` too old: the others that went out after it and after `seen`, the head of the last
    /// red look, and those still on main that were on their way out before these.
    fn went_since(rows: &[Entry], since: &Oid, seen: Option<&Oid>, leaving: &Leaving) -> (Vec<Landed>, Vec<Landed>) {
        let after = rows.iter().rev().filter_map(|e| if let Event::Landed(l) = &e.event { Some((e.seq, l)) } else { None }).take_while(|(_, l)| l.place.commit != *since && Some(&l.place.commit) != seen);
        let out = after.filter_map(|(seq, l)| taken_by(rows, seq, l).cloned()).collect();
        let on_main = leaving.before.iter().filter_map(|commit| landed_at(rows, commit)).filter(|l| !is_gone(rows, l)).collect();
        (out, on_main)
    }

    /// The newest head of main where this test passed, if every head it is red on is older: main has cured it.
    pub(crate) fn cured_on(&self, red: &Red) -> Result<Option<Oid>, Fault> {
        let rows = self.log.after(0, usize::MAX)?;
        let check = Check::Test(red.test.clone());
        let failed: BTreeSet<&Oid> = rows.iter().filter_map(|e| if let Event::Answered(p) = &e.event { (p.answer == Answer::Failed && p.check == check).then_some(&p.place.commit) } else { None }).collect();
        let newest = landings(&rows).rev().map(|(_, l)| &l.place.commit).find(|c| **c == red.first_red.commit || failed.contains(c));
        Ok(newest.and_then(|red_on| passed_after(&rows, &red.test, red_on)))
    }

    /// Where nobody can say, it can.
    pub(crate) fn can_reach(&self, red: &Red, l: &Landed) -> bool {
        self.reach.reaches(&red.test, &l.touched) != Some(false)
    }

    /// Whether a proof on this head still holds for all that the test can reach.
    pub fn holds(&self, red: &Red, since: &Oid, leaving: &Leaving) -> Result<bool, Fault> {
        let rows = self.log.after(0, usize::MAX)?;
        let (out, on_main) = Self::went_since(&rows, since, None, leaving);
        Ok(!out.iter().chain(&on_main).any(|l| self.can_reach(red, l) && !newer(&rows, since, l)))
    }

    /// How long until a second red of this test on main says more than the first one did. 0: ask now.
    pub fn again_in_ms(&self, red: &Red, out: &[ChangeId]) -> Result<u64, Fault> {
        let reds = reds(&self.log.after(0, usize::MAX)?, &red.test, out);
        Ok(reds.iter().map(|p| p.started_ms).min().map_or(0, |first| first.saturating_add(self.set.apart_ms).saturating_sub(self.time.now_ms())))
    }

    /// Changes that went out for a test in the last hour.
    fn out_this_hour(&self) -> Result<usize, Fault> {
        let now = self.time.now_ms();
        let on_a_test = |e: &Event| matches!(e, Event::TakenOut { because: Because::Test(_), .. });
        Ok(self.log.after(0, usize::MAX)?.iter().filter(|e| on_a_test(&e.event) && in_the_hour(e.at_ms, now)).count())
    }

    /// How long until another change may go out for a test. 0: now.
    pub fn room_in_ms(&self) -> Result<u64, Fault> {
        let now = self.time.now_ms();
        let on_a_test = |e: &Event| matches!(e, Event::TakenOut { because: Because::Test(_), .. });
        let rows = self.log.after(0, usize::MAX)?;
        let mut until: Vec<u64> = rows.iter().filter(|e| on_a_test(&e.event) && in_the_hour(e.at_ms, now)).map(|e| e.at_ms.saturating_add(HOUR_MS)).collect();
        until.sort_unstable_by(|a, b| b.cmp(a));
        // With room for n, the n-th newest has to be an hour old. No room at all never frees.
        Ok(match self.set.out_an_hour {
            0 => HOUR_MS,
            n => until.get(n - 1).map_or(0, |end| end - now),
        })
    }

    /// Out on evidence, and never more in an hour than the project allows. `ask`: whether main has the red still, asked again
    /// where a landing since may be its cure ([AtPush]). `red_on`: every head of main where it was seen red.
    fn take_out(&self, guilt: &Guilt, by_heads: bool, red_on: BTreeSet<Oid>, ask: Option<&mut AskMain<'_>>) -> Result<(), Stop> {
        let hour = self.out_this_hour()?;
        match guilt.out.first() {
            Some(c) if hour + guilt.out.len() > self.set.out_an_hour => {
                Err(End::Held { change: c.change.clone(), why: Hold::HourIsFull(hour) }.into())
            }
            _ => {
                let because = Because::Test(guilt.test.clone());
                if let Some((c, why)) = guilt.out.iter().find_map(|c| Some((c, self.set.stays(c)?))) {
                    return Err(End::Held { change: c.change.clone(), why: Hold::AsksAWord(asks_a_word(&c.change, c, &why)) }.into());
                }
                let mut at_push = ask.map(|ask| AtPush::new(&guilt.test, red_on, self.log, self.time, ask)).transpose()?;
                if let Some(push) = &mut at_push {
                    push.by_heads = by_heads;
                }
                out_of_main(&guilt.out, &because, self.enter, self.log, at_push.as_mut())
            }
        }
    }
}

fn keep(out: &mut Vec<Landed>, end: &mut End, stays_in: impl Fn(&ChangeId) -> bool) {
    out.retain(|l| stays_in(&l.change));
    if let End::Out { changes, .. } = end {
        changes.retain(&stays_in);
    }
}

fn is_mine(out: &[Landed], l: &Landed) -> bool {
    out.iter().any(|o| o.place.commit == l.place.commit)
}

/// The newest landing of it is no longer on main.
pub(crate) fn is_out(rows: &[Entry], change: &ChangeId) -> bool {
    landed(rows, change).is_some_and(|l| is_gone(rows, &l))
}

/// This very landing is no longer on main. A newer one of the same name, its cure, says nothing of it.
pub(crate) fn is_gone(rows: &[Entry], l: &Landed) -> bool {
    undoes_of(rows, l).next().is_some()
}

/// The commits that took this very landing out.
fn undoes_of<'r>(rows: &'r [Entry], l: &'r Landed) -> impl Iterator<Item = &'r Landed> {
    let of = move |(seq, x): &(u64, &Landed)| x.undoes.as_ref() == Some(&l.change) && taken_by(rows, *seq, x).is_some_and(|t| t.place.commit == l.place.commit);
    landings(rows).skip_while(move |(_, x)| x.place.commit != l.place.commit).filter(of).map(|(_, x)| x)
}

fn landings(rows: &[Entry]) -> impl DoubleEndedIterator<Item = (u64, &Landed)> {
    rows.iter().filter_map(|e| if let Event::Landed(l) = &e.event { Some((e.seq, l)) } else { None })
}

/// The newest head of main after this one where the log has the test green.
fn passed_after(rows: &[Entry], test: &TestId, since: &Oid) -> Option<Oid> {
    let check = Check::Test(test.clone());
    let passed: BTreeSet<&Oid> = rows
        .iter()
        .filter_map(|e| match &e.event {
            Event::Answered(p) => (p.answer == Answer::Passed && p.check == check).then_some(&p.place.commit),
            Event::PassedBatch(b) => b.tests.iter().any(|item| item.test == *test).then_some(&b.place.commit),
            _ => None,
        })
        .collect();
    // Older logs have a commit twice: the first row is its place.
    let mut seen = BTreeSet::new();
    let line: Vec<&Oid> = landings(rows).map(|(_, l)| &l.place.commit).filter(|c| seen.insert(*c)).collect();
    let from = line.iter().position(|c| *c == since)?;
    line[from + 1..].iter().rev().find(|c| passed.contains(**c)).map(|c| (*c).clone())
}

pub(crate) fn landed(rows: &[Entry], change: &ChangeId) -> Option<Landed> {
    landings(rows).rev().find(|(_, l)| l.change == *change).map(|(_, l)| l.clone())
}

/// The landing that this undo, the row `seq`, took out: the newest one before it. A branch whose landing stands lands under a
/// new name (branch~2), so there is never an older one beside it.
fn taken_by<'r>(rows: &'r [Entry], seq: u64, undo: &Landed) -> Option<&'r Landed> {
    landings(rows).rev().find(|(n, l)| *n < seq && l.undoes.is_none() && Some(&l.change) == undo.undoes.as_ref()).map(|(_, l)| l)
}

fn landed_at(rows: &[Entry], commit: &Oid) -> Option<Landed> {
    rows.iter().rev().find_map(|e| match &e.event {
        Event::Landed(l) if l.place.commit == *commit => Some(l.clone()),
        _ => None,
    })
}

/// Later landings of the same lane still on main after `l`, newest first, excluding `excluding`.
pub(crate) fn same_lane_after<'a>(rows: &'a [Entry], l: &Landed, excluding: &[&Landed]) -> Vec<&'a Landed> {
    let lane = crate::desk::branch_of(&l.change);
    let landed: Vec<&Landed> = landings(rows).map(|(_, x)| x).collect();
    let Some(at) = landed.iter().rposition(|x| x.place.commit == l.place.commit) else { return Vec::new() };
    landed[at + 1..]
        .iter()
        .rev()
        .copied()
        .filter(|later| {
            later.undoes.is_none()
                && crate::desk::branch_of(&later.change) == lane
                && !is_gone(rows, later)
                && !excluding.iter().any(|e| e.place.commit == later.place.commit)
        })
        .collect()
}

/// Whether main has the red still, and the head it was answered on, where one was. An end: nothing goes.
pub(crate) type AskMain<'f> = dyn FnMut() -> Result<Option<Oid>, Stop> + 'f;

/// How often main is asked at the push of one take-out. What may be the cure and lands after that is asked by the
/// next search: nothing goes over it.
pub(crate) const ASKS_AT_THE_PUSH: u8 = 2;

/// Where a change is WIDE: so many files that nearly every landing touches one of them, and one that does says
/// nothing.
pub(crate) const WIDE: usize = 32;

/// The newest of what main took since the red was seen that may be its cure: of the lane of `of`, in a file of the
/// red itself (`own`: the test's, or one the compiler names), or in a file that `of` touched.
pub(crate) fn may_be_the_cure<'a>(since: &'a [Since], own: &dyn Fn(&BTreeSet<String>) -> bool, of: &Landed) -> Option<&'a Since> {
    let lane = crate::desk::branch_of(&of.change);
    let wide = of.touched.paths.len() >= WIDE;
    since.iter().find(|s| {
        s.change.as_ref().is_some_and(|c| crate::desk::branch_of(c) == lane) || own(&s.paths) || (!wide || s.author.as_deref() == Some(of.author.as_str())) && !s.paths.is_disjoint(&of.touched.paths)
    })
}

/// A take-out for a test, held at its push against what main took since the test was last seen red: what was
/// decided on an older main is not carried out on a newer one without a look.
pub(crate) struct AtPush<'a> {
    test: &'a TestId,
    red_on: Oid,
    log: &'a dyn Log,
    time: &'a dyn Time,
    /// Asks main's newest head.
    ask: &'a mut AskMain<'a>,
    asks: u8,
    by_heads: bool,
}

impl<'a> AtPush<'a> {
    /// Held against the newest of the heads where the test was seen red: a look that said red after the proof has answered for
    /// all that landed up to its own head.
    pub(crate) fn new(test: &'a TestId, red_on: impl IntoIterator<Item = Oid>, log: &'a dyn Log, time: &'a dyn Time, ask: &'a mut AskMain<'a>) -> Result<Self, Fault> {
        let rows = log.after(0, usize::MAX)?;
        let red_on = red_on.into_iter().max_by_key(|c| landings(&rows).position(|(_, l)| l.place.commit == *c)).ok_or_else(|| Fault("a take-out for a test that was seen red nowhere".into()))?;
        Ok(Self { test, red_on, log, time, ask, asks: 0, by_heads: false })
    }

    fn say(&self, did: String) -> Result<(), Fault> {
        self.log.append(self.time.now_ms(), Event::Beat { tally: None, part: crate::watch::TAKE_OUT.into(), round: 0, did, ended: None }).map(drop)
    }

    /// One push of the take-out of `l`, which goes for the guilt of `of`. None: it was stopped, main was asked and has the red
    /// still, so it is to be pushed again.
    pub(crate) fn push(&mut self, enter: &dyn Enter, l: &Landed, of: &Landed, because: &Because, read_first: bool) -> Result<Option<Option<Entered>>, Stop> {
        let stopped = Mutex::new(None);
        let test = self.test;
        let stops = |_: &Oid, since: &[Since]| {
            let found = may_be_the_cure(since, &|paths| crate::heads::own_file(test, paths).is_some(), of);
            *stopped.lock().unwrap_or_else(PoisonError::into_inner) = found.map(|s| s.change.as_ref().map_or_else(|| s.commit.to_string(), |c| c.0.clone()));
            found.is_some()
        };
        let end = enter.undo_unless(&l.change, &l.place.commit, because, read_first, &Cure { red_on: &self.red_on, stops: &stops, by_heads: self.by_heads })?;
        // It can have been stopped by one that never landed, and have gone after all.
        let Some(which) = stopped.into_inner().unwrap_or_else(PoisonError::into_inner).filter(|_| end.is_none()) else { return Ok(Some(end)) };
        if self.asks >= ASKS_AT_THE_PUSH {
            // What stopped it is unasked, and nothing goes over that. The red is open, and comes back by itself.
            return Err(End::Open(format!("main was asked {ASKS_AT_THE_PUSH} times at the push of {}, and {which} landed since: it stays for now", l.change.0)).into());
        }
        self.asks += 1;
        self.say(format!("{test}: {which} landed since it was last red, so main is asked again before {} goes", l.change.0))?;
        match (self.ask)() {
            // Only what was answered: the head that stopped the push may be one that is on its way to main, and nobody has
            // asked it. Held against the older head, the next push stops at it again.
            Ok(on) => {
                let rows = self.log.after(0, usize::MAX)?;
                let at = |c: &Oid| landings(&rows).position(|(_, l)| l.place.commit == *c);
                let on = on.filter(|on| at(on) > at(&self.red_on));
                if let Some(on) = on {
                    self.red_on = on;
                }
            }
            Err(no) => {
                if matches!(no, Stop::End(End::Cured)) {
                    self.say(format!("{test} is green since {which} landed, which cured it: {} stays", of.change.0))?;
                }
                return Err(no);
            }
        }
        Ok(None)
    }
}

/// The only way out of main, the newest first. What is out already stays so: a second red asks nothing twice. The door that
/// takes it out writes the row its author hears of it by, under the same lock as the commit. If nothing went out here, the hunt
/// says so too, and the red is asked again.
fn out_of_main(out: &[Landed], because: &Because, enter: &dyn Enter, log: &dyn Log, at_push: Option<&mut AtPush>) -> Result<(), Stop> {
    out_of_main_read_first(out, because, false, enter, log, at_push)
}

fn out_of_main_read_first(out: &[Landed], because: &Because, read_first: bool, enter: &dyn Enter, log: &dyn Log, mut at_push: Option<&mut AtPush>) -> Result<(), Stop> {
    let mut went = false;
    for c in out {
        // Again where its push was stopped and the red is still there: all that is asked before the push is asked again.
        loop {
            let rows = log.after(0, usize::MAX)?;
            if is_gone(&rows, c) {
                break;
            }
            // Of several that are red together the proof is of these alone.
            if out.len() == 1 && !same_lane_after(&rows, c, &[]).is_empty() {
                return Err(End::Held { change: c.change.clone(), why: Hold::Clash(Vec::new()) }.into());
            }
            let end = match at_push.as_deref_mut() {
                Some(at) => match at.push(enter, c, c, because, read_first)? {
                    Some(end) => end,
                    None => continue,
                },
                None => enter.undo_at_read_first(&c.change, &c.place.commit, because, read_first)?,
            };
            match end {
                Some(Entered::Landed(_)) => went = true,
                None => {}
                Some(Entered::Refused(Refusal::Conflict { paths, .. })) => {
                    return Err(End::Held { change: c.change.clone(), why: Hold::Clash(paths) }.into());
                }
                Some(Entered::Refused(r)) => return Err(End::Open(format!("main refused the take-out of {}: {r:?}", c.change.0)).into()),
            }
            break;
        }
    }
    if went { Ok(()) } else { Err(End::Cured.into()) }
}

/// Out on somebody's word. The caller has asked before whether "by" may put a change into this project: it is the same right.
/// The hour's bound is for the machine, not for a person who names one change. When `read_first` is true holds the lane
/// read-first until another family reads its next tip.
pub fn by_word_read_first(change: &ChangeId, by: &Named, why: &str, read_first: bool, enter: &dyn Enter, log: &dyn Log) -> Result<End, Fault> {
    if why.trim().is_empty() {
        return Err(Fault("a take-out by word needs why".into()));
    }
    let rows = log.after(0, usize::MAX)?;
    let Some(l) = landed(&rows, change) else {
        return Err(Fault(format!("{} is on no main this log knows", change.0)));
    };
    if is_out(&rows, change) {
        return Ok(End::Cured);
    }
    if l.undoes.is_some() {
        return Ok(End::Held { change: change.clone(), why: Hold::IsATakeOut });
    }
    match out_of_main_read_first(&[l], &Because::Word { by: by.as_str().into(), why: why.into() }, read_first, enter, log, None) {
        Ok(()) => Ok(End::Out { changes: vec![change.clone()], together: Vec::new() }),
        Err(Stop::End(e)) => Ok(e),
        Err(Stop::Fault(f)) => Err(f),
    }
}

pub const BY_HEADS: &str = "main was green right before it landed and red since";

/// Key the marker to the undo commit, not a test or lane that may go out again.
pub(crate) fn heads_marker(out: &Oid) -> String {
    format!("{out}: {BY_HEADS}")
}

pub fn by_main_heads(rows: &[Entry], out: &Oid) -> bool {
    let marker = heads_marker(out);
    rows.iter().rev().any(|e| matches!(&e.event, Event::Beat { part, did, .. } if part == crate::watch::TAKE_OUT && did == &marker))
}

/// What the author of a change that went out is told: why, and how it comes back without losing its content. Git takes the
/// old commits for landed, so the door merges a returning change over the head it was first made on; it knows it by its name.
fn way_back_by(change: &ChangeId, out: &Oid, because: &Because, by_heads: bool) -> String {
    let why = match because {
        Because::Test(t) if by_heads => format!("{t}: {BY_HEADS}"),
        Because::Test(t) => format!("{t} is red with it and green without it"),
        Because::Word { by, why } => format!("{by}: {why}"),
    };
    format!(
        "{0} went out of main by {out}. Why: {why}. {1} If you merged main since, revert {out} on your side first, or its content stays away",
        change.0,
        crate::words::say_cure_next(crate::desk::branch_of(change))
    )
}

pub const USAGE: &str = "usage: fleet land out REPO.json CHANGE [LOG]\nWould CHANGE come out of the newest main cleanly, and what stands on it. Of a change that is out: why, and how it comes back. Main does not move.\nREPO.json: as in fleet land merge --help";

/// fleet land out REPO.json CHANGE: what taking it out would do on the newest head.
pub fn say(repo: &Path, log: &Path, change: &str) -> Result<Vec<String>, Fault> {
    if !log.is_file() {
        return Err(Fault(format!("no log at {}: nothing has entered by the new landing system", log.display())));
    }
    let (rows, change) = (Rows::open(log)?.after(0, usize::MAX)?, ChangeId(change.into()));
    let l = landed(&rows, &change).ok_or_else(|| Fault(format!("{} did not land by this log. Next: fleet land heads", change.0)))?;
    if is_out(&rows, &change) {
        let row = rows.iter().rev().find_map(|e| match &e.event {
            Event::TakenOut { change: c, commit, because, .. } if *c == change => {
                let innocent = rows.iter().rev().find_map(|r| match &r.event {
                    Event::Beat { did, .. } => crate::words::reentered(did)
                        .filter(|re| re.change == *c && re.out == *commit)
                        .and_then(|re| crate::words::say_innocent_out("main", &re)),
                    _ => None,
                });
                Some(innocent.unwrap_or_else(|| way_back_by(c, commit, because, by_main_heads(&rows, commit))))
            }
            _ => None,
        });
        return Ok(vec![row.unwrap_or_else(|| format!("{} by {} is out of main", change.0, l.author))]);
    }
    // fail-open-allow: the error is the answer (this crate has no fleetd-infra)
    let text = std::fs::read(repo).map_err(|e| Fault(format!("{}: {e}", repo.display())))?;
    let git = Merger::new(serde_json::from_slice(&text).map_err(|e| Fault(format!("{}: {e}", repo.display())))?);
    let head = git.place(&git.head().map_err(Fault)?)?;
    let from = format!("{} by {}, landed as {}", change.0, l.author, l.place.commit);
    Ok(match git.without(&head, &[&l])? {
        Made::Place(_) => vec![format!("{from}, comes out cleanly on {}", head.commit)],
        Made::Clash(paths) => vec![format!("{from}, does not come out on {}: later changes stand on {}", head.commit, paths.join(" "))],
    })
}

impl Case<'_> {
    fn settle(&mut self) -> Result<End, Stop> {
        let (Some(first), Some(last)) = (self.between.first(), self.between.last()) else {
            return Ok(End::Open("no change between its last green and its first red".into()));
        };
        if last.place.commit != self.red.first_red.commit {
            return Ok(End::Open("the changes between do not end at the first red".into()));
        }
        let red_at = last.place.clone();
        let green = self.red.old_words.as_ref().or(self.red.last_green.as_ref()).map_or(&first.place.parent, |g| &g.commit);
        self.heads = vec![self.part.trees.place(green)?];
        self.read_heads();

        {
            let rows = self.part.log.after(0, usize::MAX)?;
            self.read_line(&red_at, &rows);
            if self.red.old_words.is_some() {
                // The words this red is told from the old ones by, before anything is asked.
                let (test, at) = (Check::Test(self.red.test.clone()), &self.red.first_red.commit);
                let there = |e: &Entry| if let Event::Answered(p) = &e.event { (p.check == test && p.place.commit == *at && p.answer == Answer::Failed).then(|| p.clone()) } else { None };
                let proofs: Vec<Proof> = rows.iter().filter_map(there).collect();
                self.says = self.why(&proofs);
            }
            if self.red.last_green.is_none() && self.red.old_words.is_none() {
                // Which change brought a test is another one for each test.
                self.by_itself = true;
                if let Some(end) = self.brought(&rows)? {
                    return Ok(end);
                }
                self.by_itself = false;
                // Nothing is known of what lies before the log, so its first row is nobody's fault here: a project brings
                // its red tests along, and its last commit before Fleet must not go for them.
                if landings(&rows).next().zip(self.between.first()).is_some_and(|((_, first), b)| first.place.commit == b.place.commit) {
                    self.pre_first = Some(self.heads[0].clone());
                    self.heads = vec![self.between.remove(0).place];
                    self.read_heads();
                    if self.between.is_empty() {
                        return Ok(End::NoChange);
                    }
                }
            }
        }

        let n = self.between.len();
        // The common red: a change's own chosen test. One suspect, so no search: one round holds the head before it, main's
        // head and that head without it.
        let (mut out, mut before) = (vec![0], self.part.green_runs());
        if n > 1 {
            // Both stand already, so a red that is nobody's costs no build.
            let (head, green) = (self.proof_head(), vec![self.heads[0].clone(); self.part.green_runs()]);
            let round = |reds: usize| [vec![head.clone(); reds], green.clone()].concat();
            // With up to `each_at_once` suspects (none clashing), ask all trials "without X" newest-first in this same
            // round; otherwise ask those the first red's own words name.
            let all_each = self.each_trials(&head)?;
            let is_all_each = all_each.is_some();
            let trials = match all_each {
                Some(trials) => trials,
                None => self.named(&head)?,
            };
            // With a proof arm in it the round holds this red's test alone, and is proof as it stands. Without one it only says
            // that the search goes on: the head is asked once, and all its runs come alone, in [Self::each] and [Self::confirm].
            let shared = self.picker.is_some() && trials.is_empty();
            let mut reds = if shared { 1 } else { self.part.set.red_runs };
            let mut places = round(reds);
            let opening = places.len();
            let cure_runs = self.part.cure_runs();
            let green_len = green.len();
            let mut trial_slots: Vec<Option<std::ops::Range<usize>>> = Vec::with_capacity(trials.len());
            for (_, place) in &trials {
                if self.already_red(&head, place) {
                    trial_slots.push(None);
                } else {
                    let start = places.len();
                    places.extend(vec![place.clone(); cure_runs]);
                    trial_slots.push(Some(start..places.len()));
                }
            }
            // Main's own line around them, asked in passing.
            let newer_head = self.overlay.is_none() && &head.commit != self.first_red_commit();
            let main_line = self.main_line(&trials, is_all_each, newer_head)?;
            let main_start = places.len();
            places.extend(main_line.iter().map(|(_, place)| place.clone()));
            let own = self.own_heads(&mut places, trials.iter().map(|t| t.0).collect(), reds..opening, &main_line, main_start)?;
            let test_check = Check::Test(self.red.test.clone());
            let trial_said = |ans: &[Option<Proof>], idx: usize| match &trial_slots[idx] {
                None => Some(Said::Fail),
                Some(range) => group_said(&ans[range.clone()]),
            };
            let mut answers = self.beside(!trials.is_empty(), |case| {
                let solo = !trials.is_empty();
                let again = if is_all_each { main_start } else { opening };
                case.ask_stream(&test_check, &places, &BTreeSet::new(), case.part.set.ask_again + 1, solo, again, own.as_ref(), |c, ans| {
                    let at_red = &ans[..reds];
                    let at_green = &ans[reds..reds + green_len];
                    let main_ans = &ans[main_start..];
                    if shared {
                        // A missing shared answer can still be retried. Until the head answers we
                        // don't know whether a mixed last green ends the hunt or we rerun alone.
                        return matches!(group_said(at_red), Some(Said::Pass | Said::Both))
                            || (group_said(at_red) == Some(Said::Fail) && group_said(at_green) == Some(Said::Both));
                    }
                    if group_said(at_red) == Some(Said::Both)
                        || (&head.commit == c.first_red_commit() && any_passed(at_red))
                        || group_said(at_red) == Some(Said::Pass)
                        || group_said(at_green) == Some(Said::Both)
                    {
                        return true;
                    }
                    if group_said(at_red) == Some(Said::Fail) && group_said(at_green) == Some(Said::Fail) {
                        return true;
                    }
                    if is_all_each && (0..trials.len()).any(|idx| trial_said(ans, idx) == Some(Said::Both)) {
                        return true;
                    }
                    if own.is_some() && (0..trials.len()).all(|idx| !matches!(trial_said(ans, idx), Some(Said::Pass | Said::Both)))
                        && c.proven_heads(&own, ans).is_some() {
                        return true;
                    }
                    if !trials.is_empty()
                        && group_said(at_red) == Some(Said::Fail)
                        && group_said(at_green) == Some(Said::Pass)
                        // On a newer head begin_at_its_own_red can still extend the suspect list.
                        && &head.commit == c.first_red_commit()
                    {
                        for (idx, &(suspect, _)) in trials.iter().enumerate() {
                            match trial_said(ans, idx) {
                                Some(Said::Fail) => continue,
                                Some(Said::Pass) => {
                                    if is_all_each || !c.newer_untested(suspect, &trials) {
                                        return true;
                                    }
                                    if let Some(pos) = main_line.iter().position(|&(p, _)| p == suspect + 1) {
                                        if let Some(p) = &main_ans[pos] {
                                            if p.answer == Answer::Failed {
                                                let at_red_proofs = collect_done(at_red);
                                                let hunted = c.why(&at_red_proofs);
                                                let same_words = match hunted {
                                                    None => true,
                                                    Some(ref h) => {
                                                        let all = c.all_said(std::slice::from_ref(p));
                                                        all.is_empty() || all.iter().any(|r| h.words.is_subset(&r.words))
                                                    }
                                                };
                                                if same_words {
                                                    return true;
                                                }
                                            }
                                        }
                                    }
                                    break;
                                }
                                None | Some(Said::Nothing) | Some(Said::Both) => break,
                            }
                        }
                    }
                    false
                })
            })?;
            // A head that is not red in a shared job is asked alone: a neighbour can make it pass, and no proof arm follows.
            if shared && group_said(&answers[..reds]) != Some(Said::Fail) {
                reds = self.part.set.red_runs;
                let solo_places = round(reds);
                answers = self.ask_stream(&test_check, &solo_places, &BTreeSet::new(), self.part.set.ask_again + 1, true, solo_places.len(), None, |c, ans| {
                    let (at_red, at_green) = ans.split_at(reds);
                    group_said(at_red) == Some(Said::Both)
                        || (&head.commit == c.first_red_commit() && any_passed(at_red))
                        || group_said(at_red) == Some(Said::Pass)
                        || group_said(at_green) == Some(Said::Both)
                        || (group_said(at_red) == Some(Said::Fail) && group_said(at_green) == Some(Said::Fail))
                })?;
            }
            let at_red_slots = &answers[..reds];
            let at_green_slots = &answers[reds..reds + green_len];
            if group_said(at_red_slots) == Some(Said::Both)
                || (&head.commit == self.first_red_commit() && any_passed(at_red_slots))
                || group_said(at_green_slots) == Some(Said::Both)
            {
                return Ok(End::Unsteady);
            }
            match (group_said(at_red_slots), group_said(at_green_slots)) {
                (Some(Said::Pass), _) if &head.commit != self.first_red_commit() => return Ok(End::Cured),
                (Some(Said::Pass), _) => return Ok(End::Unsteady),
                (Some(Said::Fail), Some(Said::Fail)) => {
                    if shared {
                        // Confirm `last_green` alone before calling `NoChange` so a neighbor in the opening job never
                        // hides a real culprit behind a spurious failure on `last_green`.
                        let solo_green = self.ask_solo(&vec![self.heads[0].clone(); self.part.green_runs()])?;
                        match said(&solo_green) {
                            Said::Pass => {}
                            Said::Both => return Ok(End::Unsteady),
                            Said::Fail => return Ok(End::NoChange),
                            Said::Nothing => return Ok(End::Open("no answer on the last green commit alone".into())),
                        }
                    } else {
                        return Ok(End::NoChange);
                    }
                }
                _ if is_all_each && (0..trials.len()).any(|idx| trial_said(&answers, idx) == Some(Said::Both)) => {
                    return Ok(End::Unsteady);
                }
                (Some(Said::Fail), Some(Said::Pass)) => {}
                _ => return Ok(End::Open("no answer on the red or on the last green commit".into())),
            }
            if !shared {
                self.solo_red.insert(head.commit.clone());
                for (idx, (_, place)) in trials.iter().enumerate() {
                    if trial_said(&answers, idx) == Some(Said::Fail) {
                        self.solo_red.insert(place.commit.clone());
                    }
                }
            }
            let at_red = collect_done(at_red_slots);
            let on_main: BTreeMap<usize, Proof> = main_line
                .iter()
                .zip(answers.get(main_start..).unwrap_or(&[]).iter())
                .filter_map(|(&(p, _), said)| Some((p, said.clone()?)))
                .collect();
            self.says = self.why(&at_red);
            let newest_cure = (0..trials.len()).find(|&idx| trial_said(&answers, idx) == Some(Said::Pass)).map(|idx| trials[idx].0);
            if own.is_some() && newest_cure.is_none() && !(0..trials.len()).any(|idx| trial_said(&answers, idx) == Some(Said::Both)) {
                if let Some((i, green)) = self.proven_heads(&own, &answers) {
                    if let Some(end) = self.go_by_heads(i, &at_red, &green)? { return Ok(end); }
                }
            }
            let before_extend = self.between.len();
            // A cure on a later head may be the older half of a pair, even when the two reds have
            // no words to tell them apart. Cover that fixed proof head before choosing a winner.
            if head != self.heads[n] && newest_cure.is_some() {
                self.up_to_the_head()?;
            } else {
                self.begin_at_its_own_red()?;
            }
            let extended = self.between.len() != before_extend;
            if is_all_each && !extended {
                if let Some(end) = self.read_each(&head, &trials, &trial_slots, &answers, &at_red)? {
                    return Ok(end);
                }
            } else {
                // Main's own line can show that it is no older half: then nothing is asked twice.
                if !extended || newer_head && newest_cure.is_some_and(|i| self.broke_main(i, &on_main)) {
                    if let Some(end) = self.by_name(&trials, &trial_slots, &answers, &on_main, &at_red)? {
                        return Ok(end);
                    }
                }
                if let Some(end) = self.each(&at_red)? {
                    return Ok(end);
                }
            }
            out = vec![self.first_break(&[])?];
            before = 0;
        }
        loop {
            if let Some(end) = self.confirm(&mut out, before)? {
                return Ok(end);
            }
            // Red without them too.
            if out.len() >= self.part.set.guilty_a_red {
                return self.too_many(&out);
            }
            self.up_to_the_head()?;
            let next = self.first_break(&out)?;
            out.push(next);
            before = 0;
        }
    }

    /// A test that was never green, because a change brought it red: there is no head before it to compare with. The change is
    /// read off the listings, and the test is asked on that change's own head. Green there: something after it broke the test,
    /// and the search goes on from there. Red there and on main now, on two boxes, and main green with the test kept and the
    /// product files of that change taken back: its own code broke it, and it goes. Red without its code too: main was broken before, and
    /// the test tells it, or the test is wrong. Nobody goes, because with the test the red would be gone too. None: the
    /// first listing had the test already, or it is searched like any other from here on.
    fn brought(&mut self, rows: &[Entry]) -> Result<Option<End>, Stop> {
        let test = &self.red.test;
        let (mut without, mut with, mut danger) = (None, None, false);
        for e in rows {
            match &e.event {
                // A listing can drop the clock. A pass on main still counts; a trial off main does not.
                Event::Answered(p) if p.answer == Answer::Passed && matches!(&p.check, Check::Test(t) if t == test) && self.line.contains_key(&p.place.commit) => return Ok(None),
                Event::PassedBatch(b) if self.line.contains_key(&b.place.commit) && b.tests.iter().any(|p| &p.test == test) => return Ok(None),
                Event::Listed { gone, .. } if gone.contains(test) => return Ok(None),
                Event::Listed { place, reads, guards, .. } => {
                    for (t, on) in guards {
                        if t == test {
                            danger = *on;
                        }
                    }
                    if with.is_none() {
                        if reads.iter().any(|(t, _)| t == test) {
                            with = Some((&place.commit, e.seq));
                        } else {
                            without = Some(&place.commit);
                        }
                    }
                }
                _ => {}
            }
        }
        let (Some(without), Some((with, listed))) = (without, with) else { return Ok(None) };
        // The first listing may lag the first red. A later reintroduction cannot explain that red.
        let Some(from) = self.between.iter().position(|l| &l.place.commit == without) else { return Ok(None) };
        let (Some(to), Some(first)) = (self.line.get(with), self.line.get(&self.red.first_red.commit)) else { return Ok(None) };
        let to = if to >= first {
            self.between.len() - 1
        } else {
            let Some(at) = self.between.iter().position(|l| &l.place.commit == with) else { return Ok(None) };
            at
        };
        let Some(came) = self.between.get(from + 1..=to).filter(|c| !c.is_empty()) else { return Ok(None) };
        let (mut no, mut yes) = (0, came.len());
        // The trees cost nothing: the head they point at and the one before it are listed first. The lists alone decide.
        let mut guess: Vec<usize> = self.part.trees.born(came, test).map_or_else(Vec::new, |at| vec![at, at + 1]);
        while yes - no > 1 {
            let mid = std::iter::from_fn(|| guess.pop()).find(|m| no < *m && *m < yes).unwrap_or(no + (yes - no) / 2);
            if (self.part.has)(&came[mid - 1].place, test)? { yes = mid } else { no = mid }
        }
        let one = came[yes - 1].clone();
        if one.undoes.is_some() || is_gone(rows, &one) || !landings(rows).any(|(seq, l)| seq < listed && l.place.commit == one.place.commit) {
            return Ok(None);
        }
        // Listed rows are deltas. Prove the transition on the actual adjacent trees, including the two
        // endpoints that the search above takes on trust. Interior probes are already in Lists.
        let parent = &self.between[from + yes - 1].place;
        if parent.commit != one.place.parent || (self.part.has)(parent, test)? || !(self.part.has)(&one.place, test)? {
            return Ok(None);
        }
        // Both the opening and the retry can still be on the first red: another take-out may be pending, not landed.
        // As in confirm, a pass on that same commit contradicts the failure; only a newer head can show a cure.
        let first_red = &self.red.first_red.commit;
        let passed = |head: &Place| if &head.commit == first_red { End::Unsteady } else { End::Cured };
        let mut places = vec![self.proof_head(); self.part.set.red_runs];
        places.extend(vec![one.place.clone(); self.part.set.red_runs]);
        let proofs = self.beside(true, |case| case.ask_solo(&places))?;
        let (now, there) = proofs.split_at(self.part.set.red_runs);
        match (said(now), said(there)) {
            (Said::Pass, _) => return Ok(Some(passed(&now[0].place))),
            (Said::Both, _) | (_, Said::Both) => return Ok(Some(End::Unsteady)),
            (Said::Nothing, _) | (_, Said::Nothing) => return Ok(Some(End::Open("no answer on the head that brought the test, or on main".into()))),
            (Said::Fail, Said::Pass) => {
                self.between.drain(..=from + yes);
                self.heads = vec![one.place];
                self.read_heads();
                return Ok(self.between.is_empty().then_some(End::Unsteady));
            }
            (Said::Fail, Said::Fail) => {}
        }
        let red = self.elsewhere(now, &[])?;
        let mut head = red[0].place.clone();
        // Main with the product files of this change taken back and its test kept.
        let Some(alone) = self.part.trees.tests_alone(&one, &self.part.set.tests_at)? else {
            if danger && self.part.trees.only_tests(&one, &self.part.set.tests_at)? {
                return self.back_probe(rows, &one, now);
            }
            return Ok(Some(self.born_red(&one, now, "It has no other files to take back, or tests_at does not tell which are the tests")));
        };
        let mut product = one.clone();
        product.place.parent = alone.commit;
        let mut kept = String::new();
        for _ in 0..=self.part.set.ask_again {
            // Nothing is on its way out until it is proven: a hunt that only asks stands in nobody's way.
            let asking = self.part.going.begin(std::iter::empty());
            if self.part.holds(self.red, &head.commit, &asking)? {
                // Nobody is accused before this proof, so a clash here is nobody's.
                let Made::Place(trial) = self.part.trees.without(&head, &[&product])? else {
                    return Ok(Some(self.born_red(&one, now, "Later changes stand on its other files, so nobody can say whether those break it")));
                };
                let cured = self.ask_solo(&vec![trial; self.part.cure_runs()])?;
                match said(&cured) {
                    Said::Pass => {}
                    Said::Fail => return Ok(Some(self.born_red(&one, now, "It is red with its tests kept and its other files taken back too: main was red before it, or the test is wrong"))),
                    Said::Both => return Ok(Some(self.born_red(&one, now, "With its other files taken back it is red and green: nobody can say whether those break it"))),
                    // A lost runner is not a build verdict on this tree, much less on another test.
                    Said::Nothing => return Ok(Some(End::Open("no answer with the tests kept and the other files taken back".into()))),
                }
                if self.part.run.one_place()
                    && cured.iter().filter(|p| !p.job.is_empty()).map(|p| p.job.as_str()).collect::<BTreeSet<_>>().len() < 2
                {
                    return Ok(Some(End::Open("red and green, and not proven".into())));
                }
                let away = match self.part.trees.without(&head, &[&one])? {
                    Made::Place(p) => p,
                    Made::Clash(paths) => return Ok(Some(End::Held { change: one.change, why: Hold::Clash(paths) })),
                };
                if (self.part.has)(&away, &self.red.test)? {
                    return Ok(Some(self.born_red(&one, now, "Main has the test without this change too")));
                }
                let out = vec![one.clone()];
                if self.twice(&out, &head)?.holds(&out) {
                    let stay = self.part.set.stays(&one).is_some();
                    let leaving = self.part.going.begin(std::iter::once(&one).filter(|_| !stay));
                    if self.part.holds(self.red, &head.commit, &leaving)? {
                        let rows = self.part.log.after(0, usize::MAX)?;
                        if self.green_since(&rows, &head.commit) || is_gone(&rows, &one) {
                            return Ok(Some(End::Cured));
                        }
                        self.go_out(&Guilt { out, test: self.red.test.clone(), red_on: head.commit.clone() })?;
                        return Ok(Some(End::Out { changes: vec![one.change], together: Vec::new() }));
                    }
                }
            }
            // Another one went out that could be behind it: asked again on main as it is now, and no single box is believed.
            let rows = self.part.log.after(0, usize::MAX)?;
            let (gone, going) = Blame::went_since(&rows, &head.commit, None, &self.part.going.begin(std::iter::empty()));
            if is_mine(&going, &one) {
                return Ok(Some(End::Open(format!("another search is taking {} out now: this one waits for that", one.change.0))));
            }
            kept = moved(&gone, &going, self.part.run.one_place());
            head = rows.iter().rev().find_map(|e| if let Event::Landed(l) = &e.event { Some(l.place.clone()) } else { None }).unwrap_or(head);
            let again = self.ask_solo(&vec![head.clone(); self.part.set.red_runs])?;
            match said(&again) {
                Said::Pass => return Ok(Some(passed(&head))),
                Said::Both => return Ok(Some(End::Unsteady)),
                Said::Nothing => return Ok(Some(End::Open("no answer on the newest head".into()))),
                Said::Fail => drop(self.elsewhere(&again, &[])?),
            }
        }
        Ok(Some(self.born_red(&one, now, &format!("Whether its other files break it was not proven: each time {kept}"))))
    }

    /// A test-only landing red from its first day: lay it over the versions 16, 64, 256 and 1,024 landings back at once.
    /// The newest that passes twice on two boxes becomes the last good one, and the search runs from there. Answers stay
    /// inside this hunt and move no clock and no record of main.
    fn back_probe(&mut self, rows: &[Entry], one: &Landed, now: &[Proof]) -> Result<Option<End>, Stop> {
        let mut seen = BTreeSet::new();
        let before_one: Vec<Landed> = landings(rows)
            .map(|(_, l)| l)
            .filter(|l| seen.insert(l.place.commit.clone()))
            .take_while(|l| l.place.commit != one.place.commit)
            // The log's first row is nobody's fault, as in settle.
            .skip(1)
            .cloned()
            .collect();
        let one_place = self.part.run.one_place();
        let twice_where = if one_place { "in two jobs" } else { "on two boxes" };
        let m = before_one.len();
        if m == 0 {
            return Ok(Some(self.born_red(one, now, &format!("No older version passed twice {twice_where} (oldest version asked: {})", one.place.parent))));
        }
        let mut indices = Vec::with_capacity(BACK_DEPTHS.len());
        for d in BACK_DEPTHS {
            let idx = m.saturating_sub(d);
            if indices.last() != Some(&idx) {
                indices.push(idx);
            }
        }
        let version = |idx: usize| -> Result<Place, Fault> {
            if idx == 0 {
                self.part.trees.place(&before_one[0].place.parent)
            } else {
                Ok(before_one[idx - 1].place.clone())
            }
        };
        let oldest = version(*indices.last().expect("non-empty"))?.commit;
        // A place whose test command two different runners answered is not there (exit 127) ends the walk back there:
        // it is not asked a second time, nor is any older version. One runner's 127 can be its own box's lack of the
        // command, so it ends nothing.
        let mut said_127: BTreeMap<Oid, BTreeSet<String>> = BTreeMap::new();
        for e in rows {
            if let Event::Answered(p) = &e.event {
                if p.answer.command_missing() && matches!(&p.check, Check::Test(t) if *t == self.red.test) {
                    if let Some(b) = box_of(&p.runner) {
                        said_127.entry(p.place.commit.clone()).or_default().insert(b.to_owned());
                    }
                }
            }
        }
        let dead: BTreeSet<Oid> = said_127.into_iter().filter(|(_, runners)| runners.len() >= 2).map(|(commit, _)| commit).collect();
        let mut probes = Vec::with_capacity(indices.len());
        for &idx in &indices {
            let older = version(idx)?;
            if let Made::Place(place) = self.part.trees.with(&older, one)? {
                if dead.contains(&place.commit) {
                    break;
                }
                self.mark_overlay(&place.commit, one);
                probes.push((idx, place));
            }
        }
        if !probes.is_empty() {
            let places: Vec<Place> = probes.iter().map(|(_, p)| p.clone()).collect();
            let first_answers = self.beside(false, |case| case.ask_solo(&places))?;
            let extra = self.part.green_runs().saturating_sub(1).max(1);
            for ((idx, place), first) in probes.into_iter().zip(first_answers) {
                if first.answer != Answer::Passed {
                    continue;
                }
                let not_on: BTreeSet<String> = box_of(&first.runner).map(str::to_owned).into_iter().collect();
                let more = self.ask_solo_but(&vec![place.clone(); extra], &not_on)?;
                let mut all = vec![first];
                all.extend(more);
                match said(&all) {
                    Said::Both => return Ok(Some(End::Unsteady)),
                    Said::Pass => {
                        let enough = if one_place {
                            all.iter().filter(|p| !p.job.is_empty()).map(|p| p.job.as_str()).collect::<BTreeSet<_>>().len() >= 2
                        } else {
                            all.iter().filter_map(|p| box_of(&p.runner)).collect::<BTreeSet<_>>().len() >= 2
                        };
                        if enough {
                            self.overlay = Some(one.clone());
                            self.picker = None;
                            self.alone = true;
                            self.search_is_good = true;
                            self.between = before_one[idx..m].to_vec();
                            self.heads = vec![place];
                            self.read_heads();
                            return Ok(None);
                        }
                    }
                    Said::Fail | Said::Nothing => {}
                }
            }
        }
        Ok(Some(self.born_red(one, now, &format!("No older version passed twice {twice_where} (oldest version asked: {oldest})"))))
    }

    /// Marks commits produced by `Trees::with` (not on main, or older than `one`) so their answers never touch main's log or clocks.
    fn mark_overlay(&mut self, commit: &Oid, one: &Landed) {
        if self.line.get(commit) < self.line.get(&one.place.commit) {
            self.overlay_commits.insert(commit.clone());
        }
    }

    /// The commit where the red began: in a back-probed hunt (`overlay`), `first_red` (not `heads[n]`, which is `one^`).
    fn first_red_commit(&self) -> &Oid {
        if self.overlay.is_some() { &self.red.first_red.commit } else { &self.heads[self.between.len()].commit }
    }

    /// How many landings back on main the guilty change lay when found through `back_probe`.
    fn back_landings(&self, end: &End) -> Option<usize> {
        self.overlay.as_ref()?;
        let guilty = match end {
            End::Out { changes, .. } => changes.first()?,
            End::Held { change, .. } => change,
            _ => return None,
        };
        let head = self.line.get(&self.proof_head().commit)?;
        let at = self.between.iter().rfind(|l| l.change == *guilty).and_then(|l| self.line.get(&l.place.commit))?;
        head.checked_sub(*at)
    }

    /// Its author's to cure: said with the first words of the test and the job, and nobody else is searched.
    fn born_red(&self, one: &Landed, reds: &[Proof], why: &str) -> End {
        let words = self.why(reds).map_or_else(String::new, |r| format!(": \"{}\"", r.line));
        let job = reds.iter().find(|p| p.answer == Answer::Failed).map_or("", |p| p.job.as_str());
        let at = one.place.commit.as_str().get(..12).unwrap_or_default();
        End::Held {
            change: one.change.clone(),
            why: Hold::BornRed(format!(
                "{BORN_RED}: {} of {} brought it, and it is red on that change's own commit {at} and on main{words} (fab job log {job}). {why}. Next: cure it on the same branch, or take the test out. The change stays on main. Other tests it brought are not told of again",
                one.change.0, one.author
            )),
        }
    }

    /// What the reds among these proofs say, as one reason.
    fn why(&self, proofs: &[Proof]) -> Option<Reason> {
        common(self.all_said(proofs))
    }

    fn all_said(&self, proofs: &[Proof]) -> Vec<Reason> {
        let red: BTreeMap<&str, &Proof> = proofs.iter().filter(|p| p.answer == Answer::Failed).map(|p| (p.job.as_str(), p)).collect();
        let green = self.green.get_or_init(|| {
            // fail-open-allow: without it a red keeps all its words
            let rows = self.part.log.after(0, usize::MAX).unwrap_or_default();
            crate::heads::greens(&rows, &BTreeSet::from([self.red.test.clone()]), &|p| self.part.run.words(p)).remove(&self.red.test).unwrap_or_default()
        });
        red.into_values().filter_map(|p| self.part.run.words(p)).flat_map(|log| reasons(&log, green, &self.red.test)).collect()
    }

    /// Whether this is a red with the hunted one's words. Words that nobody knows are none.
    fn same(&self, red: &Proof) -> bool {
        self.says.as_ref().is_some_and(|hunted| self.same_words(red, hunted))
    }

    fn same_words(&self, red: &Proof, hunted: &Reason) -> bool {
        self.all_said(std::slice::from_ref(red)).iter().any(|r| hunted.words.is_subset(&r.words))
    }

    /// What this red says, when it is not what the hunted one says. None: it is, or nobody knows.
    fn another(&self, red: &Proof) -> Option<String> {
        self.says.as_ref().filter(|_| !self.same(red))?;
        let all = self.all_said(std::slice::from_ref(red));
        let first = all.first()?;
        Some(format!("{} ({} {})", first.line, red.runner, red.job))
    }

    fn hidden(&self, before: &str) -> End {
        End::Hidden(format!("{HIDDEN}: {before}. That hides whose change this one is, and nobody is named: {}", self.says.as_ref().map_or("", |s| s.line.as_str())))
    }

    /// The first red head may be red for another reason than the head where this is settled. Then the hunted red began after it.
    fn begin_at_its_own_red(&mut self) -> Result<(), Stop> {
        let first = self.first_red_commit().clone();
        if self.says.is_none() || first == self.proof_head().commit {
            return Ok(());
        }
        let check = Check::Test(self.red.test.clone());
        let there = |e: &Entry| if let Event::Answered(p) = &e.event { (p.place.commit == first && p.check == check && p.answer == Answer::Failed && !p.job.is_empty()).then(|| p.clone()) } else { None };
        let reds: Vec<Proof> = self.part.log.after(0, usize::MAX)?.iter().filter_map(there).collect();
        if !reds.is_empty() && reds.iter().all(|p| self.another(p).is_some()) {
            self.up_to_the_head()?;
        }
        Ok(())
    }

    fn read_heads(&mut self) {
        self.heads.truncate(1);
        self.heads.extend(self.between.iter().map(|l| l.place.clone()));
        let here: BTreeSet<&ChangeId> = self.between.iter().map(|l| &l.change).collect();
        self.gone = self.between.iter().filter_map(|l| l.undoes.clone()).filter(|c| here.contains(c)).collect();
    }

    /// Reads the log once: main's line, what is built, and the head where this red is settled.
    fn read_line(&mut self, red: &Place, rows: &[Entry]) {
        let (mut newest, mut listed) = (None, None);
        for e in rows {
            match &e.event {
                Event::Landed(l) => {
                    // Like Clocks, count only the first record of each commit in older logs.
                    let n = self.line.len();
                    if let std::collections::btree_map::Entry::Vacant(slot) = self.line.entry(l.place.commit.clone()) {
                        slot.insert(n);
                        newest = Some(l.place.clone());
                    }
                }
                Event::Listed { place, .. } => {
                    self.built.insert(place.commit.clone());
                    listed = Some(place.clone());
                }
                _ => {}
            }
        }
        let since = |p: &Place| self.line.get(&p.commit) >= self.line.get(&red.commit) && self.line.contains_key(&p.commit);
        self.head = listed.filter(since).or(newest.filter(since));
    }

    /// Main may have cured it since the search began: then it ends before the next round ([BisectPick::still_red]).
    fn still_red(&mut self) -> Result<(), Stop> {
        match self.looks {
            Some(looks) => {
                let said = looks.still_red(self.red, true)?;
                self.heard_look(said)
            }
            None => Ok(()),
        }
    }

    /// [Self::still_red] beside a round: where main has cured it, what the round said is dropped.
    fn beside<T>(&mut self, proves: bool, round: impl FnOnce(&mut Self) -> Result<T, Stop>) -> Result<T, Stop> {
        let Some(looks) = self.looks else { return round(self) };
        let (red, mut round, mut came) = (self.red, Some(round), None);
        let said = looks.beside(red, proves, &mut || {
            came = round.take().map(|round| round(self));
        })?;
        self.heard_look(said)?;
        came.unwrap_or_else(|| Err(Fault("the round beside the look did not run".into()).into()))
    }

    /// What the look at main said ends the hunt, or lets it go on.
    fn heard_look(&mut self, said: StillRed) -> Result<(), Stop> {
        match said {
            StillRed::Red(on) => {
                self.red_on.extend(on);
                Ok(())
            }
            StillRed::Cured(on) => {
                self.green_on = on;
                Err(End::Cured.into())
            }
            StillRed::Spared(why) => {
                self.spared = Some(why);
                Err(End::Cured.into())
            }
            StillRed::TimedOut(why) => {
                self.search_is_good = true;
                Err(End::Open(why).into())
            }
        }
    }

    /// [Blame::take_out], asking main again only where the push stops ([AtPush]).
    fn go_out(&mut self, guilt: &Guilt) -> Result<(), Stop> {
        let part = self.part;
        let red_on = self.red_on.iter().chain([&guilt.red_on]).cloned().collect();
        match self.looks {
            Some(_) => part.take_out(guilt, self.by_heads, red_on, Some(&mut || self.still_red_before_out())),
            None => part.take_out(guilt, self.by_heads, red_on, None),
        }
    }

    /// Main may have cured it since the proof: asked solo on the confirmation head right before the take-out.
    fn still_red_before_out(&mut self) -> Result<Option<Oid>, Stop> {
        let Some(looks) = self.looks else { return Ok(None) };
        let said = looks.still_red(self.red, false)?;
        let on = match &said {
            StillRed::Red(on) => on.clone(),
            _ => None,
        };
        self.heard_look(said)?;
        Ok(on)
    }

    /// Shared confirmation-head wait anchored at the current newest landing index: uses `Engine`'s incremental
    /// `Board.builds` (bounded by `types_wall_ms`) when running under `Engine`, or an incremental `Case.builds`
    /// (bounded by `set.wall_ms`) in standalone `Blame::hunt`.
    fn wait_confirm_head(&mut self) -> Result<Option<Confirm>, Fault> {
        if let Some(looks) = self.looks {
            return looks.wait_confirm_head();
        }
        let builds = self.builds.get_or_insert_with(Builds::default);
        builds.follow(self.part.log)?;
        let Some(n0) = builds.line.len().checked_sub(1) else {
            return Ok(None);
        };
        wait_confirm_head(builds, self.part.log, self.part.time, n0, self.part.set.wall_ms, || {
            std::thread::sleep(std::time::Duration::from_millis(5));
            Ok(true)
        })
        .map(Some)
    }

    fn proof_head(&self) -> Place {
        self.head.clone().unwrap_or_else(|| self.heads[self.between.len()].clone())
    }

    /// What landed after the last change between, up to the head, is a suspect from here on.
    fn up_to_the_head(&mut self) -> Result<(), Stop> {
        let mut later = self.later()?;
        self.between.append(&mut later);
        self.read_heads();
        Ok(())
    }

    /// What landed after the last change between, up to the head.
    fn later(&self) -> Result<Vec<Landed>, Fault> {
        let rows = self.part.log.after(0, usize::MAX)?;
        let landed = rows.iter().filter_map(|e| if let Event::Landed(l) = &e.event { Some(l) } else { None });
        let (last, end) = (self.heads[self.between.len()].commit.clone(), self.proof_head().commit);
        let mut later: Vec<Landed> = Vec::new();
        for l in landed.skip_while(|l| l.place.commit != last).skip(1).take_while(|_| last != end) {
            let here = l.place.commit == end;
            later.push(l.clone());
            if here {
                break;
            }
        }
        Ok(later)
    }

    /// More causes than one red may take out. Each is found, but the newest head is red still without them, so nothing shows that
    /// it is green without any of them: nobody goes, and those that were found are named, but for one of which nothing is left there.
    fn too_many(&self, found: &[usize]) -> Result<End, Stop> {
        let head = self.proof_head();
        let mut names = Vec::new();
        for &i in found {
            let one = &self.between[i];
            if !matches!(self.part.trees.without(&head, &[one])?, Made::Place(p) if p.tree == head.tree) {
                names.push(one.change.0.as_str());
            }
        }
        if names.is_empty() {
            return Ok(End::Open(format!(
                "main is red still, nothing was left to take out, and one red takes out at most {}. Nobody goes: a person looks at it",
                self.part.set.guilty_a_red
            )));
        }
        Ok(End::Open(format!("main is red still without {}, and one red takes out at most {}. Nobody goes: a person looks at each of them", names.join(", "), self.part.set.guilty_a_red)))
    }

    /// The suspects: what the test can reach, or every change when the reach names none.
    fn near(&self) -> Vec<usize> {
        let is_overlay = |i: usize| self.overlay.as_ref().is_some_and(|o| o.place.commit == self.between[i].place.commit);
        let all: Vec<usize> = (0..self.between.len()).filter(|&i| !self.gone.contains(&self.between[i].change) && !self.undoes_gone(i) && !is_overlay(i)).collect();
        let near: Vec<usize> =
            all.iter().copied().filter(|&i| self.part.reach.reaches(&self.red.test, &self.between[i].touched) != Some(false)).collect();
        if near.is_empty() { all } else { near }
    }

    /// The suspects that the first red's own words name, at most [NAMED_FIRST], each with the head without it. A name takes
    /// nobody out: it only says which proof is asked for before anybody searches.
    fn named(&mut self, head: &Place) -> Result<Vec<(usize, Place)>, Stop> {
        let rows = self.part.log.after(0, usize::MAX)?;
        let (check, at) = (Check::Test(self.red.test.clone()), &self.red.first_red.commit);
        let there = |e: &Entry| if let Event::Answered(p) = &e.event { (p.check == check && p.place.commit == *at && p.answer == Answer::Failed).then(|| p.clone()) } else { None };
        let first: Vec<Proof> = rows.iter().filter_map(there).collect();
        let Some(said) = self.why(&first) else { return Ok(Vec::new()) };
        let near: Vec<usize> = self.near().into_iter().filter(|&i| self.between[i].undoes.is_none() && !is_gone(&rows, &self.between[i])).collect();
        let suspects: Vec<&Landed> = near.iter().map(|&i| &self.between[i]).collect();
        let mut made = Vec::new();
        for n in crate::heads::named_by(&said.line, &said.diff, &suspects, self.part.trees, NAMED_FIRST) {
            // One that does not come out alone is left to the search.
            if let Made::Place(without) = self.part.trees.without(head, &[suspects[n]])? {
                made.push((near[n], without));
            }
        }
        made.sort_unstable_by_key(|&(i, _)| std::cmp::Reverse(i));
        Ok(made)
    }

    /// All suspects' "without X" places, newest first, when there are at most `each_at_once` of them and none clashes.
    fn each_trials(&self, head: &Place) -> Result<Option<Vec<(usize, Place)>>, Fault> {
        let near: Vec<usize> = self.near().into_iter().filter(|&i| self.between[i].undoes.is_none()).collect();
        if !(1..=self.part.set.each_at_once).contains(&near.len()) {
            return Ok(None);
        }
        let mut made = Vec::with_capacity(near.len());
        for &i in near.iter().rev() {
            match self.part.trees.without(head, &[&self.between[i]])? {
                Made::Place(p) => made.push((i, p)),
                // A clashing suspect may be the newer half of a pair; fall back to linear main history instead of blaming an older half.
                Made::Clash(_) => return Ok(None),
            }
        }
        Ok(Some(made))
    }

    /// Whether this trial's place is already known red alone (identical tree to the red head, or failed solo in this hunt).
    fn already_red(&self, head: &Place, place: &Place) -> bool {
        place.tree == head.tree || self.solo_red.contains(&place.commit)
    }

    /// Whether a suspect landed after this one of which the round without each of the named ones says nothing: unnamed, past
    /// [NAMED_FIRST], or clashing.
    fn newer_untested(&self, i: usize, named: &[(usize, Place)]) -> bool {
        self.near().into_iter().any(|j| j > i && self.between[j].undoes.is_none() && !named.iter().any(|&(k, _)| k == j))
    }

    /// Add only the repeats missing from the existing main-line probes. A shared job, an
    /// overlay or an old failure reclassified as a pass cannot prove a green parent.
    fn own_heads(&self, places: &mut Vec<Place>, suspects: Vec<usize>, before: std::ops::Range<usize>, line: &[(usize, Place)], start: usize) -> Result<Option<OwnHeads>, Fault> {
        if !self.part.set.own_heads || suspects.is_empty() || self.overlay.is_some() || self.red.old_words.is_some()
            || self.part.run.one_place() || self.part.set.cure_runs < 2 || self.part.set.red_runs == 0 || before.is_empty()
        {
            return Ok(None);
        }
        let mut all: Vec<_> = self.between.iter().collect();
        let later = self.later()?;
        all.extend(later.iter());
        let head = self.proof_head();
        if all.last().is_none_or(|l| l.place.commit != head.commit) { return Ok(None); }
        let mut slots = BTreeMap::from([(0, before.collect::<Vec<_>>()), (all.len(), (0..self.part.set.red_runs).collect())]);
        for (k, (i, place)) in line.iter().enumerate() {
            if i.checked_sub(1).and_then(|n| all.get(n)).is_none_or(|l| l.place != *place) { return Ok(None); }
            slots.entry(*i).or_default().push(start + k);
        }
        let since: Vec<_> = all.iter().map(|l| Since {
            change: Some(l.change.clone()), commit: l.place.commit.clone(), author: Some(l.author.clone()), paths: l.touched.paths.clone(),
        }).collect();
        let mut blocked = BTreeSet::new();
        for &i in &suspects {
            let x = all[i];
            // An incomplete line cannot rule out a cure between two of its entries.
            if x.undoes.is_some() || x.place.parent != self.heads[i].commit
                || all[i..].iter().any(|l| !self.line.contains_key(&l.place.commit))
                || all[i..].windows(2).any(|w| w[0].place.commit != w[1].place.parent)
                || all[i + 1..].iter().any(|l| l.undoes.as_ref().is_some_and(|c| *c == x.change || self.part.can_reach(self.red, l)))
                || may_be_the_cure(&since[i + 1..], &|paths| crate::heads::own_file(&self.red.test, paths).is_some(), x).is_some()
            {
                blocked.insert(i);
            }
        }
        if blocked.len() == suspects.len() { return Ok(None); }
        for &i in &suspects {
            for (at, need) in [(i, self.part.cure_runs()), (i + 1, self.part.set.red_runs)] {
                let group = slots.entry(at).or_default();
                for _ in group.len()..need {
                    group.push(places.len());
                    places.push(self.heads[at].clone());
                }
            }
        }
        let split = suspects.iter().filter(|i| !blocked.contains(i)).map(|i| {
            let parent = &slots[i];
            (parent[parent.len() - 1], parent[0])
        }).collect();
        Ok(Some(OwnHeads { slots, suspects, blocked, split }))
    }

    /// All of the main heads asked in this round must answer. Count breaks before screening
    /// later answers: a second green-to-red transition must not make the second suspect win.
    fn proven_heads(&self, round: &Option<OwnHeads>, ans: &[Option<Proof>]) -> Option<(usize, Vec<Proof>)> {
        let round = round.as_ref()?;
        let mut heads = BTreeMap::new();
        for (&at, slots) in &round.slots {
            let proofs = slots.iter().map(|&k| ans.get(k)?.as_ref()).collect::<Option<Vec<_>>>()?;
            let a = &proofs.first()?.answer;
            if !matches!(a, Answer::Passed | Answer::Failed) || proofs.iter().any(|p| &p.answer != a) { return None; }
            heads.insert(at, proofs);
        }
        let passed = |at| heads[&at][0].answer == Answer::Passed;
        let mut breaks = round.suspects.iter().copied().filter(|&i| passed(i) && !passed(i + 1));
        let i = breaks.next()?;
        if breaks.next().is_some() || round.blocked.contains(&i) || !passed(0) { return None; }
        let green: Vec<_> = heads[&i].iter().map(|p| (*p).clone()).collect();
        if green.iter().any(|p| p.job.is_empty() || box_of(&p.runner).is_none()) { return None; }
        Twice::shown(&green, &[], 0, false)?;
        let red = collect_done(&ans[..self.part.set.red_runs]);
        let hunted = self.why(&red)?;
        // The look beside this round can finish before the stream. It must not
        // license a push beyond our screened interval or contradict the failure.
        if let Some(seen) = self.looks.and_then(|looks| looks.seen_red(&self.red.test)) {
            let at = self.line.get(&seen.place.commit)?;
            if at > self.line.get(&red[0].place.commit)? { return None; }
            if at >= self.line.get(&self.between[i].place.commit)? && !self.same_words(&seen, &hunted) { return None; }
        }
        for p in heads.range(i + 1..).flat_map(|(_, ps)| ps.iter().copied()) {
            if p.answer != Answer::Failed || p.job.is_empty() || !self.same_words(p, &hunted) { return None; }
        }
        Some((i, green))
    }

    fn go_by_heads(&mut self, i: usize, red: &[Proof], green: &[Proof]) -> Result<Option<End>, Stop> {
        // A concurrent look may already have overtaken the round. Never credit a red
        // outside the screened interval as proof that no cure landed inside it.
        let through = self.line.get(&red[0].place.commit);
        if self.red_on.iter().any(|c| !self.line.contains_key(c) || self.line.get(c) > through) {
            return Ok(Some(End::Open("a newer look overtook the proof on main; ask the newer head".into())));
        }
        self.up_to_the_head()?;
        self.by_heads = true;
        self.go_newest(i, Vec::new(), red, green)
    }

    /// Whether main's own line shows that this one broke it by itself: green right before it landed, and red with the words that are
    /// hunted right after it and wherever it was asked since. Green there: it was cured, and a later one broke main anew with it.
    /// Words that nobody knows show nothing. The last green commit has passed when this is asked.
    fn broke_main(&self, i: usize, on_main: &BTreeMap<usize, Proof>) -> bool {
        let green_before = i == 0 || on_main.get(&i).is_some_and(|p| p.answer == Answer::Passed);
        green_before && on_main.contains_key(&(i + 1)) && on_main.range(i + 1..).all(|(_, p)| self.same(p))
    }

    /// The commits of main that show who broke it, each with its number in [Self::heads] (up to the head): right after each named
    /// one with such a suspect. On a head newer than the first red every trial can have one ([Self::broke_main]): so right after and
    /// right before each, newest first and where all are tried no more than suspects may be, and as many as a round of the search
    /// asks of those since, each right before one that can be the newer half. The last green commit and the first red one are known.
    fn main_line(&mut self, trials: &[(usize, Place)], all_each: bool, newer_head: bool) -> Result<Vec<(usize, Place)>, Fault> {
        let mut line: Vec<(usize, Place)> = Vec::new();
        for &(i, _) in trials {
            let around = match (newer_head, all_each) {
                (true, _) => vec![i + 1, i],
                (false, false) if self.newer_untested(i, trials) => vec![i + 1],
                (false, _) => continue,
            };
            let new: Vec<usize> = around.into_iter().filter(|p| *p > 0 && !line.iter().any(|(q, _)| q == p)).collect();
            if all_each && line.len() + new.len() > self.part.set.each_at_once {
                break;
            }
            for p in new {
                if let Made::Place(place) = self.tree(p, &[])? {
                    line.push((p, place));
                }
            }
        }
        if let (true, Some(&(newest, _))) = (newer_head, trials.first()) {
            let first_red = self.between.len();
            let all: Vec<Landed> = self.between.iter().cloned().chain(self.later()?).collect();
            let since: Vec<usize> = (newest + 2..all.len()).filter(|&p| p != first_red && self.part.can_reach(self.red, &all[p])).collect();
            let few = self.part.set.commits_a_round.min(since.len());
            line.extend((0..few).map(|k| since[(2 * k + 1) * since.len() / (2 * few)]).map(|p| (p, all[p - 1].place.clone())));
        }
        Ok(line)
    }

    /// The end where the opening round has proven one of the named already. None: none of them is, and the search goes on.
    /// `named` is ordered newest-first; answers are read by their exact slot range (`trial_slots`), never by chunks.
    fn by_name(
        &mut self,
        named: &[(usize, Place)],
        trial_slots: &[Option<std::ops::Range<usize>>],
        answers: &[Option<Proof>],
        on_main: &BTreeMap<usize, Proof>,
        as_it_is: &[Proof],
    ) -> Result<Option<End>, Stop> {
        let verdict = |idx: usize| match &trial_slots[idx] {
            None => Some(Said::Fail),
            Some(range) => group_said(&answers[range.clone()]),
        };
        if (0..named.len()).any(|idx| verdict(idx) == Some(Said::Both)) {
            return Ok(None);
        }
        let mut chosen = None;
        for (idx, &(i, _)) in named.iter().enumerate() {
            match verdict(idx) {
                Some(Said::Fail) => {}
                Some(Said::Pass) => {
                    let range = trial_slots[idx].clone().expect("passing trial has slots");
                    chosen = Some((idx, i, collect_done(&answers[range])));
                    break;
                }
                // As in [Self::each]: a newer trial without an answer may be the newer half of a pair.
                None | Some(Said::Nothing) | Some(Said::Both) => return Ok(None),
            }
        }
        let Some((chosen_idx, newest, green)) = chosen else { return Ok(None) };
        // A suspect newer than `newest` that was not tried may be the newer half of a pair with it: main was red with this same
        // failure right after `newest` landed, or it does not go.
        if self.newer_untested(newest, named) {
            let at_newest = match on_main.get(&(newest + 1)).filter(|p| !matches!(p.answer, Answer::NotAnswered(_))) {
                Some(said) => said.clone(),
                None => {
                    let Made::Place(place) = self.tree(newest + 1, &[])? else { return Ok(None) };
                    let Some(said) = self.beside(true, |case| case.ask_solo(&[place]))?.pop() else { return Ok(None) };
                    said
                }
            };
            if at_newest.answer != Answer::Failed || self.another(&at_newest).is_some() {
                return Ok(None);
            }
        }
        let mut together = Vec::new();
        for idx in (chosen_idx + 1..named.len()).rev() {
            if verdict(idx) == Some(Said::Pass) {
                together.push(self.between[named[idx].0].change.clone());
            }
        }
        self.go_newest(newest, together, as_it_is, &green)
    }

    /// Takes out the newest passing suspect, recording any older passing halves of a pair in `together` (oldest first).
    fn go_newest(&mut self, newest: usize, together: Vec<ChangeId>, as_it_is: &[Proof], green: &[Proof]) -> Result<Option<End>, Stop> {
        self.by_itself = true;
        let change = self.between[newest].clone();
        let end = End::Out { changes: vec![change.change.clone()], together };
        self.goes(vec![change], as_it_is, green, end).map(Some)
    }

    /// Reads newest-first trial answers by their exact slot range (`trial_slots`), never by chunks.
    fn read_each(
        &mut self,
        head: &Place,
        trials: &[(usize, Place)],
        trial_slots: &[Option<std::ops::Range<usize>>],
        answers: &[Option<Proof>],
        as_it_is: &[Proof],
    ) -> Result<Option<End>, Stop> {
        let verdict = |idx: usize| match &trial_slots[idx] {
            None => Some(Said::Fail),
            Some(range) => group_said(&answers[range.clone()]),
        };
        if (0..trials.len()).any(|idx| verdict(idx) == Some(Said::Both)) {
            return Ok(Some(End::Unsteady));
        }
        let mut chosen = None;
        let mut unbuilt = false;
        for (idx, (i, place)) in trials.iter().enumerate() {
            match verdict(idx) {
                Some(Said::Fail) => {
                    self.solo_red.insert(place.commit.clone());
                }
                Some(Said::Pass) => {
                    let range = trial_slots[idx].clone().expect("passing trial has slots");
                    chosen = Some((idx, *i, collect_done(&answers[range])));
                    break;
                }
                Some(Said::Both) => return Ok(Some(End::Unsteady)),
                // It might be the newer half of a pair, so an older trial is not read while a newer one has no answer.
                Some(Said::Nothing) => {
                    if self.unbuilt(head, place, *i)?.is_none() {
                        return Ok(Some(End::Open("a suspect gave no answer".into())));
                    }
                    unbuilt = true;
                    break;
                }
                None => return Ok(Some(End::Open("a suspect gave no answer".into()))),
            }
        }
        if unbuilt {
            return Ok(None);
        }
        let Some((chosen_idx, newest, green)) = chosen else { return Ok(None) };
        let mut together = Vec::new();
        for idx in (chosen_idx + 1..trials.len()).rev() {
            if verdict(idx) == Some(Said::Pass) {
                together.push(self.between[trials[idx].0].change.clone());
            }
        }
        self.go_newest(newest, together, as_it_is, &green)
    }

    /// Few suspects: the head without each of them, all at once, newest first, skipping any already red alone.
    /// Each pass is all the evidence a take-out needs, so the newest of them goes out; the earlier ones are the other half of a pair.
    /// None: too many for that, or none alone turns it green.
    fn each(&mut self, as_it_is: &[Proof]) -> Result<Option<End>, Stop> {
        let (head, runs) = (self.proof_head(), self.part.cure_runs());
        let Some(trials) = self.each_trials(&head)? else { return Ok(None) };
        let mut places = Vec::new();
        let mut trial_slots: Vec<Option<std::ops::Range<usize>>> = Vec::with_capacity(trials.len());
        for (_, p) in &trials {
            if self.already_red(&head, p) {
                trial_slots.push(None);
            } else {
                let start = places.len();
                places.extend(vec![p.clone(); runs]);
                trial_slots.push(Some(start..places.len()));
            }
        }
        if places.is_empty() {
            return Ok(None);
        }
        // In batched mode `as_it_is` came from a shared opening job: the head is asked alone in the same round, so that a neighbor
        // in that job can never take an innocent change off main.
        let again = if self.picker.is_some() && !self.solo_red.contains(&head.commit) { self.part.set.red_runs } else { 0 };
        let solo_red_start = places.len();
        places.extend(vec![head.clone(); again]);
        let test_check = Check::Test(self.red.test.clone());
        let trial_said = |ans: &[Option<Proof>], idx: usize| match &trial_slots[idx] {
            None => Some(Said::Fail),
            Some(range) => group_said(&ans[range.clone()]),
        };
        let answers = self.beside(true, |case| {
            let first_red_commit = case.first_red_commit().clone();
            case.ask_stream(&test_check, &places, &BTreeSet::new(), case.part.set.ask_again + 1, true, places.len(), None, |_, ans| {
                let solo_red = &ans[solo_red_start..];
                if (0..trials.len()).any(|idx| trial_said(ans, idx) == Some(Said::Both)) {
                    return true;
                }
                if again > 0
                    && (group_said(solo_red) == Some(Said::Both)
                        || group_said(solo_red) == Some(Said::Pass)
                        || (head.commit == first_red_commit && any_passed(solo_red)))
                {
                    return true;
                }
                if again == 0 || group_said(solo_red) == Some(Said::Fail) {
                    for idx in 0..trials.len() {
                        match trial_said(ans, idx) {
                            Some(Said::Fail) => continue,
                            Some(Said::Pass) => return true,
                            None | Some(Said::Nothing) | Some(Said::Both) => break,
                        }
                    }
                }
                false
            })
        })?;
        let solo_red_slots = &answers[solo_red_start..];
        if (0..trials.len()).any(|idx| trial_said(&answers, idx) == Some(Said::Both)) {
            return Ok(Some(End::Unsteady));
        }
        if again > 0 {
            if group_said(solo_red_slots) == Some(Said::Both) || (&head.commit == self.first_red_commit() && any_passed(solo_red_slots)) {
                return Ok(Some(End::Unsteady));
            }
            if group_said(solo_red_slots) == Some(Said::Pass) {
                return Ok(Some(End::Cured));
            }
        }
        let as_it_is = if again > 0 {
            let solo_red = collect_done(solo_red_slots);
            self.by_itself = true;
            match said(&solo_red) {
                Said::Fail => {
                    self.solo_red.insert(head.commit.clone());
                    solo_red
                }
                Said::Both => return Ok(Some(End::Unsteady)),
                Said::Pass if &head.commit == self.first_red_commit() => return Ok(Some(End::Unsteady)),
                Said::Pass => return Ok(Some(End::Cured)),
                Said::Nothing => return Ok(Some(End::Open("no answer on the red head alone".into()))),
            }
        } else {
            as_it_is.to_vec()
        };
        self.read_each(&head, &trials, &trial_slots, &answers, &as_it_is)
    }

    /// Out with these, if they are still on main and the test is still red there. Another one on its way out may be enough: the
    /// proof is made again on the newest head that has built, without it. So it is where one went out after the head of the proof
    /// and no look says whether that was enough. Even for a single suspect, ask again both with and without it: its landing and
    /// the newest head can be red for different reasons. One that can stay while the test turns green stays.
    fn goes(&mut self, mut out: Vec<Landed>, as_it_is: &[Proof], without: &[Proof], mut end: End) -> Result<End, Stop> {
        let mut leaving = None;
        let (mut red, mut green) = (as_it_is.to_vec(), without.to_vec());
        let mut since = red[0].place.commit.clone();
        self.red_on.insert(since.clone());
        // Red without these too (by landing commit).
        let mut known: BTreeSet<Oid> = BTreeSet::new();
        // What made the last proof too old.
        let mut kept = String::new();
        // Others only overtook the proof, which jobs of this red alone have made. So that is made again, as often as this search
        // and one made again alone would make it, and no search.
        let tries = (self.part.set.ask_again + 1) * if self.picker.is_some() { 2 } else { 1 };
        for again in 0..tries {
            let rows = self.part.log.after(0, usize::MAX)?;
            if self.green_since(&rows, &since) || out.iter().all(|l| is_gone(&rows, l)) {
                return Ok(End::Cured);
            }
            if let Some(ref l) = leaving {
                let (_, going) = Blame::went_since(&rows, &since, None, l);
                if out.iter().all(|c| is_gone(&rows, c) || is_mine(&going, c)) {
                    return Ok(End::Cured);
                }
            }
            let as_it_is = self.elsewhere(&red, &green)?;
            let twice = self.twice(&out, &red[0].place)?;
            let Some(guilt) = Guilt::proven(&self.red.test, out.clone(), &as_it_is, &green, &twice, self.part.run.one_place()) else {
                return Ok(End::Open("red and green, and not proven".into()));
            };
            // Whether others overtook the proof is found out first: a proof made again asks the newest head itself.
            let stay = out.iter().any(|c| self.part.set.stays(c).is_some());
            let mut looked = 0;
            loop {
                // Only enter `Going` once guilt is proven on two boxes: an unproven hunt must never make another
                // concurrent hunt think the change is already leaving main.
                let leaving_ref = leaving.get_or_insert_with(|| self.part.going.begin(out.iter().filter(|_| !stay)));
                let rows = self.part.log.after(0, usize::MAX)?;
                let (gone, going) = Blame::went_since(&rows, &since, None, leaving_ref);
                if self.green_since(&rows, &since) || out.iter().all(|l| is_gone(&rows, l) || is_mine(&going, l)) {
                    return Ok(End::Cured);
                }
                // Another hunt has these by the hand already, or a landing was taken out / replaced. The rest is asked for without them.
                let dropped: Vec<ChangeId> = out.iter().filter(|l| is_gone(&rows, l) || is_mine(&going, l)).map(|l| l.change.clone()).collect();
                keep(&mut out, &mut end, |c| !dropped.contains(c));
                // A newer head alone is no reason to ask again, only a change that could be behind this red. Each round takes a
                // while, and more go out in it: from the second on the word of the reach is taken for those between as well.
                let could = |l: &Landed| self.part.can_reach(self.red, l) || again == 0 && self.between.iter().any(|b| b.place.commit == l.place.commit);
                let counts = |l: &Landed| !known.contains(&l.place.commit) && !is_mine(&out, l) && could(l) && !newer(&rows, &since, l);
                // Of a pair one is enough. One that went out owes a look on a head without it: red there with the same words, and
                // the proof stands. A look from before it went says nothing of that, and neither does a red without words.
                let seen = self.looks.and_then(|looks| looks.seen_red(&self.red.test)).filter(|_| gone.iter().any(counts));
                let owed = Blame::went_since(&rows, &since, seen.as_ref().map(|p| &p.place.commit), leaving_ref).0.iter().any(counts);
                let another = !owed && seen.is_some_and(|red| !self.same(&red));
                if !dropped.is_empty() || going.iter().any(counts) || another || owed && (self.looks.is_none() || self.says.is_none() || looked == LOOKS_FOR_AN_UNDO) {
                    let behind = |all: &[Landed]| all.iter().filter(|l| counts(l)).cloned().collect::<Vec<_>>();
                    kept = moved(&behind(&gone), &behind(&going), self.part.run.one_place());
                    break;
                }
                if !owed {
                    self.go_out(&guilt)?;
                    return Ok(end);
                }
                // While main is looked at for the first proof, nobody is told that it is leaving. What goes or sets out
                // meanwhile is read again after it.
                if again == 0 {
                    leaving = None;
                }
                self.still_red_before_out()?;
                looked += 1;
            }
            let leaving_ref = leaving.get_or_insert_with(|| self.part.going.begin(out.iter().filter(|_| !stay)));
            let (head_at, head) = match self.confirm_head_for(&out, &since)? {
                None => return Err(Fault("main has no head in the log".into()).into()),
                Some(Confirm::Head { at, landed, .. }) => (at, landed.place),
                Some(Confirm::NoneBuilt) => return Ok(End::Open("no head in the log has built".into())),
                Some(Confirm::TimedOut) => {
                    self.search_is_good = true;
                    return Ok(End::Open("a newer head's type check did not answer before the wall".into()));
                }
            };
            let rows = self.part.log.after(0, usize::MAX)?;
            let (gone, going) = Blame::went_since(&rows, &since, None, leaving_ref);
            if self.green_since(&rows, &since) || out.iter().all(|l| is_gone(&rows, l) || is_mine(&going, l)) {
                return Ok(End::Cured);
            }
            let dropped: Vec<ChangeId> = out.iter().filter(|l| is_gone(&rows, l) || is_mine(&going, l)).map(|l| l.change.clone()).collect();
            keep(&mut out, &mut end, |c| !dropped.contains(c));
            let mut line_pos: HashMap<&Oid, usize> = HashMap::new();
            for (_, l) in landings(&rows) {
                let next = line_pos.len();
                line_pos.entry(&l.place.commit).or_insert(next);
            }
            let pos = |c: &Oid| line_pos.get(c).copied();
            let on_head = |l: &Landed| {
                pos(&l.place.commit).is_some_and(|n| n <= head_at)
                    && !undoes_of(&rows, l).any(|u| pos(&u.place.commit).is_some_and(|n| n <= head_at))
            };
            let mut still: Vec<Landed> = out.iter().filter(|l| !is_gone(&rows, l)).cloned().collect();
            if still.is_empty() {
                return Ok(End::Cured);
            }
            if still.iter().any(|l| !on_head(l)) {
                return Ok(End::Open("no built head holds the guilty change".into()));
            }
            let mut seen_away: BTreeSet<Oid> = BTreeSet::new();
            let mut away: Vec<&Landed> = going
                .iter()
                .chain(gone.iter())
                .filter(|l| on_head(l) && seen_away.insert(l.place.commit.clone()))
                .collect();
            let order = |all: &mut Vec<&Landed>| all.sort_by_key(|l| std::cmp::Reverse(pos(&l.place.commit)));
            order(&mut away);
            let Made::Place(now) = (if away.is_empty() { Made::Place(head.clone()) } else { self.part.trees.without(&head, &away)? }) else {
                return Ok(End::Open("those that go out do not come apart from each other".into()));
            };
            let (red_runs, cure_runs) = (self.part.set.red_runs, self.part.cure_runs());
            // As at the confirmation: a head no newer than the first red one is where it has failed, so a pass there with nothing
            // taken away is no cure. It is the head a newest one that does not build falls back to.
            let not_later = away.is_empty() && Some(&head_at) <= self.line.get(&self.red.first_red.commit);
            let over = |now: &[Proof]| match said(now) {
                Said::Pass if not_later => Some(End::Unsteady),
                Said::Pass => Some(End::Cured),
                Said::Both => Some(End::Unsteady),
                Said::Nothing => Some(End::Open("no answer on the newest head".into())),
                Said::Fail => None,
            };
            self.by_heads = false; // A fresh trial, not the original parent, now has to prove it.
            (red, green) = loop {
                // All of them away, and then all but one.
                let mut lots: Vec<Vec<&Landed>> = vec![still.iter().collect()];
                if still.len() > 1 {
                    lots.extend((0..still.len()).map(|k| still.iter().enumerate().filter(|(i, _)| *i != k).map(|(_, l)| l).collect()));
                }
                let mut places = vec![now.clone(); red_runs];
                for (k, lot) in lots.iter().enumerate() {
                    let mut all: Vec<&Landed> = away.iter().chain(lot).copied().collect();
                    order(&mut all);
                    match self.part.trees.without(&head, &all)? {
                        Made::Place(p) => places.extend(vec![p; cure_runs]),
                        Made::Clash(paths) if k == 0 => return Ok(End::Held { change: still[still.len() - 1].change.clone(), why: Hold::Clash(paths) }),
                        Made::Clash(_) => return Ok(End::Open("the guilty ones do not come apart from each other".into())),
                    }
                }
                let test_check = Check::Test(self.red.test.clone());
                let answers = self.ask_stream(&test_check, &places, &BTreeSet::new(), self.part.set.ask_again + 1, true, places.len(), None, |_, ans| {
                    let (r, tried) = ans.split_at(red_runs);
                    let (g, _) = tried.split_at(cure_runs);
                    matches!(group_said(r), Some(Said::Pass | Said::Both))
                        || (not_later && any_passed(r))
                        || group_said(g) == Some(Said::Both)
                })?;
                let (r_slots, tried_slots) = answers.split_at(red_runs);
                if group_said(r_slots) == Some(Said::Both) || (not_later && any_passed(r_slots)) {
                    return Ok(End::Unsteady);
                }
                let r = collect_done(r_slots);
                if let Some(end) = over(&r) {
                    return Ok(end);
                }
                let (g_slots, one_kept_slots) = tried_slots.split_at(cure_runs);
                if group_said(g_slots) == Some(Said::Both) {
                    return Ok(End::Unsteady);
                }
                let g = collect_done(g_slots);
                let one_kept: Vec<Said> = one_kept_slots.chunks(cure_runs).map(|c| said(&collect_done(c))).collect();
                if said(&g) == Said::Pass && one_kept.iter().any(|s| matches!(s, Said::Both | Said::Nothing)) {
                    return Ok(End::Open("one of the guilty ones alone gives no clear answer".into()));
                }
                let Some(k) = one_kept.iter().position(|s| *s == Said::Pass) else { break (r, g) };
                // Green although this one stays on main.
                let stays = still.remove(k).change;
                keep(&mut out, &mut end, |c| *c != stays);
            };
            known.extend(gone.iter().chain(&going).map(|l| l.place.commit.clone()));
            since = head.commit;
            self.red_on.insert(since.clone());
        }
        self.search_is_good = true;
        let names: Vec<&str> = out.iter().map(|l| l.change.0.as_str()).collect();
        Ok(End::Open(format!("{} would go, and each time it was to be proven {kept}. It stays", names.join(", "))))
    }

    /// Where a proof is made again. One change is asked on the newest head that has built by now: the look before it goes waits
    /// for those that landed since.
    fn confirm_head_for(&mut self, out: &[Landed], since: &Oid) -> Result<Option<Confirm>, Fault> {
        if let (Some(looks), [_]) = (self.looks, out) {
            if let Some(head) = looks.built_since(since)? {
                return Ok(Some(head));
            }
        }
        self.wait_confirm_head()
    }

    /// Somebody saw it green on a head of main after this one.
    fn green_since(&mut self, rows: &[Entry], since: &Oid) -> bool {
        let on = passed_after(rows, &self.red.test, since);
        let green = on.is_some();
        self.green_on = on.or(self.green_on.take());
        green
    }

    /// Main red with all of these in two jobs, on two boxes, at two times. Not yet long enough ago: it is asked later. Else it is
    /// asked once more now, on another box: green there, and it was the box and not the change.
    fn twice(&mut self, out: &[Landed], head: &Place) -> Result<Twice, Stop> {
        let one_place = self.part.run.one_place();
        let names: Vec<ChangeId> = out.iter().map(|l| l.change.clone()).collect();
        let last = out.last().ok_or_else(|| Fault("nobody is to go out".into()))?;
        for again in [true, false] {
            let reds = reds(&self.part.log.after(0, usize::MAX)?, &self.red.test, &names);
            if let Some(twice) = Twice::shown(&reds, out, self.part.set.apart_ms, one_place) {
                return Ok(twice);
            }
            let wait = self.part.again_in_ms(self.red, &names)?;
            if wait > 0 {
                return Err(End::Held { change: last.change.clone(), why: Hold::RedOnce(wait) }.into());
            }
            if again {
                // Another box than the one that has said so long enough ago. Two have: then any will do, and none is ruled out in vain.
                let long_ago = self.part.time.now_ms().saturating_sub(self.part.set.apart_ms);
                let mut not_on: BTreeSet<String> = reds.iter().filter(|p| p.started_ms <= long_ago).filter_map(|p| box_of(&p.runner).map(str::to_owned)).collect();
                if not_on.len() > 1 {
                    not_on.clear();
                }
                match said(&self.ask_solo_but(&vec![head.clone(); self.part.set.red_runs], &not_on)?) {
                    Said::Fail => {}
                    Said::Pass | Said::Both => return Err(End::Unsteady.into()),
                    Said::Nothing => break,
                }
            }
        }
        let where_ = if one_place { "in two jobs" } else { "in two jobs on two boxes" };
        Err(End::Open(format!("{} is not red {where_} yet, and stays", last.change.0)).into())
    }

    /// Red on one box and green on another says something about the boxes: then the red head is asked once more, elsewhere.
    fn elsewhere(&mut self, red: &[Proof], green: &[Proof]) -> Result<Vec<Proof>, Stop> {
        let mut all = red.to_vec();
        let red_everywhere = !red.is_empty() && red.iter().all(|p| p.answer == Answer::Failed);
        if red_everywhere && !not_the_box(red, green) {
            let one_place = self.part.run.one_place();
            let not_on: BTreeSet<String> = red.iter().filter_map(|p| box_of(&p.runner).map(str::to_owned)).collect();
            let jobs: BTreeSet<&str> = red.iter().map(|p| p.job.as_str()).filter(|j| !j.is_empty()).collect();
            let more = self.ask_solo_but(&vec![red[0].place.clone(); red.len()], &not_on)?;
            match said(&more) {
                Said::Pass | Said::Both => return Err(End::Unsteady.into()),
                Said::Nothing => return Err(End::Open(if one_place { "no second job answered on the red head" } else { "no other box answered on the red head" }.into()).into()),
                Said::Fail if one_place && more.iter().any(|p| p.job.is_empty() || jobs.contains(p.job.as_str())) => return Err(End::Open("the red head was only asked in one job".into()).into()),
                Said::Fail if !one_place && more.iter().any(|p| box_of(&p.runner).is_none_or(|b| not_on.contains(b))) => return Err(End::Open("the red head was only asked on one box".into()).into()),
                Said::Fail => all.extend(more),
            }
        }
        Ok(all)
    }

    fn liked(&self, p: usize) -> (bool, u32) {
        let commit = &self.heads[p].commit;
        (self.built.contains(commit), self.line.get(commit).map_or(0, |n| n.trailing_zeros()))
    }

    /// The change that turned main red for good, with those of "out" away: green before it, red with it.
    fn first_break(&mut self, out: &[usize]) -> Result<usize, Stop> {
        let near = self.near();
        // A sentence of the red that one suspect wrote: the heads around its landing are asked first. Their answers decide, as ever.
        let told = self.says.as_ref().filter(|_| out.is_empty()).and_then(|said| {
            wrote(&said.text, near.iter().filter(|&&i| self.between[i].undoes.is_none()).map(|&i| (i, self.part.trees.lines(&self.between[i]))))
        });
        let (mut green, mut red) = (0, self.between.len());
        // Heads without an answer, as one in the middle of a group that does not build by itself: another one near it is asked.
        // Three rounds without any are the boxes' fault.
        let (mut silent, mut in_vain) = (BTreeSet::new(), 0);
        // Heads that are red for another reason, and what they say: neither green nor red with the one that is hunted.
        let mut others: BTreeMap<usize, String> = BTreeMap::new();
        let mut initial_points: Option<usize> = None;
        let mut bisect_steps: usize = 0;
        while red - green > 1 {
            // What came up to the newest of them can not be told apart, so only what is after it is searched.
            let low = others.range(green + 1..red).next_back().map_or(green, |(p, _)| *p);
            if red - low == 1 {
                return Err(self.hidden(&others[&low]).into());
            }
            let inside = |p: &usize| (low + 1..red).contains(p) && !silent.contains(p);
            let left: Vec<usize> = near.iter().copied().filter(|i| (green..red).contains(i)).collect();
            // One suspect left: the head without it says at once whether it is the one. Only a second search pins it down.
            if out.is_empty() && left.len() == 1 && self.between[left[0]].undoes.is_none() {
                self.by_itself = true;
                return Ok(left[0]);
            }
            let left: Vec<usize> = left.into_iter().filter(|i| *i >= low).collect();
            let mut points: BTreeSet<usize> = if out.is_empty() {
                // Any head between two suspects tells them apart: a built one, else one that the other hunts pick too.
                left.windows(2).filter_map(|w| (w[0] + 1..=w[1]).filter(inside).max_by_key(|&p| self.liked(p))).collect()
            } else {
                near.iter().flat_map(|&i| [i, i + 1]).filter(inside).collect()
            };
            let around: BTreeSet<usize> = told.iter().flat_map(|&i| [i, i + 1]).filter(inside).collect();
            if !around.is_empty() {
                points = around;
            }
            if points.is_empty() {
                points = (low + 1..red).filter(inside).collect();
            }
            if points.is_empty() {
                return Err(End::Open(format!("{} commits between gave no answer", silent.len())).into());
            }
            let points: Vec<usize> = points.into_iter().collect();
            let plain = out.is_empty() && self.gone.is_empty();
            let known: Vec<(usize, Proof)> = match self.picker.filter(|_| plain) {
                Some(picker) => (low + 1..red).filter(inside).filter_map(|p| Some((p, picker.known(&self.red.test, &self.heads[p].commit)?))).collect(),
                None => Vec::new(),
            };
            let init = if known.is_empty() { *initial_points.get_or_insert(points.len()) } else { points.len() };
            // Minutes a step: few heads are asked at once where jobs are free, and only else halved.
            let room = self.picker.map_or(0, |p| p.room());
            let wide = plain && room > 1 && points.len() > 1 && points.len() <= room.saturating_mul(2);
            let (asked, proofs) = if !known.is_empty() {
                for (_, proof) in known.iter().filter(|(_, p)| p.answer != Answer::Passed) {
                    self.part.log.append(self.part.time.now_ms(), Event::Answered(proof.clone()))?;
                }
                self.proofs.extend(known.iter().map(|(_, p)| p.clone()));
                known.into_iter().map(|(p, proof)| ((p, proof.place.clone()), proof)).unzip()
            } else if let Some(picker) = self.picker.filter(|_| !wide) {
                let mut window = bisect_window(&points, init, bisect_steps);
                // When `out` or `gone` is non-empty, `self.tree` merges trees; bound work around midpoint.
                if (!out.is_empty() || !self.gone.is_empty()) && window.len() > 5 {
                    window.sort_by_key(|&(_, dist)| dist);
                    window.truncate(5);
                    window.sort_by_key(|&(p, _)| p);
                }
                let mut candidates = Vec::new();
                let mut place_by_p = BTreeMap::new();
                for (p, dist_from_mid) in window {
                    if let Made::Place(place) = self.tree(p, out)? {
                        place_by_p.insert(p, place.clone());
                        candidates.push(BisectPoint { index: p, place, liked: self.liked(p), dist_from_mid });
                    }
                }
                if candidates.is_empty() {
                    return Err(End::Open("the commits between do not come apart".into()).into());
                }
                let spent: u64 = self.proofs.iter().map(|p| p.core_ms).sum();
                if spent > self.part.set.core_ms_a_red {
                    return Err(End::Open(format!("its test time is used up: {spent} ms")).into());
                }
                let check = Check::Test(self.red.test.clone());
                let picked = self.beside(false, |case| Ok(picker.pick(&case.red.test, case.part.set.wall_ms, candidates)?))?;
                self.rounds += 1;
                let mut asked = Vec::new();
                let mut proofs = Vec::new();
                let mut retry_indices = Vec::new();
                for (p, mut proof) in picked {
                    let Some(expected) = place_by_p.get(&p).cloned() else { continue };
                    if proof.place != expected || proof.check != check {
                        proof.answer = Answer::NotAnswered("the runner answered for another place or test".into());
                        proof.place = expected.clone();
                        proof.check = check.clone();
                    }
                    // The pick may share its job: a pass there points the search, and is no answer in the log.
                    if proof.answer != Answer::Passed {
                        self.part.log.append(self.part.time.now_ms(), Event::Answered(proof.clone()))?;
                    }
                    self.proofs.push(proof.clone());
                    let idx = asked.len();
                    asked.push((p, expected));
                    if matches!(proof.answer, Answer::NotAnswered(_)) {
                        retry_indices.push(idx);
                    }
                    proofs.push(proof);
                }
                if !retry_indices.is_empty() && self.part.set.ask_again > 0 {
                    let retry_places: Vec<Place> = retry_indices.iter().map(|&idx| asked[idx].1.clone()).collect();
                    let retried = self.ask_retries(&check, &retry_places, &BTreeSet::new(), self.part.set.ask_again, true)?;
                    for (idx, proof) in retry_indices.into_iter().zip(retried) {
                        proofs[idx] = proof;
                    }
                }
                bisect_steps += 1;
                (asked, proofs)
            } else {
                let k = if wide { room } else { self.part.set.commits_a_round }.clamp(1, points.len());
                let mut chosen: Vec<usize> = (1..=k).map(|j| points[j * points.len() / (k + 1)]).collect();
                chosen.dedup();
                let mut asked = Vec::new();
                let mut clashed = false;
                for p in chosen {
                    match self.tree(p, out)? {
                        Made::Place(place) => asked.push((p, place)),
                        Made::Clash(_) => {
                            silent.insert(p);
                            clashed = true;
                        }
                    }
                }
                if asked.is_empty() {
                    if clashed && self.overlay.is_some() {
                        continue;
                    }
                    return Err(End::Open("the commits between do not come apart".into()).into());
                }
                let places: Vec<Place> = asked.iter().map(|(_, p)| p.clone()).collect();
                // A later pass supersedes even an adjacent red. Stream answers into the log,
                // but narrow the interval only after every selected head has answered.
                let proofs = self.beside(false, |case| case.ask_of(&Check::Test(case.red.test.clone()), &places, &BTreeSet::new()))?;
                bisect_steps += 1;
                (asked, proofs)
            };
            let (mut answers, mut none, known) = (BTreeMap::new(), String::new(), others.len());
            for ((p, _), proof) in asked.iter().zip(&proofs) {
                match proof.answer {
                    Answer::Passed => drop(answers.insert(*p, true)),
                    Answer::Failed => match self.another(proof) {
                        Some(says) => drop(others.insert(*p, says)),
                        None => drop(answers.insert(*p, false)),
                    },
                    Answer::NotAnswered(ref why) => {
                        silent.insert(*p);
                        none.clone_from(why);
                    }
                }
            }
            in_vain = if answers.is_empty() && others.len() == known { in_vain + 1 } else { 0 };
            if in_vain > 2 {
                return Err(End::Open(format!("the commits between gave no answer: {none}")).into());
            }
            green = answers.iter().filter(|(_, pass)| **pass).map(|(p, _)| *p).max().unwrap_or(green);
            red = answers.iter().filter(|(p, pass)| !**pass && **p > green).map(|(p, _)| *p).min().unwrap_or(red);
        }
        let i = red - 1;
        if self.between[i].undoes.is_some() {
            return Err(End::Held { change: self.between[i].change.clone(), why: Hold::IsATakeOut }.into());
        }
        if out.contains(&i) {
            return Err(End::Open("the search came back to a change that was away".into()).into());
        }
        Ok(i)
    }

    /// The head as it is and without the guilty ones. "before" runs on the commit before the span go into the same round, for a
    /// red that was not searched. Of several, one that is not needed for it drops out of "out": it was cured since. None: red
    /// without them as well.
    fn confirm(&mut self, out: &mut Vec<usize>, before: usize) -> Result<Option<End>, Stop> {
        let (red_runs, cure_runs, head) = (self.part.set.red_runs, self.part.cure_runs(), self.proof_head());
        loop {
            // Those that went out since this head are away in every tree, and need no proof.
            let rows = self.part.log.after(0, usize::MAX)?;
            // One that was out before this head is not on it. Taken back once more it would take back what has come in like it since,
            // and that one would pass for innocent.
            let at = self.line.get(&head.commit).copied();
            let undone = |l: &Landed| undoes_of(&rows, l).any(|x| self.line.get(&x.place.commit).copied().is_some_and(|n| Some(n) <= at));
            let mut on: Vec<usize> = out.iter().copied().filter(|&i| !undone(&self.between[i])).collect();
            on.sort_unstable_by(|a, b| b.cmp(a));
            let still: Vec<usize> = on.iter().copied().filter(|&i| !is_gone(&rows, &self.between[i])).collect();
            if still.is_empty() {
                // Out already. On a head that still holds one of them there is nothing to ask; after it, only a run can tell
                // that the red is over. Its pass is in the log and closes the red; a fail means something else breaks it too.
                if !on.is_empty() {
                    return Ok(Some(End::Cured));
                }
                let places = vec![head.clone(); red_runs];
                return Ok(match said(&self.beside(false, |case| case.ask_solo(&places))?) {
                    Said::Pass => Some(End::Cured),
                    Said::Both => Some(End::Unsteady),
                    Said::Nothing => Some(End::Open("no answer on the head after the take-out".into())),
                    Said::Fail => None,
                });
            }
            // All of them away, and then all but one.
            let mut lots = vec![on.clone()];
            if on.len() > 1 {
                lots.extend(still.iter().map(|m| on.iter().copied().filter(|i| i != m).collect()));
            }
            let mut places = vec![head.clone(); red_runs];
            for (k, lot) in lots.iter().enumerate() {
                let away: Vec<&Landed> = lot.iter().map(|&i| &self.between[i]).collect();
                match self.part.trees.without(&head, &away)? {
                    Made::Place(p) => places.extend(vec![p; cure_runs]),
                    Made::Clash(paths) if k == 0 => {
                        self.still_red()?;
                        // Nothing else will show that it is this one.
                        if let ([i], true) = (&on[..], self.says.is_some() || self.overlay.is_some()) {
                            let i = *i;
                            if let Err(end) = self.turned(i, &[])? {
                                return Ok(Some(end));
                            }
                        }
                        return Ok(Some(End::Held { change: self.between[still[0]].change.clone(), why: Hold::Clash(paths) }));
                    }
                    Made::Clash(_) => return Ok(Some(End::Open("the guilty ones do not come apart from each other".into()))),
                }
            }
            let parent = places.len();
            places.extend(vec![self.heads[0].clone(); before]);
            let ordinary = places.len();
            let own = if before > 0 && self.between.len() == 1 && on == [0] {
                self.own_heads(&mut places, vec![0], parent..ordinary, &[], ordinary)?
            } else { None };
            let test_check = Check::Test(self.red.test.clone());
            let lots_len = lots.len();
            let answers = self.beside(true, |case| {
                let first_red_commit = case.first_red_commit().clone();
                case.ask_stream(&test_check, &places, &BTreeSet::new(), case.part.set.ask_again + 1, true, ordinary, own.as_ref(), |c, ans| {
                    let (as_it_is, rest) = ans[..ordinary].split_at(red_runs);
                    let (tried, before_it) = rest.split_at(cure_runs * lots_len);
                    let cured = &tried[..cure_runs];
                    if group_said(as_it_is) == Some(Said::Both)
                        || (head.commit == first_red_commit && any_passed(as_it_is))
                        || group_said(as_it_is) == Some(Said::Pass)
                        || group_said(cured) == Some(Said::Both)
                    {
                        return true;
                    }
                    if before > 0
                        && (group_said(before_it) == Some(Said::Both)
                            || (group_said(before_it) == Some(Said::Fail) && group_said(as_it_is) == Some(Said::Fail)))
                    {
                        return true;
                    }
                    if own.is_some() && group_said(as_it_is) == Some(Said::Fail) && group_said(before_it) == Some(Said::Pass) {
                        return group_said(cured) == Some(Said::Pass) || c.proven_heads(&own, ans).is_some();
                    }
                    before == 0
                        && group_said(as_it_is) == Some(Said::Fail)
                        && group_said(cured) == Some(Said::Fail)
                })
            })?;
            let (as_it_is_slots, rest) = answers[..ordinary].split_at(red_runs);
            let (tried_slots, before_it_slots) = rest.split_at(cure_runs * lots_len);
            let (cured_slots, one_kept_slots) = tried_slots.split_at(cure_runs);
            if before > 0 {
                match group_said(before_it_slots) {
                    None | Some(Said::Pass) => {}
                    Some(Said::Fail) => return Ok(Some(End::NoChange)),
                    Some(Said::Both) => return Ok(Some(End::Unsteady)),
                    Some(Said::Nothing) => return Ok(Some(End::Open("no answer on the head before it".into()))),
                }
            }
            if group_said(as_it_is_slots) == Some(Said::Both)
                || (&head.commit == self.first_red_commit() && any_passed(as_it_is_slots))
                || group_said(cured_slots) == Some(Said::Both)
            {
                return Ok(Some(End::Unsteady));
            }
            if group_said(as_it_is_slots) == Some(Said::Pass) {
                return Ok(Some(End::Cured));
            }
            if before > 0 && group_said(before_it_slots).is_none() {
                return Ok(Some(End::Open("no answer on the head before it".into())));
            }
            let as_it_is = collect_done(as_it_is_slots);
            let cured = collect_done(cured_slots);
            if self.says.is_none() {
                self.says = self.why(&as_it_is);
            }
            if own.is_some() && group_said(cured_slots) != Some(Said::Pass) {
                if let Some((i, green)) = self.proven_heads(&own, &answers) {
                    return self.go_by_heads(i, &as_it_is, &green);
                }
            }
            let one_kept: Vec<Said> = one_kept_slots.chunks(cure_runs).map(|c| said(&collect_done(c))).collect();
            match (said(&as_it_is), said(&cured)) {
                (Said::Fail, Said::Pass) => {}
                (Said::Both, _) | (_, Said::Both) => return Ok(Some(End::Unsteady)),
                (Said::Pass, _) if &head.commit == self.first_red_commit() => return Ok(Some(End::Unsteady)),
                (Said::Pass, _) => return Ok(Some(End::Cured)),
                (Said::Fail, Said::Fail) => {
                    // What is left says why itself.
                    self.says = self.why(&cured);
                    return Ok(None);
                }
                (Said::Fail, Said::Nothing) => return self.no_build(out, &as_it_is, &cured[0].place).map(Some),
                _ => return Ok(Some(End::Open("no answer at the confirmation".into()))),
            }
            if one_kept.iter().any(|s| matches!(s, Said::Both | Said::Nothing)) {
                return Ok(Some(End::Open("one of the guilty ones alone gives no clear answer".into())));
            }
            // Green although this one stays on main.
            if let Some(k) = one_kept.iter().position(|s| *s == Said::Pass) {
                *out = on.iter().copied().filter(|i| *i != still[k]).collect();
                continue;
            }
            let mut goes: Vec<Landed> = still.iter().map(|&i| self.between[i].clone()).collect();
            if let Some(l) = goes.iter().find(|l| l.undoes.is_some()) {
                return Ok(Some(End::Held { change: l.change.clone(), why: Hold::IsATakeOut }));
            }
            goes.sort_by_key(|l| std::cmp::Reverse(self.line.get(&l.place.commit).copied()));
            let changes = goes.iter().rev().map(|l| l.change.clone()).collect();
            return self.goes(goes, &as_it_is, &cured, End::Out { changes, together: Vec::new() }).map(Some);
        }
    }

    /// Nobody answered on the head without these, and the one found last is why, if main does not build without it. That is no
    /// proof of its guilt as a take-out needs it: so it stays, and is named for what main's own line says of it, green right
    /// before it and red with it.
    fn no_build(&mut self, out: &[usize], as_it_is: &[Proof], without: &Place) -> Result<End, Stop> {
        let none = || End::Open("no answer at the confirmation".into());
        let Some((&i, others)) = out.split_last() else { return Ok(none()) };
        let Some(boxes) = self.unbuilt(&as_it_is[0].place, without, i)? else { return Ok(none()) };
        let red = self.elsewhere(as_it_is, &[])?;
        let [before, _] = match self.turned(i, others)? {
            Ok(both) => both,
            Err(end) => return Ok(end),
        };
        // If later landings of the same lane are what kept main from building without `one`, hand off to `with_those_on_it`.
        let rows = self.part.log.after(0, usize::MAX)?;
        let together = {
            let one = &self.between[i];
            let mut same = same_lane_after(&rows, one, &[]);
            if same.is_empty() {
                None
            } else {
                same.push(one);
                match self.part.trees.without(&as_it_is[0].place, &same)? {
                    Made::Place(p) => Some((p, Check::Types(one.touched.parts.clone()))),
                    Made::Clash(_) => None,
                }
            }
        };
        if let Some((together, types)) = together {
            if self.ask_of(&types, std::slice::from_ref(&together), &BTreeSet::new())?.pop().is_some_and(|p| p.answer == Answer::Passed) {
                return Ok(End::Held { change: self.between[i].change.clone(), why: Hold::Clash(Vec::new()) });
            }
        }
        let one = &self.between[i];
        let job = |p: &Proof| format!("{} {}", p.runner, p.job);
        let why = format!(
            "{NO_BUILD} ({}, {}): later changes stand on it, so it can not be taken out by itself. The test was green right before it landed ({}) and is red since ({}). Please cure it on its branch and enter it again",
            job(&boxes[0]), job(&boxes[1]), job(&before), job(&red[0])
        );
        Ok(End::Held { change: one.change.clone(), why: Hold::NoBuild(why) })
    }

    /// Main's own line on this change, those of "others" away: green right before it, and red with it as the hunted red is. Else
    /// how the hunt ends.
    fn turned(&mut self, i: usize, others: &[usize]) -> Result<Result<[Proof; 2], End>, Stop> {
        let (Made::Place(before), Made::Place(with)) = (self.tree(i, others)?, self.tree(i + 1, others)?) else {
            return Ok(Err(End::Open("the commits between do not come apart".into())));
        };
        let check = Check::Test(self.red.test.clone());
        let known = |at: &Place| self.proofs.iter().filter(|p| p.place.commit == at.commit && p.check == check).cloned().collect::<Vec<_>>();
        let (mut green, mut red) = if self.picker.is_some() { (Vec::new(), Vec::new()) } else { (known(&before), known(&with)) };
        if (said(&green), said(&red)) != (Said::Pass, Said::Fail) {
            let green_runs = self.part.green_runs();
            let mut places = vec![before; green_runs];
            places.extend(vec![with; self.part.set.red_runs]);
            green = self.ask_solo(&places)?;
            red = green.split_off(green_runs);
        }
        for p in green.iter().chain(&red).filter(|p| p.answer == Answer::Failed) {
            if let Some(says) = self.another(p) {
                return Ok(Err(self.hidden(&says)));
            }
        }
        Ok(match (said(&green), said(&red)) {
            (Said::Pass, Said::Fail) => Ok([green.swap_remove(0), red.swap_remove(0)]),
            (Said::Both, _) | (_, Said::Both) => Err(End::Unsteady),
            _ => Err(End::Open(format!("{} is not shown: the test is not green right before it and red with it", self.between[i].change.0))),
        })
    }

    /// Whether the head builds, and does not without this change: two boxes say so, or it is not known.
    fn unbuilt(&mut self, head: &Place, without: &Place, i: usize) -> Result<Option<[Proof; 2]>, Stop> {
        if let Some(known) = self.unbuilt.get(&without.tree) {
            return Ok(known.clone());
        }
        let types = Check::Types(self.between[i].touched.parts.clone());
        let mut first = self.ask_of(&types, &[head.clone(), without.clone()], &BTreeSet::new())?;
        let (red, head) = (first.pop(), first.pop());
        let mut both = None;
        let one_place = self.part.run.one_place();
        if let Some(red) = red.filter(|p| p.answer == Answer::Failed && head.is_some_and(|h| h.answer == Answer::Passed)) {
            if let Some(on) = box_of(&red.runner).map(str::to_owned) {
                let again = self.ask_of(&types, std::slice::from_ref(without), &BTreeSet::from([on.clone()]))?.pop();
                let other = |p: &Proof| {
                    if one_place {
                        !red.job.is_empty() && !p.job.is_empty() && p.job != red.job
                    } else {
                        box_of(&p.runner).is_some_and(|b| b != on)
                    }
                };
                both = again.filter(|p| p.answer == Answer::Failed && other(p)).map(|again| [red, again]);
            }
        }
        self.unbuilt.insert(without.tree.clone(), both.clone());
        Ok(both)
    }

    fn undoes_gone(&self, i: usize) -> bool {
        self.between[i].undoes.as_ref().is_some_and(|c| self.gone.contains(c))
    }

    /// Main after its first "upto" changes, without "out" and without what is gone at the end of the span anyway.
    fn tree(&mut self, upto: usize, out: &[usize]) -> Result<Made, Fault> {
        let between = &self.between[..upto];
        let undone_here = |c: &ChangeId| between.iter().any(|l| l.undoes.as_ref() == Some(c));
        let away: Vec<&Landed> = between
            .iter()
            .enumerate()
            .rev()
            .filter(|(i, l)| out.contains(i) || (self.gone.contains(&l.change) && !undone_here(&l.change)))
            .map(|(_, l)| l)
            .collect();
        let base = if away.is_empty() {
            self.heads[upto].clone()
        } else {
            match self.part.trees.without(&self.heads[upto], &away)? {
                Made::Place(p) => p,
                clash => return Ok(clash),
            }
        };
        if upto > 0 {
            if let Some(one) = self.overlay.clone() {
                if self.line.get(&self.heads[upto].commit) < self.line.get(&one.place.commit) {
                    return match self.part.trees.with(&base, &one)? {
                        Made::Place(p) => {
                            self.mark_overlay(&p.commit, &one);
                            Ok(Made::Place(p))
                        }
                        clash => Ok(clash),
                    };
                }
            }
        }
        Ok(Made::Place(base))
    }

    fn probe_before_first(&mut self) -> Result<(), Fault> {
        let Some(parent) = self.pre_first.clone() else { return Ok(()) };
        let check = Check::Test(self.red.test.clone());
        let rows = self.part.log.after(0, usize::MAX)?;
        let asked = rows.iter().any(|e| match &e.event {
            Event::Answered(p) => p.check == check && p.place.commit == parent.commit && matches!(p.answer, Answer::Passed | Answer::Failed),
            Event::PassedBatch(b) => b.place.commit == parent.commit && b.tests.iter().any(|t| t.test == self.red.test),
            _ => false,
        });
        if asked {
            return Ok(());
        }
        // fail-open-allow: no answer leaves the hunt as it was, and the words then claim no more than the log shows
        let _ = self.ask_solo(&[parent]);
        Ok(())
    }

    /// Proof round: asks this red's test alone (never coalesced with another test in a shared job).
    fn ask_solo(&mut self, places: &[Place]) -> Result<Vec<Proof>, Stop> {
        self.ask_solo_but(places, &BTreeSet::new())
    }

    /// Proof round on any box but these, running this red's test alone.
    fn ask_solo_but(&mut self, places: &[Place], not_on: &BTreeSet<String>) -> Result<Vec<Proof>, Stop> {
        self.ask_retries(&Check::Test(self.red.test.clone()), places, not_on, self.part.set.ask_again + 1, true)
    }

    fn ask_of(&mut self, check: &Check, places: &[Place], not_on: &BTreeSet<String>) -> Result<Vec<Proof>, Stop> {
        self.ask_retries(check, places, not_on, self.part.set.ask_again + 1, false)
    }

    fn ask_retries(&mut self, check: &Check, places: &[Place], not_on: &BTreeSet<String>, tries: usize, solo: bool) -> Result<Vec<Proof>, Stop> {
        self.ask_rounds(check, places, not_on, tries, solo, places.len())
    }

    fn ask_rounds(&mut self, check: &Check, places: &[Place], not_on: &BTreeSet<String>, tries: usize, solo: bool, again: usize) -> Result<Vec<Proof>, Stop> {
        let answers = self.ask_stream(check, places, not_on, tries, solo, again, None, |_, _| false)?;
        Ok(answers.into_iter().flatten().collect())
    }

    /// Streams each finished job's answers into the log and to `decide` as soon as they arrive.
    /// Once `decide(self, &answers)` returns `true`, remaining jobs in the round are called off and count as no answer and no red.
    #[allow(clippy::too_many_arguments)]
    fn ask_stream(
        &mut self,
        check: &Check,
        places: &[Place],
        not_on: &BTreeSet<String>,
        tries: usize,
        solo: bool,
        again: usize,
        own: Option<&OwnHeads>,
        decide: impl Fn(&Self, &[Option<Proof>]) -> bool + Sync,
    ) -> Result<Vec<Option<Proof>>, Stop> {
        let spent: u64 = self.proofs.iter().map(|p| p.core_ms).sum();
        if spent > self.part.set.core_ms_a_red {
            return Err(End::Open(format!("its test time is used up: {spent} ms")).into());
        }
        let ask = |p: &Place| Ask {
            check: check.clone(),
            place: p.clone(),
            why: For::Blame,
            change: None,
            wall_ms: self.part.set.wall_ms,
        };
        let mut answers: Vec<Option<Proof>> = vec![None; places.len()];
        // The runners that answered a place's command missing (exit 127) so far: one can be its own box's lack,
        // so a place is dead only once two different runners said so.
        let mut missing: Vec<BTreeSet<String>> = vec![BTreeSet::new(); places.len()];
        // A job of this red's test alone, or one that may hold other tests too.
        let shared = !solo && !self.alone && self.picker.is_some() && matches!(check, Check::Test(_));
        for round in 0..tries {
            let open: Vec<usize> = (0..if round == 0 { places.len() } else { again })
                .filter(|&i| match &answers[i] {
                    // A place whose test command is not there answers the same every time — but one runner's
                    // 127 can be that box's lack, not the place's: it is not asked again only once two
                    // different runners said so.
                    Some(p) if p.answer.command_missing() => missing[i].len() < 2,
                    Some(p) => matches!(p.answer, Answer::NotAnswered(_)),
                    None => true,
                })
                .collect();
            if open.is_empty() {
                break;
            }
            let asks: Vec<Ask> = open.iter().map(|&i| ask(&places[i])).collect();
            let state = Mutex::new((std::mem::take(&mut answers), Vec::<Proof>::new(), 0usize, false, None::<Fault>));
            let receive = |batch: Vec<(usize, Proof)>| {
                let mut st = state.lock().unwrap_or_else(PoisonError::into_inner);
                if st.3 || st.4.is_some() {
                    return false;
                }
                for (k, mut p) in batch {
                    let (Some(&i), Some(a)) = (open.get(k), asks.get(k)) else { continue };
                    // An answer to another question is no answer.
                    if p.place != a.place || p.check != a.check {
                        p.answer = Answer::NotAnswered("the runner answered for another place or test".into());
                        p.place = a.place.clone();
                        p.check = a.check.clone();
                    }
                    // A pass beside other tests may be their doing, and in the log it would close the red.
                    // Synthetic overlay answers stay inside this hunt and move no clock or record of main.
                    if !(shared && p.answer == Answer::Passed) && !self.overlay_commits.contains(&a.place.commit) {
                        if let Err(f) = self.part.log.append(self.part.time.now_ms(), Event::Answered(p.clone())) {
                            st.4 = Some(f);
                            return false;
                        }
                    }
                    // The log keeps the answer as it was. On the commit where the red of the old words ends, and only there, one
                    // that says other words is a pass for this red: it is where this red's search starts from.
                    if self.red.old_words.as_ref().is_some_and(|m| m.commit == p.place.commit) && p.answer == Answer::Failed && self.another(&p).is_some() {
                        p.answer = Answer::Passed;
                    }
                    st.1.push(p.clone());
                    st.0[i] = Some(p);
                    st.2 += 1;
                }
                if decide(self, &st.0) {
                    st.3 = true;
                    return false;
                }
                true
            };
            // The first send contains every slot, in order. Never reuse slot numbers on a retry.
            if let Some(own) = own.filter(|_| round == 0) {
                self.part.run.run_parents(&asks, &own.split, &receive);
            } else {
                self.part.run.run_each(&asks, not_on, solo || self.alone, &receive);
            }
            let (got_answers, mut round_proofs, received, decided, err) = state.into_inner().unwrap_or_else(PoisonError::into_inner);
            answers = got_answers;
            for (i, p) in answers.iter().enumerate() {
                if let Some(p) = p.as_ref().filter(|p| p.answer.command_missing()) {
                    if let Some(b) = box_of(&p.runner) {
                        missing[i].insert(b.to_owned());
                    }
                }
            }
            self.rounds += 1;
            self.proofs.append(&mut round_proofs);
            if let Some(f) = err {
                return Err(f.into());
            }
            if decided {
                break;
            }
            if received != asks.len() {
                return Err(Fault(format!("asked {} runs, got {} answers", asks.len(), received)).into());
            }
        }
        Ok(answers)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn proof(runner: &str, answer: Answer) -> Proof {
        let oid = Oid::try_from("a".repeat(40)).unwrap();
        let place = Place { commit: oid.clone(), tree: oid.clone(), parent: oid };
        Proof { check: Check::Secrets, place, answer, inputs: None, runner: runner.into(), job: "j".into(), started_ms: 0, ended_ms: 1, core_ms: 1, tests_ms: 0 }
    }

    /// A change of `files` files by `author`, and the landing of one of them by `landed_by`.
    fn wide(files: usize, author: &str, lane: &str, landed_by: Option<&str>) -> (Landed, Since) {
        let oid = Oid::try_from("b".repeat(40)).unwrap();
        let at = Oid::try_from("c".repeat(40)).unwrap();
        let touched: crate::kinds::Names = (0..files).map(|n| format!("pkg/f{n}.rs")).collect();
        let of = Landed { change: ChangeId(lane.into()), author: author.into(), place: Place { commit: oid.clone(), tree: oid.clone(), parent: oid }, touched: Touched { paths: touched, ..Default::default() }, chosen: vec![], asked_at_ms: 0, waited: vec![], undoes: None, unread: false, none_owed: None, reader_ms: 0, lines: None, looked_at: None };
        let since = Since { change: Some(ChangeId("lane/other-1230".into())), commit: at, paths: ["pkg/f3.rs".into()].into(), author: landed_by.map(String::from) };
        (of, since)
    }

    /// danger: reached-people: a wide change asked about at its push for every landing that touched one of its files stays on main while strangers land in it.
    #[test]
    fn take_out_of_a_wide_change_goes_when_only_strangers_land_in_its_files() {
        let none = &|_: &BTreeSet<String>| false;
        let (of, stranger) = wide(107, "fleet-demopc", "lane/neon-15865-wave26c-1230", Some("fleet-demoxc-qwen-2"));
        assert!(may_be_the_cure(&[stranger], none, &of).is_none(), "a stranger's file of a wide change is no cure");
        let (of, own_author) = wide(107, "fleet-demopc", "lane/neon-15865-wave26c-1230", Some("fleet-demopc"));
        assert!(may_be_the_cure(&[own_author], none, &of).is_some(), "the author's own landing is still asked");
        // The count decides where wide begins, not taste: a change of 22 files, the widest a green answer came from, stops as ever.
        let (of, stranger_narrow) = wide(22, "fleet-demopc", "lane/neon-15865-docs-misc-1228", Some("fleet-demoxc-qwen-2"));
        assert!(may_be_the_cure(&[stranger_narrow], none, &of).is_some(), "a narrow change is stopped by a file it touched");
    }

    #[test]
    fn not_the_box_normalizes_room_prefix_and_rejects_unknown() {
        let red = |rs: &[&str]| rs.iter().map(|r| proof(r, Answer::Failed)).collect::<Vec<_>>();
        let green = |rs: &[&str]| rs.iter().map(|r| proof(r, Answer::Passed)).collect::<Vec<_>>();
        // Same physical box via room ("rooms:alpha") and ordinary job ("alpha") is ONE box, never two.
        assert!(!not_the_box(&red(&["rooms:alpha", "alpha"]), &green(&["beta"])));
        // Red in a room on alpha and green in a job on alpha happened on the same box -> not the box.
        assert!(not_the_box(&red(&["rooms:alpha"]), &green(&["alpha"])));
        // Two distinct known boxes confirm each other, regardless of room prefix.
        assert!(not_the_box(&red(&["rooms:alpha", "rooms:beta"]), &green(&["gamma"])));
        assert!(not_the_box(&red(&["rooms:alpha", "beta"]), &green(&["gamma"])));
        // Unnamed / unknown / fallback runners never confirm anything.
        assert!(!not_the_box(&red(&["rooms:unknown", "unknown"]), &green(&["beta"])));
        assert!(!not_the_box(&red(&["rooms:unknown"]), &green(&["rooms:unknown"])));
        assert!(!not_the_box(&red(&["rooms:alpha", "rooms:unknown"]), &green(&["beta"])));
        assert!(!not_the_box(&red(&["rooms:alpha", "fab"]), &green(&["beta"])));
        // One-machine Guilt::proven falsifier: 1 green alone or 2 greens from the same job are rejected; 2 distinct green jobs pass.
        let test = TestId::try_from(["shop", "t.sh", "t"].map(String::from)).unwrap();
        let oid = |c: &str| Oid::try_from(c.repeat(40)).unwrap();
        let head = Place { commit: oid("a"), tree: oid("a"), parent: oid("1") };
        let without = Place { commit: oid("b"), tree: oid("b"), parent: oid("a") };

        let landed = Landed { change: ChangeId("c1".into()), author: "a".into(), place: head.clone(), touched: Touched::default(), chosen: vec![], asked_at_ms: 0, waited: vec![], undoes: None, unread: false, none_owed: None, reader_ms: 0, lines: None, looked_at: None };
        let mk = |place: &Place, answer: Answer, job: &str, started_ms: u64| Proof { check: Check::Test(test.clone()), place: place.clone(), answer, inputs: None, runner: "box-a".into(), job: job.into(), started_ms, ended_ms: started_ms + 1, core_ms: 1 , tests_ms: 0 };
        let reds = [mk(&head, Answer::Failed, "r1", 0), mk(&head, Answer::Failed, "r2", 10)];
        let twice = Twice::shown(&reds, std::slice::from_ref(&landed), 10, true).expect("two distinct reds on one_place");
        let g1 = mk(&without, Answer::Passed, "g1", 20);
        let g1_dup = mk(&without, Answer::Passed, "g1", 30);
        let g2 = mk(&without, Answer::Passed, "g2", 30);
        assert!(Guilt::proven(&test, vec![landed.clone()], &reds, std::slice::from_ref(&g1), &twice, true).is_none(), "1 green alone must be rejected");
        assert!(Guilt::proven(&test, vec![landed.clone()], &reds, &[g1.clone(), g1_dup], &twice, true).is_none(), "same green job replayed twice must be rejected");
        assert!(Guilt::proven(&test, vec![landed], &reds, &[g1, g2], &twice, true).is_some(), "2 distinct green jobs must prove guilt");
    }

    #[test]
    fn bisect_window_stays_within_middle_half_and_at_most_one_extra_step() {
        let pts: Vec<usize> = (1..=63).collect();
        let w = bisect_window(&pts, pts.len(), 0);
        // Middle half of 63 points: indices 15..=47 -> values 16..=48.
        assert_eq!(w.first().unwrap().0, 16);
        assert_eq!(w.last().unwrap().0, 48);
        assert!(w.iter().any(|&(p, d)| p == 32 && d == 0));
        // Even if the worst-case branch is hit every round, total steps never exceeds ceil_log2(64) + 1 = 7.
        let (mut lo, mut hi, mut steps) = (0usize, 64usize, 0usize);
        while hi - lo > 1 {
            let cur: Vec<usize> = (lo + 1..hi).collect();
            let w = bisect_window(&cur, 63, steps);
            // Adversarially pick the boundary point of `w` and always take the larger half.
            let p = w.last().unwrap().0;
            if p - lo >= hi - p {
                hi = p;
            } else {
                lo = p;
            }
            steps += 1;
        }
        assert!(steps <= ceil_log2(64) + 1, "expected <= 7 steps, took {steps}");
    }
}
