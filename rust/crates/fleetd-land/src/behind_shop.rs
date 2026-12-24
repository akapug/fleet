//! C's place to run tests: one warm checkout of a project on one box, driven by the project's own commands.
//!
//! The project's `tests` command builds what it needs and prints every single test with the command that runs it. A run is
//! watched (`watch`, a system call tracer), so what a test READ is seen, not declared: files, folders, programs it started,
//! and paths it looked for and did not find. The digest of those is the key of its answer. Where one path can not be told,
//! or a test does not bear being watched, the key is the whole tree of the project: any change asks it again.
//!
//! Not seen: time, network, and files of the box itself (`ignore`). That is what the longest keep of a pass is for.

use crate::choose::{reds_of, Before, Chooser, Known, Rules};
use crate::kinds::{Answer, ChangeId, Check, Fault, Landed, Oid, Place, Project, Proof, TestId, Touched};
use crate::log::{Event, Log};
use crate::project;
use crate::seams::{Ask, Choose, Listed, Past, Run, Shop, Time};
use fleetd_infra::{child, crypto, proc};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::fs::{self, File};
use std::io::Write;
use std::os::unix::process::CommandExt;
use std::path::{Component, Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

/// The settings of one shop. There are no defaults here.
#[derive(Debug, Clone, Deserialize)]
pub struct Conf {
    /// The checkout. It is kept, with everything built in it, from head to head.
    pub dir: PathBuf,
    /// What each test read, and the output of tests that failed. Lost: every test is asked once more.
    pub state: PathBuf,
    /// The name this place answers under.
    pub runner: String,
    pub cores: usize,
    /// The tracer put before a test's command, `{out}` for its record, in strace's words with descriptors as paths (`-y`).
    /// The test itself must stay the direct child of this process (`-D`): one that leaves a server behind would otherwise keep
    /// its tracer, and be waited for until its wall. Empty: nothing is watched and every key is the whole tree.
    pub watch: Vec<String>,
    /// Folders outside the checkout that count for no key: the box's own (`/usr`, `/proc`). Any other file a test reads counts,
    /// wherever it is, so a build kept elsewhere or a file in somebody's home is never left out in silence.
    pub ignore: Vec<PathBuf>,
    /// Over this the listing, with its build, is stopped.
    pub list_wall_ms: u64,
}

/// One line of the project's `tests` command.
#[derive(Debug, Clone, Serialize, Deserialize)]
struct Row {
    test: TestId,
    /// The command that runs this one test and nothing else.
    run: Vec<String>,
    /// Where it runs, from the top of the checkout.
    #[serde(default)]
    cwd: String,
    #[serde(default)]
    danger: bool,
}

/// What one test read when it was last watched.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
struct Seen {
    /// Path, and whether its folder listing was read.
    paths: BTreeMap<PathBuf, bool>,
    /// A path could not be told, or it passed unwatched where it had failed watched: the whole tree is its key.
    whole: bool,
    /// Where it did not pass when it was watched. There it runs unwatched next, so that the tracer is not to blame.
    failed_at: Option<Oid>,
}

impl Seen {
    fn line(test: &TestId, seen: &Self) -> Option<Vec<u8>> {
        let mut line = serde_json::to_vec(&(test, seen)).ok()?; // fail-open-allow: names and paths always have a line; none is asked again
        line.push(b'\n');
        Some(line)
    }
}

#[derive(Default)]
struct Held {
    at: Option<Place>,
    rows: HashMap<TestId, Row>,
    order: Vec<TestId>,
    seen: BTreeMap<TestId, Seen>,
}

pub struct Workshop {
    conf: Conf,
    project: Project,
    held: Mutex<Held>,
    digests: Mutex<HashMap<PathBuf, String>>,
    /// The folder listings read once while a head is listed. Else none is kept: a running test may write into a folder.
    listings: Mutex<Option<HashMap<PathBuf, String>>>,
    next: AtomicU64,
    /// What each test read, a line for each time it was watched; the last one counts.
    book: Mutex<File>,
}

/// The clock on the wall.
pub struct Wall;

impl Time for Wall {
    fn now_ms(&self) -> u64 {
        now_ms()
    }
}

pub(crate) fn now_ms() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |d| u64::try_from(d.as_millis()).unwrap_or(u64::MAX))
}

