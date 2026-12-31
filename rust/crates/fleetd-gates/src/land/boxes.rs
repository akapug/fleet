//! C's and D's place to run tests for a project whose checks are jobs on other boxes: one job lists a head's tests, and one
//! job builds a head once and runs every test asked of it, however many asks there are.

use super::next::{proof, ByFab, Goes, HeldLog, Hosts, Tracked, NEVER};
use super::shared::{publish_dir, publish_state};
use fleetd_land::kinds::{Answer, Check, Fault, Oid, Place, Proof, TestId};
use fleetd_land::project::{self, listed_rows, reads_carried, splice_lister, whole_listed_split, Row};
use fleetd_land::seams::{Ask, Carried, Listed, Run, Shop, Time, Wall, CARRIED_FILE};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet, VecDeque};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::mpsc::{channel, Receiver, RecvTimeoutError, Sender};
use std::sync::{Condvar, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

/// Up to so many tests are a few.
const FEW: usize = 20;
/// How many recently listed trees remember the box that built them.
const LISTED_CAP: usize = 8;

/// The boxes with a warm place, each as the words that send a job there, as the settings have them now: the parts of a head go
/// one after the other on each. None: any box, and all parts at once.
pub type Warm = Box<dyn Fn() -> Vec<Vec<String>> + Send + Sync>;

pub struct Boxes {
    jobs: ByFab,
    warm: Warm,
    /// Since when each test is known red here, and the boxes that have answered: what two halves of a test need to start together.
    red_since: Mutex<HashMap<TestId, u64>>,
    heard_of: Mutex<BTreeSet<String>>,
    /// The project's time between the two reds of a proof. Never: the halves run one after the other.
    pub(super) apart_ms: u64,
    /// The global folder this engine stands in, for the readings its pages draw from. None: they are not written.
    pub(super) estate: Option<PathBuf>,
    /// Where each test was last red. A red of one box alone says as much about the box.
    red_on: Mutex<HashMap<TestId, String>>,
    /// The box where `list` last built a tree, so test runs on that same tree prefer its warm slot.
    listed_on: Mutex<VecDeque<(Oid, String)>>,
    /// Active primary (`first`) runs per tree so concurrent `again`/confirm jobs yield its warm listing box.
    primary_active: Mutex<HashMap<Oid, usize>>,
    /// The heads whose parts the process before this one sent and [Self::left] hears, and no round of this process.
    left_of: Mutex<HashSet<Oid>>,
    /// The folders of part jobs that somebody here hears: a round or [Self::left], never both.
    taken: Mutex<HashSet<PathBuf>>,
    /// Told once a round has asked for its parts, so that it takes its own before [Self::left] takes the rest.
    round_came: (Mutex<bool>, Condvar),
    /// So long [Self::left] waits for that round: none may come, where the newest head is listed already.
    round_wait_ms: u64,
    /// How often each job's answer is in the log from the process before: a red told twice would pass for two.
    logged: Mutex<HashMap<(String, Check), usize>>,
    list_wall_ms: u64,
    tests_a_job: usize,
    /// So long a job has for its first answer.
    first_ms: Option<u64>,
    read_ms: u64,
}

/// How often a job that waits for a box is looked at.
const LOOK_AGAIN_MS: u64 = 60_000;
/// How often a job that runs is asked for what it has printed since.
const READ_MS: u64 = 15_000;
/// So long the part jobs of the process before are held for the first round.
const ROUND_WAIT_MS: u64 = 300_000;
/// How long verified job metadata (`job get`) is reused across consecutive green log polls before refreshing.
const META_REFRESH_MS: u64 = 30_000;
const NAMES: &str = "names.json";
const ROUND: &str = "round.json";

/// A job that is on its way: its name as soon as it has one, and whether it is called off.
#[derive(Default)]
struct Going {
    job: Mutex<String>,
    off: AtomicBool,
    /// Its box is still to be told to who waits for it.
    unplaced: AtomicBool,
    /// It lists and runs a whole part: only answers of tests it listed before its whole-line are told.
    whole_part: bool,
}

/// Controls and callbacks for following or running a job (a whole part or a single batch).
struct PartWatch<'a> {
    /// Stops this job without keeping its listing (sibling failed before listing, log faulted, or caller cancelled).
    abort: &'a AtomicBool,
    /// Stops a listed part cleanly when the round's time (`round_ms`) is over; its listing and answers still count.
    round_off: &'a AtomicBool,
    poll_ms: u64,
    on_taken: Option<&'a (dyn Fn() + Sync)>,
    on_listed: Option<&'a (dyn Fn(bool) + Sync)>,
}

/// The record of a job that has ended, and the rows it printed that nobody has heard yet.
type Heard = Result<(Proof, Vec<Row>), Fault>;
/// Hears the rows a job has printed since the last look, with its record by then.
type Hears<'a> = &'a (dyn Fn(&Proof, Vec<Row>) + Sync);

/// One job of tests as it was sent. Its folder in the store stays until its answer is there, so that a process that starts
/// again takes the job over and no restart loses a round.
#[derive(Debug, Clone, Serialize, Deserialize)]
struct Sent {
    place: Place,
    rounds: usize,
    names: Vec<TestId>,
    not_on: BTreeSet<String>,
    /// Boxes softly avoided via `FAB_AVOID_HOSTS` (yields when no other box fits, so single-box estates never stall).
    #[serde(default)]
    avoid: BTreeSet<String>,
    wall_ms: u64,
    /// The client's words it was sent with.
    words: Vec<String>,
    /// A hunt asked it. A pass then says something only to that hunt, and would close the red for everybody else.
    #[serde(default)]
    blame: bool,
    /// When set, this job lists and runs one whole part (`tests_parts`) with this exact command instead of `project.tests --run`.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    part_cmd: Vec<String>,
    /// Somebody waits to hear its box.
    #[serde(skip)]
    tell_box: bool,
}

/// Hears the box a job stands on, once it has one.
type Placed<'a> = Option<&'a (dyn Fn(&str) + Sync)>;

impl Sent {
    fn write(&self, rounds: &Path) -> std::io::Result<PathBuf> {
        self.write_with_carried(rounds, None)
    }

    fn write_with_carried(&self, rounds: &Path, carried: Option<&[u8]>) -> std::io::Result<PathBuf> {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let at = SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default().as_millis();
        let id = format!("{at}-{}-{}", std::process::id(), NEXT.fetch_add(1, Ordering::Relaxed));
        let (new, dir) = (format!("{id}.new"), id);
        std::fs::create_dir_all(rounds.join(&new))?;
        // The order is published file by file and then as one folder, each synced: a power loss between the write and
        // the rename used to leave an empty round.json, which the process that takes this job over reads as a fault.
        publish_state(&rounds.join(&new).join(NAMES), &serde_json::to_vec(&self.names)?)?;
        if let Some(bytes) = carried {
            publish_state(&rounds.join(&new).join(CARRIED_FILE), bytes)?;
        }
        publish_state(&rounds.join(&new).join(ROUND), &serde_json::to_vec(self)?)?;
        publish_dir(rounds, &new, &dir)?;
        Ok(rounds.join(dir))
    }
}

struct PrimaryHold<'a> {
    active: &'a Mutex<HashMap<Oid, usize>>,
    trees: Vec<Oid>,
}

impl<'a> PrimaryHold<'a> {
    fn new(active: &'a Mutex<HashMap<Oid, usize>>, trees: Vec<Oid>) -> Self {
        if !trees.is_empty() {
            let mut map = lock(active);
            for tree in &trees {
                *map.entry(tree.clone()).or_default() += 1;
            }
        }
        Self { active, trees }
    }
}

impl Drop for PrimaryHold<'_> {
    fn drop(&mut self) {
        if !self.trees.is_empty() {
            let mut map = lock(self.active);
            for tree in &self.trees {
                if let Some(n) = map.get_mut(tree) {
                    *n -= 1;
                    if *n == 0 {
                        map.remove(tree);
                    }
                }
            }
        }
    }
}

impl Boxes {
    pub fn new(jobs: ByFab, warm: Warm, list_wall_ms: u64, tests_a_job: usize, first_ms: Option<u64>) -> Self {
        Self { jobs, warm, red_since: Mutex::default(), heard_of: Mutex::default(), apart_ms: u64::MAX, estate: None, red_on: Mutex::default(), listed_on: Mutex::default(), primary_active: Mutex::default(), left_of: Mutex::default(), taken: Mutex::default(), round_came: Default::default(), round_wait_ms: ROUND_WAIT_MS, logged: Mutex::default(), list_wall_ms, tests_a_job, first_ms, read_ms: READ_MS }
    }

    fn primary_holds(&self, tree: &Oid) -> bool {
        lock(&self.primary_active).get(tree).copied().unwrap_or(0) > 0
    }

    fn note_listed(&self, tree: &Oid, runner: &str) {
        if runner.is_empty() || runner == "fab" || runner.starts_with('-') || runner.chars().any(char::is_whitespace) {
            return;
        }
        let mut listed = lock(&self.listed_on);
        listed.retain(|(t, _)| t != tree);
        listed.push_back((tree.clone(), runner.to_owned()));
        while listed.len() > LISTED_CAP {
            listed.pop_front();
        }
    }

    fn preferred_host(&self, tree: &Oid, words: &[String], not_on: &BTreeSet<String>) -> Option<String> {
        let host = lock(&self.listed_on).iter().rev().find(|(t, _)| t == tree).map(|(_, h)| h.clone())?;
        if not_on.contains(&host) || words_pin_or_exclude(words, &host) || env_excludes_host(&host) {
            return None;
        }
        Some(host)
    }

    fn any(&self) -> Vec<String> {
        let project = (self.jobs.project)();
        project.jobs.test.as_ref().unwrap_or(&project.job).clone()
    }

    /// The project's `tests` command there, with `more` after it, as one job sent with these words and to none of the boxes in `hosts.not_on`.
    fn send(&self, ask: &Ask, words: &[String], more: &[String], sent: Option<(&Path, &Going)>, hosts: Hosts<'_>, caller_off: &AtomicBool) -> Result<Proof, Fault> {
        let tests = (self.jobs.project)().tests.clone();
        if tests.is_empty() {
            return Err(Fault("the project has no command that lists its tests".into()));
        }
        let tests = splice_lister(tests);
        let name = memory_asked(words);
        let named = sent.map(|_| ["sh", "-c", &format!("exec \"$@\" \"$FAB_INPUT_DIR/{NAMES}\""), &name].map(String::from));
        let argv: Vec<String> = named.iter().flatten().chain(&tests).chain(more).cloned().collect();
        let names = sent.map(|s| s.0.join(NAMES));
        let offs = [sent.map_or(&NEVER, |s| &s.1.off), caller_off];
        let tracked = names.as_deref().zip(sent.map(|s| &s.1.job)).map(|(file, job)| Tracked { file, job, on_taken: None });
        Ok(self.jobs.command(ask, words, tracked, &argv, hosts, &offs))
    }

    /// Sends one whole-part list+run command (`tests_parts`), bound to `dir`'s folder key so a restart takes it over.
    fn send_part(&self, ask: &Ask, dir: &Path, sent: &Sent, going: &Going, watch: &PartWatch<'_>) -> Result<Proof, Fault> {
        if sent.part_cmd.is_empty() {
            return Err(Fault("the part has no command".into()));
        }
        let argv = splice_lister(sent.part_cmd.clone());
        let carried = dir.join(CARRIED_FILE);
        let input = if carried.is_file() { carried } else { dir.join(NAMES) };
        let offs = [&going.off, watch.abort, watch.round_off];
        let hosts = Hosts { not_on: &sent.not_on, avoid: &sent.avoid };
        Ok(self.jobs.command(ask, &sent.words, Some(Tracked { file: &input, job: &going.job, on_taken: watch.on_taken }), &argv, hosts, &offs))
    }

    /// Sends one whole-part job (or takes over one left on disk), streaming answer rows to `hears` while it runs, and returning
    /// its whole listing once `{"listed": N}` is verified. Deletes `dir` unless this process is shutting down (`over`).
    fn ask_part(&self, dir: &Path, sent: &Sent, going: &Going, watch: &PartWatch<'_>, hears: Hears) -> Heard {
        let got = self.heard_part(dir, sent, going, watch, hears);
        if got.is_ok() || !self.jobs.over.load(Ordering::SeqCst) {
            let _ = std::fs::remove_dir_all(dir); // fail-open-allow: one that stays is taken over after a restart
            lock(&self.taken).remove(dir);
        }
        got
    }

    /// What the log holds already of the jobs that may be taken over, by job and check.
    pub fn logged(&self, known: HashMap<(String, Check), usize>) {
        *lock(&self.logged) = known;
    }

    fn unlogged(&self, mut heard: Vec<Proof>) -> Vec<Proof> {
        let mut logged = lock(&self.logged);
        heard.retain(|p| logged.get_mut(&(p.job.clone(), p.check.clone())).filter(|n| **n > 0).map(|n| *n -= 1).is_none());
        heard
    }

    /// The jobs left in the store that have no answer yet, each with its folder.
    fn left_jobs(&self) -> Vec<(PathBuf, Option<Sent>)> {
        let dirs = std::fs::read_dir(self.rounds()).into_iter().flatten().flatten(); // fail-open-allow: mostly there is none
        let read = |dir: &PathBuf| serde_json::from_slice::<Sent>(&std::fs::read(dir.join(ROUND)).ok()?).ok(); // fail-open-allow: half written, so its job was never sent
        dirs.map(|e| (e.path(), read(&e.path()))).collect()
    }

    /// Holds the part jobs for the round that asks first, and then takes those of them that it left.
    fn parts_left_over(&self, parts: Vec<(PathBuf, Sent)>) -> Vec<(PathBuf, Sent)> {
        if parts.is_empty() {
            return parts;
        }
        let (came, told) = &self.round_came;
        let since = Wall.now_ms();
        let mut came = lock(came);
        while !*came && !self.jobs.over.load(Ordering::SeqCst) && Wall.now_ms() < since.saturating_add(self.round_wait_ms) {
            came = told.wait_timeout(came, Duration::from_millis(100)).unwrap_or_else(PoisonError::into_inner).0;
        }
        drop(came);
        // While the process is ending they stay for the next one.
        if self.jobs.over.load(Ordering::SeqCst) {
            return Vec::new();
        }
        let mut taken = lock(&self.taken);
        let mine: Vec<(PathBuf, Sent)> = parts.into_iter().filter(|(dir, _)| taken.insert(dir.clone())).collect();
        lock(&self.left_of).extend(mine.iter().map(|(_, sent)| sent.place.commit.clone()));
        mine
    }

    fn heard_part(&self, dir: &Path, sent: &Sent, going: &Going, watch: &PartWatch<'_>, hears: Hears) -> Heard {
        let ask = Ask { check: Check::Secrets, place: sent.place.clone(), why: fleetd_land::seams::For::Behind, change: None, wall_ms: sent.wall_ms };
        let names = dir.join(NAMES);
        let (said, (_of, _to, told, _twice)) = std::thread::scope(|s| {
            let (runs, ended) = channel::<()>();
            let (ask, names) = (&ask, &names);
            going.unplaced.store(false, Ordering::SeqCst);
            let reader = s.spawn(move || fleetd_infra::dutyio::fold("land-box-follow", || self.follow(ask, names, going, watch, hears, &ended)));
            let said = self.send_part(ask, dir, sent, going, watch);
            drop(runs);
            (said, reader.join().unwrap_or_default())
        });
        let mut said = said?;
        let cut = if let Answer::NotAnswered(why) = &said.answer { Some(why.clone()) } else { None };
        let of_cut = |Fault(e): Fault| Fault(cut.as_ref().map_or(e.clone(), |why| format!("{why}; {e}")));
        if let Some(why) = &cut {
            if said.job.is_empty() || self.jobs.over.load(Ordering::SeqCst) || going.off.load(Ordering::SeqCst) || watch.abort.load(Ordering::SeqCst) {
                return Err(Fault(why.clone()));
            }
            self.jobs.sent_with(&ask, &names, &mut said).map_err(of_cut)?;
        }
        let full = self.jobs.output(&said.job).map_err(of_cut)?;
        let listed_rows = listed_rows(&format!("job {}", said.job), &full).map_err(of_cut)?;
        if let Some(listed) = watch.on_listed {
            listed(true);
        }
        let mut heard = told;
        let names: HashSet<&TestId> = listed_rows.iter().map(|r| &r.test).collect();
        // Answers may stream while later binaries are still compiling (before `{"listed": N}`), so scan the whole log once
        // `{"listed": N}` has been verified, keeping only answers of tests that were listed and not yet delivered by `follow`.
        let mut trailing: Vec<Row> = project::rows::<Row>(&format!("job {}", said.job), &full)
            .unwrap_or_default()
            .into_iter()
            .filter(|r| r.is_answer() && names.contains(&r.test))
            .collect();
        trailing.retain(|r| heard.get_mut(&r.test).filter(|n| **n > 0).map(|n| *n -= 1).is_none());
        // The round's end is no fault of the job: what it printed red counts too, and is looked at again like any red.
        if cut.is_some() && !watch.round_off.load(Ordering::SeqCst) {
            trailing.retain(|r| r.passed != Some(false));
        }
        if !trailing.is_empty() {
            hears(&said, trailing);
        }
        Ok((said, listed_rows))
    }

    /// Where the jobs of tests lie that have no answer yet.
    fn rounds(&self) -> PathBuf {
        self.jobs.repo.join(".git/land-tests")
    }

    /// Sends one job, or takes over the one that was sent from this folder, and tells what each test answered while it runs. What
    /// it printed last comes back with its record. One that was cut or lost has not answered as a job, and the rows it printed
    /// before are answers all the same. The folder goes with the answer; when this process ends first it stays for the next one.
    fn ask(&self, dir: &Path, sent: &Sent, going: &Going, caller_off: &AtomicBool, hears: Hears) -> Heard {
        let got = self.heard(dir, sent, going, caller_off, hears);
        if got.is_ok() || !self.jobs.over.load(Ordering::SeqCst) {
            let _ = std::fs::remove_dir_all(dir); // fail-open-allow: one that stays is asked once more after a restart, and has its answer then
        }
        got
    }

    fn heard(&self, dir: &Path, sent: &Sent, going: &Going, caller_off: &AtomicBool, hears: Hears) -> Heard {
        let ask = Ask { check: Check::Secrets, place: sent.place.clone(), why: fleetd_land::seams::For::Behind, change: None, wall_ms: sent.wall_ms };
        let names = dir.join(NAMES);
        let (said, (of, to, told, twice)) = std::thread::scope(|s| {
            let (runs, ended) = channel::<()>();
            let (ask, names) = (&ask, &names);
            going.unplaced.store(sent.tell_box, Ordering::SeqCst);
            let watch = PartWatch { abort: caller_off, round_off: &NEVER, poll_ms: self.read_ms, on_taken: None, on_listed: None };
            let reader = s.spawn(move || fleetd_infra::dutyio::fold("land-box-follow", || self.follow(ask, names, going, &watch, hears, &ended)));
            let said = self.send(ask, &sent.words, &["--run".into(), sent.rounds.to_string()], Some((dir, going)), Hosts { not_on: &sent.not_on, avoid: &sent.avoid }, caller_off);
            drop(runs);
            (said, reader.join().unwrap_or_default())
        });
        let mut said = said?;
        let cut = if let Answer::NotAnswered(why) = &said.answer { Some(why.clone()) } else { None };
        let of_cut = |Fault(e): Fault| Fault(cut.as_ref().map_or(e.clone(), |why| format!("{why}; {e}")));
        if let Some(why) = &cut {
            // While the one who asks is ending its job goes on, and the next one hears all of it.
            if said.job.is_empty() || self.jobs.over.load(Ordering::SeqCst) || going.off.load(Ordering::SeqCst) || caller_off.load(Ordering::SeqCst) {
                return Err(Fault(why.clone()));
            }
            self.jobs.sent_with(&ask, &names, &mut said).map_err(of_cut)?;
        }
        let job = said.job.clone();
        let read = |from: u64| {
            let out = self.jobs.output_from(&job, from)?;
            let text = String::from_utf8_lossy(&out);
            project::rows::<Row>(&format!("job {job}"), &text)
        };
        let (to, mut skip) = if of == said.job { (to, twice) } else { (0, told.clone()) };
        // The row it was cut in is none, and its test is asked again.
        let mut rows = match read(to) {
            Err(_) if cut.is_some() && !told.is_empty() => Vec::new(), // fail-open-allow: what it told before counts, and the others are asked again
            got => got.map_err(of_cut)?,
        };
        rows.retain(|r| skip.get_mut(&r.test).filter(|n| **n > 0).map(|n| *n -= 1).is_none());
        let n = |some: &dyn Fn(&&Row) -> bool| rows.iter().filter(some).count();
        // One that began again on another box writes from the beginning: what is missing then is looked for in all of it.
        if cut.is_none() && to > 0 && sent.names.iter().any(|t| told.get(t).copied().unwrap_or(0) + n(&|r| r.test == *t) < sent.rounds) {
            let mut heard = told.clone();
            rows = read(0)?;
            rows.retain(|r| heard.get_mut(&r.test).filter(|n| **n > 0).map(|n| *n -= 1).is_none());
        }
        match cut {
            Some(why) if rows.is_empty() && told.is_empty() => Err(Fault(why)),
            _ => Ok((said, rows)),
        }
    }

    /// Reads what the job prints while it runs, whole lines only, until it has `ended`. Answers how far it has read, how many
    /// rows of each test it has told, and how many are still to be skipped after a job switch or restart.
    fn follow(&self, ask: &Ask, names: &Path, going: &Going, watch: &PartWatch<'_>, hears: Hears, ended: &Receiver<()>) -> (String, u64, HashMap<TestId, usize>, HashMap<TestId, usize>) {
        let mut of = String::new();
        let (mut to, mut told, mut since) = (0, HashMap::<TestId, usize>::new(), Wall.now_ms());
        let mut meta: Option<(String, Proof, u64, u64)> = None;
        // Of a whole part: what it has listed, each with what it reads, and until its whole-line the answers that came before
        // their own listing row.
        let (mut listed, mut listing, mut pending) = (HashMap::<TestId, Option<_>>::new(), going.whole_part, Vec::<Row>::new());
        let mut held: Option<(String, HeldLog)> = None;
        // What was told of a job that began again: it answers these once more.
        let mut twice = HashMap::<TestId, usize>::new();
        while let Err(RecvTimeoutError::Timeout) = ended.recv_timeout(Duration::from_millis(watch.poll_ms)) {
            let job = lock(&going.job).clone();
            if job.is_empty() || self.jobs.over.load(Ordering::SeqCst) || going.off.load(Ordering::SeqCst) || watch.abort.load(Ordering::SeqCst) {
                continue;
            }
            // Another job than the one read from: one that was heard ended without an answer, and the part was sent again.
            if of != job {
                if !of.is_empty() {
                    (held, to, twice, listing) = (None, 0, told.clone(), going.whole_part);
                    listed.clear();
                    pending.clear();
                    if let Some(f) = watch.on_listed {
                        f(false);
                    }
                }
                of.clone_from(&job);
            }
            // Once, with no rows: the box it stands on, for one who waits to send another elsewhere.
            if going.unplaced.load(Ordering::SeqCst) {
                if let Ok(Some((on, _))) = self.jobs.box_of(&job) {
                    going.unplaced.store(false, Ordering::SeqCst);
                    hears(&Proof { job: job.clone(), runner: on, ..proof(ask, Answer::NotAnswered("it runs".into())) }, Vec::new());
                }
            }
            if held.as_ref().is_none_or(|(of, _)| *of != job) {
                // fail-open-allow: what can not be read now is read in the next look, or at the end
                held = self.jobs.held_log(&job, to).ok().map(|log| (job.clone(), log));
            }
            let Some((_, log)) = &held else { continue };
            let (out, goes) = log.more();
            match goes {
                Goes::On => {}
                Goes::Over => held = None,
                Goes::Anew => {
                    (held, to, twice) = (None, 0, told.clone());
                    // It lists its tests again too, and no answer waits for the list of the attempt before.
                    listing = going.whole_part;
                    listed.clear();
                    pending.clear();
                    if let Some(f) = watch.on_listed {
                        f(false);
                    }
                    continue;
                }
            }
            let Some(whole) = out.iter().rposition(|b| *b == b'\n').map(|n| &out[..=n]) else { continue };
            // fail-open-allow: it was said, and a test without a row is asked again
            let read = |text: &str| project::rows::<Row>(&format!("job {job}"), text).unwrap_or_default();
            let text = String::from_utf8_lossy(whole);
            // Stage listing, pending and twice updates locally so a transient `sent_with` failure
            // rolls back cleanly and re-reads this chunk without losing buffered answers.
            let mut chunk_listed = HashMap::new();
            let mut chunk_pending = Vec::new();
            let mut finished_listing = false;
            let (mut before_ready, mut after_rows) = if listing {
                let (before, after) = whole_listed_split(&text).map_or((&*text, None), |(before, _, after)| (before, Some(after)));
                // A program that linked runs while others still compile: the answer of a test listed with these very reads
                // counts as it comes.
                let mut ready = Vec::new();
                for r in read(before) {
                    if !r.is_answer() {
                        chunk_listed.insert(r.test, r.reads);
                    } else if chunk_listed.get(&r.test).or_else(|| listed.get(&r.test)) == Some(&r.reads) {
                        ready.push(r);
                    } else {
                        chunk_pending.push(r);
                    }
                }
                let mut tail = Vec::new();
                if let Some(after) = after {
                    finished_listing = true;
                    tail.append(&mut chunk_pending);
                    tail.extend(read(after));
                }
                (ready, tail)
            } else {
                (Vec::new(), read(&text))
            };
            // A red test's own output can hold rows of unlisted tests; gone rows count only once the job ends SUCCEEDED.
            let keep = |r: &Row| {
                (!going.whole_part || (r.is_answer() && (listed.contains_key(&r.test) || chunk_listed.contains_key(&r.test))))
                    && !r.gone
            };
            let mut next_twice = twice.clone();
            let mut take_once = |r: &Row| keep(r) && next_twice.get_mut(&r.test).filter(|n| **n > 0).map(|n| *n -= 1).is_none();
            before_ready.retain(|r| take_once(r));
            let pending_keep: Vec<bool> = if finished_listing {
                pending.iter().map(&mut take_once).collect()
            } else {
                Vec::new()
            };
            after_rows.retain(|r| take_once(r));
            let any_pending = pending_keep.iter().any(|&k| k);
            if !before_ready.is_empty() || any_pending || !after_rows.is_empty() {
                let now = Wall.now_ms();
                let has_red = before_ready.iter().any(|r| r.passed == Some(false))
                    || pending.iter().zip(&pending_keep).any(|(r, &k)| k && r.passed == Some(false))
                    || after_rows.iter().any(|r| r.passed == Some(false));
                let cached = meta
                    .as_ref()
                    .filter(|(id, _, _, at)| *id == job && !has_red && now.saturating_sub(*at) < META_REFRESH_MS)
                    .map(|(_, base, cores, _)| (base.clone(), *cores));
                let (mut said, cores) = match cached {
                    Some(hit) => hit,
                    None => {
                        let mut fresh = Proof { job: job.clone(), ..proof(ask, Answer::NotAnswered("it runs".into())) };
                        let Ok(cores) = self.jobs.sent_with(ask, names, &mut fresh) else {
                            held = None; // fail-open-allow: as above, and these rows are read once more
                            continue;
                        };
                        meta = Some((job, fresh.clone(), cores, now));
                        (fresh, cores)
                    }
                };
                let mut rows = before_ready;
                if finished_listing {
                    rows.extend(pending.drain(..).zip(pending_keep).filter_map(|(r, k)| k.then_some(r)));
                }
                rows.extend(after_rows);
                said.ended_ms = now;
                said.core_ms = said.ended_ms.saturating_sub(since) * cores.max(1);
                since = said.ended_ms;
                rows.iter().for_each(|r| *told.entry(r.test.clone()).or_default() += 1);
                hears(&said, rows);
            }
            listed.extend(chunk_listed);
            if finished_listing {
                listing = false;
                pending.clear();
            } else {
                pending.extend(chunk_pending);
            }
            twice = next_twice;
            to += whole.len() as u64;
            if going.whole_part && !listing {
                if let Some(f) = watch.on_listed {
                    f(true);
                }
            }
        }
        (of, to, told, twice)
    }

