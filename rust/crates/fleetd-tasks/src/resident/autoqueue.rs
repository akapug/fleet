//! So this pass acts on records already written: the lane refs, the lane's claim (branch.LANE.fabLeaseHolder),
//! fab's TEST jobs and the engine's own log.
//!
//!   tick auto-queue   every land.autoqueue_look_s, in every project whose engine stands: a pushed tip that is green on its
//!   own sha, not on main, quiet for land.autoqueue_quiet_s, younger than land.autoqueue_max_age_h and
//!   never asked of the engine goes in at the signed door in the name of the seat that owns the lane, at
//!   most one a seat and look, the oldest first. A tip whose folder is not on this machine, or stands
//!   elsewhere, is not handed in: its author gets one row with the command. So does the author of one that
//!   it called dropped in a room, whose work main has already, or that brings only tests; one it released
//!   as superseded is left alone.
//!
//! A tip is handed in once. The ledger names it before the order is written, so a process that dies in between hands it in
//! never and not twice; the engine's refusal is an answer like any other. Nobody waits at a terminal for that answer, so the
//! pass sends it to the seat; one that came while no pass waited is read from the engine's log at a later look.
//!
//! The pass runs on its own worker thread, never on duty 5's one clock: the engine's answer takes minutes.
//!
//! OFF by default: land.autoqueue_seats names the seats ("*": every seat), and nothing else turns it on.

use super::{secs, Tell};
use fleetd_bones::clock::{Body, Ctx, Mount, Outcome};
use fleetd_bones::Bones;
use serde_json::{json, Map, Value};
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::hash::{DefaultHasher, Hash, Hasher};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, PoisonError};

pub const TICK: &str = "timer:kernel:tick:auto-queue";

/// A project whose changes the landing engine takes: its name, its checkout on this machine and its trunk.
#[derive(Clone, Debug)]
pub struct Place {
    pub project: String,
    pub root: PathBuf,
    pub trunk: String,
}

/// What became of one tip at the signed door.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Door {
    /// The engine's answer: whether it is on main, and its lines.
    Answered(bool, String),
    /// The order stands and has no answer yet, or nobody can say. It is not given a second time.
    Sent(String),
    /// Nothing was ordered, and only the lane's author can change why.
    Not(String),
}

/// Every project that takes orders now, or why one could not be read.
pub type Places = Arc<dyn Fn() -> Result<Vec<Place>, String> + Send + Sync>;
/// One git read in a checkout.
pub type Git = Arc<dyn Fn(&Path, &[&str]) -> Result<String, String> + Send + Sync>;
/// One page of a checkout's jobs, the newest first, below this row number, and since when (in seconds) fab still has every
/// job, if it has thrown older ones away.
pub type Jobs = Arc<dyn Fn(&Path, Option<i64>) -> Result<Page, String> + Send + Sync>;
pub type Page = (Vec<Value>, Option<f64>);
/// Of these tips the ones the engine of this project was ever asked for, each with its answer if it has one.
pub type Asked = Arc<dyn Fn(&str, &[String]) -> Result<BTreeMap<String, Option<String>>, String> + Send + Sync>;
/// (seat, words): what this seat wrote in the rooms of late with these words in it.
pub type Wrote = Arc<dyn Fn(&str, &str) -> Result<Vec<String>, String> + Send + Sync>;
/// Tells the author, by the name of its change, that it goes in now.
pub type Going<'a> = &'a dyn Fn(&str) -> Result<(), String>;
/// (seat, folder, tip, going): hands exactly this tip in as this seat. Going is called right before the order is given, and
/// where it fails none is. Err: nothing was ordered, and a later look may try again.
pub type HandIn = Arc<dyn Fn(&str, &Path, &str, Going) -> Result<Door, String> + Send + Sync>;
/// Live fab settings lookup: None when unset.
pub type Setting = Arc<dyn Fn(&str) -> Option<Value> + Send + Sync>;

/// A pushed lane that is not on main: its branch, its newest tip and what this machine knows of it.
#[derive(Clone, Debug)]
struct Lane {
    branch: String,
    tip: String,
    /// When its newest commit was made.
    made: f64,
    /// The seat that claimed it.
    holder: Option<String>,
    /// The worktree that has the branch out, and the commit it stands at.
    folder: Option<(PathBuf, String)>,
}

type AskGit<'a> = &'a dyn Fn(&[&str]) -> Result<String, String>;

/// The lanes younger than max_age_s: one call for the refs, one for the claims, one for the worktrees.
fn young_lanes(trunk: &str, now: f64, max_age_s: f64, git: AskGit) -> Result<Vec<Lane>, String> {
    const REMOTE: &str = "refs/remotes/origin/";
    let main = format!("--no-merged={REMOTE}{trunk}");
    let refs = git(&["for-each-ref", &main, "--format=%(objectname) %(committerdate:unix) %(refname)", "refs/remotes/origin/lane/"])?;
    let mut lanes: Vec<Lane> = refs
        .lines()
        .filter_map(|line| {
            let mut words = line.split_whitespace();
            let (tip, made, name) = (words.next()?, words.next()?.parse::<f64>().ok()?, words.next()?);
            Some(Lane { branch: name.strip_prefix(REMOTE)?.to_owned(), tip: tip.to_owned(), made, holder: None, folder: None })
        })
        .filter(|l| now - l.made < max_age_s)
        .collect();
    if lanes.is_empty() {
        return Ok(lanes);
    }
    let claims = git(&["config", "--get-regexp", r"^branch\..*\.fableaseholder$"])?;
    let claims: HashMap<&str, &str> = claims
        .lines()
        .filter_map(|l| {
            let (key, seat) = l.split_once(' ')?;
            Some((key.strip_prefix("branch.")?.strip_suffix(".fableaseholder")?, seat.trim()))
        })
        .collect();
    let trees = git(&["worktree", "list", "--porcelain"])?;
    let mut out: HashMap<&str, (PathBuf, String)> = HashMap::new();
    for tree in trees.split("\n\n") {
        let word = |key: &str| tree.lines().find_map(|l| l.strip_prefix(key));
        if let (Some(dir), Some(head), Some(branch)) = (word("worktree "), word("HEAD "), word("branch refs/heads/")) {
            out.insert(branch, (dir.into(), head.to_owned()));
        }
    }
    for lane in &mut lanes {
        lane.holder = claims.get(lane.branch.as_str()).filter(|s| !s.is_empty()).map(|s| (*s).to_owned());
        lane.folder = out.remove(lane.branch.as_str());
    }
    Ok(lanes)
}