pub fn git(dir: &Path, args: &[&str]) -> Result<String, Fault> {
    let said = Command::new("git").arg("-C").arg(dir).args(args).stdin(Stdio::null()).output();
    let said = said.map_err(|e| Fault(format!("git {args:?}: {e}")))?;
    if said.status.success() { Ok(String::from_utf8_lossy(&said.stdout).trim().to_string()) } else { Err(Fault(format!("git {args:?}: {}", String::from_utf8_lossy(&said.stderr).trim()))) }
}

/// Git killed half way leaves its lock files, and every later command there is refused. This process is the only one that
/// works in its checkout, so whatever lock stands there when it starts is of a dead one.
fn unlock(dir: &Path) {
    let git = dir.join(".git");
    for at in [git.clone(), git.join("refs/land")] {
        // fail-open-allow: a checkout that is not there yet has no locks
        for f in fs::read_dir(at).into_iter().flatten().flatten().map(|f| f.path()).filter(|f| f.extension().is_some_and(|e| e == "lock")) {
            let _ = fs::remove_file(&f); // fail-open-allow: if it stays, the next Git command names it
        }
    }
}

/// The project's main, for a runner that stands alone: it writes down what is on main and not in the log, as a part that
/// died between the swap and its row must.
pub struct Main {
    dir: PathBuf,
    url: String,
    trunk: String,
    chosen_core_ms: u64,
    choose: Option<Choosing>,
}

/// What the choice of tests is made from, beside the log.
struct Choosing {
    rules: Rules,
    before: Vec<Before>,
    tests: Vec<Known>,
}

impl Main {
    pub fn new(dir: &Path, project: &Project) -> Self {
        Self { dir: dir.to_owned(), url: project.url.clone(), trunk: project.trunk.clone(), chosen_core_ms: project.chosen_core_ms, choose: None }
    }

    /// From here on each row names the tests its change gets, in their order. `before`: reds from before there was a log.
    pub fn choose_by(&mut self, rules: Rules, before: Vec<Before>) {
        self.choose = Some(Choosing { rules, before, tests: Vec::new() });
    }

    /// The tests there are, and what each read.
    pub fn learn(&mut self, tests: Vec<Known>) {
        if let Some(c) = &mut self.choose {
            c.tests = tests;
        }
    }

    /// Appends a row for each commit on main's own line that the log does not hold, oldest first. An empty log starts at the
    /// newest one.
    pub fn follow(&self, log: &dyn Log, time: &dyn Time) -> Result<usize, Fault> {
        if !self.dir.join(".git").exists() {
            fs::create_dir_all(&self.dir).map_err(|e| Fault(format!("{}: {e}", self.dir.display())))?;
            git(&self.dir, &["init", "-q"])?;
        }
        git(&self.dir, &["fetch", "-q", "--no-tags", &self.url, &format!("+refs/heads/{}:{HEAD}", self.trunk)])?;
        let rows = log.after(0, usize::MAX)?;
        let known = rows.iter().rev().find_map(|e| if let Event::Landed(l) = &e.event { Some(l.place.commit.clone()) } else { None });
        let form = "--format=%H %T %P";
        let new = match known {
            Some(k) => git(&self.dir, &["log", "--first-parent", "--reverse", form, &format!("{k}..{HEAD}")])?,
            None => git(&self.dir, &["log", "-1", form, HEAD])?,
        };
        if new.is_empty() {
            return Ok(0);
        }
        let chooser = self.choose.as_ref().map(|c| Chooser::new(c.rules.clone(), &c.tests, &[c.before.clone(), reds_of(&rows)].concat()));
        let mut past = Past::default();
        if chooser.is_some() {
            for e in &rows {
                match &e.event {
                    Event::Answered(p) => {
                        if let Check::Test(t) = &p.check {
                            past.record(t, &p.place.commit, &p.answer, p.core_ms);
                        }
                    }
                    Event::PassedBatch(b) => {
                        for item in &b.tests {
                            past.record(&item.test, &b.place.commit, &Answer::Passed, item.core_ms.unwrap_or(b.core_ms));
                        }
                    }
                    _ => {}
                }
            }
        }
        let oid = |s: Option<&str>| Oid::try_from(s.unwrap_or_default().to_string()).map_err(Fault);
        for line in new.lines() {
            let mut words = line.split(' ');
            let (commit, tree) = (oid(words.next())?, oid(words.next())?);
            let parent = words.next().map_or(Ok(commit.clone()), |p| oid(Some(p)))?;
            let place = Place { commit: commit.clone(), tree, parent };
            let (mut touched, mut chosen) = (Touched::default(), Vec::new());
            if let Some(c) = &chooser {
                let paths = git(&self.dir, &["diff-tree", "-r", "-z", "--no-renames", "--name-only", place.parent.as_str(), place.commit.as_str()])?;
                touched.paths = paths.split('\0').filter(|p| !p.is_empty()).map(String::from).collect();
                chosen = c.choose(&place, &touched, &past, self.chosen_core_ms).tests.into_iter().map(|p| p.test).collect();
            }
            let landed = Landed { change: ChangeId(commit.to_string()), author: String::new(), place, touched, chosen, asked_at_ms: time.now_ms(), waited: Vec::new(), undoes: None };
            log.append(time.now_ms(), Event::Landed(landed))?;
        }
        Ok(new.lines().count())
    }
}