    /// Tells the answers of the jobs that the process before this one sent and did not hear to the end. Those who asked are gone,
    /// so they are for the log, which can hold the first of them already.
    pub fn left(&self, tell: &(dyn Fn(Vec<Proof>) + Sync)) {
        let tell = |heard: Vec<Proof>| {
            let heard = self.unlogged(heard);
            if !heard.is_empty() {
                tell(heard);
            }
        };
        let tell = &tell;
        let (mut parts, mut jobs) = (Vec::new(), Vec::new());
        for (dir, sent) in self.left_jobs() {
            match sent {
                None => drop(std::fs::remove_dir_all(&dir)), // fail-open-allow: half written, so its job was never sent
                Some(sent) if sent.part_cmd.is_empty() => jobs.push((dir, sent)),
                Some(sent) => parts.push((dir, sent)),
            }
        }
        std::thread::scope(|s| {
            let hear = |(dir, sent): (PathBuf, Sent)| {
                s.spawn(move || fleetd_infra::dutyio::fold("land-box-left", || {
                    if !sent.part_cmd.is_empty() {
                        let going = Going { whole_part: true, ..Going::default() };
                        let watch = PartWatch { abort: &NEVER, round_off: &NEVER, poll_ms: self.read_ms, on_taken: None, on_listed: None };
                        let _ = self.ask_part(&dir, &sent, &going, &watch, &|said, rows| {
                            let of = rows.len().max(1);
                            let proofs: Vec<Proof> = rows
                                .into_iter()
                                .filter(Row::is_answer)
                                .map(|r| told(said, Check::Test(r.test.clone()), &sent.place, Some(r), of))
                                .collect();
                            tell(proofs);
                        });
                        return;
                    }
                    let asked: HashSet<&TestId> = sent.names.iter().collect();
                    let proofs = |said: &Proof, rows: Vec<Row>, of: usize| -> Vec<Proof> {
                        // A red test's own output is there too, and can hold a row of a test that nobody asked.
                        rows.into_iter().filter(|r| asked.contains(&r.test)).map(|r| told(said, Check::Test(r.test.clone()), &sent.place, Some(r), of)).filter(|p| !sent.blame || p.answer != Answer::Passed).collect()
                    };
                    let got = self.ask(&dir, &sent, &Going::default(), &NEVER, &|said, rows| {
                        let of = rows.len();
                        tell(proofs(said, rows, of));
                    });
                    if let Ok((said, mut rows)) = got {
                        rows.retain(|r| !was_cut(&said) || r.passed == Some(true));
                        tell(proofs(&said, rows, sent.names.len()));
                    }
                }));
            };
            jobs.into_iter().for_each(hear);
            self.parts_left_over(parts).into_iter().for_each(hear);
        });
    }

    /// Sends one job, and a second one to another box when the first has not answered one test in its time there: it may stand on
    /// a box that is lost or full. The first that answers a test counts, and the other is called off.
    fn first_of(&self, sent: &Sent, caller_off: &AtomicBool, hears: Hears) -> Heard {
        let write = |sent: &Sent| sent.write(&self.rounds()).map_err(|e| Fault(format!("the names of the tests: {e}")));
        let (one, two, dir) = (Going::default(), Going::default(), write(sent)?);
        let Some(first_ms) = self.first_ms else { return self.ask(&dir, sent, &one, caller_off, hears) };
        // The number of the job that counts; 0 while none has answered.
        let counts = AtomicUsize::new(0);
        let claims = |n: usize| {
            let mine = counts.compare_exchange(0, n, Ordering::SeqCst, Ordering::SeqCst).is_ok() || counts.load(Ordering::SeqCst) == n;
            if mine {
                (if n == 1 { &two } else { &one }).off.store(true, Ordering::SeqCst);
            }
            mine
        };
        let claims = &claims;
        std::thread::scope(|s| {
            let (tell, hear) = channel();
            let ask = |n: usize, dir: PathBuf, sent: Sent, going, tell: Sender<(usize, Heard)>| {
                s.spawn(move || fleetd_infra::dutyio::fold("land-box-first", || {
                    // A box that is told is no answer, so it claims nothing.
                    let got = self.ask(&dir, &sent, going, caller_off, &|said, rows| if rows.is_empty() || claims(n) { hears(said, rows) });
                    if got.as_ref().is_ok_and(|(said, _)| !was_cut(said)) {
                        claims(n);
                    }
                    drop(tell.send((n, got))); // fail-open-allow: the other one has answered
                }));
            };
            ask(1, dir, sent.clone(), &one, tell.clone());
            let lost = || (0, Err(Fault("the runner itself failed".into())));
            let mut wait = first_ms;
            let on = loop {
                if let Ok((_, got)) = hear.recv_timeout(Duration::from_millis(wait)) {
                    return got;
                }
                if counts.load(Ordering::SeqCst) == 1 || caller_off.load(Ordering::SeqCst) {
                    return hear.recv().unwrap_or_else(|_| lost()).1;
                }
                match self.jobs.box_of(&lock(&one.job).clone()) {
                    // Its time begins on its box. While it waits for one, a second job would only wait behind it.
                    Ok(None) => wait = first_ms.min(LOOK_AGAIN_MS),
                    Ok(Some((_, since))) if Wall.now_ms() < since.saturating_add(first_ms) => wait = since.saturating_add(first_ms).saturating_sub(Wall.now_ms()),
                    on => break on.ok().flatten(), // fail-open-allow: no record is no box to leave out
                }
            };
            if caller_off.load(Ordering::SeqCst) {
                return hear.recv().unwrap_or_else(|_| lost()).1;
            }
            let mut again = Sent { words: self.any(), ..sent.clone() };
            again.not_on.extend(on.map(|(on, _)| on));
            match write(&again) {
                Ok(dir) => ask(2, dir, again, &two, tell),
                Err(_) => drop(tell), // fail-open-allow: the first one goes on
            }
            // One that was lost says nothing: then the other one is waited for.
            let (n, first) = hear.recv().unwrap_or_else(|_| lost());
            if counts.load(Ordering::SeqCst) == n {
                return first;
            }
            hear.recv().ok().filter(|(n, got)| counts.load(Ordering::SeqCst) == *n || got.is_ok()).map_or(first, |(_, got)| got)
        })
    }

    /// Asks them in one job and tells what each of them answered while it runs. The others come back, with what the job printed
    /// last, and whether it was cut.
    #[allow(clippy::too_many_arguments)]
    fn at(&self, words: &[String], asks: &[(usize, &Ask)], not_on: &BTreeSet<String>, before: &BTreeSet<String>, primary: bool, all: &Asked, placed: Placed) -> (Vec<(usize, Proof)>, bool) {
        let Some((_, first)) = asks.first() else { return (Vec::new(), false) };
        let place = &first.place;
        let (caller_off, tell) = (all.caller_off, all.tell);
        let mut open: BTreeMap<&TestId, Vec<(usize, &Ask)>> = BTreeMap::new();
        asks.iter().for_each(|(n, a)| if let Check::Test(t) = &a.check { open.entry(t).or_default().push((*n, a)) });
        // The same test asked twice runs twice, in a round of its own. Twenty thousand names are more than a command line holds,
        // so they go as a file.
        // Whose job it is, for the runner: a program's own, whose red test nobody waits to see debugged. Kept with the names,
        // so that one sent by the process before this one is taken over with the words it was sent with.
        let mut sent_words = Vec::with_capacity(words.len() + 4);
        sent_words.extend(["--serves".to_owned(), "pass=land".to_owned()]);
        sent_words.extend_from_slice(words);
        let (excl, mut avoid) = self.resolve_hosts(words, not_on, before);
        if let Some(host) = self.preferred_host(&place.tree, words, &excl) {
            if !avoid.contains(&host) {
                if primary || !self.primary_holds(&place.tree) {
                    sent_words.extend(["--host".to_owned(), host]);
                } else {
                    avoid.insert(host);
                }
            }
        }
        let sent = Sent {
            place: place.clone(),
            rounds: open.values().map(Vec::len).max().unwrap_or(1),
            names: ordered_names(asks),
            not_on: excl,
            avoid,
            wall_ms: asks.iter().map(|(_, a)| a.wall_ms).max().unwrap_or(0),
            words: sent_words,
            tell_box: placed.is_some(),
            blame: asks.iter().any(|(_, a)| a.why == fleetd_land::seams::For::Blame),
            part_cmd: Vec::new(),
        };
        let open = Mutex::new(open);
        // A red test's own output is there too, and can hold a row of a test that nobody asked.
        let answers = |said: &Proof, rows: Vec<Row>, of: usize| -> Vec<(usize, Proof)> {
            let mut open = lock(&open);
            rows.into_iter().filter_map(|row| open.get_mut(&row.test)?.pop().map(|(n, ask)| {
                let proof = told(said, ask.check.clone(), place, Some(row), of);
                (n, proof)
            })).collect()
        };
        let got = self.first_of(&sent, caller_off, &|said, rows| {
            if let Some(placed) = placed.filter(|_| rows.is_empty()) {
                placed(&said.runner);
            }
            let of = rows.len();
            tell(answers(said, rows, of));
        });
        let (said, mut all) = match got {
            Ok((said, rows)) => {
                let all = answers(&said, rows, asks.len());
                (Ok(said), all)
            }
            Err(Fault(why)) => (Err(why), Vec::new()),
        };
        all.extend(lock(&open).values().flatten().map(|(n, ask)| (*n, match &said {
            Ok(said) => told(said, ask.check.clone(), place, None, asks.len()),
            Err(why) => proof(ask, Answer::NotAnswered(why.clone())),
        })));
        (all, said.is_ok_and(|said| was_cut(&said)))
    }
}

fn ordered_names(asks: &[(usize, &Ask)]) -> Vec<TestId> {
    let mut seen: HashSet<&TestId> = HashSet::with_capacity(asks.len());
    asks.iter()
        .filter_map(|(_, a)| match &a.check {
            Check::Test(t) if seen.insert(t) => Some(t.clone()),
            _ => None,
        })
        .collect()
}

fn was_cut(said: &Proof) -> bool {
    matches!(said.answer, Answer::NotAnswered(_))
}

/// What one test answered in this job.
fn told(said: &Proof, check: Check, place: &Place, row: Option<Row>, of: usize) -> Proof {
    let answer = match row.as_ref().and_then(|r| r.passed) {
        Some(true) => Answer::Passed,
        Some(false) => Answer::Failed,
        None if let Some(why) = row.as_ref().and_then(|r| r.skipped.as_deref()) => Answer::skipped(why),
        None if row.as_ref().is_some_and(|r| r.gone) && said.answer == Answer::Passed => Answer::NotAnswered(project::NO_SUCH_TEST.into()),
        None => match &said.answer {
            Answer::NotAnswered(why) => Answer::NotAnswered(format!("job {} was cut before it: {why}", said.job)),
            _ => Answer::NotAnswered(format!("job {} did not answer it", said.job)),
        },
    };
    let core_ms = row.as_ref().and_then(|r| r.core_ms).unwrap_or(said.core_ms / of.max(1) as u64);
    Proof { check, place: place.clone(), answer, core_ms, inputs: row.and_then(|r| r.reads), ..said.clone() }
}


/// Tests of one commit that go in one job, and the other half of their repeats, which goes in a second one after it.
/// `(hard_not_on, prior_red_on, halves)`: caller exclusions stay hard; boxes left out only because they answered before
/// become a soft wish (`FAB_AVOID_HOSTS`) as soon as fewer than two other boxes can take the job now.
type Part<'a> = (BTreeSet<String>, BTreeSet<String>, Halves<'a>);
type Halves<'a> = [Vec<(usize, &'a Ask)>; 2];

/// What one call asks of the boxes, and who hears it.
struct Asked<'a, 'b> {
    asks: &'a [Ask],
    /// Off: no part is begun any more.
    on: &'b AtomicBool,
    caller_off: &'b AtomicBool,
    tell: &'b (dyn Fn(Vec<(usize, Proof)>) + Sync),
}

fn cut<'a>(not_on: &BTreeSet<String>, before: &BTreeSet<String>, [first, second]: &Halves<'a>, most: usize) -> Vec<Part<'a>> {
    let mut later = second.chunks(most).map(<[_]>::to_vec);
    first.chunks(most).map(|part| (not_on.clone(), before.clone(), [part.to_vec(), later.next().unwrap_or_default()])).collect()
}

impl Boxes {
    /// Asks all of it and tells each answer, with the number of its ask, soon after its job has printed it. False: no part is begun
    /// any more but where one that was begun before still runs. It is waited for all the same, and the other boxes work on.
    /// When `caller_off` turns true, every in-flight job for this call is called off immediately and nothing more is started.
    fn go<'a>(&self, asks: &'a [Ask], not_on: &BTreeSet<String>, caller_off: &AtomicBool, said: &(dyn Fn(Vec<(usize, Proof)>) -> bool + Sync)) {
        // Every other repeat of a test runs in a second job, after the first: what a whole job is red for, a load, a taken port,
        // the hour, is red for all repeats in it, so six of them in one job say no more than one.
        let red_on = lock(&self.red_on).clone();
        let mut by_place: BTreeMap<(&str, BTreeSet<String>, BTreeSet<String>), Halves> = BTreeMap::new();
        let mut times: HashMap<(&str, &TestId), usize> = HashMap::new();
        let mut single = Vec::new();
        for (n, ask) in asks.iter().enumerate() {
            let Check::Test(test) = &ask.check else {
                single.push((n, ask));
                continue;
            };
            let place = ask.place.commit.as_str();
            let nth = times.entry((place, test)).or_default();
            let prior: BTreeSet<String> = red_on.get(test).filter(|h| !not_on.contains(*h)).cloned().into_iter().collect();
            by_place.entry((place, not_on.clone(), prior)).or_default()[*nth % 2].push((n, ask));
            *nth += 1;
        }
        let most = self.tests_a_job.max(1);
        let (first, again): (Vec<Part>, Vec<Part>) = by_place
            .into_iter()
            .flat_map(|((_, not_on, prior), halves)| cut(&not_on, &prior, &halves, most))
            .partition(|p| p.0.is_empty() && p.1.is_empty());
        let first_trees: Vec<Oid> = first
            .iter()
            .filter_map(|(_, _, [f, s])| f.first().or_else(|| s.first()).map(|(_, a)| a.place.tree.clone()))
            .collect();
        let _primary_hold = PrimaryHold::new(&self.primary_active, first_trees);
        let on = AtomicBool::new(true);
        let tell = |some: Vec<(usize, Proof)>| {
            for (n, p) in &some {
                if let (Check::Test(t), Answer::Passed | Answer::Failed) = (&p.check, &p.answer) {
                    lock(&self.heard_of).insert(p.runner.clone());
                    if p.answer == Answer::Failed {
                        lock(&self.red_since).entry(t.clone()).or_insert(p.started_ms);
                    } else if asks[*n].why == fleetd_land::seams::For::Behind {
                        lock(&self.red_since).remove(t);
                    }
                }
                match (&p.check, &p.answer) {
                    (Check::Test(t), Answer::Failed) => drop(lock(&self.red_on).insert(t.clone(), p.runner.clone())),
                    (Check::Test(t), Answer::Passed) => drop(lock(&self.red_on).remove(t)),
                    _ => {}
                }
                if let (Some(estate), Check::Lints, Answer::Passed | Answer::Failed) = (&self.estate, &p.check, &p.answer) {
                    if asks[*n].why == fleetd_land::seams::For::Behind {
                        persist_dead_parts_reading(&self.jobs, p, estate);
                    }
                }
            }
            if !some.is_empty() && !said(some) {
                on.store(false, Ordering::SeqCst);
            }
        };
        let all = Asked { asks, on: &on, caller_off, tell: &tell };
        // Together, the second is sent when the first has its box, and not to that one.
        let run = |words: &[String], (not_on, prior, [first, second]): Part<'a>, primary: bool| {
            if !self.at_once(words, &not_on, &prior, &second) {
                return self.in_turn(&all, words, &not_on, &prior, primary, VecDeque::from([first, second]), None);
            }
            std::thread::scope(|s| {
                let (placed, on) = channel::<String>();
                let (all, before, prior_ref) = (&all, &not_on, &prior);
                s.spawn(move || fleetd_infra::dutyio::fold("land-box-half", move || self.in_turn(all, words, before, prior_ref, primary, VecDeque::from([first]), Some(&move |host: &str| drop(placed.send(host.to_owned()))))));
                // None: the first ended and told no box. Then the second is what it always was, the one after it.
                let mut not_on = not_on.clone();
                not_on.extend(on.recv().ok());
                self.in_turn(all, words, &not_on, &prior, primary, VecDeque::from([second]), None);
            });
        };
        let (warm, any) = (&(self.warm)(), &self.any());
        let (places, hands) = if warm.is_empty() { (std::slice::from_ref(any), first.len()) } else { (&warm[..], warm.len()) };
        let few = |(_, _, [first, _]): &Part| first.iter().map(|(_, ask)| &ask.check).collect::<BTreeSet<_>>().len() <= FEW;
        // What waits, and how many parts run that were begun in time.
        let waiting = Mutex::new((VecDeque::from(first), 0_usize));
        let (run, tell, waiting) = (&run, &tell, &waiting);
        let next = || {
            if caller_off.load(Ordering::SeqCst) {
                return None;
            }
            let mut all = lock(waiting);
            let in_time = on.load(Ordering::SeqCst);
            let part = if in_time || all.1 > 0 { all.0.pop_front() } else { None }?;
            all.1 += usize::from(in_time);
            Some((part, in_time))
        };
        let next = &next;
        std::thread::scope(|s| {
            for words in places.iter().cycle().take(hands) {
                s.spawn(move || fleetd_infra::dutyio::fold("land-box-pool", || {
                    while let Some((part, in_time)) = next() {
                        run(if few(&part) { any } else { words }, part, true);
                        lock(waiting).1 -= usize::from(in_time);
                    }
                }));
            }
            for part in again {
                if caller_off.load(Ordering::SeqCst) {
                    break;
                }
                s.spawn(move || fleetd_infra::dutyio::fold("land-box-again", move || run(any, part, false)));
            }
            for (n, ask) in single {
                if caller_off.load(Ordering::SeqCst) {
                    break;
                }
                s.spawn(move || fleetd_infra::dutyio::fold("land-box-single", || tell(vec![(n, self.jobs.one(ask, not_on, caller_off))])));
            }
        });
    }
}

impl Boxes {
    /// Boxes left out because they answered before (`before`) become a wish (`FAB_AVOID_HOSTS`) as soon as fewer
    /// than two other known boxes can take a job now; caller exclusions (`hard`) always stay hard exclusions so two
    /// reds still come from two distinct boxes.
    fn resolve_hosts(&self, words: &[String], hard: &BTreeSet<String>, before: &BTreeSet<String>) -> (BTreeSet<String>, BTreeSet<String>) {
        let mut excl = hard.clone();
        let mut wish = BTreeSet::new();
        if before.is_empty() {
            return (excl, wish);
        }
        let heard = lock(&self.heard_of);
        let others = heard
            .iter()
            .filter(|b| !hard.contains(*b) && !before.contains(*b) && !words_pin_or_exclude(words, b) && !env_excludes_host(b))
            .count();
        if !heard.is_empty() && others < 2 {
            wish.extend(before.iter().filter(|b| !hard.contains(*b)).cloned());
        } else {
            excl.extend(before.iter().cloned());
        }
        (excl, wish)
    }

    /// Runs these jobs one after the other, and what each leaves open after them.
    #[allow(clippy::too_many_arguments)]
    fn in_turn<'a>(&self, all: &Asked<'a, '_>, words: &[String], not_on: &BTreeSet<String>, before: &BTreeSet<String>, primary: bool, mut jobs: VecDeque<Vec<(usize, &'a Ask)>>, placed: Placed) {
        while let Some(some) = jobs.pop_front() {
            if all.caller_off.load(Ordering::SeqCst) {
                break;
            }
            if some.is_empty() {
                continue;
            }
            let (said, cut) = self.at(words, &some, not_on, before, primary, all, placed);
            let told = said.len() < some.len();
            // A last red of a job that was cut may be the cut. The reds are asked again with only each other beside them, and so
            // is what it did not come to, for as long as each job brings something.
            let (sure, left): (Vec<_>, Vec<_>) = said.into_iter().partition(|(_, p)| !cut || p.answer == Answer::Passed);
            let more = told || !sure.is_empty();
            (all.tell)(sure);
            if all.caller_off.load(Ordering::SeqCst) {
                break;
            }
            let (reds, open): (Vec<_>, Vec<_>) = left.into_iter().partition(|(_, p)| p.answer == Answer::Failed);
            if more && all.on.load(Ordering::SeqCst) {
                let again = |some: Vec<(usize, Proof)>| some.into_iter().map(|(n, _)| (n, &all.asks[n])).collect::<Vec<_>>();
                jobs.extend([again(reds), again(open)]);
            } else {
                let unsure = |(n, p): (usize, Proof)| (n, Proof { answer: Answer::NotAnswered(format!("red in job {}, which was cut", p.job)), ..p });
                (all.tell)(reds.into_iter().map(unsure).chain(open).collect());
            }
        }
    }

    /// Whether the two halves of these tests may start at one time. Only where a proof then needs no third run: each test has a
    /// red here that is older than the time a proof wants between two, and of two boxes one is not that red's. And only where
    /// there is a second box for the second half.
    fn at_once(&self, words: &[String], not_on: &BTreeSet<String>, before: &BTreeSet<String>, second: &[(usize, &Ask)]) -> bool {
        let (excl, _) = self.resolve_hosts(words, not_on, before);
        let boxes = lock(&self.heard_of)
            .iter()
            .filter(|b| !excl.contains(*b) && !words_pin_or_exclude(words, b) && !env_excludes_host(b))
            .count();
        let (since, now) = (lock(&self.red_since), Wall.now_ms());
        let old = |(_, a): &(usize, &Ask)| matches!(&a.check, Check::Test(t) if since.get(t).is_some_and(|at| now >= at.saturating_add(self.apart_ms)));
        !second.is_empty() && boxes > 1 && !words.iter().any(|w| w.starts_with("--host")) && second.iter().all(old)
    }
}

fn lock<T>(it: &Mutex<T>) -> MutexGuard<'_, T> {
    it.lock().unwrap_or_else(PoisonError::into_inner)
}

fn words_pin_or_exclude(words: &[String], host: &str) -> bool {
    let mut iter = words.iter();
    while let Some(w) = iter.next() {
        if w == "--host" || w.starts_with("--host=") {
            return true;
        }
        let excluded = if w == "--exclude-host" {
            iter.next().map(String::as_str)
        } else {
            w.strip_prefix("--exclude-host=")
        };
        if excluded.is_some_and(|list| list.split(',').any(|h| h.trim() == host)) {
            return true;
        }
    }
    false
}

fn env_excludes_host(host: &str) -> bool {
    std::env::var("FAB_EXCLUDE_HOSTS").ok().is_some_and(|list| list.split(',').any(|h| h.trim() == host))
}

/// The name of a round's job: the word after its `-c` script, which nobody runs and which is the only word of the command that fab's kind reads (kind_identity's template is over the argv, and `--memory-gb` is a word of the submit, not of it).
fn memory_asked(words: &[String]) -> String {
    let mut words = words.iter();
    while let Some(word) = words.next() {
        let asked = if word == "--memory-gb" { words.next().map(String::as_str) } else { word.strip_prefix("--memory-gb=") };
        if let Some(gb) = asked.filter(|gb| gb.chars().all(|c| c.is_ascii_digit()) && !gb.is_empty()) {
            return format!("tests-{gb}gb");
        }
    }
    "tests".to_owned()
}