/// Whether main has the lane's work already: merging it changes nothing, or main has every one of its patches. The same
/// two questions the owed line asks (fleetd-hooks facts/owed_by.rs).
fn on_main(trunk: &str, tip: &str, git: AskGit) -> Result<bool, String> {
    let main = format!("refs/remotes/origin/{trunk}");
    let tree = git(&["rev-parse", &format!("{main}^{{tree}}")])?;
    if git(&["merge-tree", "--write-tree", &main, tip])?.lines().next().map(str::trim) == Some(tree.trim()) {
        return Ok(true);
    }
    let patches = git(&["cherry", &main, tip])?;
    Ok(!patches.trim().is_empty() && patches.lines().all(|l| l.starts_with('-')))
}

/// The row in which its author called the lane dropped. A room is prose, so this only makes the pass ask.
fn called_dropped(lane: &Lane, rows: &[String]) -> Option<String> {
    let name = lane.branch.strip_prefix("lane/").unwrap_or(&lane.branch);
    let tip = lane.tip.get(..10).unwrap_or(&lane.tip);
    let named = |row: &str| {
        let whole = |(at, _): (usize, &str)| !row[at + name.len()..].starts_with(|c: char| c.is_ascii_alphanumeric() || c == '-' || c == '_');
        row.contains(tip) || row.match_indices(name).any(whole)
    };
    let word = |row: &str| ["dropped", "superseded", "archived", "abandoned"].iter().any(|w| row.to_lowercase().contains(w));
    rows.iter().rfind(|row| named(row) && word(row)).map(|row| row.split_whitespace().next().unwrap_or_default().to_owned())
}