/// Main as this checkout last read it.
const HEAD: &str = "refs/land/head";

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(PoisonError::into_inner)
}

/// Does `f` for every item on at most `cores` threads; the answers come in the order of the items.
pub(crate) fn side_by_side<T: Sync, R: Send>(items: &[T], cores: usize, f: impl Fn(&T) -> R + Sync) -> Vec<R> {
    let next = AtomicUsize::new(0);
    let done: Mutex<Vec<(usize, R)>> = Mutex::default();
    std::thread::scope(|s| {
        for _ in 0..cores.clamp(1, items.len().max(1)) {
            s.spawn(|| {
                while let Some((n, item)) = { let n = next.fetch_add(1, Ordering::Relaxed); items.get(n).map(|i| (n, i)) } {
                    let r = f(item);
                    lock(&done).push((n, r));
                }
            });
        }
    });
    let mut done = done.into_inner().unwrap_or_else(PoisonError::into_inner);
    done.sort_by_key(|d| d.0);
    done.into_iter().map(|d| d.1).collect()
}

impl Workshop {
    pub fn open(conf: Conf, project: Project) -> Result<Self, Fault> {
        unlock(&conf.dir);
        let made = fs::create_dir_all(conf.state.join("out"));
        made.map_err(|e| Fault(format!("{}: {e}", conf.state.display())))?;
        let (at, new) = (conf.state.join("seen.jsonl"), conf.state.join("seen.new"));
        let fault = |e: std::io::Error| Fault(format!("{}: {e}", at.display()));
        // fail-open-allow: a line that does not read is none: its test is asked once more, none is believed
        let seen: BTreeMap<TestId, Seen> = fs::read(&at).unwrap_or_default().split(|b| *b == b'\n').filter_map(|l| serde_json::from_slice(l).ok()).collect();
        let lines: Vec<u8> = seen.iter().filter_map(|row| Seen::line(row.0, row.1)).flatten().collect();
        fs::write(&new, lines).and_then(|()| fs::rename(&new, &at)).map_err(fault)?;
        let book = Mutex::new(File::options().append(true).open(&at).map_err(fault)?); // fail-open-allow: the error goes out with its path
        let held = Held { seen, ..Held::default() };
        Ok(Self { conf, project, held: Mutex::new(held), digests: Mutex::default(), listings: Mutex::default(), next: AtomicU64::new(now_ms()), book })
    }