impl Run for Boxes {
    fn run(&self, asks: &[Ask]) -> Vec<Proof> {
        self.run_but(asks, &BTreeSet::new())
    }
    fn run_but(&self, asks: &[Ask], not_on: &BTreeSet<String>) -> Vec<Proof> {
        self.run_until(asks, not_on, &NEVER)
    }
    fn run_until(&self, asks: &[Ask], not_on: &BTreeSet<String>, off: &AtomicBool) -> Vec<Proof> {
        let done = Mutex::new(vec![None; asks.len()]);
        self.go(asks, not_on, off, &|some| {
            let mut done = lock(&done);
            some.into_iter().for_each(|(n, proof)| done[n] = Some(proof));
            true
        });
        let done = done.into_inner().unwrap_or_else(PoisonError::into_inner);
        done.into_iter().zip(asks).map(|(p, ask)| p.unwrap_or_else(|| proof(ask, Answer::NotAnswered("the runner itself failed".into())))).collect()
    }
    fn run_each(&self, asks: &[Ask], not_on: &BTreeSet<String>, _solo: bool, said: &(dyn Fn(Vec<(usize, Proof)>) -> bool + Sync)) {
        let caller_off = AtomicBool::new(false);
        self.go(asks, not_on, &caller_off, &|some| {
            if caller_off.load(Ordering::SeqCst) {
                return false;
            }
            let keep = said(some);
            if !keep {
                caller_off.store(true, Ordering::SeqCst);
            }
            keep
        });
    }
    fn one_place(&self) -> bool {
        self.jobs.one_place()
    }
    fn words(&self, proof: &Proof) -> Option<String> {
        self.jobs.words(proof)
    }
}

impl Shop for Boxes {
    fn each(&self, asks: &[Ask], said: &(dyn Fn(Vec<Proof>) -> bool + Sync)) {
        self.go(asks, &BTreeSet::new(), &NEVER, &|some| said(some.into_iter().map(|(_, proof)| proof).collect()));
    }
    fn list(&self, place: &Place) -> Result<Vec<Listed>, Fault> {
        let (project, warm) = ((self.jobs.project)(), (self.warm)());
        // The listing builds and lists every test and runs none of them, so it needs none of the round's cores: the project's own
        // `jobs.list` is its ask, before the warm boxes' words and before the round's `jobs.tests`. None: the words of today.
        let words = project.jobs.list.as_ref().or(warm.first()).or(project.jobs.tests.as_ref()).unwrap_or(&project.job);
        let ask = Ask { check: Check::Secrets, place: place.clone(), why: fleetd_land::seams::For::Behind, change: None, wall_ms: self.list_wall_ms };
        let empty = BTreeSet::new();
        let said = self.send(&ask, words, &[], None, Hosts { not_on: &empty, avoid: &empty }, &NEVER)?;
        if let Answer::NotAnswered(why) = said.answer {
            return Err(Fault(why));
        }
        let rows: Vec<Row> = project::rows(&format!("job {}", said.job), &self.jobs.output(&said.job)?)?;
        if said.answer != Answer::Passed || rows.is_empty() {
            return Err(Fault(format!("listing the tests at {}: job {} ended {:?} with {} tests", place.commit, said.job, said.answer, rows.len())));
        }
        self.note_listed(&place.tree, &said.runner);
        Ok(rows.into_iter().map(|r| Listed { test: r.test, reads: r.reads, danger: r.danger, door: r.door }).collect())
    }
    fn round_parts(&self, place: &Place, wall_ms: u64, round_ms: u64, carried: &Carried, said: &(dyn Fn(Vec<Proof>) -> bool + Sync)) -> Option<Result<Vec<Listed>, Fault>> {
        let parts = (self.jobs.project)().tests_parts.clone();
        if parts.is_empty() {
            return None;
        }
        if let Err(why) = project::check_tests_parts(&parts) {
            return Some(Err(why));
        }
        let carried_bytes = carried.tsv();
        // The parts of this head that the process before this one sent are this round's own: each goes on from its folder, so
        // it is the same job, and it lists and answers like one sent now. Check `left_of` under the same `taken` lock as
        // [Self::parts_left_over] so the two cannot race to run the same head twice, and claim at most one folder per part
        // command so any duplicate folder stays unclaimed for [Self::left].
        let mut before: Vec<(PathBuf, Sent)> = {
            let mut taken = lock(&self.taken);
            if lock(&self.left_of).contains(&place.commit) {
                return None;
            }
            let mut claimed_cmds: HashSet<Vec<String>> = HashSet::new();
            self.left_jobs()
                .into_iter()
                .filter_map(|(dir, sent)| Some((dir, sent?)))
                .filter(|(dir, sent)| {
                    sent.place.commit == place.commit
                        && parts.contains(&sent.part_cmd)
                        && !claimed_cmds.contains(&sent.part_cmd)
                        && taken.insert(dir.clone())
                        && claimed_cmds.insert(sent.part_cmd.clone())
                })
                .collect()
        };
        *lock(&self.round_came.0) = true;
        self.round_came.1.notify_all();
        let (warm, any) = ((self.warm)(), self.any());
        let _primary_hold = PrimaryHold::new(&self.primary_active, vec![place.tree.clone()]);
        let poll_ms = self.read_ms.min((round_ms / 4).max(20));
        let abort = AtomicBool::new(false);
        let round_ended = AtomicBool::new(false);
        let on = Mutex::new(true);
        let seen_answered: Mutex<HashSet<TestId>> = Mutex::default();
        // Per-part whole-listing progress and whether all part threads have finished. Once every part has listed and
        // `deadline` has passed, `round_ended` stops any still-running parts cleanly with a reason while keeping all
        // answers printed before or as they stop.
        let progress: (Mutex<(Vec<bool>, bool)>, Condvar) = (Mutex::new((vec![false; parts.len()], false)), Condvar::new());
        let deadline: Mutex<Option<Instant>> = Mutex::new(None);
        let mark_listed = |i: usize, is_listed: bool| {
            let mut st = lock(&progress.0);
            if st.0[i] != is_listed {
                st.0[i] = is_listed;
                if is_listed && st.0.iter().all(|&l| l) {
                    let mut d = lock(&deadline);
                    if d.is_none() {
                        *d = Some(Instant::now() + Duration::from_millis(round_ms));
                    }
                    progress.1.notify_all();
                }
            }
        };

        let deliver = |job_said: &Proof, rows: Vec<Row>, of: usize| {
            let mut proofs = Vec::new();
            {
                let mut seen = lock(&seen_answered);
                for row in rows {
                    if !row.is_answer() || !seen.insert(row.test.clone()) {
                        continue;
                    }
                    let p = told(job_said, Check::Test(row.test.clone()), place, Some(row), of);
                    if let (Check::Test(t), Answer::Passed | Answer::Failed) = (&p.check, &p.answer) {
                        lock(&self.heard_of).insert(p.runner.clone());
                        if p.answer == Answer::Failed {
                            lock(&self.red_since).entry(t.clone()).or_insert(p.started_ms);
                            lock(&self.red_on).insert(t.clone(), p.runner.clone());
                        } else {
                            lock(&self.red_since).remove(t);
                            lock(&self.red_on).remove(t);
                        }
                    }
                    proofs.push(p);
                }
            }
            let proofs = self.unlogged(proofs);
            if !proofs.is_empty() {
                let mut keep = lock(&on);
                if *keep && !said(proofs) {
                    *keep = false;
                    abort.store(true, Ordering::SeqCst);
                    progress.1.notify_all();
                }
            }
        };

        // Start part 0 first so its source upload is taken by fabd before sibling parts submit the same new commit;
        // once part 0's job is accepted (or part 0 exits), the rest launch together in parallel.
        let first_ready = (Mutex::new(false), Condvar::new());
        let release = || {
            *lock(&first_ready.0) = true;
            first_ready.1.notify_all();
        };
        struct ReleaseOnDrop<F: Fn()>(F);
        impl<F: Fn()> Drop for ReleaseOnDrop<F> {
            fn drop(&mut self) {
                (self.0)();
            }
        }

        let results: Vec<Result<(Proof, Vec<Row>), Fault>> = std::thread::scope(|s| {
            let watcher = {
                let (abort, round_ended, progress, deadline) = (&abort, &round_ended, &progress, &deadline);
                s.spawn(move || {
                    let mut st = lock(&progress.0);
                    loop {
                        if st.1 || abort.load(Ordering::SeqCst) || self.jobs.over.load(Ordering::SeqCst) {
                            return;
                        }
                        if st.0.iter().all(|&l| l) {
                            let now = Instant::now();
                            let at = lock(deadline).unwrap_or(now);
                            if now >= at {
                                if !self.jobs.over.load(Ordering::SeqCst) {
                                    round_ended.store(true, Ordering::SeqCst);
                                }
                                return;
                            }
                            let wait = at.saturating_duration_since(now).min(Duration::from_millis(100));
                            st = progress.1.wait_timeout(st, wait).unwrap_or_else(PoisonError::into_inner).0;
                        } else {
                            st = progress.1.wait_timeout(st, Duration::from_millis(100)).unwrap_or_else(PoisonError::into_inner).0;
                        }
                    }
                })
            };
            let handles: Vec<_> = parts
                .into_iter()
                .enumerate()
                .map(|(i, part_cmd)| {
                    let base = if warm.is_empty() { &any } else { &warm[i % warm.len()] };
                    let mut words = Vec::with_capacity(base.len() + 2);
                    words.extend(["--serves".to_owned(), "pass=land".to_owned()]);
                    words.extend_from_slice(base);
                    let (kept, sent) = match before.iter().position(|(_, sent)| sent.part_cmd == part_cmd).map(|at| before.swap_remove(at)) {
                        Some((dir, sent)) => (Some(dir), sent),
                        None => (None, Sent {
                            place: place.clone(),
                            rounds: 1,
                            names: Vec::new(),
                            not_on: BTreeSet::new(),
                            avoid: BTreeSet::new(),
                            wall_ms,
                            words,
                            blame: false,
                            part_cmd,
                            tell_box: false,
                        }),
                    };
                    let (abort, round_ended, deliver, first_ready, release, progress, mark_listed, carried_bytes) =
                        (&abort, &round_ended, &deliver, &first_ready, &release, &progress, &mark_listed, carried_bytes.as_deref());
                    s.spawn(move || {
                        fleetd_infra::dutyio::fold("land-box-part", move || {
                            let _guard = (i == 0).then(|| ReleaseOnDrop(release));
                            if i > 0 && kept.is_none() {
                                let mut ready = lock(&first_ready.0);
                                while !*ready {
                                    ready = first_ready.1.wait(ready).unwrap_or_else(PoisonError::into_inner);
                                }
                                if abort.load(Ordering::SeqCst) || self.jobs.over.load(Ordering::SeqCst) {
                                    return Err(Fault("first part ended before its upload was taken".into()));
                                }
                            }
                            let going = Going { whole_part: true, ..Going::default() };
                            let on_taken: Option<&(dyn Fn() + Sync)> = (i == 0).then_some(release as &(dyn Fn() + Sync));
                            let part_listed = |is_listed: bool| mark_listed(i, is_listed);
                            let watch = PartWatch { abort, round_off: round_ended, poll_ms, on_taken, on_listed: Some(&part_listed) };
                            // Held over the write: the folder is this round's before anybody can see it.
                            let part_carried = carried_bytes.filter(|_| reads_carried(&sent.part_cmd));
                            let dir = kept.map_or_else(|| {
                                let mut taken = lock(&self.taken);
                                sent.write_with_carried(&self.rounds(), part_carried).inspect(|dir| _ = taken.insert(dir.clone()))
                            }, Ok);
                            let res = dir.map_err(|e| Fault(format!("the part of the tests: {e}"))).and_then(|dir| {
                                self.ask_part(&dir, &sent, &going, &watch, &|job_said, rows| {
                                    let of = rows.len().max(1);
                                    deliver(job_said, rows, of);
                                })
                            });
                            if res.is_err() && !self.jobs.over.load(Ordering::SeqCst) {
                                abort.store(true, Ordering::SeqCst);
                                progress.1.notify_all();
                            }
                            res
                        })
                    })
                })
                .collect();
            let results: Vec<_> = handles
                .into_iter()
                .map(|h| h.join().unwrap_or_else(|_| Err(Fault("a part thread panicked".into()))))
                .collect();
            lock(&progress.0).1 = true;
            progress.1.notify_all();
            let _ = watcher.join();
            results
        });

        let mut combined: Vec<Listed> = Vec::new();
        let mut seen_listed: HashSet<TestId> = HashSet::new();
        for (i, res) in results.into_iter().enumerate() {
            let (job_said, rows) = match res {
                Ok(ok) => ok,
                Err(why) => return Some(Err(why)),
            };
            if i == 0 {
                self.note_listed(&place.tree, &job_said.runner);
            }
            for r in rows {
                if seen_listed.insert(r.test.clone()) {
                    combined.push(Listed { test: r.test, reads: r.reads, danger: r.danger, door: r.door });
                }
            }
        }
        if combined.is_empty() {
            return Some(Err(Fault(format!("parts listed 0 tests at {}", place.commit))));
        }
        Some(Ok(combined))
    }
}

/// The reading the checks print beside their report (checks/deadparts.go printDeadParts): one `DEAD_PARTS {json}` line — the tree's TOTAL dead-parts count, its lines, the head judged, every part.
fn dead_parts_from(words: &str) -> Option<serde_json::Value> {
    words.lines().filter_map(|l| l.strip_prefix("DEAD_PARTS ")).find_map(|rest| {
        serde_json::from_str::<serde_json::Value>(rest).ok().filter(|v| {
            v.is_object()
                && v.get("count").and_then(serde_json::Value::as_u64).is_some()
                && v.get("largest").and_then(serde_json::Value::as_array).is_some()
        })
    })
}

/// Write the reading atomically and durably: a torn write would read as invalid JSON and refuse, never as a wrong
/// count, and a power loss would leave the count that is there now instead of an empty file. When `repo` is given and
/// holds both commits, refuses to rewind `dead-parts.json` if an older commit's behind-main lints job finishes after a
/// newer commit.
fn write_dead_parts(estate: &Path, repo: Option<&Path>, doc: &serde_json::Value) -> Result<(), String> {
    const ANCESTOR_BOUND: Duration = Duration::from_secs(10);
    let final_path = estate.join("dead-parts.json");
    std::fs::create_dir_all(estate).map_err(|e| format!("{}: {e}", estate.display()))?;
    let head = |v: &serde_json::Value| v.get("head").and_then(serde_json::Value::as_str).map(str::to_owned);
    if let Some(old) = std::fs::read(&final_path).ok().and_then(|b| serde_json::from_slice::<serde_json::Value>(&b).ok()) {
        if let (Some(old_head), Some(new_head)) = (head(&old).filter(|h| !h.is_empty()), head(doc).filter(|h| !h.is_empty())) {
            if old_head != new_head {
                if let Some(repo) = repo {
                    // As before, only a proven rewind suppresses a reading (old objects may be gone).
                    let under = |a: &str, b: &str| super::git::ancestor(repo, a, b, ANCESTOR_BOUND, &[]);
                    if matches!(under(&old_head, &new_head), Ok(false)) && matches!(under(&new_head, &old_head), Ok(true)) {
                        return Ok(());
                    }
                }
                let prev_path = estate.join("dead-parts.prev.json");
                let prev = serde_json::to_string(&old).map_err(|e| e.to_string())?;
                publish_state(&prev_path, format!("{prev}\n").as_bytes()).map_err(|e| format!("{}: {e}", prev_path.display()))?;
            }
        }
    }
    let text = serde_json::to_string(doc).map_err(|e| e.to_string())?;
    publish_state(&final_path, format!("{text}\n").as_bytes()).map_err(|e| format!("{}: {e}", final_path.display()))
}

/// When a Check::Lints behind main has answered, write its dead-parts reading to the estate. Fail-open: no output, no
/// reading — and neither is the engine's red. The page keeps the last reading it has, and
/// `fleet q dead-parts` keeps refusing, never reading a zero.
fn persist_dead_parts_reading(jobs: &ByFab, proof: &Proof, estate: &Path) {
    // fail-open-allow: the engine's verdict is the tree, not the page.
    let Ok(words) = jobs.output(&proof.job) else { return };
    let Some(mut doc) = dead_parts_from(&words) else { return };
    let Some(obj) = doc.as_object_mut() else { return };
    // The head is the tree the count judged, which this proof knows: `place.commit`, the commit the check was asked
    // about. The printed head is the box's own `HEAD` (`git rev-parse HEAD`, checks/main.go:367) and the farm's
    // checkout makes a commit of its own, so that sha is no object of this repository: a reading carrying it named a
    // tree no one can look up, and `fleet q dead-parts` and the Work page both print it as the tree judged.
    obj.insert("head".into(), serde_json::Value::String(proof.place.commit.as_str().to_owned()));
    let _ = write_dead_parts(estate, Some(&jobs.repo), &doc);
}

#[cfg(test)]
mod tests {
    use super::*;
    use fleetd_land::kinds::Project;
    use std::io::Write;
    use std::sync::Arc;

    /// The state files are published synced: each is written to a staged file, synced, renamed, and its folder synced.
    /// A power loss between the write and the rename of a hand-rolled publish left the name pointing at an empty file,
    /// which the process that takes the job over reads as a fault (PP-5).
    #[test]
    fn sent_job_and_dead_parts_are_published_synced_and_whole() {
        let home = std::env::temp_dir().join(format!("pp5-{}-{}", std::process::id(), std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH).unwrap_or_default().as_nanos()));
        let rounds = home.join(".git/land-tests");
        let sent = Sent { place: there(), rounds: 1, names: vec![TestId::try_from(["go".to_owned(), "./pkg".to_owned(), "TestX".to_owned()]).unwrap()], not_on: BTreeSet::new(), avoid: BTreeSet::new(), wall_ms: 0, words: vec![], blame: false, part_cmd: vec![], tell_box: false };
        let dir = sent.write(&rounds).unwrap();
        let names: Vec<TestId> = serde_json::from_slice(&std::fs::read(dir.join(NAMES)).unwrap()).unwrap();
        let round: Sent = serde_json::from_slice(&std::fs::read(dir.join(ROUND)).unwrap()).unwrap();
        // The folder is renamed from its stage into its own name, and the stage is gone with it.
        let stages: Vec<String> = std::fs::read_dir(&rounds).unwrap().flatten().map(|e| e.file_name().to_string_lossy().into_owned()).collect();
        let _ = std::fs::remove_dir_all(&home);
        assert_eq!(names.len(), 1, "the names the job was sent with read back");
        assert_eq!(round.rounds, 1, "the order itself reads back whole");
        assert_eq!(stages, vec![dir.file_name().unwrap().to_string_lossy().into_owned()], "one folder in its own name, and no .new stage left");

        let estate = home.join("estate");
        write_dead_parts(&estate, None, &serde_json::json!({"count": 138, "lines": 10439})).unwrap();
        let doc = std::fs::read_to_string(estate.join("dead-parts.json")).unwrap();
        let _ = std::fs::remove_dir_all(&home);
        assert_eq!(serde_json::from_str::<serde_json::Value>(&doc).unwrap()["count"], 138, "the reading reads back whole");
    }

    /// Notes its key and its command. While `held` is there it does not answer.
    const CLIENT: &str = r#"#!/bin/sh
at=$(dirname "$0")
trap 'echo off >"$at/off"; exit 143' TERM
[ "$1" = capacity ] && exit 1
[ "$1" = job ] && { cat "$at/said"; exit 0; }
while [ "$1" != -- ]; do
  case $1 in --key) key=$2 ;; --tree) tree=$2 ;; --input) names=$2 ;; esac
  shift
done
echo "$key $(cat "$names")" >>"$at/sent"
while [ -e "$at/held" ]; do sleep 0.05; done
printf '{"job_id":"j","idempotency_key":"%s","terminal":true,"tree":"%s","exit_code":0,"node":"one"}\n' "$key" "$tree"
"#;

    /// Its first job is cut after two rows and a half; it answers by job.
    const CUT: &str = r#"#!/bin/sh
at=$(dirname "$0")
[ "$1 $2" = "job log" ] && { cat "$at/said-$3"; exit 0; }
[ "$1 $2" = "job get" ] && { printf '{"job_id":"%s","idempotency_key":"%s","tree":"%s","node":"one"}\n' "$3" "$(cat "$at/key")" "$(cat "$at/tree")"; exit 0; }
while [ "$1" != -- ]; do
  case $1 in --key) echo "$2" >"$at/key"; key=$2 ;; --tree) echo "$2" >"$at/tree"; tree=$2 ;; --input) names=$2 ;; esac
  shift
done
echo "$(cat "$names")" >>"$at/sent"
job=job_$(wc -l <"$at/sent" | tr -d ' ')
echo "fab: job $job ACCEPTED" >&2
[ $job = job_1 ] && exec tail -f /dev/null
printf '{"job_id":"%s","idempotency_key":"%s","terminal":true,"tree":"%s","exit_code":0,"node":"one"}\n' $job "$key" "$tree"
"#;

    /// A program to run, written by a child: a sibling test's fork would hold a writer of ours, and it would be "Text file busy".
    fn program(at: &std::path::Path, text: impl AsRef<[u8]>) {
        let from = at.with_extension("txt");
        std::fs::write(&from, text).unwrap();
        assert!(std::process::Command::new("install").args(["-m", "755"]).arg(&from).arg(at).status().unwrap().success());
    }

    /// A shop whose jobs this client answers, in a folder of its own.
    fn by(tag: &str, client: &str) -> (PathBuf, Boxes) {
        let home = std::env::temp_dir().join(format!("land-boxes-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&home);
        std::fs::create_dir_all(home.join(".git")).unwrap();
        program(&home.join("client"), client);
        let project: Project = serde_json::from_value(serde_json::json!({"name": "toy", "url": "/x", "trunk": "main", "secrets": ["x"], "types": ["x"], "lints": ["lint"], "test": ["x"], "tests": ["list"], "parts": [], "dangers": {}, "job": ["--small"], "door_core_ms": 1, "chosen_core_ms": 1})).unwrap();
        let boxes = Boxes::new(ByFab { fab: home.join("client"), repo: home.clone(), project: project::fixed(project), over: Arc::default(), lost: Arc::default(), fleet_home: PathBuf::new(), fab_home: PathBuf::new(), places: Arc::default() }, Box::new(Vec::new), 9000, 9, None);
        (home, boxes)
    }

    fn there() -> Place {
        let oid = |c: &str| fleetd_land::kinds::Oid::try_from(c.repeat(40)).unwrap();
        Place { commit: oid("a"), tree: oid("b"), parent: oid("c") }
    }

    fn ask(test: &str) -> Ask {
        Ask { check: Check::Test(serde_json::from_value(serde_json::json!(["p", "s", test])).unwrap()), place: there(), why: fleetd_land::seams::For::Behind, change: None, wall_ms: 5000 }
    }

    /// Answers by job, the same job for the same key. TERM is what the unit's stop sends to every process of the engine: a
    /// client sent to cancel on exit cancels its job then, any other leaves it running.
    const UNIT_STOPS: &str = r#"#!/bin/sh
at=$(dirname "$0")
[ "$1 $2" = "job log" ] && { cat "$at/said"; exit 0; }
[ "$1" = job ] && exit 1
case " $* " in *" --cancel-on-exit "*) ends=cancelled ;; *) ends=kept ;; esac
while [ "$1" != -- ]; do
  case $1 in --key) key=$2 ;; --tree) tree=$2 ;; esac
  shift