/// Whether the lane brings nothing but tests: the red half of a pair, or a cure of a test. Only its author knows which.
fn only_tests(trunk: &str, tip: &str, git: AskGit) -> Result<bool, String> {
    let range = format!("refs/remotes/origin/{trunk}..{tip}");
    let log = git(&["log", "--no-merges", "--name-only", "--format=%x1e%s", &range])?;
    let test_path = |p: &str| {
        let low = p.to_ascii_lowercase();
        low.contains("/tests/") || low.contains("/test/") || low.ends_with("_test.rs") || low.ends_with("_tests.rs") || low.contains("test_")
    };
    if log.split('\u{1e}').skip(1).all(|commit| {
        let (subject, paths) = commit.split_once('\n').unwrap_or((commit, ""));
        let mut paths = paths.lines().filter(|p| !p.trim().is_empty()).peekable();
        subject.starts_with("test:") || subject.starts_with("test(") || (paths.peek().is_some() && paths.all(test_path))
    }) {
        return Ok(true);
    }
    // A cure put in and taken out again leaves only the tests.
    let left = git(&["diff", "--name-only", &format!("refs/remotes/origin/{trunk}...{tip}")])?;
    Ok(left.lines().all(test_path))
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Ended {
    Green,
    Red,
    Runs,
    /// Called off, or nobody knows: it says nothing.
    Not,
}

#[derive(Debug)]
struct Job {
    id: String,
    tip: String,
    ended: Ended,
    created: f64,
    /// When it ended; when it was sent, while it has not.
    at: f64,
    seat: Option<String>,
    lane: Option<String>,
    command: u64,
}

impl Job {
    fn read(row: &Value) -> Option<Job> {
        let text = |v: &Value, key: &str| v.get(key).and_then(Value::as_str).filter(|s| !s.is_empty()).map(str::to_owned);
        if row["kind"] != "TEST" {
            return None;
        }
        let ended = match (row["state"].as_str()?, row["exit_code"].as_i64()) {
            ("SUCCEEDED", Some(0)) => Ended::Green,
            ("SUCCEEDED" | "FAILED", _) => Ended::Red,
            ("CANCELLED" | "UNKNOWN", _) => Ended::Not,
            _ => Ended::Runs,
        };
        let created = created(row)?;
        let mut command = DefaultHasher::new();
        row["argv"].to_string().hash(&mut command);
        Some(Job {
            id: text(row, "job_id")?,
            tip: text(row, "tip")?,
            ended,
            created,
            at: row["finished_ms"].as_f64().map_or(created, |ms| ms / 1000.0),
            seat: text(&row["serves"], "seat"),
            lane: text(&row["serves"], "lane"),
            command: command.finish(),
        })
    }
}

fn created(row: &Value) -> Option<f64> {
    row["created_ms"].as_f64().map(|ms| ms / 1000.0)
}

/// So many pages of jobs one look asks for. The first looks after a start reach further back each time.
const PAGES: usize = 12;
/// A job that still ran this long after it was sent is not asked for again, and holds nothing up.
const LATE_S: f64 = 7200.0;

/// The jobs of one project by id, without a gap from the newest one down to where the looks have reached. A row
/// number is a place in fab's list of now, and falls when fab throws old jobs away, so it only says where the next
/// page begins: there it repeats some rows and leaves none out.
#[derive(Debug)]
struct Book {
    jobs: HashMap<String, Job>,
    /// When the newest one was sent.
    top: f64,
    low: i64,
    /// Every job sent since then is in here.
    since: f64,
}

impl Default for Book {
    fn default() -> Self {
        Book { jobs: HashMap::new(), top: f64::NEG_INFINITY, low: i64::MAX, since: f64::INFINITY }
    }
}

impl Book {
    /// Reads what is new, down past whatever still ran on one of these tips, then further back until it holds all jobs sent
    /// since from.
    fn look(&mut self, page: &dyn Fn(Option<i64>) -> Result<Page, String>, tips: &BTreeSet<&str>, now: f64, from: f64) -> Result<(), String> {
        let runs = |j: &Job| j.ended == Ended::Runs && now - j.created < LATE_S && tips.contains(j.tip.as_str());
        let known = self.jobs.values().filter(|j| runs(j)).map(|j| j.created).fold(self.top, f64::min) - 1.0;
        let (mut top, mut low, mut since, mut joined) = (self.top, i64::MAX, f64::INFINITY, false);
        for _ in 0..PAGES {
            let (rows, whole) = page((low < i64::MAX).then_some(low))?;
            let end = rows.iter().filter_map(|r| r["rid"].as_i64()).min();
            // Below the last row there may have been more once.
            since = if end.is_some() { rows.iter().filter_map(created).fold(since, f64::min) } else { whole.unwrap_or(f64::NEG_INFINITY).min(if joined { since } else { f64::INFINITY }) };
            top = rows.iter().filter_map(created).fold(top, f64::max);
            low = end.unwrap_or(low);
            self.jobs.extend(rows.iter().filter_map(Job::read).map(|j| (j.id.clone(), j)));
            if !joined && since <= known {
                (joined, low, since) = (true, low.min(self.low), since.min(self.since));
            }
            if since <= from || end.is_none() {
                break;
            }
        }
        // Where the pages did not reach what was known, the jobs between are missing: all below is read again.
        self.jobs.retain(|_, j| j.created >= since && j.created >= from);
        (self.top, self.low, self.since) = (top, low, since);
        Ok(())
    }

    /// The jobs of a tip, the newest last.
    fn of(&self, tip: &str) -> Vec<&Job> {
        let mut of: Vec<&Job> = self.jobs.values().filter(|j| j.tip == tip).collect();
        of.sort_by(|a, b| a.created.total_cmp(&b.created).then_with(|| a.id.cmp(&b.id)));
        of
    }

    /// When the last test of this tip ended and which it was, if it is green: the newest answer of every command that ran
    /// on it, and nothing runs there now.
    fn green(&self, tip: &str, now: f64) -> Option<(f64, String)> {
        let (mut newest, mut last) = (HashMap::new(), (f64::NEG_INFINITY, ""));
        for job in self.of(tip) {
            match job.ended {
                Ended::Runs if now - job.created < LATE_S => return None,
                Ended::Green | Ended::Red => {
                    newest.insert(job.command, job.ended);
                    if job.at >= last.0 {
                        last = (job.at, &job.id);
                    }
                }
                _ => {}
            }
        }
        (!newest.is_empty() && newest.values().all(|e| *e == Ended::Green)).then(|| (last.0, last.1.to_owned()))
    }

    /// Whose lane it is: the seat that claimed it, else the one seat whose jobs on this tip name it. A seat that only
    /// tested the tip of another is never taken for its author.
    fn owner(&self, lane: &Lane) -> Option<String> {
        if lane.holder.is_some() {
            return lane.holder.clone();
        }
        let named: BTreeSet<&str> = self.jobs.values().filter(|j| j.lane.as_deref() == Some(&lane.branch)).filter_map(|j| j.seat.as_deref()).collect();
        let here = self.of(&lane.tip).iter().any(|j| j.lane.as_deref() == Some(&lane.branch));
        match named.into_iter().collect::<Vec<_>>()[..] {
            [seat] if here => Some((*seat).to_owned()),
            _ => None,
        }
    }
}

struct Knobs {
    seats: Vec<String>,
    look_s: f64,
    quiet_s: f64,
    max_age_s: f64,
}

impl Knobs {
    fn from_lookup(get: &dyn Fn(&str) -> Option<Value>) -> Result<Knobs, String> {
        let seats: Vec<String> = match get("land.autoqueue_seats") {
            None | Some(Value::Null) => Vec::new(),
            Some(Value::Array(a)) => a.iter().filter_map(Value::as_str).map(|w| w.trim().to_owned()).filter(|w| !w.is_empty()).collect(),
            Some(Value::String(s)) => s.split([',', ' ']).map(|w| w.trim().to_owned()).filter(|w| !w.is_empty()).collect(),
            Some(x) => return Err(format!("land.autoqueue_seats: {x} is not a words list")),
        };
        let number = |key: &str, default: f64, from: f64, to: f64| match get(key) {
            None | Some(Value::Null) => Ok(default),
            Some(x) => x.as_f64().filter(|n| (from..=to).contains(n)).ok_or_else(|| format!("{key}: {x} is not a number in {from}..={to}")),
        };
        Ok(Knobs {
            seats,
            look_s: number("land.autoqueue_look_s", 120.0, 30.0, 3600.0)?,
            quiet_s: number("land.autoqueue_quiet_s", 600.0, 0.0, 86_400.0)?,
            max_age_s: number("land.autoqueue_max_age_h", 24.0, 1.0, 168.0)? * 3600.0,
        })
    }

    fn names(&self, seat: &str) -> bool {
        self.seats.iter().any(|s| s == "*" || s == seat)
    }
}

/// GLOBAL/.state/autoqueue/tips.json: every tip this pass is done with, by its sha, with what it did. One it handed in and
/// whose author has not heard the answer is owed.
struct Ledger(PathBuf);

/// Longer than any lane is young.
const KEPT_S: f64 = 30.0 * 86_400.0;

impl Ledger {
    fn under(global: &Path) -> Ledger {
        Ledger(global.join(".state/autoqueue/tips.json"))
    }

    /// One that is there and does not read is an error: read as empty, every tip in it would be handed in again.
    fn doc(&self) -> Result<Map<String, Value>, String> {
        let why = |e: String| format!("{}: {e}", self.0.display());
        match fleetd_infra::fs::read_regular(&self.0) {
            Ok(bytes) => fleetd_infra::json::decode(&bytes).map_err(|e| why(e.to_string())),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(Map::new()),
            Err(e) => Err(why(e.to_string())),
        }
    }

    fn write(&self, doc: &Map<String, Value>) -> Result<(), String> {
        let why = |e: String| format!("{}: {e}", self.0.display());
        self.0.parent().map_or(Ok(()), std::fs::create_dir_all).map_err(|e| why(e.to_string()))?;
        let bytes = Value::Object(doc.clone()).to_string();
        fleetd_infra::fs::replace_atomic(&self.0, bytes.as_bytes(), fleetd_infra::fs::ReplaceOptions { mode: 0o600 }).map_err(|e| why(e.to_string()))
    }
}

/// A finished lane that nobody handed in, its author, and why only the author may hand it in.
struct Found {
    project: String,
    seat: String,
    lane: Lane,
    /// The test that ended last, green.
    job: String,
    hold: Option<String>,
}

impl Found {
    fn row(&self, what: &str, now: f64) -> Value {
        json!({"project": self.project, "seat": self.seat, "lane": self.lane.branch, "what": what, "at": now})
    }

    fn short(&self) -> &str {
        self.lane.tip.get(..12).unwrap_or(&self.lane.tip)
    }
}

/// What the author hears of a tip that was handed in for it.
fn answer_line(lane: &str, tip: &str, said: &str) -> String {
    let short = tip.get(..12).unwrap_or(tip);
    format!("[fleet] auto-queue: {lane} {short}, handed in for you, has its answer. {said}")
}

/// What the author hears when it is handed in: which lane, why, and how to take it back.
fn going_line(lane: &str, tip: &str, job: &str, change: &str) -> String {
    let short = tip.get(..12).unwrap_or(tip);
    format!("[fleet] auto-queue: {lane} {short} handed in for you, green on {job}. Once it is on main, this takes it out again: fleet land undo {change} WHY")
}

struct Tick {
    binds: Reads,
    /// Where `fab work release --superseded` files its receipts.
    state: PathBuf,
    ledger: Ledger,
    books: Mutex<HashMap<String, Book>>,
}

struct Reads {
    places: Places,
    git: Git,
    jobs: Jobs,
    asked: Asked,
    wrote: Wrote,
    hand_in: HandIn,
    tell: Tell,
}

type Emit<'a> = &'a mut dyn FnMut(&str, &str, Value);

impl Tick {
    fn pass(&self, k: &Knobs, now: f64, emit: Emit) -> Result<(), String> {
        let mut ledger = self.ledger.doc()?;
        ledger.retain(|_, row| row["at"].as_f64().is_some_and(|at| now - at < KEPT_S));
        let (mut found, mut failed) = (Vec::new(), Vec::new());
        for place in (self.binds.places)()? {
            match self.look(&place, k, now, &mut ledger) {
                Ok(more) => found.extend(more),
                Err(why) => failed.push(format!("{}: {why}", place.project)),
            }
        }
        // A lane built on another one waits for it.
        found.sort_by(|a, b| a.lane.made.total_cmp(&b.lane.made));
        let mut by_hand: Vec<(Found, String)> = Vec::new();
        let mut picks: BTreeMap<String, (Found, PathBuf)> = BTreeMap::new();
        for f in found {
            if let Some(why) = f.hold.clone() {
                by_hand.push((f, why));
                continue;
            }
            match f.lane.folder.clone() {
                None => by_hand.push((f, "no folder on this machine has the lane out".into())),
                Some((dir, head)) if head != f.lane.tip => {
                    let why = format!("its folder {} stands at {}", dir.display(), head.get(..12).unwrap_or(&head));
                    by_hand.push((f, why));
                }
                Some((dir, _)) => {
                    picks.entry(f.seat.clone()).or_insert((f, dir));
                }
            }
        }
        for (f, _) in picks.values() {
            ledger.insert(f.lane.tip.clone(), f.row("handed", now));
        }
        self.ledger.write(&ledger)?;
        let said: Vec<Result<Door, String>> = std::thread::scope(|s| {
            let asks: Vec<_> = picks.values().map(|(f, dir)| s.spawn(move || {
                fleetd_infra::dutyio::fold("autoqueue-handin", move || {
                    let (seat, tip) = (f.seat.as_str(), f.lane.tip.as_str());
                    (self.binds.hand_in)(seat, dir, tip, &|change| self.tell(seat, &going_line(&f.lane.branch, tip, &f.job, change), &format!("autoqueue-in:{seat}:{tip}")))
                })
            })).collect();
            asks.into_iter().map(|a| a.join().unwrap_or_else(|_| Ok(Door::Sent("the hand-in panicked".into())))).collect()
        });
        for ((f, dir), said) in picks.into_values().zip(said) {
            let (landed, line) = match said {
                Ok(Door::Answered(landed, line)) => (Some(landed), line),
                Ok(Door::Sent(line)) => (None, line),
                Ok(Door::Not(why)) => {
                    ledger.remove(&f.lane.tip);
                    by_hand.push((f, format!("{why} (folder {})", dir.display())));
                    continue;
                }
                Err(why) => {
                    ledger.remove(&f.lane.tip);
                    failed.push(format!("{} {} {}: {why}", f.seat, f.lane.branch, f.short()));
                    continue;
                }
            };
            emit("seat.autoqueue", &format!("{}@{}", f.seat, f.lane.tip), json!({"seat": f.seat, "project": f.project, "lane": f.lane.branch, "tip": f.lane.tip, "landed": landed, "said": line}));
            if landed.is_some() {
                self.answer(&mut ledger, &f.lane.tip, &line, &mut failed);
            }
        }
        self.by_hand(by_hand, now, &mut ledger, &mut failed);
        self.ledger.write(&ledger)?;
        if failed.is_empty() { Ok(()) } else { Err(format!("auto-queue: {}", failed.join("; "))) }
    }

    /// The finished lanes of one project that nobody handed in. A tip that is no change to hand in, or that the engine
    /// knows, goes into the ledger; an answer its author has not heard yet is sent.
    fn look(&self, place: &Place, k: &Knobs, now: f64, ledger: &mut Map<String, Value>) -> Result<Vec<Found>, String> {
        let git = |args: &[&str]| (self.binds.git)(&place.root, args);
        let lanes = young_lanes(&place.trunk, now, k.max_age_s, &git)?;
        let mut found = Vec::new();
        if !lanes.is_empty() {
            let mut books = self.books.lock().unwrap_or_else(PoisonError::into_inner);
            let book = books.entry(place.project.clone()).or_default();
            let tips = lanes.iter().map(|l| l.tip.as_str()).collect();
            book.look(&|before| (self.binds.jobs)(&place.root, before), &tips, now, now - k.max_age_s)?;
            for lane in lanes {
                // No job on a tip is older than the tip: where the book, or fab's own record, does not reach back that far
                // a red one may be missing.
                if ledger.contains_key(&lane.tip) || book.since > lane.made {
                    continue;
                }
                let Some((ended, job)) = book.green(&lane.tip, now) else { continue };
                let Some(seat) = book.owner(&lane).filter(|seat| k.names(seat)) else { continue };
                if now - ended.max(lane.made) >= k.quiet_s {
                    found.push(Found { project: place.project.clone(), seat, lane, job, hold: None });
                }
            }
        }
        let owed: Vec<String> = ledger.iter().filter(|(_, row)| row["what"] == "handed" && row["project"] == place.project.as_str()).map(|(tip, _)| tip.clone()).collect();
        let tips: Vec<String> = found.iter().map(|f| f.lane.tip.clone()).chain(owed.iter().cloned()).collect();
        if tips.is_empty() {
            return Ok(found);
        }
        // The log is long, and read only when something hangs on it.
        let asked = (self.binds.asked)(&place.project, &tips)?;
        let mut failed = Vec::new();
        for tip in &owed {
            let late = now - ledger[tip]["at"].as_f64().unwrap_or(now) > LATE_S;
            match asked.get(tip) {
                Some(Some(said)) => self.answer(ledger, tip, said, &mut failed),
                _ if late => self.answer(ledger, tip, "The engine has no answer to it. Next, in its folder: fleet land enter", &mut failed),
                _ => {}
            }
        }
        let common = crate::vcs::common_of(&place.root).map(|(_, common)| common);
        let mut left = Vec::new();
        for mut f in found {
            let (branch, tip) = (f.lane.branch.as_str(), f.lane.tip.as_str());
            let receipt = |common: &PathBuf| !crate::retire::superseded_tips(&self.state, common, &f.seat, &BTreeMap::from([((branch, tip), f.lane.made as i64)]), now).is_empty();
            let done = if asked.contains_key(tip) {
                Some("asked by its author")
            } else {
                common.as_ref().is_some_and(receipt).then_some("released as superseded")
            };
            if let Some(what) = done {
                ledger.insert(tip.to_owned(), f.row(what, now));
                continue;
            }
            let mut rows = (self.binds.wrote)(&f.seat, branch.strip_prefix("lane/").unwrap_or(branch))?;
            rows.extend((self.binds.wrote)(&f.seat, tip.get(..10).unwrap_or(tip))?);
            f.hold = if on_main(&place.trunk, tip, &git)? {
                Some(format!("its work already stands on {}", place.trunk))
            } else if let Some(row) = called_dropped(&f.lane, &rows) {
                Some(format!("you wrote of it as dropped or superseded, row {row}"))
            } else {
                only_tests(&place.trunk, tip, &git)?.then(|| "it brings only tests".to_owned())
            };
            left.push(f);
        }
        if failed.is_empty() { Ok(left) } else { Err(failed.join("; ")) }
    }

    /// Tells the author what became of the tip that was handed in for it. One that is not told stays owed.
    fn answer(&self, ledger: &mut Map<String, Value>, tip: &str, said: &str, failed: &mut Vec<String>) {
        let Some(row) = ledger.get_mut(tip) else { return };
        let (seat, lane) = (row["seat"].as_str().unwrap_or_default().to_owned(), row["lane"].as_str().unwrap_or_default().to_owned());
        match self.tell(&seat, &answer_line(&lane, tip, said), &format!("autoqueue:{seat}:{tip}")) {
            Ok(()) => row["what"] = "answered".into(),
            Err(why) => failed.push(why),
        }
    }

    /// One row a seat for all its lanes that only it can hand in, each named once.
    fn by_hand(&self, lanes: Vec<(Found, String)>, now: f64, ledger: &mut Map<String, Value>, failed: &mut Vec<String>) {
        let mut seats: BTreeMap<String, Vec<(Found, String)>> = BTreeMap::new();
        for (f, why) in lanes {
            seats.entry(f.seat.clone()).or_default().push((f, why));
        }
        for (seat, lanes) in seats {
            let named: Vec<String> = lanes.iter().map(|(f, why)| format!("{} {} of {}: {why}", f.lane.branch, f.short(), f.project)).collect();
            let text = format!(
                "[fleet] auto-queue: green, quiet, and nobody has handed it in. It is not handed in for you: {}. Next, in the folder of the lane, at that commit: fleet land enter; or, if it is not to land: fab work release LANE --superseded=REASON. This is said once for each commit",
                named.join("; ")
            );
            let Some((first, _)) = lanes.first() else { continue };
            match self.tell(&seat, &text, &format!("autoqueue-by-hand:{seat}:{}", first.lane.tip)) {
                Ok(()) => ledger.extend(lanes.iter().map(|(f, _)| (f.lane.tip.clone(), f.row("told", now)))),
                Err(why) => failed.push(why),
            }
        }
    }

    fn tell(&self, seat: &str, text: &str, key: &str) -> Result<(), String> {
        match (self.binds.tell)(seat, &super::page(seat, &format!("autoqueue:{seat}"), text, key), key) {
            Err(why) if !why.starts_with(fleetd_bones::bnw::REUSED) => Err(format!("{seat} was not told: {why}")),
            _ => Ok(()),
        }
    }
}

/// A worker's answer: the events its pass emitted, booked on the clock at the next look, and why a part of it failed.
type Said = (Vec<(String, String, Value)>, Result<(), String>);

/// The tick on duty 5's one clock (bones.job_budget_s, 30 s, is what a job may hold it). A pass waits minutes for the
/// engine's answer, so it runs on its own worker, never on the clock (the idle-assigned tick's shape, idleassigned.rs
/// run_worker): a look books the last worker's answer and starts the next only when none runs.
struct Part {
    tick: Arc<Tick>,
    setting: Setting,
    busy: Arc<std::sync::atomic::AtomicBool>,
    last: Arc<Mutex<Option<Said>>>,
}

impl Part {
    fn new(tick: Arc<Tick>, setting: Setting) -> Part {
        Part { tick, setting, busy: Arc::default(), last: Arc::default() }
    }

    /// The last finished worker's answer, taken once.
    fn take_said(&self) -> Option<Said> {
        match self.last.lock() {
            Ok(mut g) => g.take(),
            Err(p) => p.into_inner().take(),
        }
    }

    /// Start one pass on a worker thread and return at once: Ok(true) started, Ok(false) one still runs (never two).
    fn start(&self, k: Knobs, now: f64) -> Result<bool, String> {
        use std::sync::atomic::Ordering;
        if self.busy.swap(true, Ordering::SeqCst) {
            return Ok(false);
        }
        let (tick, busy, last) = (Arc::clone(&self.tick), Arc::clone(&self.busy), Arc::clone(&self.last));
        let spawned = std::thread::Builder::new().name("auto-queue".into()).spawn(move || {
            let said = match std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                let mut events = Vec::new();
                let ended = fleetd_infra::dutyio::fold("auto-queue", || tick.pass(&k, now, &mut |what, key, doc| events.push((what.to_owned(), key.to_owned(), doc))));
                (events, ended)
            })) {
                Ok(said) => said,
                Err(_) => (Vec::new(), Err("the auto-queue worker panicked".to_owned())),
            };
            match last.lock() {
                Ok(mut g) => *g = Some(said),
                Err(p) => *p.into_inner() = Some(said),
            }
            busy.store(false, Ordering::SeqCst);
        });
        match spawned {
            Ok(_) => Ok(true),
            Err(e) => {
                self.busy.store(false, Ordering::SeqCst);
                Err(format!("the auto-queue worker did not start: {e}"))
            }
        }
    }
}