    /// Brings the checkout to `place` and lists its tests, with the build that needs. Nothing happens where it stands already.
    fn stand_at(&self, held: &mut Held, place: &Place) -> Result<(), Fault> {
        if held.at.as_ref() == Some(place) {
            return Ok(());
        }
        held.at = None;
        let commit = place.commit.as_str();
        if !self.conf.dir.join(".git").exists() {
            fs::create_dir_all(&self.conf.dir).map_err(|e| Fault(format!("{}: {e}", self.conf.dir.display())))?;
            git(&self.conf.dir, &["init", "-q"])?;
        }
        if git(&self.conf.dir, &["cat-file", "-e", &format!("{commit}^{{commit}}")]).is_err() {
            git(&self.conf.dir, &["fetch", "-q", "--no-tags", &self.project.url, commit]).or_else(|_| git(&self.conf.dir, &["fetch", "-q", "--no-tags", &self.project.url, "+refs/heads/*:refs/heads/*"]))?;
        }
        git(&self.conf.dir, &["checkout", "-q", "-f", "--detach", commit])?;
        // What is built stays: only files the project does not ignore go.
        git(&self.conf.dir, &["clean", "-q", "-f", "-d"])?;
        lock(&self.digests).clear();
        let kept = self.conf.state.join("listed.json");
        if let Some(rows) = self.listed(&kept, commit) {
            Self::hold(held, place, rows);
            return Ok(());
        }
        let (program, args) = self.project.tests.split_first().ok_or_else(|| Fault("the project has no command that lists its tests".into()))?;
        let said = child::bounded(Command::new(program).args(args).current_dir(&self.conf.dir), None, Duration::from_millis(self.conf.list_wall_ms));
        let said = said.map_err(|e| Fault(format!("{program}: {e}")))?;
        if !said.ok() {
            let err = said.err_text();
            let tail: Vec<&str> = err.lines().rev().take(ERROR_LINES).collect();
            return Err(Fault(format!("listing the tests at {commit}: exit {:?}: {}", said.code(), tail.into_iter().rev().collect::<Vec<_>>().join("\n"))));
        }
        let rows: Vec<Row> = project::rows(&format!("the tests at {commit}"), &said.out_text())?;
        let text = serde_json::to_vec(&(commit, &self.project.tests, &rows)).map_err(|e| Fault(e.to_string()))?;
        fs::write(&kept, text).map_err(|e| Fault(format!("{}: {e}", kept.display())))?;
        Self::hold(held, place, rows);
        Ok(())
    }

    /// What the last listing here said, if it was of this very commit and all it built is still there. Whoever builds another
    /// head writes over the programs, so the list of one head is all that is kept.
    fn listed(&self, kept: &Path, commit: &str) -> Option<Vec<Row>> {
        let text = fs::read(kept); // fail-open-allow: no list, or one that does not read, is made anew
        let (of, by, rows): (String, Vec<String>, Vec<Row>) = serde_json::from_slice(&text.ok()?).ok()?;
        let built: BTreeSet<&str> = rows.iter().flat_map(|r| &r.run).map(String::as_str).filter(|w| Path::new(w).is_absolute()).collect();
        if of == commit && by == self.project.tests && !rows.is_empty() && built.iter().all(|p| Path::new(p).exists()) {
            return Some(rows);
        }
        let _ = fs::remove_file(kept); // fail-open-allow: it is written over when the listing ends, and names its commit
        None
    }

    fn hold(held: &mut Held, place: &Place, rows: Vec<Row>) {
        held.order = rows.iter().map(|r| r.test.clone()).collect();
        held.rows = rows.into_iter().map(|r| (r.test.clone(), r)).collect();
        held.at = Some(place.clone());
    }

    /// The tests of the listed head, with the files each read when it was last watched, from the top of the checkout.
    pub fn known(&self) -> Vec<Known> {
        let held = lock(&self.held);
        let read = |t: &TestId| held.seen.get(t).into_iter().flat_map(|s| s.paths.iter().filter(|(_, listing)| !**listing));
        let within = |p: &Path| p.strip_prefix(&self.conf.dir).ok().map(|p| p.to_string_lossy().into_owned());
        held.order.iter().map(|t| Known { test: t.clone(), read: read(t).filter_map(|(p, _)| within(p)).collect() }).collect()
    }