done
job=job_$(printf %s "$key" | cksum | cut -d' ' -f1)
trap 'echo $job >>"$at/$ends"; sleep 30; exit 143' TERM
echo "fab: job $job ACCEPTED" >&2
echo "$$ $job" >>"$at/sent"
while [ -e "$at/held" ]; do sleep 0.02; done
printf '{"job_id":"%s","idempotency_key":"%s","terminal":true,"tree":"%s","exit_code":0,"node":"one"}\n' "$job" "$key" "$tree"
"#;

    /// danger: lost-data: the unit's stop sends TERM to the job clients too, and they cancelled the jobs of the round and of
    /// the search, so that the process after it had nothing to hear
    #[test]
    fn a_stop_of_the_unit_leaves_the_jobs_of_a_round_and_a_search_running() {
        let (home, first) = by("unit-stop", UNIT_STOPS);
        std::fs::write(home.join("held"), "").unwrap();
        std::fs::write(home.join("said"), "{\"test\":[\"p\",\"s\",\"a\"],\"passed\":true}\n{\"test\":[\"p\",\"s\",\"b\"],\"passed\":false}\n").unwrap();
        let read = |name: &str| std::fs::read_to_string(home.join(name)).unwrap_or_default();
        std::thread::scope(|s| {
            let round = s.spawn(|| first.each(&[ask("a")], &|_| true));
            let search = s.spawn(|| first.run(&[Ask { why: fleetd_land::seams::For::Blame, ..ask("b") }]));
            crate::testwait::until("both jobs are sent", || read("sent").lines().count() >= 2);
            for line in read("sent").lines() {
                let group = format!("-{}", line.split(' ').next().unwrap());
                assert!(std::process::Command::new("kill").args(["-TERM", "--", &group]).status().unwrap().success());
            }
            crate::testwait::until("both clients have heard the stop", || read("cancelled").lines().count() + read("kept").lines().count() >= 2);
            first.jobs.over.store(true, Ordering::SeqCst);
            round.join().unwrap();
            search.join().unwrap();
        });
        assert_eq!(read("cancelled"), "", "the stop ends the engine and no job of it");
        std::fs::remove_file(home.join("held")).unwrap();
        let next = Boxes::new(ByFab { fab: home.join("client"), repo: home.clone(), project: first.jobs.project.clone(), over: Arc::default(), lost: Arc::default(), fleet_home: PathBuf::new(), fab_home: PathBuf::new(), places: Arc::default() }, Box::new(Vec::new), 9000, 9, None);
        let heard = Mutex::new(Vec::new());
        next.left(&|some| lock(&heard).extend(some));
        let heard = heard.into_inner().unwrap();
        assert_eq!(heard.len(), 2, "the next process hears the round and the search: {heard:#?}");
        std::fs::remove_dir_all(&home).unwrap();
    }

    /// danger: lost-data: ten of 17,274 rows had a compiler's words behind them, and main had no list of its tests for hours
    #[test]
    fn a_row_with_a_tools_words_on_its_line_is_read_and_one_that_does_not_read_costs_only_its_own_test() {
        let (home, boxes) = by("glued", &CUT.replace("[ $job = job_1 ] && exec tail -f /dev/null\n", ""));
        let said = |job: &str, rows: &[&str]| std::fs::write(home.join(job), rows.join("\n")).unwrap();
        let glued = [
            r#"{"test":["p","s","a"],"passed":true}   Compiling rusqlite v0.32.1"#,
            r#"   Compiling x v0.1.0{"test":["p","s","b"],"passed":true}warning: unused import"#,
            r#"{"test":["p","s","c"],"passed":true}{"test":["p","s","d"],"passed":true}"#,
            r#"{"test":["p","s","f"],"skipped":"no image here"}"#,
            r#"{"test":["p","s","g"],"gone":true}"#,
            r#"{"test":["p","s","e"],"pas   Compiling y v0.1.0"#,
        ];
        said("said-job_1", &glued);
        said("said-job_2", &glued);
        said("said-job_3", &glued[5..]);
        let said: Vec<Answer> = boxes.run(&["a", "b", "c", "d", "e", "f", "g"].map(ask)).into_iter().map(|p| p.answer).collect();
        assert_eq!(said.iter().map(|a| *a == Answer::Passed).collect::<Vec<_>>(), [true, true, true, true, false, false, false]);
        assert!(matches!(&said[4], Answer::NotAnswered(w) if w.contains("did not answer it")));
        assert_eq!(said[5], Answer::skipped("no image here"));
        assert_eq!(said[6], Answer::NotAnswered(project::NO_SUCH_TEST.into()));
        let gone_row = || serde_json::from_str::<Row>(r#"{"test":["p","s","g"],"gone":true}"#).ok();
        assert!(matches!(told(&proof(&ask("g"), Answer::Failed), ask("g").check, &there(), gone_row(), 1).answer, Answer::NotAnswered(w) if w.contains("did not answer it")));
        assert!(matches!(told(&proof(&ask("g"), Answer::NotAnswered("cut".into())), ask("g").check, &there(), gone_row(), 1).answer, Answer::NotAnswered(w) if w.contains("was cut before it")));
        assert_eq!(boxes.list(&there()).unwrap().len(), 6);
        assert!(boxes.list(&there()).unwrap_err().0.contains("job_3"));
        std::fs::remove_dir_all(&home).unwrap();
    }

    /// danger: lost-data: a round of 40 minutes with 7,172 of 7,195 answers there was thrown away at its wall
    #[test]
    fn a_job_cut_after_half_its_rows_gives_half_its_answers_and_the_other_half_is_asked_again() {
        let (home, mut boxes) = by("cut", CUT);
        boxes.read_ms = 60_000;
        let at = |name: &str| home.join(name);
        let said = |job: &str, rows: &[&str]| std::fs::write(at(job), rows.join("\n")).unwrap();
        let red = r#"{"test":["p","s","b"],"passed":false}"#;
        said("said-job_1", &[r#"{"test":["p","s","a"],"passed":true}"#, red, r#"{"test":["p","s","c"],"pas"#]);
        said("said-job_2", &[red]);
        said("said-job_3", &[r#"{"test":["p","s","c"],"passed":true}"#, r#"{"test":["p","s","d"],"passed":true}"#]);
        let said: Vec<(String, Answer)> = boxes.run(&["a", "b", "c", "d"].map(ask)).into_iter().map(|p| (p.job, p.answer)).collect();
        let (green, red) = (|n: &str| (format!("job_{n}"), Answer::Passed), (String::from("job_2"), Answer::Failed));
        assert_eq!(said, [green("1"), red, green("3"), green("3")]);
        let sent = std::fs::read_to_string(at("sent")).unwrap();
        assert_eq!(sent.lines().skip(1).collect::<Vec<_>>(), [r#"[["p","s","b"]]"#, r#"[["p","s","c"],["p","s","d"]]"#]);
        std::fs::remove_dir_all(&home).unwrap();
    }

    /// Test `a` hangs on its first box, and passes on another one once the seven others have.
    const HANGS: &str = r#"#!/bin/sh
at=$(dirname "$0")
[ "$1 $2" = "job log" ] && { cat "$at/said-$3" 2>/dev/null; exit 0; }
[ "$1 $2" = "job get" ] && mkdir "$at/queued" 2>/dev/null && { printf '{"job_id":"%s","node":null,"attempts":[]}\n' "$3"; exit 0; }
[ "$1 $2" = "job get" ] && { printf '{"job_id":"%s","node":"lost","attempts":[{"started_ms":1}]}\n' "$3"; exit 0; }
while [ "$1" != -- ]; do
  case $1 in --key) key=$2 ;; --tree) tree=$2 ;; --input) names=$(cat "$2") ;; esac
  shift
done
job=job_$(echo "$key" | tr -cd 'a-z0-9')
echo "fab: job $job ACCEPTED" >&2
case $names in *'"a"'*)
  trap 'echo off >"$at/off"; exit 143' TERM
  mkdir "$at/first" 2>/dev/null && while :; do sleep 0.02; done
  case $FAB_EXCLUDE_HOSTS in *lost*) ;; *) exit 1 ;; esac
  while [ "$(ls "$at" | grep -c ^said-)" -lt 7 ]; do sleep 0.02; done
esac
names=${names#[}
printf '{"test":%s,"passed":true}\n' "${names%]}" >"$at/said-$job"
printf '{"job_id":"%s","idempotency_key":"%s","terminal":true,"tree":"%s","exit_code":0,"node":"two"}\n' "$job" "$key" "$tree"
"#;

    /// danger: stuck: one of three boxes hangs, the round's time is over, and 4,211 tests wait for it while two boxes stand idle
    #[test]
    fn one_box_that_hangs_holds_up_neither_the_others_nor_its_own_tests() {
        let (home, mut boxes) = by("hangs", HANGS);
        (boxes.tests_a_job, boxes.first_ms) = (1, Some(500));
        boxes.warm = Box::new(|| vec![vec![]; 3]);
        let asks = ["a", "b", "c", "d", "e", "f", "g", "h"].map(ask).map(|a| Ask { wall_ms: 20_000, ..a });
        let passed = Mutex::new(0);
        boxes.each(&asks, &|some| {
            *lock(&passed) += some.iter().filter(|p| p.answer == Answer::Passed).count();
            false
        });
        assert_eq!((lock(&passed).to_owned(), home.join("off").exists()), (8, true));
        std::fs::remove_dir_all(&home).unwrap();
    }

    /// It prints more as somebody writes to `said`, and is cut once `cut` is there. A second job answers what is left.
    const GROWS: &str = r#"#!/bin/sh
at=$(dirname "$0")
[ "$1 $2 $3 $6" = "job log job_1 --follow" ] && { echo look >>"$at/looks"; exec tail -c +$(($5 + 1)) -f "$at/said"; }
[ "$1 $2" = "job log" ] && { [ $3 = job_1 ] && tail -c +$(($5 + 1)) "$at/said" || printf '{"test":["p","s","c"],"passed":true}\n'; exit 0; }
[ "$1 $2" = "job get" ] && { printf '{"job_id":"%s","idempotency_key":"%s","tree":"%s","node":"one","allocated_cores":3}\n' "$3" "$(cat "$at/key")" "$(cat "$at/tree")"; exit 0; }
while [ "$1" != -- ]; do
  case $1 in --key) echo "$2" >"$at/key"; key=$2 ;; --tree) echo "$2" >"$at/tree"; tree=$2 ;; --input) names=$2 ;; esac
  shift
done
echo "$(cat "$names")" >>"$at/sent"
job=job_$(wc -l <"$at/sent" | tr -d ' ')
echo "fab: job $job ACCEPTED" >&2
[ $job = job_1 ] && { while [ ! -e "$at/cut" ]; do sleep 0.02; done; exit 1; }
printf '{"job_id":"%s","idempotency_key":"%s","terminal":true,"tree":"%s","exit_code":0,"node":"one"}\n' $job "$key" "$tree"
"#;

    /// danger: stuck: a test is red two minutes after its job begins, and the job runs for twenty more before anybody hears of it; then
    /// it is cut, and everything it had answered is lost
    #[test]
    fn a_red_is_told_while_its_job_runs_and_what_a_job_told_before_it_was_cut_is_not_asked_again() {
        let (home, mut boxes) = by("grows", GROWS);
        boxes.read_ms = 20;
        let more = |text: &str| std::fs::OpenOptions::new().append(true).open(home.join("said")).unwrap().write_all(text.as_bytes()).unwrap();
        // The second row is there by half.
        std::fs::write(home.join("said"), "   Compiling p\n{\"test\":[\"p\",\"s\",\"a\"],\"passed\":false}\n{\"test\":[\"p\",\"s\",\"b\"],\"pas").unwrap();
        let told = Mutex::new(Vec::new());
        boxes.each(&["a", "b", "c"].map(ask).map(|a| Ask { wall_ms: 20_000, ..a }), &|some| {
            let mut told = lock(&told);
            for p in some {
                let Check::Test(test) = &p.check else { panic!("{p:?}") };
                let [.., name]: [String; 3] = test.clone().into();
                // The job goes on only when its first row was heard, and is cut when its second was.
                match name.as_str() {
                    "a" => more("sed\":true}\n{\"test\":[\"p\",\"s\",\"c\"],\"pa"),
                    "b" => std::fs::write(home.join("cut"), "").unwrap(),
                    _ => {}
                }
                told.push((name, p.answer, p.job, p.runner));
            }
            true
        });
        let row = |name: &str, answer: Answer, job: &str| (name.to_owned(), answer, job.to_owned(), "one".to_owned());
        assert_eq!(told.into_inner().unwrap(), [row("a", Answer::Failed, "job_1"), row("b", Answer::Passed, "job_1"), row("c", Answer::Passed, "job_2")]);
        assert_eq!(std::fs::read_to_string(home.join("sent")).unwrap().lines().last().unwrap(), r#"[["p","s","c"]]"#);
        assert_eq!(std::fs::read_to_string(home.join("looks")).unwrap(), "look\n", "one client holds the log while the job runs");
        std::fs::remove_dir_all(&home).unwrap();
    }

    /// danger: lost-data: a restart loses the round of tests that runs, so main has no red and no green for hours
    #[test]
    fn a_round_that_runs_when_the_process_ends_is_heard_by_the_next_one() {
        let home = std::env::temp_dir().join(format!("land-boxes-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&home);
        let at = |name: &str| home.join(name);
        std::fs::create_dir_all(at(".git")).unwrap();
        program(&at("client"), CLIENT);
        std::fs::write(at("held"), "").unwrap();
        std::fs::write(at("said"), "{\"test\":[\"p\",\"s\",\"t\"],\"passed\":true}\n").unwrap();
        let project: Project = serde_json::from_value(serde_json::json!({"name": "toy", "url": "/x", "trunk": "main", "secrets": ["x"], "types": ["x"], "test": ["x"], "tests": ["list"], "parts": [], "dangers": {}, "job": ["--small"], "door_core_ms": 1, "chosen_core_ms": 1})).unwrap();
        let over = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let boxes = |over: &Arc<std::sync::atomic::AtomicBool>| Boxes::new(ByFab { fab: at("client"), repo: home.clone(), project: project::fixed(project.clone()), over: Arc::clone(over), lost: Arc::default(), fleet_home: PathBuf::new(), fab_home: PathBuf::new(), places: Arc::default() }, Box::new(Vec::new), 9000, 9, None);
        let oid = |c: &str| fleetd_land::kinds::Oid::try_from(c.repeat(40)).unwrap();
        let place = Place { commit: oid("a"), tree: oid("b"), parent: oid("c") };
        let test: TestId = serde_json::from_value(serde_json::json!(["p", "s", "t"])).unwrap();
        let ask = Ask { check: Check::Test(test.clone()), place: place.clone(), why: fleetd_land::seams::For::Behind, change: None, wall_ms: 60_000 };
        let sent = || std::fs::read_to_string(at("sent")).unwrap_or_default();

        let first = boxes(&over);
        let lost = std::thread::scope(|s| {
            let asked = s.spawn(|| first.run(std::slice::from_ref(&ask)));
            crate::testwait::until("the job is sent", || !sent().is_empty());
            over.store(true, Ordering::SeqCst);
            asked.join().unwrap()
        });
        assert!(matches!(lost[0].answer, Answer::NotAnswered(_)));
        std::fs::remove_file(at("held")).unwrap();
        let next = boxes(&Arc::default());
        let left = |boxes: &Boxes| {
            let heard = Mutex::new(Vec::new());
            boxes.left(&|some| lock(&heard).extend(some));
            heard.into_inner().unwrap()
        };
        let heard = left(&next);
        assert!(heard.len() == 1 && heard[0].answer == Answer::Passed && heard[0].place == place && heard[0].check == Check::Test(test), "{heard:?}");
        let lines = sent();
        let lines: Vec<&str> = lines.lines().collect();
        assert!(lines.len() == 2 && lines[0] == lines[1] && lines[0].starts_with("land-"), "{lines:?}");
        assert!(left(&next).is_empty());
        // The same test asked again is another job, and the second of two asks is one too.
        next.run(&[ask.clone(), ask.clone()]);
        let keys: BTreeSet<String> = sent().lines().map(String::from).collect();
        assert_eq!(keys.len(), 3);
        // A pass that a hunt asked for closes no red once the hunt is gone.
        std::fs::write(at("held"), "").unwrap();
        let (over, before) = (Arc::new(std::sync::atomic::AtomicBool::new(false)), sent().len());
        let (hunts, ask) = (boxes(&over), Ask { why: fleetd_land::seams::For::Blame, ..ask });
        std::thread::scope(|s| {
            s.spawn(|| hunts.run(std::slice::from_ref(&ask)));
            crate::testwait::until("the hunt's job is sent", || sent().len() > before);
            over.store(true, Ordering::SeqCst);
        });
        std::fs::remove_file(at("held")).unwrap();
        assert!(left(&next).is_empty());
        std::fs::remove_dir_all(&home).unwrap();
    }

    /// danger: stuck: a process that starts again with other words for its jobs is refused every check it asked before
    #[test]
    fn the_same_check_is_the_same_job_only_with_the_same_words() {
        let home = std::env::temp_dir().join(format!("land-keys-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&home);
        std::fs::create_dir_all(&home).unwrap();
        program(&home.join("client"), CLIENT);
        let git = |args: &[&str]| {
            let out = std::process::Command::new("git").current_dir(&home).env("GIT_CONFIG_GLOBAL", "/dev/null").args(["-c", "user.name=toy", "-c", "user.email=toy@example.invalid"]).args(args).output().unwrap();
            assert!(out.status.success(), "git {args:?}: {}", String::from_utf8_lossy(&out.stderr));
            fleetd_land::kinds::Oid::try_from(String::from_utf8(out.stdout).unwrap().trim().to_owned())
        };
        let _ = git(&["init", "-q", "-b", "main"]);
        let _ = git(&["commit", "-q", "--allow-empty", "-m", "start"]);
        let (commit, tree) = (git(&["rev-parse", "HEAD"]).unwrap(), git(&["rev-parse", "HEAD^{tree}"]).unwrap());
        let ask = Ask { check: Check::Secrets, place: Place { commit: commit.clone(), tree, parent: commit }, why: fleetd_land::seams::For::Door, change: None, wall_ms: 60_000 };
        // Each time a new process: it knows nothing of the one before.
        let key = |words: &[&str], wall_ms: u64| {
            let ask = Ask { wall_ms, ..ask.clone() };
            let project: Project = serde_json::from_value(serde_json::json!({"name": "toy", "url": "/x", "trunk": "main", "secrets": ["x"], "types": ["x"], "test": ["x"], "parts": [], "job": words, "door_core_ms": 1, "chosen_core_ms": 1})).unwrap();
            let run = ByFab { fab: home.join("client"), repo: home.clone(), project: project::fixed(project), over: Arc::default(), lost: Arc::default(), fleet_home: PathBuf::new(), fab_home: PathBuf::new(), places: Arc::default() };
            assert_eq!(run.run(std::slice::from_ref(&ask))[0].answer, Answer::Passed);
            std::fs::read_to_string(home.join("sent")).unwrap().lines().last().unwrap().trim().to_owned()
        };
        let first = key(&["--cores", "8:24"], 60_000);
        assert!(first.starts_with("land-"), "{first}");
        assert_eq!(key(&["--cores", "8:24"], 60_000), first);
        assert_eq!(key(&["--cores", "4:24"], 60_000), first);
        assert_eq!(key(&["--cores", "8:24", "--p0", "--exclude-host", "one", "--host", "two", "--cores-max", "9"], 60_000), first);
        assert_eq!(key(&["--cores=4:24", "--exclude-host=one", "--host=two", "--cores-max=9", "--priority", "normal", "--priority=p0", "--research"], 60_000), first);
        assert_ne!(key(&["--cores", "8:24", "--env", "A=1"], 60_000), first);
        assert_ne!(key(&["--cores", "8:24"], 120_000), first);
        std::fs::remove_dir_all(&home).unwrap();
    }

    /// As fab: a key sent again with the same words is the same job, with other words it is refused. It ends as `rc` says.
    const HOLDS: &str = r#"#!/bin/sh
at=$(dirname "$0")
[ "$1 $2" = "job log" ] && { echo '{"test":["c","s","t"],"reads":"d"}'; exit 0; }
[ "$1 $2" = "job list" ] && { printf '{"jobs":[%s],"next_before":null}\n' "$(cat "$at"/rec-* | paste -sd,)"; exit 0; }
[ "$1 $2" = "job wait" ] && exit 0
[ "$1 $2" = "job get" ] && { k=${3#j_}; cat "$at/done-$k"; exit 0; }
all="$*"
while [ "$1" != -- ]; do
  case $1 in --key) key=$2 ;; --tree) tree=$2 ;; esac
  shift
done
if [ -e "$at/rec-$key" ]; then
  [ "$all" = "$(cat "$at/words-$key")" ] || { echo "fab: REFUSED PAYLOAD_CONFLICT: idempotency_key '$key' reused with different canonical payload (key $key)" >&2; exit 2; }
else
  rc=$(cat "$at/rc" 2>/dev/null || echo 0)
  printf '{"job_id":"j_%s","idempotency_key":"%s","terminal":true,"tree":"%s","exit_code":%d,"failure_class":"%s","node":"one"}\n' "$key" "$key" "$tree" "$rc" "$([ "$rc" = 0 ] || echo test)" >"$at/rec-$key"
  echo "$all" >"$at/words-$key"
  echo "$key" >>"$at/sent"
fi
cat "$at/rec-$key"
"#;

    /// danger: stuck: every head is listed again, for half an hour, after the words that place its jobs changed
    #[test]
    fn a_check_asked_again_with_other_job_words_hears_the_job_that_ran_it() {
        let home = std::env::temp_dir().join(format!("land-words-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&home);
        std::fs::create_dir_all(&home).unwrap();
        program(&home.join("client"), HOLDS);
        let git = |args: &[&str]| {
            let out = std::process::Command::new("git").current_dir(&home).env("GIT_CONFIG_GLOBAL", "/dev/null").args(["-c", "user.name=toy", "-c", "user.email=toy@example.invalid"]).args(args).output().unwrap();
            assert!(out.status.success(), "git {args:?}: {}", String::from_utf8_lossy(&out.stderr));
            fleetd_land::kinds::Oid::try_from(String::from_utf8(out.stdout).unwrap().trim().to_owned())
        };
        let _ = git(&["init", "-q", "-b", "main"]);
        let _ = git(&["commit", "-q", "--allow-empty", "-m", "start"]);
        let (commit, tree) = (git(&["rev-parse", "HEAD"]).unwrap(), git(&["rev-parse", "HEAD^{tree}"]).unwrap());
        let place = Place { commit: commit.clone(), tree: tree.clone(), parent: commit };
        // Each time a new process, with its own job words.
        let started = |cores: &str| {
            let project: Project = serde_json::from_value(serde_json::json!({"name": "toy", "url": "/x", "trunk": "main", "secrets": ["x"], "types": ["x"], "test": ["x"], "tests": ["list"], "parts": [], "job": ["--cores", cores], "door_core_ms": 1, "chosen_core_ms": 1})).unwrap();
            Boxes::new(ByFab { fab: home.join("client"), repo: home.clone(), project: project::fixed(project), over: Arc::default(), lost: Arc::default(), fleet_home: PathBuf::new(), fab_home: PathBuf::new(), places: Arc::default() }, Box::new(Vec::new), 60_000, 9, None)
        };
        let sent = || std::fs::read_to_string(home.join("sent")).unwrap().lines().count();
        for cores in ["4:16", "8:24"] {
            assert_eq!(started(cores).list(&place).map(|l| l.len()).map_err(|e| e.0), Ok(1), "{cores}");
        }
        assert_eq!(sent(), 1, "one listing of one tree");
        // A red is not heard from a job with other words: they may have been changed to cure it.
        std::fs::write(home.join("rc"), "1").unwrap();
        let ask = Ask { check: Check::Types(Default::default()), place: place.clone(), why: fleetd_land::seams::For::Door, change: None, wall_ms: 60_000 };
        assert_eq!(started("4:16").run(std::slice::from_ref(&ask))[0].answer, Answer::Failed);
        std::fs::remove_file(home.join("rc")).unwrap();
        assert_eq!(started("8:24").run(std::slice::from_ref(&ask))[0].answer, Answer::Passed);
        assert_eq!(sent(), 3);
        // Same when the old-words job was still running at takeover and then ends red.
        let running_key = std::fs::read_to_string(home.join("sent")).unwrap().lines().nth(1).unwrap().to_owned();
        let live_rec = serde_json::json!({"job_id": format!("j_{running_key}"), "idempotency_key": running_key, "terminal": false, "tree": tree.as_str(), "node": "one"});
        let red_rec = serde_json::json!({"job_id": format!("j_{running_key}"), "idempotency_key": running_key, "terminal": true, "tree": tree.as_str(), "exit_code": 1, "failure_class": "test", "node": "one"});
        std::fs::write(home.join(format!("rec-{running_key}")), format!("{live_rec}\n")).unwrap();
        std::fs::write(home.join(format!("done-{running_key}")), format!("{red_rec}\n")).unwrap();
        // Remove the retry key record so the fresh retry runs with the new words.
        let retry_key = std::fs::read_to_string(home.join("sent")).unwrap().lines().nth(2).unwrap().to_owned();
        let _ = std::fs::remove_file(home.join(format!("rec-{retry_key}")));
        let _ = std::fs::remove_file(home.join(format!("words-{retry_key}")));
        assert_eq!(started("8:24").run(std::slice::from_ref(&ask))[0].answer, Answer::Passed);
        assert_eq!(sent(), 4);
        std::fs::remove_dir_all(&home).unwrap();
    }

    #[test]
    fn a_job_whose_answer_came_from_elsewhere_is_called_off() {
        let home = std::env::temp_dir().join(format!("land-off-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&home);
        std::fs::create_dir_all(&home).unwrap();
        program(&home.join("client"), CLIENT);
        std::fs::write(home.join("held"), "").unwrap();
        let project: Project = serde_json::from_value(serde_json::json!({"name": "toy", "url": "/x", "trunk": "main", "secrets": ["x"], "types": ["x"], "test": ["x"], "parts": [], "door_core_ms": 1, "chosen_core_ms": 1})).unwrap();
        let run = ByFab { fab: home.join("client"), repo: home.clone(), project: project::fixed(project), over: Arc::default(), lost: Arc::default(), fleet_home: PathBuf::new(), fab_home: PathBuf::new(), places: Arc::default() };
        let oid = |c: &str| fleetd_land::kinds::Oid::try_from(c.repeat(40)).unwrap();
        let ask = Ask { check: Check::Secrets, place: Place { commit: oid("a"), tree: oid("b"), parent: oid("c") }, why: fleetd_land::seams::For::Door, change: None, wall_ms: 600_000 };
        let off = AtomicBool::new(false);
        let (said, told) = std::thread::scope(|s| {
            let asked = s.spawn(|| run.run_until(std::slice::from_ref(&ask), &BTreeSet::new(), &off));
            crate::testwait::until("the job is sent", || home.join("sent").exists());
            off.store(true, Ordering::SeqCst);
            let told = crate::testwait::seen(|| home.join("off").exists());
            std::fs::remove_file(home.join("held")).unwrap();
            (asked.join().unwrap(), told)
        });
        assert_eq!(told, Some(()), "its client was told");
        assert!(matches!(said[0].answer, Answer::NotAnswered(_)));
        std::fs::remove_dir_all(&home).unwrap();
    }

    /// danger: false-green: Boxes did not delegate Run::words to ByFab, so many-reds behind main read no job log in production
    #[test]
    fn boxes_words_delegates_to_fab_job_log() {
        let (home, boxes) = by("words", CLIENT);
        std::fs::write(home.join("said"), "fabd-node: starting\ncmd/fabc/read.go: patch does not apply\nfab: exit=1\n").unwrap();
        let p = Proof { check: Check::Secrets, place: there(), answer: Answer::Failed, inputs: None, runner: "one".into(), job: "job_42".into(), started_ms: 0, ended_ms: 0, core_ms: 1 , tests_ms: 0};
        assert_eq!(Run::words(&boxes, &p).as_deref(), Some("cmd/fabc/read.go: patch does not apply"));
        std::fs::remove_dir_all(&home).unwrap();
    }

    #[test]
    fn names_sent_to_job_keep_the_priority_order_of_asks() {
        let (home, boxes) = by("order", &CUT.replace("[ $job = job_1 ] && exec tail -f /dev/null\n", ""));
        let ask_id = |crate_name: &str, prog: &str, name: &str| Ask {
            check: Check::Test(serde_json::from_value(serde_json::json!([crate_name, prog, name])).unwrap()),
            place: there(),
            why: fleetd_land::seams::For::Behind,
            change: None,
            wall_ms: 5000,
        };
        let rows = [
            r#"{"test":["z_crate","suite","z_red_record"],"passed":false}"#,
            r#"{"test":["m_crate","suite","m_chosen"],"passed":true}"#,
            r#"{"test":["a_crate","suite","a_clean"],"passed":true}"#,
        ];
        std::fs::write(home.join("said-job_1"), rows.join("\n")).unwrap();
        let asks = [
            ask_id("z_crate", "suite", "z_red_record"),
            ask_id("m_crate", "suite", "m_chosen"),
            ask_id("a_crate", "suite", "a_clean"),
        ];
        let answers = Mutex::new(Vec::new());
        boxes.each(&asks, &|told| {
            lock(&answers).extend(told.into_iter().map(|p| (p.check, p.answer)));
            true
        });
        assert_eq!(lock(&answers).len(), 3);
        let sent = std::fs::read_to_string(home.join("sent")).unwrap();
        let first_line = sent.lines().next().unwrap_or("");
        assert_eq!(
            first_line,
            r#"[["z_crate","suite","z_red_record"],["m_crate","suite","m_chosen"],["a_crate","suite","a_clean"]]"#,
            "names.json must preserve Standing::order priority order instead of sorting alphabetically"
        );
        std::fs::remove_dir_all(&home).unwrap();
    }

    /// Notes what each job of tests was kept off, and whether another one ran as it was sent. The first waits for that one.
    const PAIR: &str = r#"#!/bin/sh
at=$(dirname "$0")
[ "$1" = capacity ] && exit 1
[ "$1 $2" = "job log" ] && { printf '{"test":["p","s","a"],"passed":false}\n%.0s' 1 2 3; exit 0; }
[ "$1 $2" = "job get" ] && { printf '{"job_id":"%s","node":"box-a","attempts":[]}\n' "$3"; exit 0; }
while [ "$1" != -- ]; do
  case $1 in --key) key=$2 ;; --tree) tree=$2 ;; esac
  shift
done
if mkdir "$at/running" 2>/dev/null; then with=alone; else with=beside; fi
echo "$with ${FAB_EXCLUDE_HOSTS%,}" >>"$at/calls"
job=job_$(wc -l <"$at/calls" | tr -d ' ')
echo "fab: job $job ACCEPTED" >&2
if [ $with = alone ]; then
  n=0
  while [ -e "$at/held" ] && [ "$(wc -l <"$at/calls")" -lt 2 ] && [ $n -lt 500 ]; do sleep 0.02; n=$((n + 1)); done
  rmdir "$at/running"
fi
printf '{"job_id":"%s","idempotency_key":"%s","terminal":true,"tree":"%s","exit_code":0,"node":"box-a"}\n' $job "$key" "$tree"
"#;

    /// danger: stuck: each half of a proof waits for the other, and the red stays on main for a job longer
    #[test]
    fn the_halves_of_a_proof_start_together_on_two_boxes_where_no_proof_needs_the_time_between_them() {
        let (home, mut boxes) = by("pair", PAIR);
        (boxes.read_ms, boxes.apart_ms) = (20, 0);
        let asked = |boxes: &Boxes, held: bool| {
            let _ = std::fs::remove_file(home.join("calls"));
            if held {
                std::fs::write(home.join("held"), "").unwrap();
            } else {
                let _ = std::fs::remove_file(home.join("held"));
            }
            boxes.run(&[ask("a"), ask("a")].map(|a| Ask { wall_ms: 30_000, ..a }));
            std::fs::read_to_string(home.join("calls")).unwrap().lines().map(str::trim_end).map(String::from).collect::<Vec<_>>()
        };
        // Nobody has said it red yet: the two reds of its proof may need the time between these two.
        assert_eq!(asked(&boxes, false), ["alone", "alone"]);
        // Red, and one box is all that has answered.
        lock(&boxes.red_on).clear();
        assert_eq!(asked(&boxes, false), ["alone", "alone"]);
        lock(&boxes.red_on).clear();
        lock(&boxes.heard_of).insert("box-b".to_owned());
        assert_eq!(asked(&boxes, true), ["alone", "beside box-a"]);
        lock(&boxes.red_on).clear();
        boxes.apart_ms = u64::MAX;
        assert_eq!(asked(&boxes, false), ["alone", "alone"]);
        std::fs::remove_dir_all(&home).unwrap();
    }

    const RECORD_HOST: &str = r#"#!/bin/sh
at=$(dirname "$0")
[ "$1" = capacity ] && { [ -e "$at/capacity" ] && exec cat "$at/capacity"; exit 1; }
[ "$1 $2" = "job log" ] && { cat "$at/said"; exit 0; }
[ "$1 $2" = "job get" ] && { printf '{"job_id":"%s","node":"box-a","attempts":[]}\n' "$3"; exit 0; }
host=""; strict=""; names=""
while [ "$1" != -- ]; do
  case $1 in
    --key) key=$2; shift ;;
    --tree) tree=$2; shift ;;
    --host) host="${host}${host:+,}$2"; shift ;;
    --host=*) host="${host}${host:+,}${1#--host=}" ;;
    --strict) strict=1; shift ;;
    --input) names=$(cat "$2"); shift ;;
  esac
  shift
done
if [ -e "$at/one-box" ] && [ -n "$names" ]; then
  case ",${FAB_EXCLUDE_HOSTS}," in *,box-a,*)
    printf '{"job_id":"j","idempotency_key":"%s","terminal":true,"tree":"%s","exit_code":1,"node":"box-a"}\n' "$key" "$tree"
    exit 0 ;;
  esac