impl Body for Part {
    fn run(&mut self, ctx: &mut Ctx) -> Outcome {
        let k = match Knobs::from_lookup(&*self.setting) {
            Ok(k) => k,
            Err(e) => return Outcome::Failed(e),
        };
        ctx.wake_in(super::safe_duration(k.look_s));
        let outcome = match self.take_said() {
            Some((events, ended)) => {
                let changed = !events.is_empty();
                for (what, key, doc) in events {
                    ctx.emit(&what, &key, doc);
                }
                match ended {
                    Err(why) => Outcome::Failed(why),
                    Ok(()) if changed => Outcome::Changed,
                    Ok(()) => Outcome::Unchanged,
                }
            }
            None => Outcome::Unchanged,
        };
        if k.seats.is_empty() {
            return outcome;
        }
        match self.start(k, secs(ctx.now)) {
            Ok(_) => outcome,
            Err(e) => Outcome::Failed(e),
        }
    }
}

/// What the composition binds.
pub struct Binds {
    pub places: Places,
    pub git: Git,
    pub jobs: Jobs,
    pub asked: Asked,
    pub wrote: Wrote,
    pub hand_in: HandIn,
    pub tell: Tell,
    pub setting: Setting,
}

/// Mount the auto-queue tick: `timer:kernel:tick:auto-queue` every `land.autoqueue_look_s`.
pub fn mount(bones: &Bones, global: &Path, b: Binds) -> Result<(), String> {
    let binds = Reads { places: b.places, git: b.git, jobs: b.jobs, asked: b.asked, wrote: b.wrote, hand_in: b.hand_in, tell: b.tell };
    let part = Part::new(Arc::new(Tick { binds, state: global.to_owned(), ledger: Ledger::under(global), books: Mutex::default() }), b.setting);
    let mount = Mount { inputs: Vec::new(), due_in: None, at_start: true, doc: "listed seats' finished lanes that nobody handed in go to the landing engine".into(), body: Box::new(part) };
    bones.mount(TICK, mount)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testwait as wait;

    const NOW: f64 = 1_000_000.0;
    const TIP: &str = "3d6cd864dd603d6cd864dd603d6cd864dd603d6c";
    const OTHER: &str = "2222222222222222222222222222222222222222";

    /// (branch, tip, age, claimed by, the head of its folder, subject)
    type Pushed = (&'static str, &'static str, f64, Option<&'static str>, Option<&'static str>, &'static str);

    /// One project with lanes, jobs and an engine whose log remembers what it was asked. Everything in it can be changed
    /// between two passes.
    struct World {
        dir: PathBuf,
        now: f64,
        lanes: Vec<Pushed>,
        jobs: Vec<Value>,
        wrote: Vec<String>,
        /// No row reaches anybody.
        mute: bool,
        /// Since when fab has every job, if it threw some away.
        whole: Option<f64>,
        log: Arc<Mutex<BTreeMap<String, Option<String>>>>,
        door: Result<Door, String>,
        calls: Arc<Mutex<Vec<String>>>,
        told: Arc<Mutex<Vec<String>>>,
    }

    impl Drop for World {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.dir);
        }
    }

    /// A TEST job that ended a quarter of an hour ago.
    fn job(rid: i64, tip: &str, state: &str, exit: Option<i64>, seat: &str, lane: &str, command: &str) -> Value {
        let ms = |s: f64| (s * 1000.0) as i64;
        json!({"rid": rid, "job_id": format!("job_{rid}"), "kind": "TEST", "state": state, "exit_code": exit, "tip": tip, "argv": [command], "created_ms": ms(NOW - 1500.0),
            "finished_ms": exit.map(|_| ms(NOW - 900.0)), "serves": {"seat": seat, "lane": lane}})
    }

    fn green() -> Value {
        job(7, TIP, "SUCCEEDED", Some(0), "ann", "lane/cure", "cargo test")
    }

    impl World {
        /// ann's lane: claimed, pushed, green, quiet, and its folder stands at the tip.
        fn new(tag: &str) -> World {
            let dir = std::env::temp_dir().join(format!("autoqueue-{tag}-{}", std::process::id()));
            let _ = std::fs::remove_dir_all(&dir);
            std::fs::create_dir_all(&dir).unwrap();
            World {
                dir,
                now: NOW,
                lanes: vec![("lane/cure", TIP, 1800.0, Some("ann"), Some(TIP), "fix: the clock")],
                jobs: vec![green()],
                wrote: Vec::new(),
                mute: false,
                whole: None,
                log: Arc::default(),
                door: Ok(Door::Answered(true, "landed abc on main".into())),
                calls: Arc::default(),
                told: Arc::default(),
            }
        }
        /// A pass of a process that has just started: it knows only what is on disk.
        fn pass(&self, seats: &[&str]) -> Result<(), String> {
            let tick = Tick { binds: self.binds(), state: self.dir.clone(), ledger: Ledger::under(&self.dir), books: Mutex::default() };
            let seats = json!(seats);
            let knobs = Knobs::from_lookup(&|key| (key == "land.autoqueue_seats").then(|| seats.clone())).unwrap();
            tick.pass(&knobs, self.now, &mut |_, _, _| {})
        }
        fn binds(&self) -> Reads {
            let (lanes, now, jobs) = (self.lanes.clone(), self.now, self.jobs.clone());
            let (asked, log, door) = (Arc::clone(&self.log), Arc::clone(&self.log), self.door.clone());
            let (calls, told, wrote) = (Arc::clone(&self.calls), Arc::clone(&self.told), self.wrote.clone());
            let (mute, whole) = (self.mute, self.whole);
            Reads {
                places: Arc::new(|| Ok(vec![Place { project: "shop".into(), root: "/shop".into(), trunk: "main".into() }])),
                git: Arc::new(move |_, args| {
                    let each = |f: &dyn Fn(&Pushed) -> String| lanes.iter().map(f).collect::<String>();
                    Ok(match args[0] {
                        "for-each-ref" => each(&|l| format!("{} {} refs/remotes/origin/{}\n", l.1, now - l.2, l.0)),
                        "config" => each(&|l| l.3.map_or(String::new(), |seat| format!("branch.{}.fableaseholder {seat}\n", l.0))),
                        "worktree" => each(&|l| l.4.map_or(String::new(), |head| format!("worktree /wt/{}\nHEAD {head}\nbranch refs/heads/{}\n\n", l.0, l.0))),
                        "log" => each(&|l| if args[4].ends_with(l.1) { format!("\u{1e}{}\n\nrust/crates/fleetd-bones/src/clock.rs\n", l.5) } else { String::new() }),
                        "diff" => each(&|l| if args[2].ends_with(l.1) && !l.5.starts_with("revert") { "rust/crates/fleetd-bones/src/clock.rs\n".into() } else { "rust/crates/fleetd-bones/tests/clock.rs\n".into() }),
                        "rev-parse" => "main-tree\n".into(),
                        "merge-tree" => each(&|l| if args[3] == l.1 && l.5.starts_with("landed") { "main-tree\n".into() } else { String::new() }),
                        "cherry" => "+ 1\n- 2\n".into(),
                        other => return Err(format!("nobody asks git {other}")),
                    })
                }),
                jobs: Arc::new(move |_, before| Ok((jobs.iter().filter(|j| before.is_none_or(|b| j["rid"].as_i64().unwrap() < b)).cloned().collect(), whole))),
                asked: Arc::new(move |_, tips| Ok(asked.lock().unwrap().iter().filter(|(tip, _)| tips.contains(tip)).map(|(t, a)| (t.clone(), a.clone())).collect())),
                wrote: Arc::new(move |_, words| Ok(wrote.iter().filter(|r| r.contains(words)).cloned().collect())),
                hand_in: Arc::new(move |seat, folder, tip, going| {
                    if let Ok(Door::Answered(..) | Door::Sent(_)) = &door {
                        going("lane/cure~2")?;
                    }
                    calls.lock().unwrap().push(format!("{seat} {} {tip}", folder.display()));
                    if let Ok(Door::Answered(..) | Door::Sent(_)) = &door {
                        log.lock().unwrap().insert(tip.to_owned(), None);
                    }
                    door.clone()
                }),
                tell: Arc::new(move |seat, text, _| {
                    if mute {
                        return Err("the store is full".into());
                    }
                    told.lock().unwrap().push(format!("{seat}: {text}"));
                    Ok(())
                }),
            }
        }
        fn calls(&self) -> Vec<String> {
            self.calls.lock().unwrap().clone()
        }
        fn told(&self) -> Vec<String> {
            self.told.lock().unwrap().clone()
        }
    }

    /// danger: refusal: a change is handed in twice, or the engine's no reaches nobody
    #[test]
    fn a_finished_lane_goes_in_once_as_its_author_who_hears_the_answer() {
        let mut w = World::new("once");
        for (door, heard) in [(Door::Answered(true, "landed abc on main".into()), "landed abc on main"), (Door::Answered(false, "not landed: the type check is red".into()), "the type check is red")] {
            w.door = Ok(door);
            assert_eq!((w.pass(&["ann"]), w.pass(&["*"])), (Ok(()), Ok(())));
            assert_eq!(w.calls(), [format!("ann /wt/lane/cure {TIP}")]);
            let going = ["ann: ", "lane/cure 3d6cd864dd60 handed in for you, green on job_7.", "fleet land undo lane/cure~2 WHY"];
            assert!(matches!(&w.told()[..], [now, then] if going.iter().all(|t| now.contains(t)) && then.starts_with("ann: ") && then.contains(heard)), "{:?}", w.told());
            let _ = std::fs::remove_dir_all(&w.dir);
            (w.log, w.calls, w.told) = Default::default();
        }
        // Nobody can tell the author: then nothing goes in, and the next look tries again.
        w.mute = true;
        assert!(w.pass(&["ann"]).is_err() && w.calls().is_empty());
        w.mute = false;
        // The process ended before the answer came: it is read from the engine's log, and told once.
        w.door = Ok(Door::Sent("no answer yet".into()));
        assert_eq!(w.pass(&["ann"]), Ok(()));
        assert_eq!(w.told().len(), 1, "that it went in");
        w.log.lock().unwrap().insert(TIP.into(), Some("not landed: it conflicts".into()));
        assert_eq!((w.pass(&["ann"]), w.pass(&["ann"])), (Ok(()), Ok(())));
        assert_eq!((w.calls().len(), w.told().len()), (1, 2), "{:?}", w.told());
        // A ledger that does not read stops the pass. Taken for an empty one, it would hand all of it in again.
        std::fs::write(w.dir.join(".state/autoqueue/tips.json"), "{").unwrap();
        w.log.lock().unwrap().clear();
        assert!(w.pass(&["ann"]).is_err() && w.calls().len() == 1);
    }

    /// danger: refusal: a lane is handed in under the name of a seat that only tested it, or that nobody turned this on for
    #[test]
    fn a_lane_is_its_claimers_and_never_its_testers() {
        let mut w = World::new("whose");
        w.jobs = vec![job(7, TIP, "SUCCEEDED", Some(0), "bob", "lane/cure", "cargo test")];
        w.pass(&["bob"]).unwrap();
        assert!(w.calls().is_empty(), "bob read ann's lane");
        w.lanes[0].3 = None;
        w.jobs.push(job(3, OTHER, "FAILED", Some(1), "ann", "lane/cure", "cargo test"));
        w.pass(&["*"]).unwrap();
        assert!(w.calls().is_empty(), "nobody claimed it, and two seats name it");
        w.jobs = vec![job(7, TIP, "SUCCEEDED", Some(0), "bob", "", "cargo test")];
        w.pass(&["*"]).unwrap();
        assert!(w.calls().is_empty(), "nobody claimed it, and the job names no lane");
        w.jobs = vec![green()];
        w.pass(&["*"]).unwrap();
        assert_eq!(w.calls(), [format!("ann /wt/lane/cure {TIP}")], "control: only ann's job names it");
    }

    /// danger: refusal: red teeth, a red or unfinished tip, or one that was asked before, goes in by itself
    #[test]
    fn what_is_not_finished_or_was_asked_before_is_left_alone() {
        type Change = fn(&mut World);
        let cases: [(&str, Change); 9] = [
            ("fab threw away jobs younger than the tip", |w| w.whole = Some(NOW - 1700.0)),
            ("red after green", |w| w.jobs.push(job(8, TIP, "FAILED", Some(1), "ann", "lane/cure", "cargo test"))),
            ("another command is red", |w| w.jobs.push(job(6, TIP, "FAILED", Some(1), "ann", "lane/cure", "checks/run"))),
            ("a job runs", |w| w.jobs.push(job(8, TIP, "RUNNING", None, "ann", "lane/cure", "checks/run"))),
            ("green on another commit only", |w| w.jobs[0]["tip"] = OTHER.into()),
            ("not quiet", |w| w.jobs[0]["finished_ms"] = json!((NOW - 60.0) * 1000.0)),
            ("too old", |w| w.lanes[0].2 = 100_000.0),
            ("asked by its author", |w| drop(w.log.lock().unwrap().insert(TIP.into(), Some("not landed".into())))),
            ("not listed", |w| w.lanes[0].3 = Some("eve")),
        ];
        for (n, (what, change)) in cases.into_iter().enumerate() {
            let mut w = World::new(&format!("left-{n}"));
            change(&mut w);
            assert_eq!(w.pass(&["ann"]), Ok(()), "{what}");
            assert!(w.calls().is_empty() && w.told().is_empty(), "{what}: {:?} {:?}", w.calls(), w.told());
        }
    }

    /// danger: refusal: work its author dropped, or that main has in another form, or red teeth, goes in by itself
    #[test]
    fn a_lane_that_may_not_be_meant_to_land_is_asked_about_once() {
        type Change = fn(&mut World);
        let cases: [(&str, Change); 5] = [
            ("dropped or superseded, row [bdb7]", |w| w.wrote = vec![format!("[bdb7] Both lanes: `lane/cure` (`{}`): Dropped, because the board has it", &TIP[..12])]),
            ("dropped or superseded, row [aa01]", |w| w.wrote = vec!["[aa01] cure is archived with its numbers".into()]),
            ("already stands on main", |w| w.lanes[0].5 = "landed: as another commit"),
            ("only tests", |w| w.lanes[0].5 = "test(bones): red teeth"),
            ("only tests", |w| w.lanes[0].5 = "revert: the cure, to show the teeth"),
        ];
        for (n, (why, change)) in cases.into_iter().enumerate() {
            let mut w = World::new(&format!("asked-{n}"));
            change(&mut w);
            assert_eq!((w.pass(&["ann"]), w.pass(&["ann"])), (Ok(()), Ok(())), "{why}");
            assert!(w.calls().is_empty() && matches!(&w.told()[..], [row] if row.contains(why)), "{why}: {:?} {:?}", w.calls(), w.told());
        }
        let mut w = World::new("other");
        w.wrote = vec!["[aa02] cure-two is dropped".into(), "[aa03] LAND cure, green".into()];
        w.pass(&["ann"]).unwrap();
        assert_eq!(w.calls().len(), 1, "another lane was dropped");
    }

    #[test]
    fn a_lane_that_only_its_author_can_hand_in_is_named_to_it_once() {
        let mut w = World::new("by-hand");
        w.lanes[0].4 = Some(OTHER);
        w.lanes.push(("lane/far", "4444444444444444444444444444444444444444", 1700.0, Some("ann"), None, "fix: far"));
        w.lanes.push(("lane/dirty", "5555555555555555555555555555555555555555", 1600.0, Some("ann"), Some("5555555555555555555555555555555555555555"), "fix: dirty"));
        for (rid, l) in [(8, 1), (9, 2)] {
            w.jobs.push(job(rid, w.lanes[l].1, "SUCCEEDED", Some(0), "ann", w.lanes[l].0, "cargo test"));
        }
        w.door = Ok(Door::Not("2 changed files are not committed".into()));
        assert_eq!((w.pass(&["ann"]), w.pass(&["ann"])), (Ok(()), Ok(())));
        assert_eq!(w.calls().len(), 1, "{:?}", w.calls());
        let told = w.told();
        assert!(matches!(&told[..], [row] if ["lane/cure", "stands at 222222222222", "lane/far", "no folder", "lane/dirty", "2 changed files", "fleet land enter"].iter().all(|t| row.contains(t))), "{told:?}");
    }

    /// The jobs come in pages; between two looks more may be sent than one look asks for, and fab throws old ones away, so
    /// that a row number names another job.
    #[test]
    fn the_book_of_jobs_has_no_gap() {
        // The jobs sent in these seconds, numbered as fab does it: from one, the oldest first.
        let list = |low: i64, top: i64| -> Vec<Value> {
            (low..=top).rev().map(|n| json!({"rid": n - low + 1, "job_id": format!("job_{n}"), "kind": "TEST", "state": "SUCCEEDED", "exit_code": 0, "tip": TIP, "argv": [], "created_ms": n * 1000, "finished_ms": n * 1000})).collect()
        };
        let all = std::cell::RefCell::new((list(1, 300), None));
        let page = |before: Option<i64>| Ok((all.borrow().0.iter().filter(|j| before.is_none_or(|b| j["rid"].as_i64().unwrap() < b)).take(10).cloned().collect(), all.borrow().1));
        let mut book = Book::default();
        let whole = |book: &Book, low: i64, top: i64| book.of(TIP).iter().map(|j| j.created as i64).eq(low..=top);
        let mut look = |jobs, since, low, top| {
            *all.borrow_mut() = (jobs, since);
            book.look(&page, &BTreeSet::new(), NOW, 0.0).unwrap();
            assert!(whole(&book, low, top), "{low}..={top}: {} from {}", book.jobs.len(), book.since);
            book.since
        };
        assert_eq!(look(list(1, 300), None, 181, 300), 181.0);
        assert_eq!(look(list(1, 305), None, 71, 305), 71.0, "the look goes on where the one before ended");
        assert_eq!(look(list(1, 600), None, 481, 600), 481.0, "too many came: the older ones are read again");
        assert_eq!(look(list(451, 605), Some(451.0), 481, 605), 481.0, "the numbers fell: what is known is read past once more");
        assert_eq!(look(list(451, 605), Some(451.0), 451, 605), 451.0, "to the end of what fab has, and no further");
        assert_eq!(look(list(501, 610), Some(501.0), 451, 610), 451.0, "what it threw away since then is kept");
    }

    #[test]
    fn a_long_answer_never_holds_the_clock_and_its_event_is_booked_on_the_next_look() {
        let w = World::new("worker");
        let (release, held) = std::sync::mpsc::channel::<()>();
        let (entered, held) = (Arc::new(std::sync::atomic::AtomicBool::new(false)), Mutex::new(held));
        let mut binds = w.binds();
        let inside = Arc::clone(&entered);
        binds.hand_in = Arc::new(move |_, _, _, _| {
            inside.store(true, std::sync::atomic::Ordering::SeqCst);
            let _ = held.lock().unwrap().recv();
            Ok(Door::Answered(true, "landed".into()))
        });
        let part = Part::new(Arc::new(Tick { binds, state: w.dir.clone(), ledger: Ledger::under(&w.dir), books: Mutex::default() }), Arc::new(|_| None));
        let knobs = || Knobs::from_lookup(&|key| (key == "land.autoqueue_seats").then(|| json!(["ann"]))).unwrap();
        assert_eq!(part.start(knobs(), NOW), Ok(true));
        wait::until("the worker never came to the door", || entered.load(std::sync::atomic::Ordering::SeqCst));
        assert_eq!(part.start(knobs(), NOW), Ok(false), "one pass at a time");
        assert!(part.take_said().is_none());
        release.send(()).unwrap();
        wait::until("the worker never finished", || !part.busy.load(std::sync::atomic::Ordering::SeqCst));
        let (events, ended) = part.take_said().expect("the answer is booked");
        assert_eq!((ended, events.len(), events[0].1.as_str()), (Ok(()), 1, format!("ann@{TIP}").as_str()));
        assert!(part.take_said().is_none(), "once");
    }

    /// The knobs are read from fab's settings (Binds.setting). A key in the other catalog has no reader.
    #[test]
    fn the_knobs_ship_in_the_fab_catalog_the_pass_reads() {
        let fleet = fleetd_store::settings::catalog::Catalog::shipped_fleet();
        let fab = fleetd_store::settings::catalog::Catalog::shipped_fab();
        for key in ["land.autoqueue_seats", "land.autoqueue_look_s", "land.autoqueue_quiet_s", "land.autoqueue_max_age_h"] {
            assert!(fab.entry(key).is_some() && fleet.entry(key).is_none(), "{key}");
        }
    }
}