    /// The digest of what `row` reads here.
    fn key(&self, place: &Place, row: &Row, seen: &Seen) -> String {
        let mut text = format!("{:?} {:?}\n", row.run, row.cwd);
        if seen.whole || self.conf.watch.is_empty() {
            text.push_str(&format!("tree {}\n", place.tree));
        } else {
            for (path, listing) in &seen.paths {
                text.push_str(&format!("{} {}\n", path.display(), self.digest(path, *listing)));
            }
        }
        crypto::sha256_hex(text.as_bytes())
    }

    fn digest(&self, path: &Path, listing: bool) -> String {
        if let Some(d) = lock(&self.digests).get(path).filter(|_| !listing) {
            return d.clone();
        }
        if let Some(d) = lock(&self.listings).as_ref().filter(|_| listing).and_then(|l| l.get(path)) {
            return d.clone();
        }
        let mut said = fs::read_link(path).map(|to| format!("-> {} ", to.display())).unwrap_or_default();
        match fs::metadata(path) {
            Err(e) => said.push_str(&format!("none {:?}", e.kind())),
            Ok(m) if m.is_dir() && listing => {
                let mut names: Vec<_> = fs::read_dir(path).map(|d| d.flatten().map(|e| e.file_name()).collect()).unwrap_or_default();
                names.sort();
                let text = format!("{said}{names:?}");
                // A digest, since a thousand tests may have read the same long folder.
                let text = crypto::sha256_hex(text.as_bytes());
                if let Some(l) = lock(&self.listings).as_mut() {
                    l.insert(path.to_owned(), text.clone());
                }
                return text;
            }
            Ok(m) if m.is_dir() => said.push_str("folder"),
            Ok(m) if m.is_file() => said.push_str(&crypto::sha256_file(path).unwrap_or_else(|e| format!("unread {e}"))),
            Ok(_) => said.push_str("no file"),
        }
        lock(&self.digests).insert(path.to_owned(), said.clone());
        said
    }

    /// Runs one test, and says what it read when it was watched.
    fn one(&self, ask: &Ask, place: &Place, row: &Row, seen: Option<&Seen>) -> (Proof, Option<Seen>) {
        let n = self.next.fetch_add(1, Ordering::Relaxed);
        let (out, record) = (self.conf.state.join("out").join(format!("{n}.txt")), self.conf.state.join(format!("{n}.trace")));
        let again = seen.is_some_and(|s| s.failed_at.as_ref() == Some(&place.commit));
        let watched = !self.conf.watch.is_empty() && !again && !seen.is_some_and(|s| s.whole);
        let before: Vec<String> = if watched { self.conf.watch.iter().map(|w| w.replace("{out}", &record.to_string_lossy())).collect() } else { Vec::new() };
        let started_ms = now_ms();
        let cwd = self.conf.dir.join(&row.cwd);
        let argv: Vec<&String> = before.iter().chain(&row.run).collect();
        let (mut answer, core_ms) = core_time(&argv, &cwd, &out, ask.wall_ms);
        if answer == Answer::Passed {
            // fail-open-allow: an output that does not read holds no proof, so it is no pass
            answer = project::passed(&self.project, &ask.check, place, &fs::read(&out).map(|t| String::from_utf8_lossy(&t).into_owned()).unwrap_or_default());
        }
        let mut new = None;
        if watched {
            let failed_at = (answer != Answer::Passed).then(|| place.commit.clone());
            // fail-open-allow: a record that does not read makes the whole tree the key
            let paths = fs::read_to_string(&record).ok().and_then(|text| paths_read(&text, &cwd));
            let counted = paths.map(|p| -> BTreeMap<PathBuf, bool> {
                // A test's own scratch folder is new each time, and nothing of it is an input. Not where its program lies there.
                let scratch = std::env::var_os("TMPDIR").map(PathBuf::from).filter(|t| t.is_absolute() && !row.run.iter().any(|a| Path::new(a).starts_with(t)));
                let out = self.conf.ignore.iter().chain(&scratch);
                p.into_iter().filter(|(p, _)| p.starts_with(&self.conf.dir) || !out.clone().any(|i| p.starts_with(i))).collect()
            });
            new = Some(match counted {
                // A test that read not even its own program was not seen at work.
                Some(paths) if !paths.is_empty() => Seen { paths, whole: false, failed_at },
                _ => Seen { paths: BTreeMap::new(), whole: true, failed_at },
            });
            let _ = fs::remove_file(&record); // fail-open-allow: a left record costs room and is never read again
        } else if again && answer == Answer::Passed {
            new = Some(Seen { whole: true, ..Seen::default() });
        }
        if answer == Answer::Passed {
            let _ = fs::remove_file(&out); // fail-open-allow: the output of a pass is never read
        }
        let known = Seen { whole: true, ..Seen::default() };
        let key = self.key(place, row, if watched { new.as_ref().unwrap_or(&known) } else { &known });
        let proof = Proof { check: ask.check.clone(), place: place.clone(), answer, inputs: Some(key), runner: self.conf.runner.clone(), job: out.to_string_lossy().into_owned(), started_ms, ended_ms: now_ms(), core_ms };
        (proof, new)
    }