fi
printf 'host=%s strict=%s excl=%s avoid=%s tree=%s names=%s key=%s\n' "$host" "$strict" "${FAB_EXCLUDE_HOSTS%,}" "${FAB_AVOID_HOSTS%,}" "$tree" "$names" "$key" >>"$at/calls"
case $names in *'"a"'*)
  if [ -e "$at/hold-primary" ]; then
    touch "$at/primary-started"
    n=0; while [ -e "$at/hold-primary" ] && [ $n -lt 500 ]; do sleep 0.02; n=$((n + 1)); done
  fi ;;
esac
printf '{"job_id":"j","idempotency_key":"%s","terminal":true,"tree":"%s","exit_code":0,"node":"box-a"}\n' "$key" "$tree"
"#;

    fn warm_host_shop(tag: &str) -> (PathBuf, Boxes) {
        let (home, boxes) = by(tag, RECORD_HOST);
        std::fs::write(home.join("said"), "{\"test\":[\"p\",\"s\",\"a\"],\"passed\":true}\n{\"test\":[\"p\",\"s\",\"b\"],\"passed\":true}\n{\"test\":[\"p\",\"s\",\"c\"],\"passed\":true}\n").unwrap();
        assert_eq!(boxes.list(&there()).unwrap().len(), 3);
        (home, boxes)
    }

    #[test]
    fn test_jobs_prefer_the_box_that_just_listed_the_same_tree() {
        let (home, mut boxes) = warm_host_shop("warm-list-host");

        // 1. Same tree (even under a different commit): prefers box-a as a soft --host, never --strict.
        let same_tree = Place { commit: fleetd_land::kinds::Oid::try_from("d".repeat(40)).unwrap(), ..there() };
        let ask_same = Ask { place: same_tree, ..ask("a") };
        boxes.each(std::slice::from_ref(&ask_same), &|_| true);

        // 2. Excluding box-a (e.g. concurrent confirm off first runner): must not pass --host box-a.
        let excl_a = BTreeSet::from(["box-a".to_owned()]);
        boxes.run_but(std::slice::from_ref(&ask_same), &excl_a);

        // 3. Excluding another box (box-b): still prefers warm listing box box-a when no primary `each` holds it.
        let excl_b = BTreeSet::from(["box-b".to_owned()]);
        boxes.run_but(std::slice::from_ref(&ask_same), &excl_b);

        // 4. Different tree: must not inherit box-a preference.
        let other_tree = Place { tree: fleetd_land::kinds::Oid::try_from("e".repeat(40)).unwrap(), ..there() };
        let ask_other = Ask { place: other_tree, ..ask("a") };
        boxes.each(std::slice::from_ref(&ask_other), &|_| true);

        // 5. Existing --host or --exclude-host box-a in warm words: never duplicates or conflicts.
        boxes.tests_a_job = 100;
        let big_asks: Vec<Ask> = (0..25).map(|i| Ask {
            check: Check::Test(serde_json::from_value(serde_json::json!(["p", "s", format!("t{i}")])).unwrap()),
            ..ask_same.clone()
        }).collect();
        boxes.warm = Box::new(|| vec![vec!["--host".into(), "box-c".into()]]);
        boxes.each(&big_asks, &|_| true);
        boxes.warm = Box::new(|| vec![vec!["--exclude-host".into(), "box-a,box-d".into()]]);
        boxes.each(&big_asks, &|_| true);

        let calls: Vec<String> = std::fs::read_to_string(home.join("calls")).unwrap().lines().map(String::from).collect();
        // calls[0] is list(); calls[1..=6] are the 6 test jobs above.
        assert_eq!(calls.len(), 7, "{calls:#?}");
        assert!(calls[1].starts_with(&format!("host=box-a strict= excl= avoid= tree={}", there().tree)), "{}", calls[1]);
        assert!(calls[2].starts_with(&format!("host= strict= excl=box-a avoid= tree={}", there().tree)), "{}", calls[2]);
        assert!(calls[3].starts_with(&format!("host=box-a strict= excl=box-b avoid= tree={}", there().tree)), "{}", calls[3]);
        assert!(calls[4].starts_with(&format!("host= strict= excl= avoid= tree={}", "e".repeat(40))), "{}", calls[4]);
        assert!(calls[5].starts_with(&format!("host=box-c strict= excl= avoid= tree={}", there().tree)), "{}", calls[5]);
        assert!(calls[6].starts_with(&format!("host= strict= excl= avoid= tree={}", there().tree)), "{}", calls[6]);
        std::fs::remove_dir_all(&home).unwrap();
    }

    /// danger: stuck: a 1-test `again` or concurrent confirm job steals the 0-diff warm listing slot from the full `each` round
    #[test]
    fn again_and_concurrent_confirm_yield_the_warm_listing_box_to_primary_each() {
        let (home, boxes) = warm_host_shop("warm-yield");
        std::fs::write(home.join("one-box"), "").unwrap();

        // `b` previously failed on `box-b`, so `each` splits `a` into `first` and `b` into `again`.
        // `one-box` rejects hard exclusion of `box-a` so soft `FAB_AVOID_HOSTS=box-a` proves single-box fallback still passes.
        let b_id: TestId = serde_json::from_value(serde_json::json!(["p", "s", "b"])).unwrap();
        lock(&boxes.red_on).insert(b_id, "box-b".to_owned());
        let got = Mutex::new(Vec::new());
        boxes.each(&[ask("a"), ask("b")], &|some| { lock(&got).extend(some); true });
        assert_eq!(got.into_inner().unwrap().into_iter().filter(|p| p.answer == Answer::Passed).count(), 2);
        let calls: Vec<String> = std::fs::read_to_string(home.join("calls")).unwrap().lines().map(String::from).collect();
        let primary = calls.iter().find(|l| l.contains(r#"[["p","s","a"]]"#)).expect("primary");
        let again = calls.iter().find(|l| l.contains(r#"[["p","s","b"]]"#)).expect("again");
        assert!(primary.starts_with(&format!("host=box-a strict= excl= avoid= tree={}", there().tree)), "{primary}");
        assert!(again.starts_with(&format!("host= strict= excl=box-b avoid=box-a tree={}", there().tree)), "{again}");

        // Concurrent `run_but` confirm while `each` is in-flight also yields `box-a`; standalone after `each` reuses it.
        let _ = std::fs::remove_file(home.join("calls"));
        std::fs::write(home.join("hold-primary"), "").unwrap();
        let excl_b = BTreeSet::from(["box-b".to_owned()]);
        std::thread::scope(|s| {
            let p = s.spawn(|| boxes.each(&[ask("a")], &|_| true));
            crate::testwait::until("primary started", || home.join("primary-started").exists());
            assert_eq!(boxes.run_but(&[ask("c")], &excl_b)[0].answer, Answer::Passed);
            std::fs::remove_file(home.join("hold-primary")).unwrap();
            p.join().unwrap();
        });
        let calls = std::fs::read_to_string(home.join("calls")).unwrap();
        let confirm = calls.lines().find(|l| l.contains(r#"[["p","s","c"]]"#)).expect("confirm");
        assert!(confirm.starts_with(&format!("host= strict= excl=box-b avoid=box-a tree={}", there().tree)), "{confirm}");

        let _ = std::fs::remove_file(home.join("calls"));
        assert_eq!(boxes.run_but(&[ask("c")], &excl_b)[0].answer, Answer::Passed);
        let after = std::fs::read_to_string(home.join("calls")).unwrap();
        assert!(after.starts_with(&format!("host=box-a strict= excl=box-b avoid= tree={}", there().tree)), "{after}");
        std::fs::remove_dir_all(&home).unwrap();
    }

    /// One line of recorded words as the words the project asked: the runner's own `--serves pass=land`, and the `--host` of the
    /// box that answered (a job's key drops both for the same reason: they say where, not what).
    fn asked(line: &str) -> Vec<String> {
        let mut words = line.split(' ').peekable();
        let mut asked = Vec::new();
        while let Some(word) = words.next() {
            let pair = matches!(word, "--serves" | "--host") || word.starts_with("--serves=") || word.starts_with("--host=");
            if !pair {
                asked.push(word.to_owned());
            }
            if pair {
                words.next();
            }
        }
        asked
    }

    /// The words each job is sent with, one a line, beside the rows it prints.
    const WORDS: &str = r#"#!/bin/sh
at=$(dirname "$0")
[ "$1" = capacity ] && exit 1
[ "$1" = job ] && { cat "$at/said"; exit 0; }
words=""; tree=""; key=""
while [ $# -gt 0 ]; do
  case $1 in
    --tree) tree=$2; shift ;;
    --wall-min) words_on=1; shift ;;
    --key) key=$2; break ;;
    *) [ "$words_on" = 1 ] && words="${words}${words:+ }$1" ;;
  esac
  shift
done
echo "$words" >>"$at/words"
printf '{"job_id":"j","idempotency_key":"%s","terminal":true,"tree":"%s","exit_code":0,"node":"one"}\n' "$key" "$tree"
"#;

    /// A job that only lists the tests of a head asks for the round's cores and memory beside them, and the box that lists 81
    /// heads a day spends what the round's jobs ask for. The project's `jobs.list` is the listing's own ask; the round's jobs
    /// keep theirs, and a project that has no `jobs.list` sends the words it has always sent.
    #[test]
    fn the_listing_job_goes_with_its_own_words_and_the_rounds_jobs_keep_theirs() {
        let home = std::env::temp_dir().join(format!("land-list-words-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&home);
        std::fs::create_dir_all(&home).unwrap();
        program(&home.join("client"), WORDS);
        std::fs::write(home.join("said"), "{\"test\":[\"p\",\"s\",\"a\"],\"passed\":true}\n").unwrap();
        let make = |jobs: serde_json::Value| {
            let project: Project = serde_json::from_value(serde_json::json!({
                "name": "toy", "url": "/x", "trunk": "main", "secrets": ["x"], "types": ["x"],
                "test": ["x"], "tests": ["list"], "parts": [], "job": ["--cores", "8:24"],
                "jobs": jobs, "door_core_ms": 1, "chosen_core_ms": 1
            })).unwrap();
            Boxes::new(ByFab { fab: home.join("client"), repo: home.clone(), project: project::fixed(project), over: Arc::default(), lost: Arc::default(), fleet_home: PathBuf::new(), fab_home: PathBuf::new(), places: Arc::default() }, Box::new(Vec::new), 60_000, 9, None)
        };
        // One listing, then one job of the round. Each job's words are read whole, and read as only the words that ask:
        // `--serves pass=land` is the runner's own, and `--host one` the box the client answered on, not an ask of the project.
        let said = |boxes: &Boxes| {
            assert_eq!(boxes.list(&there()).unwrap().len(), 1);
            boxes.run(std::slice::from_ref(&ask("a")));
            let _ = std::fs::remove_file(home.join("words"));
            boxes.list(&there()).unwrap();
            boxes.run(std::slice::from_ref(&ask("a")));
            std::fs::read_to_string(home.join("words")).unwrap().lines().map(|line| asked(line).join(" ")).collect::<Vec<_>>()
        };

        // With `jobs.list`: the listing goes with those words, and the round's job with `jobs.test` and none of them.
        let with = said(&make(serde_json::json!({"tests": ["--cores", "8:24"], "list": ["--cores", "2:4"], "test": ["--cores", "4:8"]})));
        assert_eq!(with, ["--cores 2:4", "--cores 4:8"], "the listing carries jobs.list and the round's job does not: {with:?}");

        // Without it: the listing carries `jobs.tests`, as it always has, and the round's job carries `jobs.test`.
        let without = said(&make(serde_json::json!({"tests": ["--cores", "8:24"], "test": ["--cores", "4:8"]})));
        assert_eq!(without, ["--cores 8:24", "--cores 4:8"], "no jobs.list: the words of today: {without:?}");

        // Without either: the listing carries the project's own `job`, as it always has.
        let bare = said(&make(serde_json::json!({})));
        assert_eq!(bare, ["--cores 8:24", "--cores 8:24"], "no jobs at all: the words of today: {bare:?}");
        let _ = std::fs::remove_dir_all(&home);
    }

    /// The whole command of each job, one a line.
    const CMDS: &str = r#"#!/bin/sh
at=$(dirname "$0")
[ "$1" = capacity ] && exit 1
[ "$1" = job ] && { cat "$at/said"; exit 0; }
key=""; tree=""
while [ $# -gt 0 ]; do
  case $1 in
    --key) key=$2; shift 2 ;;
    --tree) tree=$2; shift 2 ;;
    --) shift; break ;;
    *) shift ;;
  esac
done
echo "$*" >>"$at/cmds"
printf '{"job_id":"j","idempotency_key":"%s","terminal":true,"tree":"%s","exit_code":0,"node":"one"}\n' "$key" "$tree"
"#;

    #[test]
    fn the_rounds_job_is_named_with_the_memory_the_words_ask_and_keeps_the_old_word_when_none_is_asked() {
        let home = std::env::temp_dir().join(format!("land-named-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&home);
        std::fs::create_dir_all(&home).unwrap();
        program(&home.join("client"), CMDS);
        std::fs::write(home.join("said"), "{\"test\":[\"p\",\"s\",\"a\"],\"passed\":true}\n").unwrap();
        // The name of the one job a round sends, read off the word that follows the `-c` script.
        let said = |jobs: serde_json::Value| {
            let project: Project = serde_json::from_value(serde_json::json!({
                "name": "toy", "url": "/x", "trunk": "main", "secrets": ["x"], "types": ["x"],
                "test": ["x"], "tests": ["land-tests"], "parts": [], "job": ["--cores", "8:12"],
                "jobs": jobs, "door_core_ms": 1, "chosen_core_ms": 1
            })).unwrap();
            let boxes = Boxes::new(ByFab { fab: home.join("client"), repo: home.clone(), project: project::fixed(project), over: Arc::default(), lost: Arc::default(), fleet_home: PathBuf::new(), fab_home: PathBuf::new(), places: Arc::default() }, Box::new(Vec::new), 60_000, 9, None);
            boxes.run(std::slice::from_ref(&ask("a")));
            let last = std::fs::read_to_string(home.join("cmds")).unwrap().lines().last().unwrap_or_default().to_owned();
            last.strip_prefix(&format!("sh -c exec \"$@\" \"$FAB_INPUT_DIR/{NAMES}\" ")).expect("the round's job").split(' ').next().expect("its name").to_owned()
        };
        // The two asks of one project, and then a project that asks no memory at all.
        assert_eq!(said(serde_json::json!({"test": ["--cores", "2:4", "--memory-gb", "8"]})), "tests-8gb");
        assert_eq!(said(serde_json::json!({"test": ["--cores", "8:12", "--memory-gb", "24"]})), "tests-24gb");
        assert_eq!(said(serde_json::json!({"test": ["--cores", "2:4"], "tests": ["--memory-gb", "24"]})), "tests");
        assert_eq!(said(serde_json::json!({})), "tests");
        let _ = std::fs::remove_dir_all(&home);
    }

    /// danger: stuck: excluding prior-red boxes hard when < 2 other boxes remain stalls hunts while those boxes stand idle;
    /// danger: revert: caller's hard not_on (two-box proof) must stay in FAB_EXCLUDE_HOSTS so two reds come from two boxes.
    #[test]
    fn boxes_left_out_from_prior_red_become_a_wish_when_fewer_than_two_others_can_take_a_job() {
        let home = std::env::temp_dir().join(format!("land-wish-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&home);
        std::fs::create_dir_all(&home).unwrap();
        program(&home.join("client"), RECORD_HOST);
        std::fs::write(home.join("said"), "{\"test\":[\"p\",\"s\",\"b\"],\"passed\":true}\n").unwrap();
        let make = |job_words: &[&str]| {
            let project: Project = serde_json::from_value(serde_json::json!({
                "name": "toy", "url": "/x", "trunk": "main", "secrets": ["x"], "types": ["x"],
                "test": ["x"], "tests": ["list"], "parts": [], "job": job_words,
                "door_core_ms": 1, "chosen_core_ms": 1
            })).unwrap();
            Boxes::new(ByFab { fab: home.join("client"), repo: home.clone(), project: project::fixed(project), over: Arc::default(), lost: Arc::default(), fleet_home: PathBuf::new(), fab_home: PathBuf::new(), places: Arc::default() }, Box::new(Vec::new), 60_000, 9, None)
        };
        let b_id: TestId = serde_json::from_value(serde_json::json!(["p", "s", "b"])).unwrap();

        // 1. 4 known boxes, 2 excluded by job words -> excluding red_on box-a leaves only 1 other (< 2): box-a becomes a wish (FAB_AVOID_HOSTS).
        let boxes = make(&["--exclude-host", "box-c,box-d"]);
        lock(&boxes.heard_of).extend(["box-a", "box-b", "box-c", "box-d"].map(String::from));
        lock(&boxes.red_on).insert(b_id.clone(), "box-a".to_owned());
        boxes.each(&[ask("b")], &|_| true);
        let c1 = std::fs::read_to_string(home.join("calls")).unwrap();
        assert!(c1.contains("excl= avoid=box-a "), "prior red_on must become a wish when < 2 others remain: {c1}");

        // 2. Explicit caller not_on (two-box proof) MUST stay hard in FAB_EXCLUDE_HOSTS even when < 2 others remain.
        let _ = std::fs::remove_file(home.join("calls"));
        boxes.run_but(&[ask("b")], &BTreeSet::from(["box-a".to_owned()]));
        let c2 = std::fs::read_to_string(home.join("calls")).unwrap();
        assert!(c2.contains("excl=box-a "), "caller not_on must stay hard for two-box proof: {c2}");

        // 3. 3 open boxes -> excluding red_on box-a still leaves 2 others (>= 2): box-a stays hard in FAB_EXCLUDE_HOSTS.
        let _ = std::fs::remove_file(home.join("calls"));
        let boxes3 = make(&[]);
        lock(&boxes3.heard_of).extend(["box-a", "box-b", "box-c"].map(String::from));
        lock(&boxes3.red_on).insert(b_id, "box-a".to_owned());
        boxes3.each(&[ask("b")], &|_| true);
        let c3 = std::fs::read_to_string(home.join("calls")).unwrap();
        assert!(c3.contains("excl=box-a avoid= "), "with >= 2 other boxes open, red_on stays hard: {c3}");

        // 4. Case 1 (2 registered, 1 in MAINT -> strict), per-job pins/excludes & malformed rows -> strict, 1 registered -> one_place + no wish + distinct key.
        let cap_two = r#"{"nodes":[{"host":"local","executor":"local","state":"UP"},{"host":"box-a","executor":"fab-nodes","state":"UP"},{"host":"box-b","executor":"fab-nodes","state":"MAINT","held":true},{"host":"mac-1","executor":"mac","state":"VISITED","visited":true}]}"#;
        let cap_one = r#"{"nodes":[{"host":"local","executor":"local","state":"UP"},{"host":"box-a","executor":"fab-nodes","state":"UP"},{"host":"mac-1","executor":"mac","state":"VISITED","visited":true}]}"#;
        let cap_loc = r#"{"nodes":[{"host":"local","executor":"local","state":"UP"}]}"#;
        let cap_bad = r#"{"nodes":["junk",{"host":"box-a","executor":"fab-nodes","state":"UP"}]}"#;
        let cap_nohost = r#"{"nodes":[{"executor":"fab-nodes","state":"UP"},{"host":"box-a","executor":"fab-nodes","state":"UP"}]}"#;
        for (label, cap, words, one) in [
            ("no answer", None, &[][..], false),
            ("two, one maint", Some(cap_two), &[][..], false),
            ("hub + one remote", Some(cap_one), &[][..], true),
            ("local only", Some(cap_loc), &[][..], true),
            ("exclude stays strict", Some(cap_two), &["--exclude-host", "box-b"][..], false),
            ("strict pin stays strict", Some(cap_two), &["--strict", "--host", "box-a"][..], false),
            ("bad row stays strict", Some(cap_bad), &[][..], false),
            ("no host stays strict", Some(cap_nohost), &[][..], false),
            ("explicit visited", Some(cap_two), &["--executor", "mac"][..], true),
        ] {
            match cap { Some(t) => std::fs::write(home.join("capacity"), t).unwrap(), None => drop(std::fs::remove_file(home.join("capacity"))) }
            let _ = std::fs::remove_file(home.join("calls"));
            let b = make(words);
            assert_eq!(Run::one_place(&b), one, "{label}");
            b.run_but(&[ask("b")], &BTreeSet::from(["box-a".to_owned()]));
            let calls = std::fs::read_to_string(home.join("calls")).unwrap();
            assert!(calls.contains(if one { "excl= avoid= " } else { "excl=box-a " }), "{label}: {calls}");
        }
        // Restricted `jobs.tests` must not weaken proof on unrestricted `jobs.test`/`jobs.types`.
        std::fs::write(home.join("capacity"), cap_two).unwrap();
        let mut p = (*make(&[]).jobs.project)().as_ref().clone();
        p.jobs.tests = Some(vec!["--executor".into(), "mac".into()]);
        assert!(!ByFab { fab: home.join("client"), repo: home.clone(), project: project::fixed(p), over: Arc::default(), lost: Arc::default(), fleet_home: PathBuf::new(), fab_home: PathBuf::new(), places: Arc::default() }.one_place());
        // One registered machine: prior red_on sends no wish, and type re-asks keep distinct keys with no wish.
        let git = |a: &[&str]| String::from_utf8(std::process::Command::new("git").current_dir(&home).env("GIT_CONFIG_GLOBAL", "/dev/null").args(["-c", "user.name=t", "-c", "user.email=t@x"]).args(a).output().unwrap().stdout).unwrap().trim().to_owned();
        git(&["init", "-q", "-b", "main"]);
        git(&["commit", "-q", "--allow-empty", "-m", "s"]);
        let (c, t) = (fleetd_land::kinds::Oid::try_from(git(&["rev-parse", "HEAD"])).unwrap(), fleetd_land::kinds::Oid::try_from(git(&["rev-parse", "HEAD^{tree}"])).unwrap());
        std::fs::write(home.join("capacity"), cap_one).unwrap();
        let _ = std::fs::remove_file(home.join("calls"));
        let b = make(&[]);
        lock(&b.heard_of).insert("box-a".to_owned());
        lock(&b.red_on).insert(serde_json::from_value(serde_json::json!(["p", "s", "b"])).unwrap(), "box-a".to_owned());
        b.each(&[ask("b")], &|_| true);
        let ta = Ask { check: Check::Types(["app".into()].into()), place: Place { commit: c.clone(), tree: t, parent: c }, why: fleetd_land::seams::For::Door, change: None, wall_ms: 60_000 };
        let _ = b.jobs.run(std::slice::from_ref(&ta));
        let _ = b.jobs.run_but(std::slice::from_ref(&ta), &BTreeSet::from(["box-a".to_owned()]));
        let calls = std::fs::read_to_string(home.join("calls")).unwrap();
        let keys: Vec<String> = calls.lines().skip(1).filter_map(|l| l.split("key=").nth(1).map(str::to_owned)).collect();
        assert!(keys.len() == 2 && keys[0] != keys[1] && keys.iter().all(|k| k.starts_with("land-") && !k.starts_with("land-once-")), "{keys:?}");
        assert!(calls.lines().all(|l| l.contains("excl= avoid= ")), "{calls}");

        std::fs::remove_dir_all(&home).unwrap();
    }

    #[test]
    fn follow_polls_within_fifteen_seconds_caches_job_get_on_green_and_refreshes_on_red() {
        const META_CACHE: &str = r#"#!/bin/sh
at=$(dirname "$0")
if [ "$1 $2" = "job log" ]; then
  tail -c +$(($5 + 1)) "$at/said" 2>/dev/null
  exit 0
fi
if [ "$1 $2" = "job get" ]; then
  echo "$3" >>"$at/gets"
  node=$(cat "$at/node")
  printf '{"job_id":"%s","idempotency_key":"%s","tree":"%s","node":"%s","allocated_cores":3}\n' "$3" "$(cat "$at/key")" "$(cat "$at/tree")" "$node"
  exit 0
fi
while [ "$1" != -- ]; do
  case $1 in --key) echo "$2" >"$at/key"; key=$2 ;; --tree) echo "$2" >"$at/tree"; tree=$2 ;; esac
  shift
done
echo "fab: job job_1 ACCEPTED" >&2
while [ ! -e "$at/done" ]; do sleep 0.02; done
node=$(cat "$at/node")
printf '{"job_id":"job_1","idempotency_key":"%s","terminal":true,"tree":"%s","exit_code":0,"node":"%s"}\n' "$key" "$tree" "$node"
"#;
        let (home, mut boxes) = by("meta-cache", META_CACHE);
        assert!(boxes.read_ms <= 15_000, "default read_ms must poll within 15s for fast red detection, got {}", boxes.read_ms);
        boxes.read_ms = 20;
        std::fs::write(home.join("node"), "one").unwrap();
        std::fs::write(home.join("said"), "{\"test\":[\"p\",\"s\",\"a\"],\"passed\":true}\n").unwrap();
        let told = Mutex::new(Vec::new());
        boxes.each(&["a", "b", "c"].map(ask).map(|a| Ask { wall_ms: 20_000, ..a }), &|some| {
            for p in some {
                let Check::Test(test) = &p.check else { panic!("{p:?}") };
                let [.., name]: [String; 3] = test.clone().into();
                if name == "a" {
                    std::fs::OpenOptions::new().append(true).open(home.join("said")).unwrap().write_all(b"{\"test\":[\"p\",\"s\",\"b\"],\"passed\":true}\n").unwrap();
                } else if name == "b" {
                    std::fs::write(home.join("node"), "two").unwrap();
                    std::fs::OpenOptions::new().append(true).open(home.join("said")).unwrap().write_all(b"{\"test\":[\"p\",\"s\",\"c\"],\"passed\":false}\n").unwrap();
                } else if name == "c" {
                    std::fs::write(home.join("done"), "").unwrap();
                }
                lock(&told).push((name, p.answer, p.runner));
            }
            true
        });
        assert_eq!(
            told.into_inner().unwrap(),
            vec![
                ("a".to_owned(), Answer::Passed, "one".to_owned()),
                ("b".to_owned(), Answer::Passed, "one".to_owned()),
                ("c".to_owned(), Answer::Failed, "two".to_owned()),
            ]
        );
        let gets = std::fs::read_to_string(home.join("gets")).unwrap();
        assert_eq!(gets.lines().count(), 2, "expected 1 initial job get + 1 refresh on red (skipping cached green poll), got:\n{gets}");
        std::fs::remove_dir_all(&home).unwrap();
    }

    /// danger: false-green: a dead-parts count on the page with nothing behind it is a story, not a reading.
    #[test]
    fn the_dead_parts_reading_lands_as_the_estates_reading_file() {
        let words = "PASS reach\nDEAD_PARTS {\"count\":242,\"lines\":11455,\"head\":\"abc123\",\"largest\":[{\"file\":\"a.rs\",\"line\":1,\"lines\":900,\"kind\":\"fn\",\"name\":\"x\"}]}\n";
        let doc = dead_parts_from(words).expect("the DEAD_PARTS line parses");
        assert_eq!(doc["count"], 242, "the reading is the tree's total, never a delta");
        assert_eq!(doc["lines"], 11455);
        assert_eq!(doc["largest"][0]["file"], "a.rs");
        // An answer with no reading (an older tree, or reach did not measure) writes nothing: the hub keeps the last
        // reading it has, and `fleet q dead-parts` keeps refusing, never reading a zero.
        assert!(dead_parts_from("PASS reach\n").is_none());

        let root = std::env::temp_dir().join(format!("bx-deadparts-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        write_dead_parts(&root, None, &doc).unwrap();
        let read: serde_json::Value = serde_json::from_str(&std::fs::read_to_string(root.join("dead-parts.json")).unwrap()).unwrap();
        assert_eq!(read["count"], 242);
        let _ = std::fs::remove_dir_all(&root);
    }

    /// danger: false-green: the reading's head was the box's own HEAD, which the farm's checkout commits for itself, so
    /// it named a tree that is no object of this repository while the page printed it as the tree judged.
    #[test]
    fn the_head_written_is_the_trees_commit_and_not_the_boxs_own() {
        const LOGS: &str = r#"#!/bin/sh
[ "$1 $2" = "job log" ] && { printf 'PASS reach\nDEAD_PARTS {"count":242,"lines":11455,"head":"1f004207c7df6011abc6d982136102a8f2d16f99","largest":[]}\n'; exit 0; }
exit 1
"#;
        let (home, boxes) = by("deadparts-head", LOGS);
        let estate = home.join("estate");
        let proof = Proof { check: Check::Lints, place: there(), answer: Answer::Passed, inputs: None, runner: "fab".into(), job: "job_1".into(), started_ms: 0, ended_ms: 0, core_ms: 0 , tests_ms: 0};
        persist_dead_parts_reading(&boxes.jobs, &proof, &estate);
        let doc: serde_json::Value = serde_json::from_str(&std::fs::read_to_string(estate.join("dead-parts.json")).unwrap()).unwrap();
        assert_eq!(doc["head"], there().commit.as_str(), "the head is the tree the engine judged, not the box's own HEAD");
        assert_eq!(doc["count"], 242, "the count still rides with it");
        let _ = std::fs::remove_dir_all(&home);
    }

    /// danger: lost-data: a non-object `DEAD_PARTS ` line panicked `doc["head"] = ...` inside the landing engine, and
    /// an incomplete JSON value like `DEAD_PARTS null` overwrote the estate's last good dead-parts reading.
    #[test]
    fn non_object_or_incomplete_dead_parts_lines_never_panic_or_overwrite_a_good_reading() {
        const LOGS: &str = r#"#!/bin/sh
if [ "$1 $2" = "job log" ]; then
  case "$3" in
    job_good) printf 'DEAD_PARTS 0\nDEAD_PARTS []\nDEAD_PARTS {"count":242,"lines":11455,"head":"1f004207c7df6011abc6d982136102a8f2d16f99","largest":[]}\n' ;;
    job_null) printf 'DEAD_PARTS null\n' ;;
    job_bad)  printf 'DEAD_PARTS {"only":"noise"}\n' ;;
  esac
  exit 0
fi
exit 1
"#;
        let (home, boxes) = by("deadparts-malformed", LOGS);
        let estate = home.join("estate");
        let mk = |job: &str| Proof { check: Check::Lints, place: there(), answer: Answer::Passed, inputs: None, runner: "fab".into(), job: job.into(), started_ms: 0, ended_ms: 0, core_ms: 0 , tests_ms: 0};
        persist_dead_parts_reading(&boxes.jobs, &mk("job_good"), &estate);
        let doc: serde_json::Value = serde_json::from_str(&std::fs::read_to_string(estate.join("dead-parts.json")).unwrap()).unwrap();
        assert_eq!(doc["head"], there().commit.as_str());
        assert_eq!(doc["count"], 242);

        persist_dead_parts_reading(&boxes.jobs, &mk("job_null"), &estate);
        persist_dead_parts_reading(&boxes.jobs, &mk("job_bad"), &estate);
        let kept: serde_json::Value = serde_json::from_str(&std::fs::read_to_string(estate.join("dead-parts.json")).unwrap()).unwrap();
        assert_eq!(kept["count"], 242, "malformed DEAD_PARTS lines must not overwrite a good reading: {kept}");
        let _ = std::fs::remove_dir_all(&home);
    }

    /// danger: false-green: a non-Behind `Check::Lints` ask (e.g. a pre-land lane check) must not stamp an unlanded
    /// commit into the estate's `<global>/dead-parts.json` as if it were main's reading.
    #[test]
    fn only_a_behind_main_lints_check_writes_the_estates_dead_parts_reading() {
        const CLIENT: &str = r#"#!/bin/sh
[ "$1 $2" = "job log" ] && { printf 'PASS reach\nDEAD_PARTS {"count":242,"lines":11455,"head":"1f004207c7df6011abc6d982136102a8f2d16f99","largest":[]}\n'; exit 0; }
while [ "$1" != -- ]; do
  case $1 in --key) key=$2 ;; --tree) tree=$2 ;; esac
  shift
done
printf '{"job_id":"job_lint","idempotency_key":"%s","terminal":true,"tree":"%s","exit_code":0,"node":"one"}\n' "$key" "$tree"
"#;
        let (home, mut boxes) = by("deadparts-why", CLIENT);
        let estate = home.join("estate");
        boxes.estate = Some(estate.clone());

        let door = Ask { check: Check::Lints, place: there(), why: fleetd_land::seams::For::Door, change: None, wall_ms: 5000 };
        let res = boxes.run(&[door]);
        assert_eq!(res[0].answer, Answer::Passed);
        assert!(!estate.join("dead-parts.json").exists(), "non-Behind lints check must not write dead-parts.json");

        let behind = Ask { check: Check::Lints, place: there(), why: fleetd_land::seams::For::Behind, change: None, wall_ms: 5000 };
        let res = boxes.run(&[behind]);
        assert_eq!(res[0].answer, Answer::Passed);
        let doc: serde_json::Value = serde_json::from_str(&std::fs::read_to_string(estate.join("dead-parts.json")).unwrap()).unwrap();
        assert_eq!(doc["head"], there().commit.as_str());
        assert_eq!(doc["count"], 242);
        let _ = std::fs::remove_dir_all(&home);
    }

    /// danger: lost-data: out-of-order behind-main lints jobs must not let an older commit rewind `dead-parts.json`
    /// or overwrite `dead-parts.prev.json` with the newer commit.
    #[test]
    fn write_dead_parts_refuses_to_rewind_older_commit_after_newer() {
        const LOGS: &str = r#"#!/bin/sh
if [ "$1 $2" = "job log" ]; then
  case "$3" in
    job_new) printf 'DEAD_PARTS {"count":200,"lines":10000,"head":"0000000000000000000000000000000000000000","largest":[]}\n' ;;
    job_old) printf 'DEAD_PARTS {"count":250,"lines":12500,"head":"0000000000000000000000000000000000000000","largest":[]}\n' ;;
    job_next) printf 'DEAD_PARTS {"count":190,"lines":9500,"head":"0000000000000000000000000000000000000000","largest":[]}\n' ;;
  esac
  exit 0
fi
exit 1
"#;
        let (home, boxes) = by("deadparts-rewind", LOGS);
        let repo = &boxes.jobs.repo;
        let git_in = |args: &[&str]| -> String {
            let out = std::process::Command::new("git")
                .current_dir(repo)
                .env("GIT_CONFIG_GLOBAL", "/dev/null")
                .env("GIT_CONFIG_SYSTEM", "/dev/null")
                .env("GIT_CONFIG_NOSYSTEM", "1")
                .args(["-c", "user.name=toy", "-c", "user.email=toy@example.invalid"])
                .args(args)
                .output()
                .unwrap();
            assert!(out.status.success(), "git {args:?}: {}", String::from_utf8_lossy(&out.stderr));
            String::from_utf8_lossy(&out.stdout).trim().to_owned()
        };
        git_in(&["init", "-q", "-b", "main"]);
        std::fs::write(repo.join("f"), "1\n").unwrap();
        git_in(&["add", "."]);
        git_in(&["commit", "-q", "-m", "c1"]);
        let c1 = git_in(&["rev-parse", "HEAD"]);
        std::fs::write(repo.join("f"), "2\n").unwrap();
        git_in(&["add", "."]);
        git_in(&["commit", "-q", "-m", "c2"]);
        let c2 = git_in(&["rev-parse", "HEAD"]);
        std::fs::write(repo.join("f"), "3\n").unwrap();
        git_in(&["add", "."]);
        git_in(&["commit", "-q", "-m", "c3"]);
        let c3 = git_in(&["rev-parse", "HEAD"]);

        let estate = home.join("estate");
        let mk = |job: &str, commit: &str| Proof {
            check: Check::Lints,
            place: Place { commit: Oid::try_from(commit.to_owned()).unwrap(), tree: there().tree, parent: there().parent },
            answer: Answer::Passed,
            inputs: None,
            runner: "fab".into(),
            job: job.into(),
            started_ms: 0,
            ended_ms: 0,
            core_ms: 0,
        tests_ms: 0 };
        persist_dead_parts_reading(&boxes.jobs, &mk("job_new", &c2), &estate);
        persist_dead_parts_reading(&boxes.jobs, &mk("job_old", &c1), &estate);

        let cur: serde_json::Value = serde_json::from_str(&std::fs::read_to_string(estate.join("dead-parts.json")).unwrap()).unwrap();
        assert_eq!(cur["head"], c2, "older commit finishing later must not rewind dead-parts.json");
        assert_eq!(cur["count"], 200);
        assert!(!estate.join("dead-parts.prev.json").exists(), "rewind attempt must not rotate newer reading into dead-parts.prev.json");

        persist_dead_parts_reading(&boxes.jobs, &mk("job_next", &c3), &estate);
        let cur: serde_json::Value = serde_json::from_str(&std::fs::read_to_string(estate.join("dead-parts.json")).unwrap()).unwrap();
        let prev: serde_json::Value = serde_json::from_str(&std::fs::read_to_string(estate.join("dead-parts.prev.json")).unwrap()).unwrap();
        assert_eq!(cur["head"], c3, "newer descendant must advance dead-parts.json");
        assert_eq!(cur["count"], 190);
        assert_eq!(prev["head"], c2, "forward advance must rotate previous reading into dead-parts.prev.json");
        let _ = std::fs::remove_dir_all(&home);
    }

    /// Fake fab client for `tests_parts`: records key/cmd per part, serves per-part stdout logs, supports `held` for restart takeover.
    const PARTS_CLIENT: &str = r#"#!/bin/sh
at=$(dirname "$0")
if [ "$1 $2" = "job log" ]; then
  if [ "$4" = "--offset" ]; then
    tail -c +$(($5 + 1)) "$at/log-$3" 2>/dev/null
  else
    cat "$at/log-$3" 2>/dev/null
  fi
  exit 0
fi
if [ "$1 $2" = "job list" ]; then
  if [ -e "$at/old" ]; then printf '{"jobs":[%s],"next_before":null}\n' "$(cat "$at/old")"; else echo '{"jobs":[],"next_before":null}'; fi
  exit 0
fi
if [ "$1 $2" = "job wait" ] || [ "$1 $2" = "job cancel" ]; then
  echo "$2 $3" >>"$at/asked"
  sed 's/"terminal":false/"terminal":true,"exit_code":0/' "$at/old" >"$at/old.new" && mv "$at/old.new" "$at/old"
  exit 0
fi
if [ "$1 $2" = "job get" ]; then
  if [ -e "$at/fail-get-once" ]; then rm -f "$at/fail-get-once"; exit 1; fi
  if [ "$3" = job_old ]; then cat "$at/old"; exit 0; fi
  key=$(cat "$at/key-$3" 2>/dev/null)
  tree=$(cat "$at/tree-$3" 2>/dev/null)
  printf '{"job_id":"%s","idempotency_key":"%s","tree":"%s","node":"box-p","allocated_cores":4,"attempts":[{"started_ms":1}]}\n' "$3" "$key" "$tree"
  exit 0
fi
trap 'echo off >>"$at/off"; exit 143' TERM
while [ "$1" != -- ]; do
  case $1 in --key) key=$2; shift ;; --tree) tree=$2; shift ;; esac
  shift
done
shift
part="$1"
job="job_${part}"
# Fab holds this part's first key for a job sent with other words. "gone": it lists no such job any more.
if [ -e "$at/conflict-$part" ] && [ "${key##*-}" = 0 ]; then
  case $(cat "$at/conflict-$part") in
    runs) printf '{"job_id":"job_old","idempotency_key":"%s","terminal":false,"tree":"%s","node":"box-old"}\n' "$key" "$tree" >"$at/old" ;;
    elsewhere) printf '{"job_id":"job_old","idempotency_key":"%s","terminal":false,"tree":"0000","node":"box-old"}\n' "$key" >"$at/old" ;;
  esac
  echo "fab: REFUSED PAYLOAD_CONFLICT: idempotency_key '$key' reused with different canonical payload (key $key)" >&2
  exit 2
fi
echo "$key" >"$at/key-$job"
echo "$tree" >"$at/tree-$job"
echo "$part $key" >>"$at/sent"
while [ "$part" = p0 ] && [ -e "$at/uploading" ]; do echo x >>"$at/p0_ticks"; sleep 0.02; done
if [ -e "$at/fail-before-job-$part" ]; then
  echo "fab: upload failed" >&2
  exit 1
fi
echo "fab: job $job ACCEPTED" >&2
while [ -e "$at/held" ]; do sleep 0.02; done
# A test's pacing gate: print the first `paced`-file many lines, wait for `go`, then print the rest.
if [ -e "$at/paced" ]; then
  n=$(cat "$at/paced")
  head -n "$n" "$at/log-$job" 2>/dev/null
  while [ ! -e "$at/go" ]; do sleep 0.02; done
  tail -n +"$((n + 1))" "$at/log-$job" 2>/dev/null