    fn unanswered(&self, ask: &Ask, why: String) -> Proof {
        let at = now_ms();
        Proof { check: ask.check.clone(), place: ask.place.clone(), answer: Answer::NotAnswered(why), inputs: None, runner: self.conf.runner.clone(), job: String::new(), started_ms: at, ended_ms: at, core_ms: 0 }
    }

    /// One test on the listed head. What it read is written down before anybody hears its answer.
    fn answer(&self, held: &Held, stood: &Result<(), Fault>, place: &Place, ask: &Ask) -> (Proof, Option<Seen>) {
        let test = match (stood, &ask.check) {
            (Err(f), _) => return (self.unanswered(ask, f.0.clone()), None),
            (Ok(()), Check::Test(t)) => t,
            (Ok(()), _) => return (self.unanswered(ask, "this place runs single tests only".into()), None),
        };
        let Some(row) = held.rows.get(test) else { return (self.unanswered(ask, NO_SUCH_TEST.into()), None) };
        let (proof, seen) = self.one(ask, place, row, held.seen.get(test));
        if let Some(line) = seen.as_ref().and_then(|s| Seen::line(test, s)) {
            if let Err(e) = lock(&self.book).write_all(&line) {
                eprintln!("what {test} read was not written down, so a restart asks it again: {e}");
            }
        }
        (proof, seen)
    }

    fn go(&self, asks: &[Ask], said: &(dyn Fn(usize, Proof) -> bool + Sync)) {
        let mut held = lock(&self.held);
        let on = AtomicBool::new(true);
        let mut left: Vec<(usize, &Ask)> = asks.iter().enumerate().collect();
        // One checkout stands in one place at a time.
        while let Some(place) = left.first().map(|(_, a)| a.place.clone()) {
            let (here, others) = left.into_iter().partition(|(_, a)| a.place == place);
            left = others;
            let stood = self.stand_at(&mut held, &place);
            let seen: Vec<Option<Seen>> = {
                let held = &*held;
                side_by_side(&here, self.conf.cores, |(n, ask)| {
                    if !on.load(Ordering::SeqCst) {
                        return None;
                    }
                    let (proof, seen) = self.answer(held, &stood, &place, ask);
                    if !said(*n, proof) {
                        on.store(false, Ordering::SeqCst);
                    }
                    seen
                })
            };
            for ((_, ask), seen) in here.into_iter().zip(seen) {
                if let (Some(seen), Check::Test(t)) = (seen, &ask.check) {
                    held.seen.insert(t.clone(), seen);
                }
            }
        }
    }
}

/// Why a test has no answer that is not there any more, deleted or renamed: that is an answer of its own.
pub(crate) const NO_SUCH_TEST: &str = "no such test there";

/// Lines of a failed listing that are said.
const ERROR_LINES: usize = 20;
const LOOK: Duration = Duration::from_millis(3);
/// How long what a test left behind has to end by itself.
const LEAVE: Duration = Duration::from_millis(500);

/// Runs a command to its end or to `wall_ms`, in a process group of its own, and answers with the core time of all of it.
pub(crate) fn core_time(argv: &[&String], cwd: &Path, out: &Path, wall_ms: u64) -> (Answer, u64) {
    let none = |why: String| (Answer::NotAnswered(why), 0);
    let Some((program, args)) = argv.split_first() else { return none("a test without a command".into()) };
    let (said, too) = match File::create(out).and_then(|f| Ok((f.try_clone()?, f))) {
        Ok(f) => f,
        Err(e) => return none(format!("{}: {e}", out.display())),
    };
    let mut child = match Command::new(program).args(args).current_dir(cwd).stdin(Stdio::null()).stdout(said).stderr(too).process_group(0).spawn() {
        Ok(c) => c,
        Err(e) => return none(format!("{program}: {e}")),
    };
    let until = Instant::now() + Duration::from_millis(wall_ms);
    let group = i32::try_from(child.id()).unwrap_or(0);
    let mut over = false;
    loop {
        match child::exited_unreaped(&mut child) {
            Ok(true) => break,
            Ok(false) if Instant::now() < until => std::thread::sleep(LOOK),
            _ => {
                over = true;
                break;
            }
        }
    }
    let core_ms = core_ms_of(child.id());
    // What it left behind in its group goes with it, so it takes no core from the next test. Its tracer ends in order.
    proc::signal_group(group, proc::SIGTERM);
    let ended = child.wait();
    let until = Instant::now() + LEAVE;
    while proc::signal_group(group, 0) {
        if Instant::now() > until {
            proc::signal_group(group, proc::SIGKILL);
            break;
        }
        std::thread::sleep(LOOK);
    }
    match ended {
        _ if over => (Answer::NotAnswered(format!("stopped after {wall_ms} ms")), core_ms),
        Ok(s) if s.success() => (Answer::Passed, core_ms),
        Ok(s) if s.code().is_some() => (Answer::Failed, core_ms),
        // Ended from outside: the box, not the test. One that ends itself this way says so twice and is seen as never answered.
        Ok(s) => (Answer::NotAnswered(format!("ended by a signal: {s}")), core_ms),
        Err(e) => (Answer::NotAnswered(e.to_string()), core_ms),
    }
}

/// User and system time of an ended, unreaped process and of its reaped children.
fn core_ms_of(pid: u32) -> u64 {
    // fail-open-allow: a cost that does not read is the smallest one, it decides no answer
    let stat = fs::read_to_string(format!("/proc/{pid}/stat")).unwrap_or_default();
    let after = stat.rsplit_once(')').map_or("", |x| x.1);
    let ticks: u64 = after.split_whitespace().skip(11).take(4).filter_map(|n| n.parse::<u64>().ok()).sum();
    (ticks * 1000 / proc::clock_ticks().unwrap_or(100).max(1)).max(1)
}

/// Where each process of a traced run stood, line by line. The tracer names it in every call that starts from there
/// (`AT_FDCWD</folder>`); a call of the old kind (`access("file")`) does not say it.
#[derive(Default)]
struct Stood<'a>(HashMap<&'a str, BTreeMap<usize, (PathBuf, bool)>>);

impl<'a> Stood<'a> {
    fn read(record: &'a str, cwd: &Path) -> Self {
        let mut stood = Self::default();
        for (n, line) in record.lines().enumerate() {
            let (pid, call) = pid_of(line);
            if n == 0 {
                stood.0.entry(pid).or_default().insert(0, (cwd.to_owned(), true));
            }
            let named = |after: &str| Some(PathBuf::from(call.split_once(after)?.1.split_once('>')?.0));
            let at = if let Some(to) = call.strip_prefix("chdir(\"") {
                let to = to.split_once('"').filter(|(p, end)| !p.contains('\\') && end.ends_with("= 0")).map(|x| Path::new(x.0));
                to.and_then(|to| Some((if to.is_absolute() { to.to_owned() } else { stood.at(pid, n)?.join(to) }, true)))
            } else if call.starts_with("fchdir(") {
                named("<").map(|p| (p, true))
            } else {
                named("AT_FDCWD<").map(|p| (p, false))
            };
            if let Some((path, moved)) = at {
                stood.0.entry(pid).or_default().insert(n, (plain(&path), moved));
            }
        }
        stood
    }
    /// The last place named before this line, else the first after it, if the process did not move there.
    fn at(&self, pid: &str, n: usize) -> Option<PathBuf> {
        let of = self.0.get(pid)?;
        let before = of.range(..=n).next_back().map(|x| x.1);
        before.or_else(|| of.range(n..).next().map(|x| x.1).filter(|x| !x.1)).map(|x| x.0.clone())
    }
}