fi
rc=0
[ -e "$at/fail-$part" ] && rc=1
printf '{"job_id":"%s","idempotency_key":"%s","terminal":true,"tree":"%s","exit_code":%d,"node":"box-%s"}\n' "$job" "$key" "$tree" "$rc" "$part"
"#;

    fn parts_shop(tag: &str, parts: &[&str], over: Arc<AtomicBool>) -> (PathBuf, Boxes) {
        let home = std::env::temp_dir().join(format!("land-parts-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&home);
        std::fs::create_dir_all(home.join(".git")).unwrap();
        program(&home.join("client"), PARTS_CLIENT);
        let tests_parts: Vec<Vec<String>> = parts.iter().map(|p| vec![(*p).to_owned()]).collect();
        let project: Project = serde_json::from_value(serde_json::json!({
            "name": "toy", "url": "/x", "trunk": "main",
            "secrets": ["x"], "types": ["x"], "test": ["x"], "tests": ["list"],
            "tests_parts": tests_parts,
            "parts": [], "dangers": {}, "job": ["--small"],
            "door_core_ms": 1, "chosen_core_ms": 1
        }))
        .unwrap();
        let boxes = Boxes::new(
            ByFab { fab: home.join("client"), repo: home.clone(), project: project::fixed(project), over, lost: Arc::default(), fleet_home: PathBuf::new(), fab_home: PathBuf::new(), places: Arc::default() },
            Box::new(|| vec![vec!["--cores".into(), "4:8".into()], vec!["--cores".into(), "2:4".into()]]),
            9000,
            9,
            None,
        );
        (home, boxes)
    }

    /// danger: lost-data: a job that holds a part's key with other words is heard, or ended before the part is sent again
    #[test]
    fn a_part_whose_key_holds_a_job_with_other_words_takes_that_job_over() {
        for (old, sends, asked) in [("runs", 0, "wait job_old\n"), ("gone", 1, ""), ("elsewhere", 1, "cancel job_old\nwait job_old\n")] {
            let (home, boxes) = parts_shop(&format!("conflict-{old}"), &["p0", "p1"], Arc::default());
            std::fs::write(home.join("conflict-p0"), old).unwrap();
            let log = |name: &str| {
                "{\"test\":[\"c0\",\"s\",\"NAME\"],\"reads\":\"d\"}\n{\"listed\":1}\n{\"test\":[\"c0\",\"s\",\"NAME\"],\"passed\":true,\"reads\":\"d\",\"core_ms\":10}\n".replace("NAME", name)
            };
            for (job, name) in [("old", "t0"), ("p0", "t0"), ("p1", "t1")] {
                std::fs::write(home.join(format!("log-job_{job}")), log(name)).unwrap();
            }
            let heard = Mutex::new(Vec::new());
            let listed = boxes.round_parts(&there(), 60_000, 60_000, &Carried::default(), &|some| {
                lock(&heard).extend(some);
                true
            });
            assert_eq!(listed.map(|l| l.map(|l| l.len()).map_err(|e| e.0)), Some(Ok(2)), "{old}");
            let heard = heard.into_inner().unwrap();
            assert_eq!(heard.len(), 2, "{old}: {heard:#?}");
            assert!(heard.iter().all(|p| p.answer == Answer::Passed), "{old}: {heard:#?}");
            assert_eq!(heard.iter().any(|p| p.job == "job_old"), sends == 0, "{old}: {heard:#?}");
            let sent = std::fs::read_to_string(home.join("sent")).unwrap();
            let p0: Vec<&str> = sent.lines().filter(|l| l.starts_with("p0 ")).collect();
            assert_eq!(p0.len(), sends, "{old}: {sent}");
            assert!(p0.iter().all(|l| l.ends_with("-1")), "{old}: sent under the next key: {sent}");
            assert_eq!(std::fs::read_to_string(home.join("asked")).unwrap_or_default(), asked, "{old}");
            std::fs::remove_dir_all(&home).unwrap();
        }
    }

    /// danger: lost-data: a restart in the middle of a multi-part round must take over both running jobs by the same idempotency keys
    #[test]
    fn parts_round_restart_in_the_middle_takes_over_both_jobs() {
        let over = Arc::new(AtomicBool::new(false));
        let (home, first) = parts_shop("restart", &["p0", "p1"], Arc::clone(&over));
        std::fs::write(home.join("held"), "").unwrap();
        std::fs::write(
            home.join("log-job_p0"),
            "{\"test\":[\"c0\",\"s\",\"t0\"],\"reads\":\"d0\"}\n{\"listed\":1}\n{\"test\":[\"c0\",\"s\",\"t0\"],\"passed\":true,\"reads\":\"d0\",\"core_ms\":10}\n",
        )
        .unwrap();
        std::fs::write(
            home.join("log-job_p1"),
            "{\"test\":[\"go\",\"./pkg\",\"TestOne\"],\"reads\":\"d1\"}\n{\"listed\":1}\n{\"test\":[\"go\",\"./pkg\",\"TestOne\"],\"passed\":true,\"reads\":\"d1\",\"core_ms\":20}\n",
        )
        .unwrap();
        let sent = || std::fs::read_to_string(home.join("sent")).unwrap_or_default();

        let finished = AtomicBool::new(false);
        let ended = std::thread::scope(|s| {
            let run = s.spawn(|| {
                let res = first.round_parts(&there(), 60_000, 60_000, &Carried::default(), &|_| true);
                finished.store(true, Ordering::SeqCst);
                res
            });
            crate::testwait::until("both parts are sent", || finished.load(Ordering::SeqCst) || sent().lines().count() >= 2);
            over.store(true, Ordering::SeqCst);
            run.join().unwrap()
        });
        assert!(matches!(ended, Some(Err(_))), "restarting process must not report a complete listing: {ended:?}");
        std::fs::remove_file(home.join("held")).unwrap();

        let next = Boxes::new(
            ByFab { fab: home.join("client"), repo: home.clone(), project: first.jobs.project.clone(), over: Arc::default(), lost: Arc::default(), fleet_home: PathBuf::new(), fab_home: PathBuf::new(), places: Arc::default() },
            Box::new(Vec::new),
            9000,
            9,
            None,
        );
        // The first round of the next process is in parts like every other: it takes the running jobs over.
        let heard = Mutex::new(Vec::new());
        let listed = next.round_parts(&there(), 60_000, 60_000, &Carried::default(), &|some| {
            lock(&heard).extend(some);
            true
        });
        assert_eq!(listed.map(|l| l.map(|l| l.len()).map_err(|e| e.0)), Some(Ok(2)), "one listing from the two jobs taken over");
        let heard = heard.into_inner().unwrap();
        assert_eq!(heard.len(), 2, "takeover must deliver answers from both parts (and zero listing-only rows): {heard:#?}");
        assert!(heard.iter().all(|p| p.answer == Answer::Passed), "{heard:#?}");
        let lines: Vec<String> = sent().lines().map(String::from).collect();
        assert_eq!(lines.len(), 4, "both parts sent once before restart and taken over once after: {lines:#?}");
        let keys_before: BTreeSet<&str> = lines[..2].iter().map(String::as_str).collect();
        let keys_after: BTreeSet<&str> = lines[2..].iter().map(String::as_str).collect();
        assert_eq!(keys_before, keys_after, "takeover must reuse exact idempotency keys for both parts");

        let again = Mutex::new(Vec::new());
        next.left(&|some| lock(&again).extend(some));
        assert!(again.into_inner().unwrap().is_empty(), "leftover part folders must be cleaned up after takeover");
        std::fs::remove_dir_all(&home).unwrap();
    }

    /// danger: false-green: a part job that is taken over says again what the log holds already, and one red told twice would
    /// pass for two; danger: lost-data: with no round that asks for them, the parts left are heard all the same
    #[test]
    fn parts_left_over_tell_no_row_twice_and_are_heard_when_no_round_comes() {
        let over = Arc::new(AtomicBool::new(false));
        let (home, first) = parts_shop("left-alone", &["p0"], Arc::clone(&over));
        std::fs::write(home.join("held"), "").unwrap();
        std::fs::write(
            home.join("log-job_p0"),
            "{\"test\":[\"c0\",\"s\",\"t0\"],\"reads\":\"d\"}\n{\"test\":[\"c0\",\"s\",\"t1\"],\"reads\":\"d\"}\n{\"listed\":2}\n{\"test\":[\"c0\",\"s\",\"t0\"],\"passed\":false,\"reads\":\"d\"}\n{\"test\":[\"c0\",\"s\",\"t1\"],\"passed\":true,\"reads\":\"d\"}\n",
        )
        .unwrap();
        std::thread::scope(|s| {
            let run = s.spawn(|| first.round_parts(&there(), 60_000, 60_000, &Carried::default(), &|_| true));
            crate::testwait::until("the part is sent", || home.join("sent").exists());
            over.store(true, Ordering::SeqCst);
            run.join().unwrap()
        });
        std::fs::remove_file(home.join("held")).unwrap();
        let mut next = Boxes::new(ByFab { fab: home.join("client"), repo: home.clone(), project: first.jobs.project.clone(), over: Arc::default(), lost: Arc::default(), fleet_home: PathBuf::new(), fab_home: PathBuf::new(), places: Arc::default() }, Box::new(Vec::new), 9000, 9, None);
        next.round_wait_ms = 0;
        let red = TestId::try_from(["c0".to_owned(), "s".to_owned(), "t0".to_owned()]).unwrap();
        next.logged(HashMap::from([(("job_p0".to_owned(), Check::Test(red)), 1)]));
        let heard = Mutex::new(Vec::new());
        next.left(&|some| lock(&heard).extend(some));
        let heard = heard.into_inner().unwrap();
        assert_eq!(heard.iter().map(|p| &p.answer).collect::<Vec<_>>(), [&Answer::Passed], "only the row the log lacks: {heard:#?}");
        assert!(next.round_parts(&there(), 60_000, 60_000, &Carried::default(), &|_| true).is_none(), "a head that was heard so goes the old way");
        std::fs::remove_dir_all(&home).unwrap();
    }

    /// danger: reached-people: a red that was listed before it ran is told while its part still compiles, not at its whole-line;
    /// a part that breaks afterwards takes it not back, and is still no list
    #[test]
    fn a_red_of_a_part_is_told_before_its_whole_line_and_outlasts_a_part_that_breaks() {
        let (home, mut boxes) = parts_shop("early-red", &["p0"], Arc::default());
        boxes.read_ms = 20;
        std::fs::write(home.join("held"), "").unwrap();
        std::fs::write(
            home.join("log-job_p0"),
            "{\"test\":[\"c0\",\"s\",\"red\"],\"reads\":\"d0\"}\n{\"test\":[\"c0\",\"s\",\"red\"],\"passed\":false,\"reads\":\"d0\"}\n",
        )
        .unwrap();
        let (streamed, boxes) = (Mutex::new(Vec::new()), &boxes);
        let ended = std::thread::scope(|s| {
            let run = s.spawn(|| {
                boxes.round_parts(&there(), 60_000, 60_000, &Carried::default(), &|some| {
                    lock(&streamed).extend(some);
                    true
                })
            });
            crate::testwait::until("the red is told while the part still compiles", || !lock(&streamed).is_empty());
            std::fs::write(home.join("fail-p0"), "").unwrap();
            std::fs::remove_file(home.join("held")).unwrap();
            run.join().unwrap()
        });
        assert!(matches!(ended, Some(Err(_))), "a part that broke before its whole-line is no list: {ended:?}");
        let streamed = streamed.into_inner().unwrap();
        assert!(matches!(&streamed[..], [p] if p.answer == Answer::Failed), "the red, once: {streamed:#?}");
        std::fs::remove_dir_all(&home).unwrap();

        // A buffered red answer in `pending` must survive a transient `job get` failure when the whole-line arrives.
        let (home, mut boxes) = parts_shop("early-red-retry", &["p0"], Arc::default());
        boxes.read_ms = 20;
        std::fs::write(home.join("held"), "").unwrap();
        let log_path = home.join("log-job_p0");
        std::fs::write(
            &log_path,
            "{\"test\":[\"c0\",\"s\",\"ok\"],\"reads\":\"d0\"}\n{\"test\":[\"c0\",\"s\",\"ok\"],\"passed\":true,\"reads\":\"d0\"}\n{\"test\":[\"c0\",\"s\",\"red\"],\"passed\":false,\"reads\":\"d0\"}\n",
        )
        .unwrap();
        let (streamed, boxes) = (Mutex::new(Vec::new()), &boxes);
        let _ = std::thread::scope(|s| {
            let run = s.spawn(|| {
                boxes.round_parts(&there(), 60_000, 60_000, &Carried::default(), &|some| {
                    lock(&streamed).extend(some);
                    true
                })
            });
            crate::testwait::until("chunk 1 read and ok streamed", || !lock(&streamed).is_empty());
            std::fs::write(home.join("fail-get-once"), "").unwrap();
            let mut body = std::fs::read_to_string(&log_path).unwrap();
            body.push_str("{\"test\":[\"c0\",\"s\",\"red\"],\"reads\":\"d0\"}\n{\"test\":[\"c0\",\"s\",\"tail\"],\"reads\":\"d0\"}\n{\"listed\":3}\n");
            std::fs::write(&log_path, &body).unwrap();
            crate::testwait::until("transient job get failure fired", || !home.join("fail-get-once").exists());
            body.push_str("{\"test\":[\"c0\",\"s\",\"tail\"],\"passed\":true,\"reads\":\"d0\"}\n");
            std::fs::write(&log_path, &body).unwrap();
            crate::testwait::until("post-retry tail streamed", || {
                lock(&streamed).iter().filter(|p| p.answer == Answer::Passed).count() >= 2
            });
            std::fs::write(home.join("fail-p0"), "").unwrap();
            std::fs::remove_file(home.join("held")).unwrap();
            run.join().unwrap()
        });
        let streamed = streamed.into_inner().unwrap();
        assert!(
            streamed.iter().any(|p| p.answer == Answer::Failed),
            "buffered red must survive transient job get failure: {streamed:#?}"
        );
        std::fs::remove_dir_all(&home).unwrap();
    }

    /// danger: false-green: Boxes::round_parts must reject a part dying before its whole-line, deduplicate cross-part tests, and preserve whole listing on post-list cut
    #[test]
    fn boxes_round_parts_guards_whole_line_dedups_and_streams_answers() {
        let (home, mut boxes) = parts_shop("guards", &["p0", "p1"], Arc::default());

        // 1. Part p1 dies before printing {"listed": N} -> round_parts returns Some(Err), no listing stands.
        std::fs::write(
            home.join("log-job_p0"),
            "{\"test\":[\"c0\",\"s\",\"t0\"],\"reads\":\"d0\"}\n{\"listed\":1}\n{\"test\":[\"c0\",\"s\",\"t0\"],\"passed\":true,\"reads\":\"d0\"}\n",
        )
        .unwrap();
        std::fs::write(home.join("log-job_p1"), "{\"test\":[\"go\",\"./pkg\",\"TestHalf\"],\"reads\":\"d1\"}\n").unwrap();
        std::fs::write(home.join("fail-p1"), "").unwrap();
        let res = boxes.round_parts(&there(), 60_000, 60_000, &Carried::default(), &|_| true);
        assert!(matches!(res, Some(Err(_))), "part dying before whole-line must fail round_parts: {res:?}");

        // 2. Both parts print whole-line; duplicate test in both parts is listed once and answered once; cut after whole-line keeps listing.
        std::fs::remove_file(home.join("fail-p1")).unwrap();
        std::fs::write(
            home.join("log-job_p0"),
            "{\"test\":[\"shared\",\"s\",\"dup\"],\"reads\":\"d0\"}\n{\"test\":[\"c0\",\"s\",\"t0\"],\"reads\":\"d0\"}\n{\"listed\":2}\n{\"test\":[\"shared\",\"s\",\"dup\"],\"passed\":true,\"reads\":\"d0\"}\n{\"test\":[\"c0\",\"s\",\"t0\"],\"passed\":true,\"reads\":\"d0\"}\n",
        )
        .unwrap();
        std::fs::write(
            home.join("log-job_p1"),
            "{\"test\":[\"shared\",\"s\",\"dup\"],\"reads\":\"d0\"}\n{\"test\":[\"go\",\"./pkg\",\"TestMiss\"],\"reads\":\"d1\"}\n{\"listed\":2}\n{\"test\":[\"shared\",\"s\",\"dup\"],\"passed\":true,\"reads\":\"d0\"}\n",
        )
        .unwrap();
        let streamed = Mutex::new(Vec::new());
        let listed = boxes
            .round_parts(&there(), 60_000, 60_000, &Carried::default(), &|some| {
                lock(&streamed).extend(some);
                true
            })
            .expect("tests_parts configured")
            .expect("both parts reached whole-line");
        assert_eq!(listed.len(), 3, "duplicate test across parts must be listed once: {listed:#?}");
        let streamed = streamed.into_inner().unwrap();
        assert_eq!(streamed.len(), 2, "dup answered once + t0 answered once (TestMiss left unanswered): {streamed:#?}");

        // 3. A red test's own output holds rows of tests that no part lists: they are nobody's answer, read at the end or while it runs.
        std::fs::write(
            home.join("log-job_p1"),
            "{\"test\":[\"go\",\"./pkg\",\"TestRed\"],\"reads\":\"d1\"}\n{\"listed\":1}\n| left: {\"test\":[\"toy\",\"s\",\"a\"],\"passed\":false}\n{\"test\":[\"toy\",\"s\",\"b\"]} {\"test\":[\"toy\",\"s\",\"b\"],\"passed\":true}\n{\"test\":[\"go\",\"./pkg\",\"TestRed\"],\"passed\":false,\"reads\":\"d1\"}\n",
        )
        .unwrap();
        for live in [false, true] {
            if live {
                boxes.read_ms = 20;
                std::fs::write(home.join("held"), "").unwrap();
            }
            let (streamed, boxes) = (Mutex::new(Vec::new()), &boxes);
            let listed = std::thread::scope(|s| {
                let run = s.spawn(|| {
                    boxes.round_parts(&there(), 60_000, 60_000, &Carried::default(), &|some| {
                        lock(&streamed).extend(some);
                        true
                    })
                });
                if live {
                    crate::testwait::until("the answers of both parts are heard while they run", || lock(&streamed).len() >= 3);
                    std::fs::remove_file(home.join("held")).unwrap();
                }
                run.join().unwrap().unwrap().unwrap()
            });
            assert_eq!(listed.len(), 3, "{listed:#?}");
            let streamed = streamed.into_inner().unwrap();
            assert_eq!(streamed.len(), 3, "live {live}: dup, t0 and TestRed, and no test out of another's words: {streamed:#?}");
        }

        // 4. Answers emitted before {"listed": N} (overlap of compile and run) are counted once, and one whose own listing
        //    row never came does not count from a part that dies before {"listed": N}.
        std::fs::write(
            home.join("log-job_p0"),
            "{\"test\":[\"c0\",\"s\",\"early\"],\"reads\":\"d0\"}\n{\"test\":[\"c0\",\"s\",\"early\"],\"passed\":true,\"reads\":\"d0\"}\n{\"test\":[\"unlisted\",\"s\",\"bogus\"],\"passed\":true}\n{\"test\":[\"c0\",\"s\",\"late\"],\"reads\":\"d0\"}\n{\"listed\":2}\n{\"test\":[\"c0\",\"s\",\"late\"],\"passed\":true,\"reads\":\"d0\"}\n",
        )
        .unwrap();
        std::fs::write(
            home.join("log-job_p1"),
            "{\"test\":[\"go\",\"./pkg\",\"TestOk\"],\"reads\":\"d1\"}\n{\"listed\":1}\n{\"test\":[\"go\",\"./pkg\",\"TestOk\"],\"passed\":true,\"reads\":\"d1\"}\n",
        )
        .unwrap();
        let streamed = Mutex::new(Vec::new());
        let listed = boxes
            .round_parts(&there(), 60_000, 60_000, &Carried::default(), &|some| {
                lock(&streamed).extend(some);
                true
            })
            .unwrap()
            .unwrap();
        assert_eq!(listed.len(), 3, "{listed:#?}");
        assert_eq!(streamed.into_inner().unwrap().len(), 3, "early + late + TestOk counted once, bogus dropped");

        // An answer with no listing row before it, from a p0 that dies before {"listed": N}: it never counts.
        std::fs::write(
            home.join("log-job_p0"),
            "{\"test\":[\"c0\",\"s\",\"early\"],\"passed\":true,\"reads\":\"d0\"}\n",
        )
        .unwrap();
        std::fs::write(home.join("fail-p0"), "").unwrap();
        let streamed = Mutex::new(Vec::new());
        let res = boxes.round_parts(&there(), 60_000, 60_000, &Carried::default(), &|some| {
            lock(&streamed).extend(some);
            true
        });
        assert!(matches!(res, Some(Err(_))), "part dying before whole-line must fail even after early answers");
        assert!(
            !streamed.into_inner().unwrap().iter().any(|p| matches!(&p.check, Check::Test(t) if t.name() == "early")),
            "an answer without its listing row, from a part that never printed whole-line, must never count"
        );
        std::fs::remove_file(home.join("fail-p0")).unwrap();

        // 5. Incomplete land-tests --all tests_parts (omitting release) is refused without sending any job.
        let _ = std::fs::remove_file(home.join("sent"));
        let incomplete: Project = serde_json::from_value(serde_json::json!({
            "name": "toy", "url": "/x", "trunk": "main",
            "secrets": ["x"], "types": ["x"], "test": ["x"], "tests": ["list"],
            "tests_parts": [
                ["python3", "scripts/land-tests", "python3", "scripts/land-tests-cargo", "rust", "--all", "cargo"],
                ["python3", "scripts/land-tests", "python3", "scripts/land-tests-cargo", "rust", "--all", "go"]
            ],
            "parts": [], "dangers": {}, "job": ["--small"],
            "door_core_ms": 1, "chosen_core_ms": 1
        }))
        .unwrap();
        let bad_boxes = Boxes::new(
            ByFab { fab: home.join("client"), repo: home.clone(), project: project::fixed(incomplete), over: Arc::default(), lost: Arc::default(), fleet_home: PathBuf::new(), fab_home: PathBuf::new(), places: Arc::default() },
            Box::new(Vec::new),
            9000,
            9,
            None,
        );
        let res = bad_boxes.round_parts(&there(), 60_000, 60_000, &Carried::default(), &|_| true);
        let Err(Fault(why)) = res.expect("tests_parts is non-empty") else { panic!("incomplete tests_parts must be refused") };
        assert!(why.contains("release"), "refusal must name missing release part: {why}");
        assert!(!home.join("sent").exists(), "refused tests_parts must send no job");

        std::fs::remove_dir_all(&home).unwrap();
    }

    /// danger: stuck: launching all parts concurrently on a new commit raced uploads into empty-bundle failures; siblings must wait until part 0's upload is taken, then run in parallel.
    #[test]
    fn boxes_round_parts_starts_siblings_only_after_first_part_upload_is_taken() {
        let (home, boxes) = parts_shop("staged-upload", &["p0", "p1", "p2"], Arc::default());
        for (p, log) in [
            ("p0", "{\"test\":[\"p0\",\"s\",\"t\"],\"reads\":\"d\"}\n{\"listed\":1}\n{\"test\":[\"p0\",\"s\",\"t\"],\"passed\":true,\"reads\":\"d\"}\n"),
            ("p1", "{\"test\":[\"p1\",\"s\",\"t\"],\"reads\":\"d\"}\n{\"listed\":1}\n{\"test\":[\"p1\",\"s\",\"t\"],\"passed\":true,\"reads\":\"d\"}\n"),
            ("p2", "{\"test\":[\"p2\",\"s\",\"t\"],\"reads\":\"d\"}\n{\"listed\":1}\n{\"test\":[\"p2\",\"s\",\"t\"],\"passed\":true,\"reads\":\"d\"}\n"),
        ] {
            std::fs::write(home.join(format!("log-job_{p}")), log).unwrap();
        }
        std::fs::write(home.join("uploading"), "").unwrap();
        std::fs::write(home.join("held"), "").unwrap();
        let sent = || std::fs::read_to_string(home.join("sent")).unwrap_or_default();
        let ticks = || std::fs::read_to_string(home.join("p0_ticks")).unwrap_or_default().lines().count();

        let listed = std::thread::scope(|s| {
            let run = s.spawn(|| boxes.round_parts(&there(), 10_000, 10_000, &Carried::default(), &|_| true));
            crate::testwait::until("part 0 polls while uploading", || ticks() >= 5);
            let during_upload = sent();
            assert_eq!(during_upload.lines().count(), 1, "siblings must wait for part 0's upload:\n{during_upload}");
            std::fs::remove_file(home.join("uploading")).unwrap();
            crate::testwait::until("parts 1 and 2 launch while p0 is still held", || sent().lines().count() == 3);
            std::fs::remove_file(home.join("held")).unwrap();
            run.join().unwrap().expect("parts configured").expect("all 3 parts listed")
        });
        assert_eq!(listed.len(), 3, "all three parts combined: {listed:#?}");

        let _ = std::fs::remove_file(home.join("sent"));
        std::fs::write(home.join("fail-before-job-p0"), "").unwrap();
        let failed = boxes.round_parts(&there(), 10_000, 10_000, &Carried::default(), &|_| true);
        assert!(matches!(failed, Some(Err(_))), "part 0 failing pre-upload must fail round_parts: {failed:?}");
        assert_eq!(sent().lines().count(), 1, "siblings must not launch after part 0 fails pre-upload");
        std::fs::remove_dir_all(&home).unwrap();
    }

    /// danger: stuck: part "source" must stream its Class A red immediately while slower parts still run, and deduplicate against Cargo's later answer
    #[test]
    fn source_part_streams_early_red_before_slow_parts_and_dedups_against_cargo() {
        const PER_PART_HOLD: &str = r#"#!/bin/sh
at=$(dirname "$0")
if [ "$1 $2" = "job log" ]; then
  if [ "$4" = "--offset" ]; then
    tail -c +$(($5 + 1)) "$at/log-$3" 2>/dev/null
  else
    cat "$at/log-$3" 2>/dev/null
  fi
  exit 0
fi
if [ "$1 $2" = "job get" ]; then
  key=$(cat "$at/key-$3" 2>/dev/null)
  tree=$(cat "$at/tree-$3" 2>/dev/null)
  printf '{"job_id":"%s","idempotency_key":"%s","tree":"%s","node":"box-%s","allocated_cores":4,"attempts":[{"started_ms":1}]}\n' "$3" "$key" "$tree" "${3#job_}"
  exit 0
fi
while [ "$1" != -- ]; do
  case $1 in --key) key=$2; shift ;; --tree) tree=$2; shift ;; esac
  shift
done
shift
part="$1"
job="job_${part}"
echo "$key" >"$at/key-$job"
echo "$tree" >"$at/tree-$job"
echo "fab: job $job ACCEPTED" >&2
while [ -e "$at/hold-$part" ]; do sleep 0.02; done
printf '{"job_id":"%s","idempotency_key":"%s","terminal":true,"tree":"%s","exit_code":0,"node":"box-%s"}\n' "$job" "$key" "$tree" "$part"
"#;
        let home = std::env::temp_dir().join(format!("land-parts-source-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&home);
        std::fs::create_dir_all(home.join(".git")).unwrap();
        program(&home.join("client"), PER_PART_HOLD);
        let project: Project = serde_json::from_value(serde_json::json!({
            "name": "toy", "url": "/x", "trunk": "main",
            "secrets": ["x"], "types": ["x"], "test": ["x"], "tests": ["list"],
            "tests_parts": [["cargo"], ["source"]],
            "parts": [], "dangers": {}, "job": ["--small"],
            "door_core_ms": 1, "chosen_core_ms": 1
        }))
        .unwrap();
        let mut boxes = Boxes::new(
            ByFab { fab: home.join("client"), repo: home.clone(), project: project::fixed(project), over: Arc::default(), lost: Arc::default(), fleet_home: PathBuf::new(), fab_home: PathBuf::new(), places: Arc::default() },
            Box::new(|| vec![vec!["--cores".into(), "8:24".into()], vec!["--cores".into(), "4:8".into()]]),
            9000,
            9,
            None,
        );
        boxes.read_ms = 20;
        std::fs::write(home.join("hold-cargo"), "").unwrap();
        std::fs::write(
            home.join("log-job_source"),
            "{\"test\":[\"fleetd-source-checks\",\"suite\",\"one_copy::x\"],\"reads\":\"ds\"}\n{\"listed\":1}\n{\"test\":[\"fleetd-source-checks\",\"suite\",\"one_copy::x\"],\"passed\":false,\"reads\":\"ds\",\"core_ms\":12}\n",
        )
        .unwrap();

        let streamed = Mutex::new(Vec::new());
        let listed = std::thread::scope(|s| {
            let run = s.spawn(|| {
                boxes.round_parts(&there(), 60_000, 60_000, &Carried::default(), &|some| {
                    lock(&streamed).extend(some);
                    true
                })
            });
            crate::testwait::until("source part red streams before cargo finishes", || {
                lock(&streamed).iter().any(|p| matches!(&p.check, Check::Test(t) if t.name() == "one_copy::x" && p.answer == Answer::Failed))
            });
            // Part 0 starts before its siblings: it says nothing until the source part was heard.
            std::fs::write(
                home.join("log-job_cargo"),
                "{\"test\":[\"fleetd-source-checks\",\"suite\",\"one_copy::x\"],\"reads\":\"ds\"}\n{\"test\":[\"fleetd-console\",\"suite\",\"c\"],\"reads\":\"dc\"}\n{\"listed\":2}\n{\"test\":[\"fleetd-source-checks\",\"suite\",\"one_copy::x\"],\"passed\":false,\"reads\":\"ds\",\"core_ms\":15}\n{\"test\":[\"fleetd-console\",\"suite\",\"c\"],\"passed\":true,\"reads\":\"dc\",\"core_ms\":20}\n",
            )
            .unwrap();
            std::fs::remove_file(home.join("hold-cargo")).unwrap();
            run.join().unwrap().unwrap().unwrap()
        });
        assert_eq!(listed.len(), 2, "overlapping Class A test must be listed once across parts: {listed:#?}");
        let streamed = streamed.into_inner().unwrap();
        let source_reds: Vec<_> = streamed.iter().filter(|p| matches!(&p.check, Check::Test(t) if t.name() == "one_copy::x")).collect();
        assert_eq!(source_reds.len(), 1, "Class A red from source must not be double-delivered by cargo: {streamed:#?}");
        assert_eq!(source_reds[0].runner, "box-source", "fast source part delivers first");
        assert_eq!(streamed.len(), 2, "source red + cargo-only pass delivered once each: {streamed:#?}");
        std::fs::remove_dir_all(&home).unwrap();
    }

    /// danger: lost-data: claiming duplicate leftover part folders for the same commit+part_cmd into `taken` while only
    /// consuming one hides the extra folder from `left()` and leaves it orphaned on disk forever.
    #[test]
    fn round_parts_takeover_does_not_orphan_duplicate_leftover_dirs() {
        let (home, mut boxes) = parts_shop("dup-left", &["p0"], Arc::default());
        boxes.round_wait_ms = 0;
        std::fs::write(
            home.join("log-job_p0"),
            "{\"test\":[\"c0\",\"s\",\"t0\"],\"reads\":\"d0\"}\n{\"listed\":1}\n{\"test\":[\"c0\",\"s\",\"t0\"],\"passed\":true,\"reads\":\"d0\"}\n",
        )
        .unwrap();
        let sent = Sent {
            place: there(),
            rounds: 1,
            names: Vec::new(),
            not_on: BTreeSet::new(),
            avoid: BTreeSet::new(),
            wall_ms: 60_000,
            words: vec!["--serves".into(), "pass=land".into()],
            blame: false,
            part_cmd: vec!["p0".into()],
            tell_box: false,
        };
        let d1 = sent.write(&boxes.rounds()).unwrap();
        let d2 = sent.write(&boxes.rounds()).unwrap();
        assert_ne!(d1, d2);

        let listed = boxes.round_parts(&there(), 60_000, 60_000, &Carried::default(), &|_| true).unwrap().unwrap();
        assert_eq!(listed.len(), 1);

        let left_heard = Mutex::new(Vec::new());
        boxes.left(&|some| lock(&left_heard).extend(some));
        let remaining: Vec<_> = std::fs::read_dir(boxes.rounds()).into_iter().flatten().flatten().collect();
        assert!(remaining.is_empty(), "duplicate leftover part folder must not be orphaned in rounds/: {remaining:?}");
        assert_eq!(left_heard.into_inner().unwrap().len(), 1, "unclaimed duplicate leftover part folder must still be heard by left()");
        std::fs::remove_dir_all(&home).unwrap();
    }

    /// danger: lost-data: a kept sibling part folder from before a restart must not be skipped and left orphaned on disk
    /// when part 0 fails before its upload is taken.
    #[test]
    fn round_parts_takeover_does_not_orphan_kept_sibling_when_first_part_fails_pre_upload() {
        let (home, mut boxes) = parts_shop("kept-p1-fail-p0", &["p0", "p1"], Arc::default());
        boxes.round_wait_ms = 0;
        std::fs::write(home.join("fail-before-job-p0"), "").unwrap();
        std::fs::write(
            home.join("log-job_p1"),
            "{\"test\":[\"go\",\"./pkg\",\"TestKept\"],\"reads\":\"d1\"}\n{\"listed\":1}\n{\"test\":[\"go\",\"./pkg\",\"TestKept\"],\"passed\":true,\"reads\":\"d1\"}\n",
        )
        .unwrap();
        let sent_p1 = Sent {
            place: there(),
            rounds: 1,
            names: Vec::new(),
            not_on: BTreeSet::new(),
            avoid: BTreeSet::new(),
            wall_ms: 60_000,
            words: vec!["--serves".into(), "pass=land".into()],
            blame: false,
            part_cmd: vec!["p1".into()],
            tell_box: false,
        };
        let dir_p1 = sent_p1.write(&boxes.rounds()).unwrap();
        assert!(dir_p1.exists());

        let res = boxes.round_parts(&there(), 60_000, 60_000, &Carried::default(), &|_| true);
        assert!(matches!(res, Some(Err(_))), "pre-upload failure of p0 must fail round_parts: {res:?}");
        boxes.left(&|_| {});
        let remaining: Vec<_> = std::fs::read_dir(boxes.rounds()).into_iter().flatten().flatten().collect();
        assert!(remaining.is_empty(), "kept sibling folder must not stay orphaned in rounds/: {remaining:?}");
        std::fs::remove_dir_all(&home).unwrap();
    }

    /// danger: false-green: after a job switch or `Goes::Anew`, `heard()` must strip already-heard rows so no test is counted twice
    #[test]
    fn heard_does_not_double_deliver_after_job_switch_or_anew() {
        const SWITCH_CLIENT: &str = r#"#!/bin/sh
at=$(dirname "$0")
case "$1 $2" in
"job list") printf '{"jobs":[%s]}\n' "$(cat "$at/old")"; exit 0 ;;
"job wait") while [ -e "$at/hold-old" ]; do sleep 0.02; done
  sed 's/"terminal":false/"terminal":true,"exit_code":137,"failure_class":"killed"/' "$at/old" >"$at/o" && mv "$at/o" "$at/old"; exit 0 ;;
"job get") [ "$3" = job_old ] && { cat "$at/old"; exit 0; }
  printf '{"job_id":"%s","idempotency_key":"%s","tree":"%s","node":"box-n","allocated_cores":4,"attempts":[{"started_ms":1}]}\n' "$3" "$(cat "$at/k-$3")" "$(cat "$at/t-$3")"; exit 0 ;;