/// The number before a line of the tracer's record, if it follows several processes, and the call.
fn pid_of(line: &str) -> (&str, &str) {
    let end = line.find(|c: char| !c.is_ascii_digit()).unwrap_or(line.len());
    (&line[..end], line[end..].trim_start())
}

/// The paths a traced run read, each with whether its folder listing was. None: a path can not be told.
fn paths_read(record: &str, cwd: &Path) -> Option<BTreeMap<PathBuf, bool>> {
    let mut read: BTreeMap<PathBuf, bool> = BTreeMap::new();
    let mut own: BTreeSet<PathBuf> = BTreeSet::new();
    let stood = Stood::read(record, cwd);
    for (n, line) in record.lines().enumerate() {
        let (pid, line) = pid_of(line);
        let Some((call, args)) = line.split_once('(') else { continue };
        if !call.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_') {
            continue;
        }
        let Some((ahead, rest)) = args.split_once('"') else { continue };
        let (text, flags) = rest.split_once('"')?;
        // An escaped or cut path is not the path.
        if text.contains('\\') || flags.starts_with("...") {
            return None;
        }
        let from = ahead.split_once('<').and_then(|(_, p)| p.rsplit_once('>')).map(|p| p.0);
        let path = match (Path::new(text).is_absolute(), from) {
            (true, _) => PathBuf::from(text),
            (false, Some(dir)) if dir.starts_with('/') => Path::new(dir).join(text),
            (false, _) => stood.at(pid, n)?.join(text),
        };
        let path = plain(&path);
        let writes = ["O_WRONLY", "O_CREAT", "O_TRUNC"].iter().any(|f| flags.contains(f)) && call.starts_with("open");
        let changes = ["mkdir", "unlink", "rename", "rmdir", "link", "symlink", "chmod", "fchmod", "chown", "fchown", "utime", "truncate", "mknod"].iter().any(|c| call.starts_with(c));
        if writes || changes {
            own.insert(path);
        } else if !own.contains(&path) {
            let listing = call.starts_with("open") && flags.contains("O_DIRECTORY");
            let had = read.entry(path).or_default();
            *had = *had || listing;
        }
    }
    Some(read)
}

/// The path without `.` and `..`.
fn plain(path: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for part in path.components() {
        match part {
            Component::CurDir => {}
            Component::ParentDir => {
                out.pop();
            }
            p => out.push(p),
        }
    }
    out
}

impl Run for Workshop {
    fn run(&self, asks: &[Ask]) -> Vec<Proof> {
        let done: Mutex<Vec<(usize, Proof)>> = Mutex::default();
        self.go(asks, &|n, proof| {
            lock(&done).push((n, proof));
            true
        });
        let mut done = done.into_inner().unwrap_or_else(PoisonError::into_inner);
        done.sort_by_key(|d| d.0);
        done.into_iter().map(|d| d.1).collect()
    }
}

impl Shop for Workshop {
    fn each(&self, asks: &[Ask], said: &(dyn Fn(Vec<Proof>) -> bool + Sync)) {
        self.go(asks, &|_, proof| said(vec![proof]));
    }
    fn list(&self, place: &Place) -> Result<Vec<Listed>, Fault> {
        let mut held = lock(&self.held);
        self.stand_at(&mut held, place)?;
        let held = &*held;
        *lock(&self.listings) = Some(HashMap::new());
        let listed = side_by_side(&held.order, self.conf.cores, |t| {
            let row = held.rows.get(t);
            Listed { test: t.clone(), reads: row.and_then(|r| Some(self.key(place, r, held.seen.get(t)?))), danger: row.is_some_and(|r| r.danger) }
        });
        *lock(&self.listings) = None;
        Ok(listed)
    }
}