"job log") if [ "$6" = "--follow" ]; then
    if [ -e "$at/anew" ] && [ ! -e "$at/anew2" ]; then
      cat "$at/s-old"; while [ ! -e "$at/go-anew" ]; do sleep 0.02; done; : >"$at/anew2"
      echo "fab: job $3 began again as attempt 2" >&2; exec sleep 30
    fi
    [ -e "$at/s-$3" ] && cat "$at/s-$3"; exec sleep 30
  fi
  tail -c +$(($5 + 1)) "$at/log-$3" 2>/dev/null; exit 0 ;;
esac
while [ "$1" != -- ]; do case $1 in --key) key=$2; shift ;; --tree) tree=$2; shift ;; esac; shift; done
if [ ! -e "$at/anew" ] && [ "${key##*-}" = 0 ]; then
  printf '{"job_id":"job_old","idempotency_key":"%s","terminal":false,"tree":"%s","node":"box-o","allocated_cores":4}\n' "$key" "$tree" >"$at/old"
  echo "fab: REFUSED PAYLOAD_CONFLICT: idempotency_key '$key' reused with different canonical payload (key $key)" >&2; exit 2
fi
echo "$key" >"$at/k-job_new"; echo "$tree" >"$at/t-job_new"; echo "fab: job job_new ACCEPTED" >&2
while [ -e "$at/hold-new" ]; do sleep 0.02; done
printf '{"job_id":"job_new","idempotency_key":"%s","terminal":true,"tree":"%s","exit_code":0,"node":"box-n"}\n' "$key" "$tree"
"#;
        let t0: TestId = serde_json::from_value(serde_json::json!(["p", "s", "t0"])).unwrap();
        let t1: TestId = serde_json::from_value(serde_json::json!(["p", "s", "t1"])).unwrap();
        let (l0, l1) = ("{\"test\":[\"p\",\"s\",\"t0\"],\"passed\":true}\n", "{\"test\":[\"p\",\"s\",\"t1\"],\"passed\":true}\n");
        let sent = Sent {
            place: there(), rounds: 1, names: vec![t0.clone(), t1.clone()], not_on: BTreeSet::new(), avoid: BTreeSet::new(),
            wall_ms: 20_000, words: vec!["--serves".into(), "pass=land".into()], blame: false, part_cmd: Vec::new(), tell_box: false,
        };
        // (tag, read_ms, anew, hold_new, log_new): Case A (of != said.job), Case B1 (switch + tail), Case B2 (Goes::Anew + tail)
        for (tag, read_ms, anew, hold_new, log_new) in [
            ("sw-fast", 150, false, false, format!("{l0}{l1}")),
            ("sw-tail", 20, false, true, format!("{l1}{l0}")),
            ("anew-tail", 20, true, true, format!("{l1}{l0}")),
        ] {
            let (home, mut boxes) = by(tag, SWITCH_CLIENT);
            boxes.read_ms = read_ms;
            std::fs::write(home.join("s-old"), l0).unwrap();
            std::fs::write(home.join("s-job_old"), l0).unwrap();
            std::fs::write(home.join("log-job_new"), log_new).unwrap();
            if anew {
                std::fs::write(home.join("anew"), "").unwrap();
            } else {
                std::fs::write(home.join("hold-old"), "").unwrap();
            }
            if hold_new {
                std::fs::write(home.join("hold-new"), "").unwrap();
                std::fs::write(home.join("s-job_new"), l1).unwrap();
            }
            let dir = sent.write(&boxes.rounds()).unwrap();
            let got = Mutex::new(Vec::<TestId>::new());
            let (_, tail) = boxes.heard(&dir, &sent, &Going::default(), &NEVER, &|_, rows| {
                for r in rows {
                    if r.test == t0 {
                        if anew { std::fs::write(home.join("go-anew"), "").unwrap(); } else { let _ = std::fs::remove_file(home.join("hold-old")); }
                    }
                    if r.test == t1 {
                        let _ = std::fs::remove_file(home.join("hold-new"));
                    }
                    lock(&got).push(r.test);
                }
            }).unwrap();
            let mut all = got.into_inner().unwrap();
            all.extend(tail.into_iter().map(|r| r.test));
            assert_eq!((all.iter().filter(|t| **t == t0).count(), all.iter().filter(|t| **t == t1).count(), all.len()), (1, 1, 2), "{tag}: {all:?}");
            std::fs::remove_dir_all(&home).unwrap();
        }
    }

    #[test]
    fn round_parts_ends_listed_parts_at_until_keeps_late_answers_waits_for_unlisted_and_stops_on_fault() {
        const UNTIL_CLIENT: &str = r#"#!/bin/sh
at=$(dirname "$0")
case "$1 $2" in
"job log") [ "$4" = "--offset" ] && tail -c +$(($5 + 1)) "$at/log-$3" 2>/dev/null || cat "$at/log-$3" 2>/dev/null; [ "$6" = --follow ] || cat "$at/end-$3" 2>/dev/null; exit 0 ;;
"job cancel")
  job=$3; shift 3; r=""
  while [ $# -gt 0 ]; do [ "$1" = --reason ] && { r=$2; shift; }; shift; done
  printf '%s|%s\n' "$job" "$r" >>"$at/cancelled"
  [ -e "$at/late-$job" ] && { cat "$at/late-$job" >>"$at/log-$job"; rm -f "$at/late-$job"; }
  rm -f "$at/hold-${job#job_}"; exit 0 ;;
"job get")
  printf '{"job_id":"%s","idempotency_key":"%s","tree":"%s","node":"box-%s","allocated_cores":4,"attempts":[{"started_ms":1}]}\n' "$3" "$(cat "$at/k-$3")" "$(cat "$at/t-$3")" "${3#job_}"; exit 0 ;;
esac
trap 'exit 143' TERM
while [ "$1" != -- ]; do case $1 in --key) k=$2; shift ;; --tree) t=$2; shift ;; esac; shift; done
shift; p=$1; j="job_$p"
echo "$k" >"$at/k-$j"; echo "$t" >"$at/t-$j"; echo "$p" >>"$at/sent"; echo "fab: job $j ACCEPTED" >&2
while [ -e "$at/hold-$p" ]; do echo x >>"$at/ticks-$p"; sleep 0.02; done
# A part that goes on after its listing: `gap` seconds of running, then its answer row joins the log.
if [ -e "$at/gap-$j" ]; then sleep "$(cat "$at/gap-$j")"; [ -e "$at/ans-$j" ] && cat "$at/ans-$j" >>"$at/log-$j"; fi
printf '{"job_id":"%s","idempotency_key":"%s","terminal":true,"tree":"%s","exit_code":0,"node":"box-%s"}\n' "$j" "$k" "$t" "$p"
"#;
        let mk = |tag: &str| {
            let h = std::env::temp_dir().join(format!("land-parts-until-{tag}-{}", std::process::id()));
            let _ = std::fs::remove_dir_all(&h);
            std::fs::create_dir_all(h.join(".git")).unwrap();
            program(&h.join("client"), UNTIL_CLIENT);
            let p: Project = serde_json::from_value(serde_json::json!({"name":"toy","url":"/x","trunk":"main","secrets":["x"],"types":["x"],"test":["x"],"tests":["list"],"tests_parts":[["p0"],["p1"]],"parts":[],"dangers":{},"job":["--small"],"door_core_ms":1,"chosen_core_ms":1})).unwrap();
            let mut b = Boxes::new(ByFab { fab: h.join("client"), repo: h.clone(), project: project::fixed(p), over: Arc::default(), lost: Arc::default(), fleet_home: PathBuf::new(), fab_home: PathBuf::new(), places: Arc::default() }, Box::new(Vec::new), 9000, 9, None);
            b.read_ms = 20;
            (h, b)
        };
        #[derive(Serialize)]
        struct TestRow<'a> {
            test: [&'a str; 3],
            reads: &'a str,
            #[serde(skip_serializing_if = "Option::is_none")]
            passed: Option<bool>,
            #[serde(skip_serializing_if = "Option::is_none")]
            core_ms: Option<u64>,
        }
        let row = |c: &str, t: &str| format!("{}\n", serde_json::to_string(&TestRow { test: [c, "s", t], reads: "d", passed: None, core_ms: None }).unwrap());
        let pass = |c: &str, t: &str| format!("{}\n", serde_json::to_string(&TestRow { test: [c, "s", t], reads: "d", passed: Some(true), core_ms: Some(5) }).unwrap());
        let whole = |n: usize| format!("{}\n", serde_json::json!({"listed": n}));
        let names = |v: Vec<Proof>| -> BTreeSet<String> { v.into_iter().filter_map(|p| match p.check { Check::Test(t) if p.answer == Answer::Passed => Some(t.name().to_owned()), _ => None }).collect() };

        // 1. Two parts: p0 finishes; p1 lists 4 tests, answers half (t2, t3), runs past `until` (200ms vs 60s wall_ms), and flushes late t4 as cancel arrives.
        let (h, b) = mk("until");
        std::fs::write(h.join("log-job_p0"), format!("{}{}{}{}{}", row("c0", "t0"), row("c0", "t1"), whole(2), pass("c0", "t0"), pass("c0", "t1"))).unwrap();
        std::fs::write(h.join("log-job_p1"), format!("{}{}{}{}{}{}{}", row("c1", "t2"), row("c1", "t3"), row("c1", "t4"), row("c1", "t5"), whole(4), pass("c1", "t2"), pass("c1", "t3"))).unwrap();
        std::fs::write(h.join("late-job_p1"), pass("c1", "t4")).unwrap();
        // A red that only the read at the end sees: printed between the last look and the job's end.
        std::fs::write(h.join("end-job_p1"), pass("c1", "t5").replace("true", "false")).unwrap();
        std::fs::write(h.join("hold-p1"), "").unwrap();
        let heard = Mutex::new(Vec::new());
        let listed = b.round_parts(&there(), 60_000, 200, &Carried::default(), &|s| { lock(&heard).extend(s); true }).unwrap().unwrap();
        assert_eq!(listed.len(), 6);
        let heard = heard.into_inner().unwrap();
        assert_eq!(heard.iter().filter(|p| p.answer == Answer::Failed).count(), 1, "the red printed before the round's end is heard: {heard:#?}");
        assert_eq!(names(heard), ["t0", "t1", "t2", "t3", "t4"].map(String::from).into());
        let cancelled = std::fs::read_to_string(h.join("cancelled")).unwrap_or_default();
        let lines: Vec<&str> = cancelled.lines().collect();
        assert_eq!(lines.len(), 1, "only running p1 cancelled: {cancelled:?}");
        let (job, reason) = lines[0].split_once('|').unwrap();
        assert!((job == "job_p1") && !reason.trim().is_empty(), "{cancelled:?}");
        assert!(std::fs::read_dir(b.rounds()).into_iter().flatten().flatten().next().is_none());
        std::fs::remove_dir_all(&h).unwrap();

        // 2. Unlisted p1 goes on past `until` (50ms) until it prints {"listed": 2}, then stops cleanly with a reason.
        let (h, b) = mk("unlisted");
        std::fs::write(h.join("log-job_p0"), format!("{}{}{}", row("c0", "t0"), whole(1), pass("c0", "t0"))).unwrap();
        std::fs::write(h.join("log-job_p1"), row("c1", "t1")).unwrap();
        std::fs::write(h.join("hold-p1"), "").unwrap();
        let heard = Mutex::new(Vec::new());
        let listed = std::thread::scope(|s| {
            let (br, hr) = (&b, &heard);
            let run = s.spawn(move || br.round_parts(&there(), 60_000, 50, &Carried::default(), &|v| { lock(hr).extend(v); true }));
            crate::testwait::until("p1 runs past until without listing", || std::fs::read_to_string(h.join("ticks-p1")).unwrap_or_default().lines().count() >= 10);
            assert!(!h.join("cancelled").exists(), "unlisted p1 must not be cancelled before whole-line");
            std::fs::write(h.join("log-job_p1"), format!("{}{}{}{}", row("c1", "t1"), row("c1", "t2"), whole(2), pass("c1", "t1"))).unwrap();
            run.join().unwrap().unwrap().unwrap()
        });
        assert_eq!(listed.len(), 3);
        assert_eq!(names(heard.into_inner().unwrap()), ["t0", "t1"].map(String::from).into());
        assert!(std::fs::read_to_string(h.join("cancelled")).unwrap_or_default().contains("job_p1|"));
        std::fs::remove_dir_all(&h).unwrap();

        // 3. Log fault (said returns false) stops delivery cleanly and cancels running parts without waiting for wall_ms.
        // Hold p0 and withhold answer rows until p1 is running (ticks-p1 exists, written after ACCEPTED) so a slow-fsync
        // host (disk TMPDIR) cannot let p0 finish and set abort before p1 finishes writing its folder and starts.
        let (h, b) = mk("fault");
        std::fs::write(h.join("hold-p0"), "").unwrap();
        std::fs::write(h.join("hold-p1"), "").unwrap();
        let calls = AtomicUsize::new(0);
        std::thread::scope(|s| {
            let (br, cr) = (&b, &calls);
            let run = s.spawn(move || br.round_parts(&there(), 60_000, 60_000, &Carried::default(), &|_| { cr.fetch_add(1, Ordering::SeqCst); false }));
            crate::testwait::until("p1 is running before log fault triggers", || h.join("ticks-p1").exists());
            for (job, crate_name, test_name) in [("log-job_p0", "c0", "t0"), ("log-job_p1", "c1", "t1")] {
                let tmp = h.join(format!("{job}.tmp"));
                std::fs::write(&tmp, format!("{}{}{}", row(crate_name, test_name), whole(1), pass(crate_name, test_name))).unwrap();
                std::fs::rename(&tmp, h.join(job)).unwrap();
            }
            let _ = run.join().unwrap();
        });
        assert_eq!(calls.load(Ordering::SeqCst), 1, "no further batches after said returns false");
        let cancelled = std::fs::read_to_string(h.join("cancelled")).unwrap_or_default();
        assert!(cancelled.contains("job_p0|") && cancelled.contains("job_p1|"), "both running parts cancelled: {cancelled:?}");
        std::fs::remove_dir_all(&h).unwrap();

        let (h, b) = mk("late-list");
        std::fs::write(h.join("log-job_p0"), format!("{}{}{}", row("c0", "t0"), whole(1), pass("c0", "t0"))).unwrap();
        std::fs::write(h.join("log-job_p1"), row("c1", "t1")).unwrap();
        std::fs::write(h.join("hold-p1"), "").unwrap();
        std::fs::write(h.join("gap-job_p1"), "0.3").unwrap();
        std::fs::write(h.join("ans-job_p1"), pass("c1", "t1")).unwrap();
        let heard = Mutex::new(Vec::new());
        let listed = std::thread::scope(|s| {
            let (br, hr) = (&b, &heard);
            let run = s.spawn(move || br.round_parts(&there(), 60_000, 1000, &Carried::default(), &|v| { lock(hr).extend(v); true }));
            crate::testwait::until("p1 stands ACCEPTED past until without listing", || std::fs::read_to_string(h.join("ticks-p1")).unwrap_or_default().lines().count() >= 60);
            // p1 says its listing only now, past `until` from the first job's sending; its answer joins the log
            // 300ms later, from the client itself.
            std::fs::write(h.join("log-job_p1"), format!("{}{}", row("c1", "t1"), whole(1))).unwrap();
            std::fs::remove_file(h.join("hold-p1")).unwrap();
            run.join().unwrap().unwrap().unwrap()
        });
        assert_eq!(listed.len(), 2);
        assert!(!h.join("cancelled").exists(), "a round whose last part listed past the first job's sending must not be cut: {}", std::fs::read_to_string(h.join("cancelled")).unwrap_or_default());
        assert_eq!(names(heard.into_inner().unwrap()), ["t0", "t1"].map(String::from).into());
        std::fs::remove_dir_all(&h).unwrap();
    }

    /// danger: false-green: Boxes::round_parts writes compact land-carried-v1 input ONLY for land-tests/land-tests-cargo parts,
    /// leaving foreign runners completely untouched (names.json input, unchanged argv).
    #[test]
    fn round_parts_passes_carried_file_only_to_land_tests_runners_and_leaves_foreign_runners_unchanged() {
        const INPUT_SPY: &str = r#"#!/bin/sh
at=$(dirname "$0")
case "$1 $2" in
"job log") cat "$at/log-$3" 2>/dev/null; exit 0 ;;
"job get")
  printf '{"job_id":"%s","idempotency_key":"%s","tree":"%s","node":"box-a","allocated_cores":4,"attempts":[{"started_ms":1}]}\n' "$3" "$(cat "$at/k-$3")" "$(cat "$at/t-$3")"
  exit 0 ;;
esac
input=""
while [ "$1" != -- ]; do
  case $1 in --key) k=$2; shift ;; --tree) t=$2; shift ;; --input) input=$2; shift ;; esac
  shift
done
shift
tag="part"
case " $* " in
  *"scripts/land-tests"*) tag="land" ;;
  *) tag="foreign" ;;
esac
job="job_${tag}"
echo "$k" >"$at/k-$job"
echo "$t" >"$at/t-$job"
basename "$input" >"$at/input-name-$tag"
cp "$input" "$at/input-copy-$tag"
printf '%s\n' "$*" >"$at/argv-$tag"
echo "fab: job $job ACCEPTED" >&2
printf '{"job_id":"%s","idempotency_key":"%s","terminal":true,"tree":"%s","exit_code":0,"node":"box-a"}\n' "$job" "$k" "$t"
"#;
        let home = std::env::temp_dir().join(format!("land-parts-carried-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&home);
        std::fs::create_dir_all(home.join(".git")).unwrap();
        program(&home.join("client"), INPUT_SPY);

        let project: Project = serde_json::from_value(serde_json::json!({
            "name": "toy", "url": "/x", "trunk": "main",
            "secrets": ["x"], "types": ["x"], "test": ["x"], "tests": ["list"],
            "tests_parts": [
                ["python3", "scripts/land-tests", "--all", "go"],
                ["python3", "scripts/land-tests", "--all", "release"],
                ["python3", "scripts/land-tests", "python3", "scripts/land-tests-cargo", "rust", "--all", "cargo"]
            ],
            "parts": [], "dangers": {}, "job": ["--small"],
            "door_core_ms": 1, "chosen_core_ms": 1
        }))
        .unwrap();
        let boxes = Boxes::new(
            ByFab { fab: home.join("client"), repo: home.clone(), project: project::fixed(project), over: Arc::default(), lost: Arc::default(), fleet_home: PathBuf::new(), fab_home: PathBuf::new(), places: Arc::default() },
            Box::new(Vec::new),
            9000,
            9,
            None,
        );
        std::fs::write(
            home.join("log-job_land"),
            "{\"test\":[\"go\",\"./pkg\",\"TestA\"],\"reads\":\"d1\"}\n{\"listed\":1}\n",
        )
        .unwrap();
        let t1 = TestId::try_from(["go".to_owned(), "./pkg".to_owned(), "TestA".to_owned()]).unwrap();
        let mut carried = Carried::default();
        carried.tests.insert(t1, "d1".into());
        carried.complete_programs.insert(("go".into(), "./pkg".into()), 1);
        carried.complete_crates.insert("go".into(), 1);

        let listed = boxes.round_parts(&there(), 60_000, 60_000, &carried, &|_| true).unwrap().unwrap();
        assert_eq!(listed.len(), 1);
        assert_eq!(std::fs::read_to_string(home.join("input-name-land")).unwrap().trim(), "carried.tsv");
        let content = std::fs::read_to_string(home.join("input-copy-land")).unwrap();
        assert_eq!(content, "land-carried-v1\nC\tgo\t1\nP\tgo\t./pkg\t1\nT\tgo\t./pkg\tTestA\td1\n");

        // Foreign runner sees names.json and unchanged argv even when carried is non-empty, unless its words ask for the file.
        for (words, input) in [(vec!["./custom-runner", "--all", "unit"], "names.json"), (vec!["./custom-runner", "--all", "unit", "--carried"], "carried.tsv")] {
            let foreign: Project = serde_json::from_value(serde_json::json!({
                "name": "other", "url": "/x", "trunk": "main",
                "secrets": ["x"], "types": ["x"], "test": ["x"], "tests": ["list"],
                "tests_parts": [words],
                "parts": [], "dangers": {}, "job": ["--small"],
                "door_core_ms": 1, "chosen_core_ms": 1
            }))
            .unwrap();
            let foreign_boxes = Boxes::new(
                ByFab { fab: home.join("client"), repo: home.clone(), project: project::fixed(foreign), over: Arc::default(), lost: Arc::default(), fleet_home: PathBuf::new(), fab_home: PathBuf::new(), places: Arc::default() },
                Box::new(Vec::new),
                9000,
                9,
                None,
            );
            std::fs::write(
                home.join("log-job_foreign"),
                "{\"test\":[\"unit\",\"s\",\"t\"],\"reads\":\"d1\"}\n{\"listed\":1}\n{\"test\":[\"unit\",\"s\",\"t\"],\"passed\":true,\"reads\":\"d1\"}\n",
            )
            .unwrap();
            let listed = foreign_boxes.round_parts(&there(), 60_000, 60_000, &carried, &|_| true).unwrap().unwrap();
            assert_eq!(listed.len(), 1);
            assert_eq!(std::fs::read_to_string(home.join("input-name-foreign")).unwrap().trim(), input);
            assert_eq!(std::fs::read_to_string(home.join("argv-foreign")).unwrap().trim(), words.join(" "));
        }
        std::fs::remove_dir_all(&home).unwrap();
    }
}
