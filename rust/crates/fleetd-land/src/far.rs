//! Where the door's checks run when that is another box: a few rooms there, held open by one job.
//!
//! Whether main's own newest head builds goes before any change that waits, once it is asked: one such question at a time, and
//! none while the newest head is answered or may stand a while (`engine/mend`), so the door loses one place at
//! the most. With its first word that it does not, and not when that check has ended, another box is asked the same: a room
//! that is free this moment, else an ordinary job.

use crate::enter_merge::{Merger, Said};
use crate::kinds::{Answer, Check, Fault, Oid, Place, Proof};
use crate::log::{Event, Log, Rows};
use crate::project;
use crate::seams::{Ask, For, Room, Run, Time};
use fleetd_infra::proc;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{Shutdown, TcpListener, TcpStream};
use std::os::unix::process::CommandExt;
use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::mpsc::{channel, Sender};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, PoisonError, TryLockError};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

/// There are no defaults here.
#[derive(Debug, Clone, Deserialize)]
pub struct Conf {
    /// Starts the rooms and stays until they end. {port} and {word} are what they call and say, {commit} is main as it is.
    pub start: Vec<String>,
    /// What the checks said is written here, a file each, and what the job said.
    pub dir: PathBuf,
    /// The name this place answers under.
    pub runner: String,
    /// How long after it ended the job is started again.
    pub again_ms: u64,
    /// The longest wait for a free room. After it the ordinary jobs are asked.
    pub free_ms: u64,
    /// How long a room may be silent before the ordinary jobs are asked too, while the log has no time of such a check in a
    /// room. Else it is twice the usual time, and at least `free_ms`.
    pub silent_ms: u64,
    /// How many rooms of a box are asked at once. None: every room that calls.
    #[serde(default)]
    pub follow: Option<Follow>,
    /// So long with no check in a room and none that waits for one, and the job is ended: what it held of its boxes is free.
    /// The next check that waits starts it again, and what the rooms built is still there. None: the job stays.
    #[serde(default)]
    pub idle_ms: Option<u64>,
    /// Warm stale idle rooms in the background after a check finishes. Off by default so idle rooms never spend cores until opted in.
    #[serde(default)]
    pub prewarm: bool,
}

/// So many rooms of one box are asked at once: `lowest` at first, one more (to `highest`) each time that a room there says it
/// had the cores for it while somebody stood in line, and fewer when one says the box had none left. The job starts at least `highest` rooms on a box; one that is not asked only waits. An answer
/// with no word of the cores changes nothing, and a box that has said nothing of them for [Conf::silent_ms] has `lowest`.
#[derive(Debug, Clone, Copy, Deserialize)]
pub struct Follow {
    pub lowest: usize,
    pub highest: usize,
    /// The free cores one more room needs.
    #[serde(default = "room_cores")]
    pub cores: f64,
}

/// Nine of ten type checks used no more cores than this, the middle one about 4 (job_3f13b97ef237, 8 cores a room).
fn room_cores() -> f64 {
    5.0
}

/// So many rooms a box with `open` of them is to have, after one of its `busy` rooms said `free` cores: one more while somebody
/// stands in line and the cores for it were free, and with not a core to spare at once one less than are at work. How many are
/// at work says nothing of a box with cores free: they end at other times than the one that answers.
fn rooms_for(f: Follow, open: usize, busy: usize, free: f64, stands: bool) -> usize {
    let new = if free < 1.0 {
        open.min(busy.saturating_sub(1))
    } else if free >= f.cores && stands {
        open.saturating_add(1)
    } else {
        open
    };
    new.clamp(f.lowest, f.highest)
}

/// What the rooms stand beside.
pub struct Others {
    /// The ordinary jobs.
    pub run: Arc<dyn Run>,
    pub time: Arc<dyn Time>,
    /// The one who asks is ending.
    pub over: Arc<AtomicBool>,
    /// Read once, for the usual time of a check in a room.
    pub log: Arc<Rows>,
    pub tell: Tell,
    /// Whether a change stands in line before it has asked here.
    pub stands: Box<dyn Fn() -> bool + Send + Sync>,
}

/// Where a line for the reader of the engine goes.
pub type Tell = Box<dyn Fn(&str) + Send + Sync>;

pub struct Far {
    conf: Conf,
    project: project::Now,
    git: Arc<Merger>,
    time: Arc<dyn Time>,
    /// Who is asked when the rooms give no answer.
    jobs: Arc<dyn Run>,
    tell: Tell,
    stands: Box<dyn Fn() -> bool + Send + Sync>,
    usual: Mutex<Usual>,
    /// By commit: where its checks run now, or what they wait for.
    now: Mutex<BTreeMap<Oid, String>>,
    /// Main's own head, asked again since the first word that it does not build. Whoever asks that next gets this answer.
    second: Mutex<Option<Second>>,
    /// Held by the one try at work.
    trying: Mutex<()>,
    shared: Arc<Shared>,
    n: AtomicU64,
    /// Whether an idle stale room warms itself in the background to the newest passed type-check commit.
    prewarm: bool,
}

struct Second {
    ask: Ask,
    not_on: BTreeSet<String>,
    stop: Arc<AtomicBool>,
    said: JoinHandle<Vec<Proof>>,
}

struct Mode {
    wait_room: bool,
    track_now: bool,
    early: bool,
    stop: Option<Arc<AtomicBool>>,
    /// The room that was waited for before there was a question.
    kept: Option<Kept>,
    /// When the question was first asked, and how many more rooms may be asked if a line breaks with nothing answered.
    again: Option<(u64, usize)>,
}

/// A room that somebody waited for before there was a question, or word that none was free in time. Unasked it goes back.
struct Kept {
    far: Arc<Far>,
    line: Option<Line>,
    free_ms: u64,
}

impl Kept {
    fn line(mut self) -> Said<Line> {
        self.line.take().ok_or_else(|| none_free(self.free_ms))
    }
}

impl Drop for Kept {
    fn drop(&mut self) {
        if let Some(line) = self.line.take() {
            self.far.back(line);
        }
    }
}

impl Room for Kept {
    fn run(self: Box<Self>, asks: &[Ask]) -> Vec<Proof> {
        let far = self.far.clone();
        far.asks(asks, &BTreeSet::new(), Some(*self))
    }
}

fn none_free(ms: u64) -> String {
    format!("no room was free in {ms} ms")
}

#[derive(Default)]
struct Shared {
    free: Mutex<Rooms>,
    back: Condvar,
    /// The one who asks is ending: the job is called off and nothing is asked again.
    over: Arc<AtomicBool>,
}

/// Which room a check prefers when more than one is free.
#[derive(Clone)]
enum Want {
    /// Type-checking `commit` (parent `parent`): exact commit, then exact parent, then warmest, then coldest FIFO.
    Types { commit: Oid, parent: Oid },
    /// Reserving a room before `place` is known (`Far::room`): warmest room, then coldest FIFO.
    Warm,
    /// Non-type check (e.g. a secret scan): coldest room so warm build caches are not disturbed.
    Cold,
}

impl Want {
    /// Smaller tuple is preferred; `pos` preserves FIFO within equal warmth.
    fn rank(&self, line: &Line, pos: usize) -> (u8, u64, usize) {
        match self {
            Self::Types { commit, parent } => {
                if line.built.as_ref() == Some(commit) {
                    (0, u64::MAX - line.warm_seq, pos)
                } else if line.built.as_ref() == Some(parent) {
                    (1, u64::MAX - line.warm_seq, pos)
                } else if line.warm_seq > 0 {
                    (2, u64::MAX - line.warm_seq, pos)
                } else {
                    (3, 0, pos)
                }
            }
            Self::Warm => {
                if line.warm_seq > 0 {
                    (0, u64::MAX - line.warm_seq, pos)
                } else {
                    (1, 0, pos)
                }
            }
            Self::Cold => (0, line.warm_seq, pos),
        }
    }
}

struct Waiter {
    not_on: BTreeSet<String>,
    want: Want,
}

struct LatestTypes {
    place: Place,
    check: Check,
    /// Boxes already warmed or attempted for `place.commit`, so a failing box is never retried in a loop.
    tried: BTreeSet<String>,
}

/// The free rooms, and who waits for one: by `turn`, and of the same turn by arrival.
#[derive(Default)]
struct Rooms {
    lines: VecDeque<Line>,
    /// And the boxes none of whose rooms will do, plus which room each waiter prefers.
    wait: BTreeMap<(u8, u64), Waiter>,
    came: u64,
    /// Monotonic counter bumped each time a room passes a type check; larger means fresher build cache.
    warm_seq: u64,
    /// How many background prewarm tasks are currently in flight.
    prewarming: usize,
    /// Newest commit that passed a type check in a room, used to warm idle stale rooms in the background.
    latest_types: Option<LatestTypes>,
    /// The boxes a room ever called from.
    boxes: BTreeMap<String, Site>,
    /// When the job was started, a check last waited here or a room last came back.
    wanted_ms: u64,
    /// The job is being ended for want of work: who calls now is no room.
    shut: bool,
}

/// One box.
struct Site {
    /// Every open line from there holds one of these.
    lines: Arc<()>,
    /// So many of them are asked at once.
    open: usize,
    /// When a room there last said what was free.
    read_ms: u64,
}

impl Site {
    fn lines(&self) -> usize {
        Arc::strong_count(&self.lines) - 1
    }
}

impl Rooms {
    /// The rooms of a box that are being asked now.
    fn busy(&self, on: &str) -> usize {
        let free = self.lines.iter().filter(|line| line.on == on).count();
        self.boxes.get(on).map_or(0, |site| site.lines().saturating_sub(free))
    }

    /// Nobody waits, no room is at work, and so long nothing was wanted.
    fn idle(&self, conf: &Conf, time: &dyn Time) -> bool {
        let at_work = || self.boxes.values().map(Site::lines).sum::<usize>() > self.lines.len();
        conf.idle_ms.is_some_and(|ms| self.wait.is_empty() && !at_work() && time.now_ms().saturating_sub(self.wanted_ms) >= ms)
    }

    /// Which free room this one takes now: the best-matching free room of those that will do and that nobody before it takes.
    fn of(&self, me: &(u8, u64)) -> Option<usize> {
        let mut left: Vec<usize> = (0..self.lines.len()).collect();
        let mut more: BTreeMap<&str, usize> = self.boxes.iter().map(|(on, site)| (on.as_str(), site.open.saturating_sub(self.busy(on)))).collect();
        for (who, waiter) in &self.wait {
            let at = left
                .iter()
                .enumerate()
                .filter(|(_, n)| !waiter.not_on.contains(&self.lines[**n].on) && more.get(self.lines[**n].on.as_str()).is_some_and(|more| *more > 0))
                .min_by_key(|(_, n)| waiter.want.rank(&self.lines[**n], **n))
                .map(|(at, _)| at);
            if who == me {
                return at.map(|at| left[at]);
            }
            if let Some(at) = at {
                if let Some(more) = more.get_mut(self.lines[left[at]].on.as_str()) {
                    *more -= 1;
                }
                left.remove(at);
            }
        }
        None
    }
}

/// Whose check goes first: what mends main, whether main builds, a change or the head that a red change waits for, and then what
/// else is asked of main's own heads.
fn turn(why: For) -> u8 {
    match why {
        For::Out => 0,
        For::Main => 1,
        For::Door | For::Guarded => 2,
        For::Chosen | For::Behind | For::Blame => 3,
        For::Try => 4,
    }
}

/// One room: the box it is on, what is said to it and heard from it, the newest commit it has, and its last built type-check commit.
struct Line {
    on: String,
    say: TcpStream,
    hear: BufReader<TcpStream>,
    has: Oid,
    built: Option<Oid>,
    warm_seq: u64,
    _open: Arc<()>,
}

#[derive(Serialize)]
struct Told<'a> {
    commit: &'a Oid,
    tree: &'a Oid,
    wall_ms: u64,
    pack: usize,
    checks: &'a [Vec<String>],
    /// It says {RED} as soon as a check prints an error, and goes on.
    early: bool,
}

/// Why a check the project's row has no command for gets no answer.
pub(crate) const NO_COMMAND: &str = "the project has no command for this check";
/// The line of a room whose check goes on and has said already that it fails.
const RED: &str = "\"red\"";

#[derive(Deserialize)]
struct Said1 {
    code: Option<i32>,
    ms: u64,
    core_ms: u64,
    /// What the runner itself spent on the tests, not the whole wall; 0: not said.
    #[serde(default)]
    tests_ms: u64,
    said: String,
    /// The cores of the box that were free while this was checked.
    #[serde(default)]
    free: Option<f64>,
}

/// What comes back for one question.
enum Heard {
    /// The room goes on.
    Red,
    Room(Line, Said<Vec<Said1>>),
    Jobs(Vec<Proof>),
}

/// By kind of check: how long the newest ones took in a room.
#[derive(Default)]
struct Usual(BTreeMap<&'static str, VecDeque<u64>>);

impl Usual {
    /// So many of a kind are remembered.
    const LAST: usize = 21;

    fn of(log: &Rows, runner: &str) -> Result<Self, Fault> {
        let mut usual = Self::default();
        let is_runner = |r: &str| r.strip_prefix(runner).is_some_and(|on| on.is_empty() || on.starts_with(':'));
        for entry in log.after(0, usize::MAX)? {
            match &entry.event {
                Event::Answered(p) if is_runner(&p.runner) && !matches!(p.answer, Answer::NotAnswered(_)) => {
                    usual.took(&p.check, p.ended_ms.saturating_sub(p.started_ms));
                }
                Event::PassedBatch(b) if is_runner(&b.runner) => {
                    let ms = b.ended_ms.saturating_sub(b.started_ms);
                    for item in b.tests.iter().take(Self::LAST) {
                        usual.took(&Check::Test(item.test.clone()), ms);
                    }
                }
                _ => {}
            }
        }
        Ok(usual)
    }

    fn took(&mut self, check: &Check, ms: u64) {
        let all = self.0.entry(kind(check)).or_default();
        all.push_back(ms);
        if all.len() > Self::LAST {
            all.pop_front();
        }
    }

    /// The middle one. None: there was none yet.
    fn ms(&self, check: &Check) -> Option<u64> {
        let mut all: Vec<u64> = self.0.get(kind(check))?.iter().copied().collect();
        all.sort_unstable();
        all.get(all.len() / 2).copied()
    }
}

fn kind(check: &Check) -> &'static str {
    match check {
        Check::Secrets => "secrets",
        Check::Types(_) => "types",
        Check::Lints => "lints",
        Check::Test(_) => "test",
    }
}

fn held<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(PoisonError::into_inner)
}

/// How often the watch over the job looks.
const LOOK: Duration = Duration::from_millis(200);
/// How long a try waits for a room to spare.
const SPARE_MS: u64 = 20_000;
/// How long a job gets after SIGTERM before SIGKILL ends its process group.
const KILL_AFTER: Duration = Duration::from_millis(10_000);
/// The longest word a caller may say.
const WORD: u64 = 256;

impl Far {
    /// Starts the rooms and does not wait for them.
    pub fn open(conf: Conf, project: project::Now, git: Arc<Merger>, others: Others) -> Result<Arc<Self>, Fault> {
        Self::open_with(conf, project, git, others, KILL_AFTER)
    }

    fn open_with(conf: Conf, project: project::Now, git: Arc<Merger>, others: Others, kill_after: Duration) -> Result<Arc<Self>, Fault> {
        let Others { run: jobs, time, over, log, tell, stands } = others;
        if let Some(f) = conf.follow.filter(|f| f.lowest == 0 || f.lowest > f.highest || f.cores.is_nan() || f.cores <= 0.0) {
            return Err(Fault(format!("rooms.follow needs 1 <= lowest <= highest and cores above 0: {f:?}")));
        }
        let first = conf.follow.map_or(usize::MAX, |f| f.lowest);
        let usual = Mutex::new(Usual::of(&log, &conf.runner)?);
        let said = |e: std::io::Error| Fault(format!("the rooms can not be started: {e}"));
        std::fs::create_dir_all(&conf.dir).map_err(said)?;
        let door = TcpListener::bind(("127.0.0.1", 0)).map_err(said)?;
        let port = door.local_addr().map_err(said)?.port();
        let mut word = [0_u8; 16];
        std::fs::File::open("/dev/urandom").and_then(|mut f| f.read_exact(&mut word)).map_err(said)?; // fail-open-allow: the error goes out
        let word: String = word.iter().map(|b| format!("{b:02x}")).collect();
        let shared = Arc::new(Shared { over, ..Shared::default() });
        let has = Arc::new(Mutex::new(git.head().map_err(Fault)?));
        if conf.idle_ms.is_some() {
            held(&shared.free).wanted_ms = time.now_ms(); // the job starts with the engine, asked or not
        }
        {
            let (shared, word, has, time, idle) = (shared.clone(), word.clone(), has.clone(), time.clone(), conf.idle_ms.is_some());
            std::thread::spawn(move || {
                for call in door.incoming().map_while(Result::ok) {
                    if shared.over.load(Ordering::SeqCst) {
                        return;
                    }
                    let has = held(&has).clone();
                    if let Some(mut line) = greet(call, &word, &has) {
                        let mut free = held(&shared.free);
                        // Counted (`at_once`) under the lock that puts it in line and says it was wanted: a room seen there is both.
                        line._open = free.boxes.entry(line.on.clone()).or_insert_with(|| Site { lines: Arc::default(), open: first, read_ms: 0 }).lines.clone();
                        if !free.shut {
                            if idle {
                                free.wanted_ms = time.now_ms();
                            }
                            free.lines.push_back(line);
                            shared.back.notify_all();
                        }
                    }
                }
            });
        }
        {
            let (shared, conf, git, time) = (shared.clone(), conf.clone(), git.clone(), time.clone());
            std::thread::spawn(move || {
                while !shared.over.load(Ordering::SeqCst) {
                    {
                        let mut free = held(&shared.free);
                        if free.idle(&conf, &*time) {
                            drop(free);
                            std::thread::sleep(LOOK);
                            continue;
                        }
                        if conf.idle_ms.is_some() {
                            free.wanted_ms = time.now_ms();
                        }
                        free.shut = false;
                    }
                    // A head that can not be asked now leaves the one before: the rooms get what they lack with each question.
                    let head = git.head().unwrap_or_else(|_| held(&has).clone());
                    *held(&has) = head.clone();
                    let fill = |a: &String| a.replace("{port}", &port.to_string()).replace("{word}", &word).replace("{commit}", head.as_str());
                    match keep(&conf, conf.start.iter().map(fill), &shared, &*time, kill_after) {
                        // Ended for want of work: who asks next does not wait out `again_ms`.
                        Ok(true) => continue,
                        Ok(false) => {}
                        Err(e) => eprintln!("the rooms' job did not start: {e}"),
                    }
                    let until = Instant::now() + Duration::from_millis(conf.again_ms);
                    while Instant::now() < until && !shared.over.load(Ordering::SeqCst) {
                        std::thread::sleep(LOOK);
                    }
                }
            });
        }
        let prewarm = conf.prewarm;
        Ok(Arc::new(Self { conf, project, git, time, jobs, tell, stands, usual, now: Mutex::default(), second: Mutex::default(), trying: Mutex::default(), shared, n: AtomicU64::new(0), prewarm }))
    }

    fn stopped(&self, stop: Option<&AtomicBool>) -> bool {
        self.shared.over.load(Ordering::SeqCst) || stop.is_some_and(|s| s.load(Ordering::SeqCst))
    }

    /// The next free room when it is this one's turn, or None when there was none by then.
    /// `until_ms: None` takes a room only when one is free at once and never waits.
    fn line(&self, until_ms: Option<u64>, turn: u8, not_on: &BTreeSet<String>, stop: Option<&AtomicBool>, want: Want) -> Option<Line> {
        let mut free = held(&self.shared.free);
        self.age(&mut free);
        free.came += 1;
        let me = (turn, free.came);
        free.wait.insert(me, Waiter { not_on: not_on.clone(), want });
        let line = loop {
            if self.stopped(stop) {
                break None;
            }
            free.lines.retain(|line| !closed(line));
            if let Some(n) = free.of(&me) {
                break free.lines.remove(n);
            }
            if !free.boxes.is_empty() && free.boxes.keys().all(|on| not_on.contains(on)) {
                break None;
            }
            let Some(until_ms) = until_ms else {
                break None;
            };
            let now = self.time.now_ms();
            let left = until_ms.saturating_sub(now);
            if left == 0 {
                break None;
            }
            if self.conf.idle_ms.is_some() {
                free.wanted_ms = now;
            }
            free = self.shared.back.wait_timeout(free, Duration::from_millis(left).min(LOOK)).unwrap_or_else(PoisonError::into_inner).0;
        };
        free.wait.remove(&me);
        drop(free);
        self.shared.back.notify_all();
        line
    }

    /// Swaps a room reserved before `place` was known for a strictly better-matching free room when nobody waits.
    fn swap_better(&self, line: Line, want: &Want, not_on: &BTreeSet<String>) -> Line {
        let mut free = held(&self.shared.free);
        self.age(&mut free);
        if !free.wait.is_empty() {
            return line;
        }
        let cur = want.rank(&line, usize::MAX);
        let best = free
            .lines
            .iter()
            .enumerate()
            .filter(|(_, cand)| {
                !not_on.contains(&cand.on)
                    && (cand.on == line.on || free.boxes.get(&cand.on).is_some_and(|site| free.busy(&cand.on) < site.open))
            })
            .min_by_key(|(pos, cand)| want.rank(cand, *pos));
        let Some((idx, cand)) = best else {
            return line;
        };
        let cand_rank = want.rank(cand, 0);
        if (cand_rank.0, cand_rank.1) >= (cur.0, cur.1) {
            return line;
        }
        let better = free.lines.remove(idx).expect("index came from free.lines");
        free.lines.push_back(line);
        drop(free);
        self.shared.back.notify_all();
        better
    }

    /// Asks one room, once; what it says comes by `tell`. The other end of its line, to end the wait for it, since when it is
    /// asked, and its box.
    fn ask(&self, place: &Place, checks: Vec<Vec<String>>, asks: &[&Ask], not_on: &BTreeSet<String>, mode: &mut Mode, tell: Sender<Heard>) -> Said<(TcpStream, u64, String)> {
        let held_room = usize::from(mode.kept.as_ref().is_some_and(|kept| kept.line.is_some()));
        let (from_ms, _) = *mode.again.get_or_insert_with(|| (self.time.now_ms(), (held(&self.shared.free).lines.len() + held_room).saturating_sub(1)));
        let kept = mode.kept.take();
        let stop = mode.stop.as_deref();
        let wall_ms = asks.iter().map(|ask| ask.wall_ms).max().unwrap_or(0);
        let free_ms = self.conf.free_ms.min(wall_ms);
        let turn = if is_second(asks, not_on) { 0 } else { asks.iter().map(|ask| turn(ask.why)).min().unwrap_or(0) };
        let want = if asks.iter().any(|ask| matches!(ask.check, Check::Types(_))) {
            Want::Types { commit: place.commit.clone(), parent: place.parent.clone() }
        } else {
            Want::Cold
        };
        if mode.track_now && mode.wait_room {
            held(&self.now).insert(place.commit.clone(), "waits for a box".into());
        }
        let until_ms = mode.wait_room.then(|| from_ms.saturating_add(free_ms));
        let mut line = match kept {
            // A try keeps the room it was given: the better one is the next change's.
            Some(kept) if asks.iter().all(|ask| ask.why == For::Try) => kept.line()?,
            Some(kept) => self.swap_better(kept.line()?, &want, not_on),
            None => self.line(until_ms, turn, not_on, stop, want).ok_or_else(|| if mode.wait_room { none_free(free_ms) } else { "no room was free at once".into() })?,
        };
        if self.stopped(stop) {
            self.back(line);
            return Err("the rooms are ending".into());
        }
        if mode.track_now {
            held(&self.now).insert(place.commit.clone(), format!("on {}", line.on));
        }
        let asked_ms = self.time.now_ms();
        let new = format!("{}\n^{}\n", place.commit, line.has);
        let pack = match self.git.run(self.git.command(&["pack-objects", "--quiet", "--revs", "--thin", "--stdout"]), Some(new.as_bytes())) {
            Ok(pack) => pack,
            Err(e) => {
                self.back(line);
                return Err(format!("{} can not be sent to a room: {e}", place.commit));
            }
        };
        if self.stopped(stop) {
            self.back(line);
            return Err("the rooms are ending".into());
        }
        let end = line.say.try_clone().map_err(|e| format!("a room is gone: {e}"))?;
        let left = Duration::from_millis(wall_ms.saturating_sub(asked_ms.saturating_sub(from_ms)));
        let (place, on, early) = (place.clone(), line.on.clone(), mode.early);
        std::thread::spawn(move || {
            let said = talk(&mut line, &place, &checks, &pack, left, early.then_some(&tell));
            let _ = tell.send(Heard::Room(line, said)); // fail-open-allow: nobody waits for it any more, and its line closes
        });
        Ok((end, asked_ms, on))
    }

    /// Asks main's own head on another box while the first one still works. A room there goes back by itself, asked for or not.
    fn look_again(self: &Arc<Self>, ask: &Ask, checks: &[Vec<String>], on: &str) -> Arc<AtomicBool> {
        (self.tell)(&format!("main is said on {on} not to build at {}, and another box is asked at once", ask.place.commit));
        let not_on = BTreeSet::from([on.to_owned()]);
        let stop = Arc::new(AtomicBool::new(false));
        let (far, asked, boxes, checks, off) = (Arc::clone(self), ask.clone(), not_on.clone(), checks.to_vec(), Arc::clone(&stop));
        let mode = Mode { wait_room: false, track_now: false, early: false, stop: Some(off), kept: None, again: None };
        let said = std::thread::spawn(move || far.either(&asked.place, &[&asked], checks, &boxes, mode));
        if let Some(old) = held(&self.second).replace(Second { ask: ask.clone(), not_on, stop: Arc::clone(&stop), said }) {
            old.stop.store(true, Ordering::SeqCst);
            self.shared.back.notify_all();
        }
        stop
    }

    /// Calls off that second box when its answer will never be taken.
    fn cancel_second(&self, stop: &Arc<AtomicBool>) {
        stop.store(true, Ordering::SeqCst);
        self.shared.back.notify_all();
        let _ = held(&self.second).take_if(|s| Arc::ptr_eq(&s.stop, stop));
    }

    /// The answer of that second box, where these ask for it.
    fn seconded(&self, asks: &[&Ask], not_on: &BTreeSet<String>) -> Option<Vec<Proof>> {
        let ask = asks.first().filter(|_| is_second(asks, not_on))?;
        let same = |s: &mut Second| s.ask.place == ask.place && s.ask.check == ask.check && not_on.is_subset(&s.not_on);
        let second = held(&self.second).take_if(same)?;
        second.said.join().ok()
    }

    /// A box that has said nothing for long has its lowest number again.
    fn age(&self, rooms: &mut Rooms) {
        rooms.lines.retain(|line| !closed(line));
        let Some(f) = self.conf.follow else { return };
        for (on, site) in rooms.boxes.iter_mut().filter(|(_, site)| site.open > f.lowest) {
            if self.time.now_ms().saturating_sub(site.read_ms) > self.conf.silent_ms {
                (self.tell)(&format!("rooms on {on}: {} -> {}: nothing was heard of its cores for {} ms", site.open, f.lowest, self.conf.silent_ms));
                site.open = f.lowest;
            }
        }
    }

    /// A room of this box has answered, and said this of its cores. Before it goes back, so that it counts as working.
    fn read_cores(&self, on: &str, free: Option<f64>) {
        // A check of under a second says nothing of the cores: the number stays, and [Self::age] lets it sink.
        let (Some(f), Some(free)) = (self.conf.follow, free) else { return };
        // Asked before the rooms are held: who stands at the door may ask for their number meanwhile.
        let stands = (self.stands)();
        let mut rooms = held(&self.shared.free);
        let (stands, busy, read_ms) = (stands || !rooms.wait.is_empty(), rooms.busy(on), self.time.now_ms());
        let Some(site) = rooms.boxes.get_mut(on) else { return };
        let (old, new) = (site.open, rooms_for(f, site.open, busy, free, stands));
        (site.open, site.read_ms) = (new, read_ms);
        drop(rooms);
        if new != old {
            (self.tell)(&format!("rooms on {on}: {old} -> {new} of {}..{}: {free:.1} cores were free there beside {busy} at work, a room needs {}", f.lowest, f.highest, f.cores));
            self.shared.back.notify_all();
        }
    }

    fn back(&self, line: Line) {
        let mut free = held(&self.shared.free);
        if self.conf.idle_ms.is_some() {
            free.wanted_ms = self.time.now_ms();
        }
        free.lines.push_back(line);
        drop(free);
        self.shared.back.notify_all();
    }

    /// Returns a room without refreshing `wanted_ms`, so background prewarming never delays idle shutdown.
    fn back_quiet(&self, line: Line) {
        let mut free = held(&self.shared.free);
        if !free.shut {
            free.lines.push_back(line);
        }
        drop(free);
        self.shared.back.notify_all();
    }

    /// Returns a room that just passed a type check, marking it warm at `place.commit` and recording the latest target.
    fn back_built(&self, mut line: Line, place: &Place, check: Check) {
        let mut free = held(&self.shared.free);
        if self.conf.idle_ms.is_some() {
            free.wanted_ms = self.time.now_ms();
        }
        free.warm_seq = free.warm_seq.saturating_add(1);
        line.built = Some(place.commit.clone());
        line.warm_seq = free.warm_seq;
        match free.latest_types.as_mut() {
            Some(latest) if latest.place.commit == place.commit => {
                latest.tried.insert(line.on.clone());
            }
            _ => {
                free.latest_types = Some(LatestTypes {
                    place: place.clone(),
                    check,
                    tried: BTreeSet::from([line.on.clone()]),
                });
            }
        }
        free.lines.push_back(line);
        drop(free);
        self.shared.back.notify_all();
    }

    /// Silently warms one idle stale room to the newest passed type-check commit while keeping at least one hot room free.
    fn maybe_prewarm(self: &Arc<Self>) {
        if !self.prewarm || self.stopped(None) || (self.stands)() {
            return;
        }
        let project = (self.project)();
        let (mut line, target, cmd) = {
            let mut free = held(&self.shared.free);
            self.age(&mut free);
            if free.shut || free.idle(&self.conf, &*self.time) || !free.wait.is_empty() || free.prewarming > 0 || free.lines.len() < 2 {
                return;
            }
            let Some(latest) = free.latest_types.as_ref() else {
                return;
            };
            let target = latest.place.clone();
            let check = latest.check.clone();
            if !free.lines.iter().any(|l| l.built.as_ref() == Some(&target.commit)) {
                return;
            }
            let Some(cmd) = project::command(&project, &check, &target) else {
                return;
            };
            let pick = free
                .lines
                .iter()
                .enumerate()
                .filter(|(_, l)| {
                    l.built.as_ref() != Some(&target.commit)
                        && !latest.tried.contains(&l.on)
                        && free.boxes.get(&l.on).is_some_and(|site| free.busy(&l.on) < site.open)
                })
                .filter(|(idx, l)| {
                    free.lines.iter().enumerate().any(|(other_idx, other)| {
                        other_idx != *idx
                            && free.boxes.get(&other.on).is_some_and(|site| {
                                let extra = usize::from(other.on == l.on);
                                free.busy(&other.on) + extra < site.open
                            })
                    })
                })
                .min_by_key(|(pos, l)| (l.warm_seq, *pos))
                .map(|(pos, _)| pos);
            let Some(idx) = pick else {
                return;
            };
            let line = free.lines.remove(idx).expect("index came from free.lines");
            if let Some(latest) = free.latest_types.as_mut() {
                latest.tried.insert(line.on.clone());
            }
            free.prewarming += 1;
            (line, target, cmd)
        };
        let far = Arc::clone(self);
        std::thread::spawn(move || {
            struct PrewarmGuard(Arc<Far>);
            impl Drop for PrewarmGuard {
                fn drop(&mut self) {
                    let mut free = held(&self.0.shared.free);
                    free.prewarming = free.prewarming.saturating_sub(1);
                    drop(free);
                    self.0.shared.back.notify_all();
                }
            }
            let guard = PrewarmGuard(Arc::clone(&far));
            if far.stopped(None) {
                far.back_quiet(line);
                return;
            }
            let new = format!("{}\n^{}\n", target.commit, line.has);
            let Ok(pack) = far.git.run(far.git.command(&["pack-objects", "--quiet", "--revs", "--thin", "--stdout"]), Some(new.as_bytes())) else {
                far.back_quiet(line);
                return;
            };
            if far.stopped(None) {
                far.back_quiet(line);
                return;
            }
            let left = Duration::from_millis(far.conf.silent_ms.min(600_000));
            if let Ok(said) = talk(&mut line, &target, &[cmd], &pack, left, None) {
                if let Some(one) = said.first() {
                    match one.code {
                        Some(0) => {
                            line.has = target.commit.clone();
                            line.built = Some(target.commit.clone());
                            let mut free = held(&far.shared.free);
                            if !free.shut {
                                if free.latest_types.as_ref().is_some_and(|l| l.place.commit == target.commit) {
                                    free.warm_seq = free.warm_seq.saturating_add(1);
                                    line.warm_seq = free.warm_seq;
                                } else {
                                    line.warm_seq = free.warm_seq.saturating_sub(1).max(1);
                                }
                                free.lines.push_back(line);
                            }
                            drop(free);
                            far.shared.back.notify_all();
                            drop(guard);
                            far.maybe_prewarm();
                        }
                        Some(code) if code > 0 && !matches!(code, 125..=127 | 129..) => {
                            line.has = target.commit.clone();
                            line.built = None;
                            line.warm_seq = 0;
                            far.back_quiet(line);
                            drop(guard);
                            far.maybe_prewarm();
                        }
                        _ => {}
                    }
                }
            }
        });
    }

    /// The proofs of what a room said, one for each check, or why that is no answer. Then its line closes, and it calls again by itself.
    /// Each check began when the room was asked: what it took to bring the room from an old commit to this one counts for all.
    fn proofs(self: &Arc<Self>, place: &Place, asks: &[&Ask], asked_ms: u64, mut line: Line, said: Said<Vec<Said1>>) -> Said<Vec<Proof>> {
        let said = said?;
        if said.len() != asks.len() {
            return Err(format!("{} answers to {} checks", said.len(), asks.len()));
        }
        let (now, longest) = (self.time.now_ms(), said.iter().map(|s| s.ms).max().unwrap_or(0));
        let mut proofs = Vec::new();
        let free = said.iter().find_map(|s| s.free);
        for (ask, said) in asks.iter().zip(said) {
            let (job, kept) = self.keep(place, &ask.check, &said.said);
            let answer = match said.code {
                _ if !kept => return Err(format!("what the check said could not be kept in {job}")),
                Some(0) => match project::passed(&(self.project)(), &ask.check, place, &said.said) {
                    Answer::NotAnswered(why) => return Err(why),
                    answer => answer,
                },
                // Not there, not to be run, or ended from outside: the box and not the change.
                Some(code) if code > 0 && !matches!(code, 125..=127 | 129..) => Answer::Failed,
                code => {
                    let last: String = said.said.lines().last().unwrap_or_default().chars().take(200).collect();
                    return Err(format!("a room gave no answer, code {code:?}: {last} ({job})"));
                }
            };
            let ended_ms = now.saturating_sub(longest - said.ms).max(asked_ms);
            proofs.push(Proof { check: ask.check.clone(), place: place.clone(), answer, inputs: None, runner: format!("{}:{}", self.conf.runner, line.on), job, started_ms: asked_ms, ended_ms, core_ms: said.core_ms, tests_ms: said.tests_ms });
        }
        line.has = place.commit.clone();
        self.read_cores(&line.on, free);
        if asks.iter().all(|ask| ask.why == For::Try) {
            // Warm for whoever comes, but built for nothing on main: neither the newest check nor a usual time.
            line.warm_seq = if proofs.iter().all(|p| p.answer == Answer::Passed) { line.warm_seq.max(1) } else { 0 };
            line.built = None;
            self.back(line);
            return Ok(proofs);
        }
        for p in &proofs {
            held(&self.usual).took(&p.check, p.ended_ms - p.started_ms);
        }
        match proofs.iter().find(|p| matches!(p.check, Check::Types(_))) {
            Some(p) if p.answer == Answer::Passed => {
                self.back_built(line, place, p.check.clone());
                self.maybe_prewarm();
            }
            Some(_) => {
                line.built = None;
                line.warm_seq = 0;
                self.back(line);
            }
            None => {
                if line.built.as_ref() != Some(&place.commit) {
                    line.built = None;
                    line.warm_seq = 0;
                }
                self.back(line);
            }
        }
        Ok(proofs)
    }

    /// The boxes these runners are on: a room says "rooms:BOX", a job BOX.
    fn boxes(&self, runners: &BTreeSet<String>) -> BTreeSet<String> {
        runners.iter().filter_map(|r| crate::take_out::box_of(r).map(str::to_owned)).collect()
    }

    fn no_answer(&self, place: &Place, asks: &[&Ask], why: &str) -> Vec<Proof> {
        let now = self.time.now_ms();
        asks.iter().map(|ask| Proof { check: ask.check.clone(), place: place.clone(), answer: Answer::NotAnswered(why.into()), inputs: None, runner: self.conf.runner.clone(), job: String::new(), started_ms: now, ended_ms: now, core_ms: 0 , tests_ms: 0 }).collect()
    }

    /// How long a room may be silent about these checks, which it runs side by side.
    fn silent_ms(&self, asks: &[&Ask]) -> u64 {
        let usual = held(&self.usual);
        let each: Option<Vec<u64>> = asks.iter().map(|ask| usual.ms(&ask.check)).collect();
        each.and_then(|all| all.into_iter().max()).map_or(self.conf.silent_ms, |ms| ms.saturating_mul(2).max(self.conf.free_ms))
    }

    /// Says that these go to the ordinary jobs, and why.
    fn to_jobs(&self, place: &Place, asks: &[&Ask], why: &str, track_now: bool) -> Vec<Ask> {
        let change = asks.iter().find_map(|ask| ask.change.as_ref()).map_or("no change", |c| c.0.as_str());
        (self.tell)(&format!("{change}: {} goes to the ordinary jobs: {why}", place.commit));
        if track_now {
            held(&self.now).insert(place.commit.clone(), "as an ordinary job of fab".into());
        }
        asks.iter().map(|ask| (*ask).clone()).collect()
    }

    fn run_jobs(&self, place: &Place, asks: &[&Ask], why: &str, boxes: &BTreeSet<String>, track_now: bool, stop: Option<&Arc<AtomicBool>>) -> Vec<Proof> {
        if self.stopped(stop.map(Arc::as_ref)) {
            return self.no_answer(place, asks, "the rooms are ending");
        }
        let same = self.to_jobs(place, asks, why, track_now);
        let Some(stop) = stop else {
            return self.jobs.run_until(&same, boxes, &self.shared.over);
        };
        let (done_tx, done_rx) = channel();
        let (jobs, boxes, off) = (self.jobs.clone(), boxes.clone(), Arc::clone(stop));
        std::thread::spawn(move || {
            let _ = done_tx.send(jobs.run_until(&same, &boxes, &off));
        });
        loop {
            if self.shared.over.load(Ordering::SeqCst) {
                stop.store(true, Ordering::SeqCst);
            }
            match done_rx.recv_timeout(LOOK) {
                Ok(proofs) => return proofs,
                Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {}
                Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => return self.no_answer(place, asks, "the rooms are ending"),
            }
        }
    }

    /// A room's answer, or that of the ordinary jobs.
    fn either(self: &Arc<Self>, place: &Place, asks: &[&Ask], checks: Vec<Vec<String>>, boxes: &BTreeSet<String>, mut mode: Mode) -> Vec<Proof> {
        let boxes = boxes.clone();
        let (tell, hear) = channel();
        let (line, asked_ms, on) = match self.ask(place, checks.clone(), asks, &boxes, &mut mode, tell.clone()) {
            Ok(asked) => asked,
            Err(_) if self.stopped(mode.stop.as_deref()) => return self.no_answer(place, asks, "the rooms are ending"),
            Err(why) => return self.run_jobs(place, asks, &why, &boxes, mode.track_now, mode.stop.as_ref()),
        };
        let mut looked: Option<Arc<AtomicBool>> = None;
        let finish = |proofs: Vec<Proof>, looked: Option<Arc<AtomicBool>>| {
            if let Some(second_stop) = looked {
                let keep = !self.stopped(mode.stop.as_deref())
                    && proofs.iter().any(|p| p.answer == Answer::Failed && crate::take_out::box_of(&p.runner) == Some(on.as_str()));
                if !keep {
                    self.cancel_second(&second_stop);
                }
            }
            proofs
        };
        let silent_ms = self.silent_ms(asks);
        let until_ms = self.time.now_ms().saturating_add(silent_ms);
        let first = loop {
            if self.stopped(mode.stop.as_deref()) {
                let _ = line.shutdown(Shutdown::Both); // fail-open-allow: it is gone already
                return finish(self.no_answer(place, asks, "the rooms are ending"), looked);
            }
            match hear.recv_timeout(LOOK) {
                Ok(Heard::Red) => looked = Some(self.look_again(asks[0], &checks, &on)),
                Ok(heard) => break Some(heard),
                Err(_) if self.time.now_ms() >= until_ms => break None,
                Err(_) => {}
            }
        };
        if let Some(Heard::Room(answered, said)) = first {
            drop(line); // else a room whose answer is none could not call again before the jobs end
            // A line that broke with nothing answered is no answer about the change: the next free room is asked.
            match (&said, mode.again, &looked) {
                (Err(why), Some((from_ms, more @ 1..)), None) if closed(&answered) => {
                    (self.tell)(&format!("{}: {why} on {}, and the next free room is asked", place.commit, answered.on));
                    drop(answered);
                    mode.again = Some((from_ms, more - 1));
                    return self.either(place, asks, checks, &boxes, mode);
                }
                _ => {}
            }
            let proofs = self.proofs(place, asks, asked_ms, answered, said).unwrap_or_else(|why| {
                self.run_jobs(place, asks, &why, &boxes, mode.track_now, mode.stop.as_ref())
            });
            return finish(proofs, looked);
        }
        if self.stopped(mode.stop.as_deref()) {
            let _ = line.shutdown(Shutdown::Both); // fail-open-allow: it is gone already
            return finish(self.no_answer(place, asks, "the rooms are ending"), looked);
        }
        let (jobs, same) = (self.jobs.clone(), self.to_jobs(place, asks, &format!("a room has said nothing for {silent_ms} ms, and the first answer counts"), mode.track_now));
        let off = Arc::new(AtomicBool::new(false));
        let late = off.clone();
        std::thread::spawn(move || {
            let _ = tell.send(Heard::Jobs(jobs.run_until(&same, &boxes, &late))); // fail-open-allow: the room was first
        });
        let mut none = self.no_answer(place, asks, "neither a room nor a job answered");
        loop {
            if self.stopped(mode.stop.as_deref()) {
                off.store(true, Ordering::SeqCst);
                let _ = line.shutdown(Shutdown::Both); // fail-open-allow: it is gone already
                return finish(none, looked);
            }
            let heard = match hear.recv_timeout(LOOK) {
                Ok(heard) => heard,
                Err(std::sync::mpsc::RecvTimeoutError::Timeout) => continue,
                Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => break,
            };
            match heard {
                Heard::Red => looked = Some(self.look_again(asks[0], &checks, &on)),
                Heard::Room(answered, said) => {
                    if let Ok(proofs) = self.proofs(place, asks, asked_ms, answered, said) {
                        off.store(true, Ordering::SeqCst);
                        return finish(proofs, looked);
                    }
                    let _ = line.shutdown(Shutdown::Both); // fail-open-allow: it is gone already
                }
                Heard::Jobs(proofs) if proofs.iter().any(|p| matches!(p.answer, Answer::NotAnswered(_))) => none = proofs,
                Heard::Jobs(proofs) => {
                    let _ = line.shutdown(Shutdown::Both); // fail-open-allow: it is gone already
                    return finish(proofs, looked);
                }
            }
        }
        finish(none, looked)
    }

    /// A free room for a try, taken only while nobody waits and another one stays free, where there is more than one. The room
    /// that is warm for main's newest head is the last it takes.
    fn to_spare(&self, place: &Place) -> Option<Line> {
        if (self.stands)() {
            return None;
        }
        let mut free = held(&self.shared.free);
        self.age(&mut free);
        if free.shut || !free.wait.is_empty() {
            return None;
        }
        let opens = |on: &str, taken: usize| free.boxes.get(on).is_some_and(|site| free.busy(on) + taken < site.open);
        let only = free.boxes.values().map(|site| site.lines().min(site.open)).sum::<usize>() == 1;
        let another = |n: usize, on: &str| free.lines.iter().enumerate().any(|(m, l)| m != n && opens(&l.on, usize::from(l.on == on)));
        let newest = free.latest_types.as_ref().map(|l| &l.place.commit);
        let hot = |l: &Line| l.built.as_ref().is_some_and(|built| *built == place.parent || Some(built) == newest);
        let at = free.lines.iter().enumerate()
            .filter(|(n, l)| opens(&l.on, 0) && (only || another(*n, &l.on)))
            .min_by_key(|(n, l)| (hot(l), u64::MAX - l.warm_seq, *n))
            .map(|(n, _)| n)?;
        free.lines.remove(at)
    }

    /// Asks one room by itself, once there is one to spare. What began runs to its end, whoever comes.
    fn try_it(self: &Arc<Self>, ask: &Ask) -> Said<Proof> {
        let checks = vec![project::command(&(self.project)(), &ask.check, &ask.place).ok_or(NO_COMMAND)?];
        let until = self.time.now_ms().saturating_add(SPARE_MS);
        let mut alone = None;
        let line = loop {
            if alone.is_none() {
                alone = match self.trying.try_lock() {
                    Ok(one) => Some(one),
                    Err(TryLockError::Poisoned(one)) => Some(one.into_inner()),
                    Err(TryLockError::WouldBlock) => None,
                };
            }
            if let Some(line) = alone.as_ref().and_then(|_| self.to_spare(&ask.place)) {
                break line;
            }
            if self.stopped(None) || self.time.now_ms() >= until {
                return Err(format!("no room was to spare in {SPARE_MS} ms"));
            }
            std::thread::sleep(LOOK);
        };
        let kept = Kept { far: self.clone(), line: Some(line), free_ms: 0 };
        let mut mode = Mode { wait_room: false, track_now: false, early: false, stop: None, kept: Some(kept), again: None };
        let (tell, hear) = channel();
        let (line, asked_ms, _) = self.ask(&ask.place, checks, &[ask], &BTreeSet::new(), &mut mode, tell)?;
        loop {
            match hear.recv_timeout(LOOK) {
                Ok(Heard::Room(answered, said)) => {
                    drop(line); // else a room whose answer is none could not call again
                    return self.proofs(&ask.place, &[ask], asked_ms, answered, said).map(|mut all| all.remove(0));
                }
                _ if self.stopped(None) => {
                    let _ = line.shutdown(Shutdown::Both); // fail-open-allow: it is gone already
                    return Err("the rooms are ending".into());
                }
                Ok(_) | Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {}
                Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => return Err("a room is gone".into()),
            }
        }
    }

    /// All checks of one place, side by side in one room.
    fn together(self: &Arc<Self>, place: &Place, asks: &[(usize, &Ask)], not_on: &BTreeSet<String>, wait_room: bool, kept: Option<Kept>, stop: Option<Arc<AtomicBool>>) -> Vec<(usize, Proof)> {
        let (mut all, mut known, mut checks) = (Vec::new(), Vec::new(), Vec::new());
        let project = (self.project)();
        for (n, ask) in asks {
            if let Some(command) = project::command(&project, &ask.check, place) {
                known.push((*n, *ask));
                checks.push(command);
            } else {
                let now = self.time.now_ms();
                all.push((*n, Proof { check: ask.check.clone(), place: place.clone(), answer: Answer::NotAnswered(NO_COMMAND.into()), inputs: None, runner: self.conf.runner.clone(), job: String::new(), started_ms: now, ended_ms: now, core_ms: 0 , tests_ms: 0 }));
            }
        }
        if !known.is_empty() {
            let (at, asks): (Vec<usize>, Vec<&Ask>) = known.into_iter().unzip();
            let boxes = self.boxes(not_on);
            let mode = Mode { wait_room: wait_room && !is_second(&asks, &boxes), track_now: true, early: is_main(&asks) && not_on.is_empty(), stop, kept, again: None };
            all.extend(at.into_iter().zip(self.seconded(&asks, &boxes).unwrap_or_else(|| self.either(place, &asks, checks, &boxes, mode))));
            held(&self.now).remove(&place.commit);
        }
        all
    }

    /// `kept` is for the type check, and what is asked beside it of the same place.
    fn asks(self: &Arc<Self>, asks: &[Ask], not_on: &BTreeSet<String>, kept: Option<Kept>) -> Vec<Proof> {
        let all: Mutex<BTreeMap<usize, Proof>> = Mutex::default();
        self.asks_each(asks, not_on, kept, &|batch| {
            held(&all).extend(batch);
            true
        });
        all.into_inner().unwrap_or_else(PoisonError::into_inner).into_values().collect()
    }

    /// Asks each place side by side and hands its answers to `said` as soon as that place finishes, rather than joining
    /// every place first. Returning `false` from `said` calls off the remaining places at once and ignores their results.
    fn asks_each(self: &Arc<Self>, asks: &[Ask], not_on: &BTreeSet<String>, mut kept: Option<Kept>, said: &(dyn Fn(Vec<(usize, Proof)>) -> bool + Sync)) {
        // A lone secret scan (no type check beside it, e.g. a second look after main moved) takes a room only when one is free
        // at once, else it goes to an ordinary job at once instead of waiting behind type checks. Scans asked beside a group's
        // type check stay in the room, or one group would start an urgent job per change.
        let wait_room = !matches!(asks, [ask] if ask.check == Check::Secrets);
        let mut places: Vec<(Place, Vec<(usize, Ask)>)> = Vec::new();
        for (n, ask) in asks.iter().enumerate() {
            match places.iter_mut().find(|(p, _)| *p == ask.place) {
                Some((_, all)) => all.push((n, ask.clone())),
                None => places.push((ask.place.clone(), vec![(n, ask.clone())])),
            }
        }
        if places.is_empty() {
            return;
        }
        let types = places.iter().position(|(_, asks)| asks.iter().any(|(_, ask)| matches!(ask.check, Check::Types(_)))).unwrap_or(0);
        if places.len() == 1 {
            let (place, asks) = places.remove(0);
            let refs: Vec<(usize, &Ask)> = asks.iter().map(|(i, a)| (*i, a)).collect();
            let batch = self.together(&place, &refs, not_on, wait_room, kept, None);
            if !batch.is_empty() {
                let _ = said(batch);
            }
            return;
        }
        let stop = Arc::new(AtomicBool::new(false));
        let (tx, rx) = channel::<Vec<(usize, Proof)>>();
        for (n, (place, asks)) in places.into_iter().enumerate() {
            let far = Arc::clone(self);
            let not_on = not_on.clone();
            let stop = Arc::clone(&stop);
            let tx = tx.clone();
            let kept = if n == types { kept.take() } else { None };
            std::thread::spawn(move || {
                let refs: Vec<(usize, &Ask)> = asks.iter().map(|(i, a)| (*i, a)).collect();
                let batch = far.together(&place, &refs, &not_on, wait_room, kept, Some(Arc::clone(&stop)));
                if !stop.load(Ordering::SeqCst) {
                    let _ = tx.send(batch); // fail-open-allow: the caller already decided and stopped listening
                }
            });
        }
        drop(tx);
        while let Ok(batch) = rx.recv() {
            if stop.load(Ordering::SeqCst) {
                break;
            }
            if !batch.is_empty() && !said(batch) {
                stop.store(true, Ordering::SeqCst);
                self.shared.back.notify_all();
                break;
            }
        }
    }

    fn keep(&self, place: &Place, check: &Check, said: &str) -> (String, bool) {
        let what = kind(check);
        let to = self.conf.dir.join(format!("{}.{what}.{}.txt", place.commit, self.n.fetch_add(1, Ordering::Relaxed)));
        let kept = std::fs::write(&to, said).is_ok();
        (to.display().to_string(), kept)
    }
}

impl Run for Arc<Far> {
    fn run(&self, asks: &[Ask]) -> Vec<Proof> {
        self.run_but(asks, &BTreeSet::new())
    }
    fn one_place(&self) -> bool {
        self.jobs.one_place()
    }
    fn at(&self, commit: &Oid) -> Option<String> {
        held(&self.now).get(commit).cloned()
    }
    /// The rooms that are asked at once, free or not. With none the ordinary jobs are asked, and they have no number.
    fn at_once(&self) -> Option<usize> {
        let mut rooms = held(&self.shared.free);
        self.age(&mut rooms);
        Some(rooms.boxes.values().map(|site| site.lines().min(site.open)).sum()).filter(|n| *n > 0)
    }
    fn room(&self, why: For, wall_ms: u64) -> Option<Box<dyn Room>> {
        Run::at_once(self)?;
        let free_ms = self.conf.free_ms.min(wall_ms);
        let line = self.line(Some(self.time.now_ms().saturating_add(free_ms)), turn(why), &BTreeSet::new(), None, Want::Warm);
        Some(Box::new(Kept { far: self.clone(), line, free_ms }))
    }
    /// Never while no room is there: the ordinary jobs hold up nobody.
    fn full(&self) -> bool {
        let there = self.at_once().is_some();
        let free = held(&self.shared.free);
        let none = free.lines.iter().all(|line| free.boxes.get(&line.on).is_none_or(|site| free.busy(&line.on) >= site.open));
        there && (none || !free.wait.is_empty())
    }
    fn usual_ms(&self, check: &Check) -> Option<u64> {
        held(&self.usual).ms(check)
    }
    fn spare(&self, ask: &Ask) -> Option<Proof> {
        Some(self.try_it(ask).unwrap_or_else(|why| self.no_answer(&ask.place, &[ask], &why).remove(0)))
    }
    /// A room's words are in a file; those of an ordinary job are in its log.
    fn words(&self, proof: &Proof) -> Option<String> {
        if proof.job.starts_with('/') {
            return std::fs::read(&proof.job).ok().map(|said| String::from_utf8_lossy(&said).into_owned()); // fail-open-allow: no words is an answer
        }
        self.jobs.words(proof)
    }
    /// Neither in a room on such a box nor in a job there.
    fn run_but(&self, asks: &[Ask], not_on: &BTreeSet<String>) -> Vec<Proof> {
        self.asks(asks, not_on, None)
    }
    fn run_each(&self, asks: &[Ask], not_on: &BTreeSet<String>, _solo: bool, said: &(dyn Fn(Vec<(usize, Proof)>) -> bool + Sync)) {
        self.asks_each(asks, not_on, None, said);
    }
}

/// The other end has closed this line, on which nothing is being asked. It looks and does not wait.
fn closed(line: &Line) -> bool {
    let look = line.say.set_nonblocking(true).and_then(|()| line.say.peek(&mut [0]));
    let back = line.say.set_nonblocking(false);
    back.is_err() || match look {
        Ok(bytes) => bytes == 0,
        Err(e) => e.kind() != std::io::ErrorKind::WouldBlock,
    }
}

/// Only the question whether main builds.
fn is_main(asks: &[&Ask]) -> bool {
    matches!(asks, [ask] if ask.why == For::Main)
}

/// The same once more on another box, which waits for no place.
fn is_second(asks: &[&Ask], not_on: &BTreeSet<String>) -> bool {
    is_main(asks) && !not_on.is_empty()
}

/// `early`: who is told of the first word that a check fails.
fn talk(line: &mut Line, place: &Place, checks: &[Vec<String>], pack: &[u8], left: Duration, early: Option<&Sender<Heard>>) -> Said<Vec<Said1>> {
    let gone = |e: std::io::Error| format!("a room is gone: {e}");
    let wall_ms = u64::try_from(left.as_millis()).unwrap_or(u64::MAX);
    let mut told = serde_json::to_vec(&Told { commit: &place.commit, tree: &place.tree, wall_ms, pack: pack.len(), checks, early: early.is_some() }).map_err(|e| e.to_string())?;
    told.push(b'\n');
    // A box that is gone says nothing at all, so there is a longest wait for its answer too.
    line.say.set_read_timeout(Some(left + LOOK * 10)).and_then(|()| line.say.set_write_timeout(Some(left + LOOK * 10))).map_err(gone)?;
    line.say.write_all(&told).and_then(|()| line.say.write_all(pack)).and_then(|()| line.say.flush()).map_err(gone)?;
    let mut answer = String::new();
    line.hear.read_line(&mut answer).map_err(gone)?;
    if let Some(early) = early.filter(|_| answer.trim_end() == RED) {
        let _ = early.send(Heard::Red); // fail-open-allow: nobody waits for it any more
        answer.clear();
        line.hear.read_line(&mut answer).map_err(gone)?;
    }
    serde_json::from_str(&answer).map_err(|e| format!("a room is gone: {e}"))
}

/// A caller that says the word, and then a known box, is a room. Unnamed or unknown rooms are refused.
fn greet(call: TcpStream, word: &str, has: &Oid) -> Option<Line> {
    call.set_read_timeout(Some(Duration::from_secs(10))).ok()?;
    call.set_nodelay(true).ok()?;
    let mut hear = BufReader::new(call.try_clone().ok()?);
    let mut said = String::new();
    hear.by_ref().take(WORD).read_line(&mut said).ok()?; // fail-open-allow: a caller that says nothing is no room
    let mut said = said.split_whitespace();
    let ok = said.next() == Some(word);
    let on = said.next().and_then(crate::take_out::box_of)?;
    (ok && said.next().is_none()).then(|| Line { on: on.to_owned(), say: call, hear, has: has.clone(), built: None, warm_seq: 0, _open: Arc::default() })
}

/// Runs the job until it ends by itself or the rooms are not wanted any more. True: it was ended for want of work.
fn keep(conf: &Conf, mut argv: impl Iterator<Item = String>, shared: &Shared, time: &dyn Time, kill_after: Duration) -> std::io::Result<bool> {
    let log = std::fs::OpenOptions::new().create(true).append(true).open(conf.dir.join("rooms.log"))?; // fail-open-allow: the error goes out
    let program = argv.next().unwrap_or_default();
    let mut job = Command::new(program);
    job.args(argv).stdin(Stdio::null()).stdout(log.try_clone()?).stderr(log).process_group(0);
    // Without us it would go on asking for a place.
    proc::configure_pdeathsig_term(&mut job);
    let mut child = job.spawn()?;
    let mut idle = false;
    let mut signaled: Option<Instant> = None;
    while child.try_wait()?.is_none() {
        if !idle {
            let mut free = held(&shared.free);
            if free.idle(conf, time) {
                // Closed under the lock: nobody is given a line whose room is going.
                idle = true;
                free.shut = true;
                free.lines.clear();
            }
        }
        if idle || shared.over.load(Ordering::SeqCst) {
            let first = *signaled.get_or_insert_with(Instant::now);
            let sig = if first.elapsed() >= kill_after { proc::SIGKILL } else { proc::SIGTERM };
            proc::signal_group(i32::try_from(child.id()).unwrap_or(0), sig);
        }
        std::thread::sleep(LOOK);
    }
    Ok(idle)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::enter_merge::Repo;
    use crate::kinds::ChangeId;
    use std::path::Path;
    use std::sync::mpsc::Receiver;

    /// How long a room of a test waits for what must come.
    const PATIENCE: Duration = Duration::from_secs(5);
    const FREE_MS: u64 = 60_000;
    const WALL_MS: u64 = 1_800_000;

    /// Every look at it is so much later.
    struct Clock(AtomicU64, u64);
    impl Time for Clock {
        fn now_ms(&self) -> u64 {
            self.0.fetch_add(self.1, Ordering::SeqCst) + self.1
        }
    }

    /// The ordinary jobs: what they were asked, and when. With lines they say on the first that they were asked,
    /// take until the second closes, and say on the third whether they were called off by then.
    struct Jobs(Arc<Clock>, Mutex<Vec<(u64, Ask)>>, Mutex<Option<Lines>>, Mutex<BTreeSet<String>>);
    type Lines = (Sender<()>, Receiver<()>, Sender<bool>);
    impl Run for Jobs {
        fn run(&self, asks: &[Ask]) -> Vec<Proof> {
            let now = self.0 .0.load(Ordering::SeqCst);
            held(&self.1).extend(asks.iter().map(|a| (now, a.clone())));
            if let Some((asked, ..)) = &*held(&self.2) {
                asked.send(()).unwrap();
            }
            asks.iter().map(|a| Proof { check: a.check.clone(), place: a.place.clone(), answer: Answer::Passed, inputs: None, runner: "a job".into(), job: "j".into(), started_ms: now, ended_ms: now, core_ms: 1 , tests_ms: 0 }).collect()
        }
        fn run_until(&self, asks: &[Ask], not_on: &BTreeSet<String>, off: &AtomicBool) -> Vec<Proof> {
            held(&self.3).extend(not_on.iter().cloned());
            let said = self.run(asks);
            if let Some((_, end, called_off)) = held(&self.2).take() {
                let _ = end.recv();
                let _ = called_off.send(off.load(Ordering::SeqCst));
            }
            said
        }
    }

    struct Toy {
        dir: PathBuf,
        far: Arc<Far>,
        jobs: Arc<Jobs>,
        told: Arc<Mutex<Vec<String>>>,
        head: Oid,
    }
    impl Drop for Toy {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.dir);
        }
    }

    fn git(dir: &Path, args: &[&str]) -> String {
        let out = Command::new("git").current_dir(dir).env("GIT_CONFIG_GLOBAL", "/dev/null").args(["-c", "user.name=toy", "-c", "user.email=toy@example.invalid"]).args(args).output().unwrap();
        assert!(out.status.success(), "git {args:?}: {}", String::from_utf8_lossy(&out.stderr));
        String::from_utf8(out.stdout).unwrap().trim().to_string()
    }

    /// `step`: how much later each look at the clock is. 0: no time goes by, and a room is never called silent.
    fn toy(case: &str, step: u64) -> Toy {
        let dir = std::env::temp_dir().join(format!("land-far-{case}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        git(&dir, &["init", "-q", "-b", "main"]);
        git(&dir, &["commit", "-q", "--allow-empty", "-m", "start"]);
        let head = Oid::try_from(git(&dir, &["rev-parse", "HEAD"])).unwrap();
        let repo = Repo { store: dir.join(".git"), remote: None, trunk: "main".into(), joins: BTreeMap::new(), name: "toy".into(), email: "toy@example.invalid".into(), swaps: 1, guard: None };
        let project: crate::kinds::Project = serde_json::from_value(serde_json::json!({"name": "toy", "url": "/x", "trunk": "main", "secrets": ["look"], "types": ["build"], "test": ["x"], "parts": [], "door_core_ms": 1, "chosen_core_ms": 1})).unwrap();
        let clock = Arc::new(Clock(AtomicU64::new(0), step));
        let jobs = Arc::new(Jobs(clock.clone(), Mutex::default(), Mutex::default(), Mutex::default()));
        let told: Arc<Mutex<Vec<String>>> = Arc::default();
        let tell = told.clone();
        let far = Arc::new(Far {
            conf: Conf { start: Vec::new(), dir: dir.clone(), runner: "rooms".into(), again_ms: 1, free_ms: FREE_MS, silent_ms: 2 * FREE_MS, follow: None, idle_ms: None, prewarm: false },
            project: project::fixed(project),
            git: Arc::new(Merger::new(repo)),
            time: clock,
            jobs: jobs.clone(),
            tell: Box::new(move |what| held(&tell).push(what.into())),
            stands: Box::new(|| false),
            usual: Mutex::default(),
            now: Mutex::default(),
            second: Mutex::default(),
            trying: Mutex::default(),
            shared: Arc::default(),
            n: AtomicU64::new(0),
            prewarm: false,
        });
        Toy { dir, far, jobs, told, head }
    }

    impl Toy {
        /// A free room, and the room's own end of the line.
        fn room(&self) -> TcpStream {
            self.room_on("one")
        }

        /// It calls as scripts/land-room does.
        fn room_on(&self, on: &str) -> TcpStream {
            let door = TcpListener::bind(("127.0.0.1", 0)).unwrap();
            let mut room = TcpStream::connect(door.local_addr().unwrap()).unwrap();
            room.write_all(format!("word {on}\n").as_bytes()).unwrap();
            let site = |on: &str| held(&self.far.shared.free).boxes.entry(on.to_owned()).or_insert_with(|| Site { lines: Arc::default(), open: usize::MAX, read_ms: 0 }).lines.clone();
            let mut line = greet(door.accept().unwrap().0, "word", &self.head).unwrap();
            line._open = site(&line.on);
            held(&self.far.shared.free).lines.push_back(line);
            room
        }

        fn asks(&self) -> [Ask; 2] {
            let place = Place { commit: self.head.clone(), tree: Oid::try_from(git(&self.dir, &["rev-parse", "HEAD^{tree}"])).unwrap(), parent: self.head.clone() };
            [Check::Secrets, Check::Types(vec!["p".into()].into_iter().collect())].map(|check| Ask { check, place: place.clone(), why: For::Door, change: Some(ChangeId("mine".into())), wall_ms: WALL_MS })
        }

        /// Two checks of one change, both passed.
        fn checked(&self) -> Vec<Proof> {
            let asks = self.asks();
            let said = self.far.run(&asks);
            assert!(said.len() == 2 && said.iter().zip(&asks).all(|(p, a)| p.check == a.check && p.answer == Answer::Passed), "{said:?}");
            said
        }

        /// The ordinary jobs were asked both checks, once and soon, and one line says of which change and why.
        fn by_jobs(&self, why: &str) {
            assert!(self.checked().iter().all(|p| p.runner == "a job"));
            let asked = held(&self.jobs.1);
            assert!(asked.len() == 2 && asked.iter().all(|(at, _)| *at <= 10 * FREE_MS), "{asked:?}");
            let told = held(&self.told);
            assert!(told.len() == 1 && told[0].starts_with("mine: ") && told[0].contains(why), "{told:?}");
        }
    }

    /// Hears one question to its end, as scripts/land-room does: the parsed JSON header and pack object count.
    fn question_hdr(room: &mut BufReader<TcpStream>) -> (serde_json::Value, u32) {
        let mut told = String::new();
        room.read_line(&mut told).unwrap();
        let told: serde_json::Value = serde_json::from_str(&told).unwrap();
        let mut pack = vec![0; usize::try_from(told["pack"].as_u64().unwrap()).unwrap()];
        room.read_exact(&mut pack).unwrap();
        (told, u32::from_be_bytes(pack[8..12].try_into().unwrap()))
    }

    /// Hears one question to its end, as scripts/land-room does: of which commit it is, and how many objects came with it.
    fn question(room: &mut BufReader<TcpStream>) -> (String, u32) {
        let (told, count) = question_hdr(room);
        (told["commit"].as_str().unwrap().into(), count)
    }

    /// Says the same of both checks.
    fn answer(room: &mut BufReader<TcpStream>, code: Option<i32>, said: &str) {
        let one = serde_json::json!({"code": code, "ms": 1, "core_ms": 1, "said": said});
        room.get_mut().write_all(format!("{}\n", serde_json::json!([one, one])).as_bytes()).unwrap();
    }

    #[test]
    fn a_room_with_no_word_of_free_cores_leaves_the_number_until_the_silence_bound() {
        let mut toy = toy("noword", 1);
        Arc::get_mut(&mut toy.far).unwrap().conf.follow = Some(Follow { lowest: 1, highest: 4, cores: 5.0 });
        let _room = toy.room();
        let open = || held(&toy.far.shared.free).boxes["one"].open;
        held(&toy.far.shared.free).boxes.get_mut("one").unwrap().open = 3;
        toy.far.read_cores("one", Some(2.0));
        toy.far.read_cores("one", None);
        assert_eq!(open(), 3);
        toy.jobs.0 .0.fetch_add(4 * FREE_MS, Ordering::SeqCst);
        toy.far.age(&mut held(&toy.far.shared.free));
        assert_eq!(open(), 1);
    }

    #[test]
    fn when_a_room_holds_its_line_and_says_nothing_the_ordinary_jobs_answer() {
        let toy = toy("silent", FREE_MS);
        let room = toy.room();
        std::thread::scope(|s| {
            let heard = s.spawn(|| {
                room.set_read_timeout(Some(PATIENCE)).unwrap();
                let mut room = BufReader::new(room);
                question(&mut room);
                room.read_line(&mut String::new())
            });
            toy.by_jobs("a room has said nothing for 120000 ms");
            assert_eq!(heard.join().unwrap().unwrap(), 0, "its line is closed, so it can call again");
        });
        assert!(held(&toy.far.shared.free).lines.is_empty());
    }

    #[test]
    fn a_room_that_answers_before_the_jobs_it_was_slow_for_counts() {
        let toy = toy("late", FREE_MS);
        let room = toy.room();
        let ((asked, hear), (end, ends), (called, off)) = (channel(), channel(), channel());
        *held(&toy.jobs.2) = Some((asked, ends, called));
        std::thread::scope(|s| {
            s.spawn(move || {
                let mut room = BufReader::new(room);
                question(&mut room);
                if hear.recv_timeout(PATIENCE).is_ok() {
                    answer(&mut room, Some(0), "fine");
                }
            });
            assert!(toy.checked().iter().all(|p| p.runner == "rooms:one"));
        });
        drop(end);
        assert_eq!(off.recv(), Ok(true), "the jobs nobody waits for are called off");
        assert_eq!(held(&toy.jobs.1).len(), 2);
        assert_eq!(held(&toy.far.shared.free).lines.len(), 1);
    }

    #[test]
    fn when_a_room_does_not_take_the_commit_the_ordinary_jobs_answer() {
        let toy = toy("refused", 0);
        let room = toy.room();
        std::thread::scope(|s| {
            s.spawn(|| {
                let mut room = BufReader::new(room);
                question(&mut room);
                answer(&mut room, None, "the room does not take this commit: its disk is full");
            });
            toy.by_jobs("the room does not take this commit: its disk is full");
        });
        assert!(held(&toy.far.shared.free).lines.is_empty());
    }

    #[test]
    fn of_three_checks_at_once_two_rooms_take_two_and_the_ordinary_jobs_the_third() {
        let mut toy = toy("three", FREE_MS);
        Arc::get_mut(&mut toy.far).unwrap().conf.silent_ms = u64::MAX;
        let mut rooms = [toy.room(), toy.room()].map(BufReader::new);
        let asks = [0, 1, 2].map(|_| {
            git(&toy.dir, &["commit", "-q", "--allow-empty", "-m", "next"]);
            let commit = Oid::try_from(git(&toy.dir, &["rev-parse", "HEAD"])).unwrap();
            let [ask, _] = toy.asks();
            Ask { place: Place { commit, ..ask.place }, ..ask }
        });
        let (asked, hear) = channel();
        *held(&toy.jobs.2) = Some((asked, channel().1, channel().0));
        let said = std::thread::scope(|s| {
            s.spawn(move || {
                for room in &mut rooms {
                    question(room);
                }
                // Both rooms are taken until the third is asked elsewhere.
                if hear.recv_timeout(PATIENCE).is_ok() {
                    let one = serde_json::json!([{"code": 0, "ms": 1, "core_ms": 1, "said": "fine"}]);
                    rooms.iter_mut().for_each(|room| room.get_mut().write_all(format!("{one}\n").as_bytes()).unwrap());
                }
            });
            toy.far.run(&asks)
        });
        assert!(said.len() == 3 && said.iter().zip(&asks).all(|(p, a)| p.place == a.place && p.answer == Answer::Passed), "{said:?}");
        assert_eq!(said.iter().filter(|p| p.runner == "rooms:one").count(), 2);
        assert_eq!(held(&toy.jobs.1).len(), 1);
        assert_eq!(held(&toy.far.shared.free).lines.len(), 2);
    }

    /// Asked one after the other while no room is there: a test of main's own head, two changes, the head a red change waits
    /// for, whether main builds, and what mends main. With so many rooms they are taken in the right order.
    fn in_line(rooms: usize) {
        let toy = toy(&format!("line{rooms}"), 0);
        let [_, types_ask] = toy.asks();
        let asks = [(For::Behind, None), (For::Door, Some("a")), (For::Door, Some("b")), (For::Door, None), (For::Main, None), (For::Out, None)].map(|(why, change)| {
            git(&toy.dir, &["commit", "-q", "--allow-empty", "-m", "next"]);
            let commit = Oid::try_from(git(&toy.dir, &["rev-parse", "HEAD"])).unwrap();
            Ask { check: types_ask.check.clone(), place: Place { commit, ..types_ask.place.clone() }, why, change: change.map(|c| ChangeId(c.into())), wall_ms: WALL_MS }
        });
        let (heard, hear) = channel();
        std::thread::scope(|s| {
            for (n, ask) in asks.iter().enumerate() {
                let far = &toy.far;
                s.spawn(move || far.run(std::slice::from_ref(ask)));
                crate::testwait::until("it waits for a room", || held(&toy.far.shared.free).wait.len() > n);
            }
            let lines: Vec<TcpStream> = (0..rooms).map(|_| toy.room()).collect();
            let answer: Vec<Sender<()>> = lines.into_iter().enumerate().map(|(n, line)| {
                let (go, wait) = channel();
                let heard = heard.clone();
                s.spawn(move || {
                    let mut room = BufReader::new(line);
                    while wait.recv().is_ok() {
                        heard.send((n, question(&mut room).0)).unwrap();
                        wait.recv().unwrap();
                        let one = serde_json::json!([{"code": 0, "ms": 1, "core_ms": 1, "said": "fine"}]);
                        room.get_mut().write_all(format!("{one}\n").as_bytes()).unwrap();
                    }
                });
                go.send(()).unwrap();
                go
            }).collect();
            toy.far.shared.back.notify_all();
            let right = [5, 4, 1, 2, 3, 0].map(|n: usize| asks[n].place.commit.to_string());
            // The first ones come at once, in any order; then each room that is free again takes the next.
            let first: Vec<(usize, String)> = (0..rooms).map(|_| hear.recv().unwrap()).collect();
            let came: BTreeSet<&String> = first.iter().map(|(_, c)| c).collect();
            let mut wrong = (came != right[..rooms].iter().collect()).then(|| format!("first {came:?}"));
            let mut busy: VecDeque<usize> = first.iter().map(|(n, _)| *n).collect();
            for next in &right[rooms..] {
                let n = busy.pop_front().unwrap();
                answer[n].send(()).unwrap();
                answer[n].send(()).unwrap();
                let (n, commit) = hear.recv().unwrap();
                if commit != *next {
                    wrong.get_or_insert(format!("{commit} before {next}"));
                }
                busy.push_back(n);
            }
            busy.iter().for_each(|n| answer[*n].send(()).unwrap());
            drop(answer);
            assert_eq!(wrong, None);
        });
        assert!(held(&toy.jobs.1).is_empty());
    }

    #[test]
    fn one_room_is_taken_by_arrival_and_by_mains_own_heads_last() {
        in_line(1);
    }

    #[test]
    fn two_rooms_are_taken_by_arrival_and_by_mains_own_heads_last() {
        in_line(2);
    }

    #[test]
    fn a_red_is_looked_at_again_in_a_room_on_another_box_and_with_none_by_a_job_on_another_box() {
        let toy = toy("boxes", 0);
        let ask = |not_on: &[&str]| toy.far.run_but(&toy.asks()[..1], &not_on.iter().map(|on| (*on).to_owned()).collect()).pop().unwrap();
        std::thread::scope(|s| {
            for (on, code) in [("one", 1), ("two", 0)] {
                let room = toy.room_on(on);
                s.spawn(move || {
                    let mut room = BufReader::new(room);
                    while !room.fill_buf().unwrap().is_empty() {
                        question(&mut room);
                        let one = serde_json::json!([{"code": code, "ms": 1, "core_ms": 1, "said": "said"}]);
                        room.get_mut().write_all(format!("{one}\n").as_bytes()).unwrap();
                    }
                });
            }
            // Red in "one"; then the longest free room; then not on "one", where a room was red, or a job.
            let said = [ask(&[]), ask(&[]), ask(&["rooms:one"]), ask(&["one"])].map(|p| (p.runner, p.answer));
            let by_job = std::mem::take(&mut *held(&toy.jobs.1)).len();
            let last = ask(&["rooms:one", "rooms:two"]).runner;
            held(&toy.far.shared.free).lines.clear();
            let two = || ("rooms:two".to_owned(), Answer::Passed);
            assert_eq!(said, [("rooms:one".to_owned(), Answer::Failed), two(), two(), two()]);
            assert_eq!((by_job, last.as_str()), (0, "a job"));
            assert_eq!(*held(&toy.jobs.3), ["one", "two"].map(String::from).into(), "nor there by a job");
        });
    }

    #[test]
    fn a_room_far_behind_main_counts_the_way_to_the_commit_as_time_of_the_check() {
        let mut toy = toy("behind", 0);
        let room = toy.room();
        for _ in 0..20 {
            git(&toy.dir, &["commit", "-q", "--allow-empty", "-m", "next"]);
        }
        toy.head = Oid::try_from(git(&toy.dir, &["rev-parse", "HEAD"])).unwrap();
        let clock = toy.jobs.0.clone();
        let said = std::thread::scope(|s| {
            s.spawn(move || {
                let mut room = BufReader::new(room);
                assert_eq!(question(&mut room).1, 20, "all it lacks");
                clock.0.fetch_add(40_000, Ordering::SeqCst);
                let of = |ms: u64| serde_json::json!({"code": 0, "ms": ms, "core_ms": 1, "said": "fine"});
                room.get_mut().write_all(format!("{}\n", serde_json::json!([of(1000), of(30_000)])).as_bytes()).unwrap();
            });
            toy.checked()
        });
        assert_eq!(said.iter().map(|p| p.ended_ms - p.started_ms).collect::<Vec<_>>(), [11_000, 40_000]);
        assert_eq!(toy.far.usual_ms(&said[1].check), Some(40_000));
        assert!(!toy.far.full(), "the room is free again");
    }

    #[test]
    fn a_room_may_be_silent_for_twice_the_usual_time_of_such_a_check_in_a_room() {
        let toy = toy("usual", 0);
        let [secrets, types] = toy.asks();
        assert_eq!(toy.far.silent_ms(&[&secrets, &types]), 2 * FREE_MS, "nothing is known yet");
        let log = Rows::default();
        for (ask, runner, ms) in [(&secrets, "rooms", 1000), (&types, "rooms:one", 90_000), (&types, "rooms:two", 100_000), (&types, "rooms", 900_000), (&types, "a job", 5)] {
            log.append(1, Event::Answered(Proof { check: ask.check.clone(), place: ask.place.clone(), answer: Answer::Passed, inputs: None, runner: runner.into(), job: "j".into(), started_ms: 7, ended_ms: 7 + ms, core_ms: 1 , tests_ms: 0 })).unwrap();
        }
        *held(&toy.far.usual) = Usual::of(&log, "rooms").unwrap();
        assert_eq!(toy.far.silent_ms(&[&secrets, &types]), 200_000);
        assert_eq!(toy.far.silent_ms(&[&secrets]), FREE_MS, "not after two seconds");
    }

    #[test]
    fn with_no_free_room_the_ordinary_jobs_answer() {
        toy("none", FREE_MS).by_jobs("no room was free in 60000 ms");
    }

    #[test]
    fn when_a_room_is_lost_on_the_way_the_ordinary_jobs_answer() {
        let toy = toy("lost", 0);
        assert_eq!(toy.far.at_once(), None);
        let room = toy.room();
        assert_eq!(toy.far.at_once(), Some(1), "a check is free when a room is");
        std::thread::scope(|s| {
            s.spawn(|| question(&mut BufReader::new(room)));
            toy.by_jobs("a room is gone");
        });
        assert!(held(&toy.far.shared.free).lines.is_empty());
    }

    /// danger: stuck: a line to a room that died sends the change to a cold ordinary job while another room stands free
    #[test]
    fn a_line_that_breaks_gives_the_change_to_the_next_free_room() {
        // Closed while it was free; and closed after it had heard the question and before it said a word.
        for (case, heard) in [("dead_free", false), ("dead_asked", true)] {
            let toy = toy(case, 0);
            let (first, second) = (toy.room_on("one"), toy.room_on("two"));
            std::thread::scope(|s| {
                if heard {
                    s.spawn(move || question(&mut BufReader::new(first)));
                } else {
                    drop(first);
                }
                s.spawn(move || {
                    second.set_read_timeout(Some(PATIENCE)).unwrap();
                    let mut room = BufReader::new(second);
                    question(&mut room);
                    answer(&mut room, Some(0), "fine");
                });
                let said = toy.checked();
                assert!(said.iter().all(|p| p.runner == "rooms:two"), "{case}: {said:?} {:?}", held(&toy.told));
            });
            assert!(held(&toy.jobs.1).is_empty(), "{case}");
        }
    }

    #[test]
    fn with_a_free_room_no_ordinary_job_is_asked() {
        let toy = toy("free", 0);
        let room = toy.room();
        std::thread::scope(|s| {
            s.spawn(|| {
                let mut room = BufReader::new(room);
                question(&mut room);
                answer(&mut room, Some(0), "fine");
            });
            assert!(toy.checked().iter().all(|p| p.runner == "rooms:one"));
        });
        assert!(held(&toy.jobs.1).is_empty() && held(&toy.told).is_empty());
        assert_eq!(held(&toy.far.shared.free).lines.len(), 1);
    }

    /// Far::open_with with a custom shell command and the toy's clock.
    fn with_job_script(toy: &Toy, idle_ms: Option<u64>, start: &str, kill_after: Duration) -> Arc<Far> {
        let script = concat!(env!("CARGO_MANIFEST_DIR"), "/../../../scripts/land-room");
        let mut conf = serde_json::json!({"start": ["sh", "-c", start, "rooms", "{port}", "{word}", toy.dir, script], "dir": toy.dir, "runner": "rooms", "again_ms": 100, "free_ms": FREE_MS, "silent_ms": FREE_MS});
        if let Some(ms) = idle_ms {
            conf["idle_ms"] = ms.into();
        }
        let project = crate::kinds::Project { secrets: vec!["true".into()], types: vec!["true".into()], ..(*(toy.far.project)()).clone() };
        let others = Others { run: toy.jobs.clone(), time: toy.jobs.0.clone(), over: Arc::default(), log: Arc::new(Rows::open(&toy.dir.join("log")).unwrap()), tell: Box::new(|_| {}), stands: Box::new(|| false) };
        let far = Far::open_with(serde_json::from_value(conf).unwrap(), project::fixed(project), toy.far.git.clone(), others, kill_after).unwrap();
        crate::testwait::until("the room has called", || far.at_once() == Some(1));
        far
    }

    /// Far::open with scripts/land-room as its job and the toy's clock; a line in `starts` each time it is started.
    fn with_job(toy: &Toy, idle_ms: Option<u64>) -> Arc<Far> {
        let start = r#"cd "$3" && echo up >>starts && FAB_CACHE_HOME="$3/cache" exec python3 -I "$4" "$1" "$2" 1 1 one"#;
        with_job_script(toy, idle_ms, start, KILL_AFTER)
    }

    /// Reaps any test child process groups left behind if a test fails before shutdown.
    struct KillPids(PathBuf);
    impl Drop for KillPids {
        fn drop(&mut self) {
            if let Ok(text) = std::fs::read_to_string(&self.0) {
                for line in text.lines() {
                    if let Ok(pid) = line.trim().parse::<i32>() {
                        proc::signal_group(pid, proc::SIGKILL);
                    }
                }
            }
        }
    }

    /// The checks were answered by a room, and so often the job was started.
    fn by_a_room(toy: &Toy, far: &Arc<Far>, starts: usize) {
        let said = far.run(&toy.asks());
        assert!(said.len() == 2 && said.iter().all(|p| p.runner == "rooms:one" && p.answer == Answer::Passed), "{said:?}");
        assert_eq!(std::fs::read_to_string(toy.dir.join("starts")).unwrap().lines().count(), starts);
        far.shared.over.store(true, Ordering::SeqCst);
    }

    /// danger: stuck: a closed room that does not open again keeps every later check waiting and then on a cold job
    #[test]
    fn an_idle_job_of_rooms_ends_and_the_next_check_that_waits_starts_it_again() {
        let toy = toy("idle", 0);
        let far = with_job(&toy, Some(FREE_MS));
        toy.jobs.0 .0.fetch_add(FREE_MS, Ordering::SeqCst);
        crate::testwait::until("the idle job's room is gone", || far.at_once().is_none());
        by_a_room(&toy, &far, 2);
    }

    #[test]
    fn with_no_idle_ms_the_job_of_rooms_stays() {
        let toy = toy("stays", 0);
        let far = with_job(&toy, None);
        toy.jobs.0 .0.fetch_add(1000 * FREE_MS, Ordering::SeqCst);
        by_a_room(&toy, &far, 1);
    }

    /// danger: stuck: a slow reopen after idle gets immediately re-killed before a room connects so later checks fall back to cold jobs
    #[test]
    fn reopened_job_gets_fresh_idle_window_after_slow_reopen() {
        let toy = toy("slow_reopen", 0);
        let _kill = KillPids(toy.dir.join("pids"));
        let start = r#"cd "$3"
echo $$ >> pids
echo up >> starts
n=$(wc -l < starts)
if [ "$n" -eq 1 ]; then
    FAB_CACHE_HOME="$3/cache" python3 -I "$4" "$1" "$2" 1 1 one &
    p=$!
    trap 'trap "" TERM' TERM
    wait "$p"
    while [ ! -f allow_exit1 ]; do sleep 0.02; done
    wait "$p"
    exit 0
fi
: > reopened
while [ ! -f allow_connect ]; do sleep 0.02; done
FAB_CACHE_HOME="$3/cache" exec python3 -I "$4" "$1" "$2" 1 1 one"#;
        let far = with_job_script(&toy, Some(FREE_MS), start, KILL_AFTER);
        toy.jobs.0 .0.fetch_add(FREE_MS, Ordering::SeqCst);
        crate::testwait::until("the idle job's room is gone", || far.at_once().is_none());
        let wanted0 = held(&far.shared.free).wanted_ms;
        // Box-excluded, stopped, and zero-time checks must not wake the idle job.
        let excluded = far.run_but(&toy.asks(), &BTreeSet::from(["one".into()]));
        assert!(excluded.iter().all(|p| p.runner == "a job"), "{excluded:?}");
        assert!(far.line(Some(2 * FREE_MS), 0, &BTreeSet::new(), Some(&AtomicBool::new(true)), Want::Warm).is_none());
        assert!(far.line(Some(FREE_MS), 0, &BTreeSet::new(), None, Want::Warm).is_none());
        assert_eq!(held(&far.shared.free).wanted_ms, wanted0, "non-waiting checks must not refresh wanted_ms");
        let asks = toy.asks();
        let said1 = std::thread::scope(|s| {
            let first = s.spawn(|| far.run(&asks));
            crate::testwait::until("waiting check enters line", || held(&far.shared.free).wait.len() == 1);
            // Half the idle window elapses while the old job finishes exiting, then the reopened job starts.
            toy.jobs.0 .0.fetch_add(FREE_MS / 2, Ordering::SeqCst);
            std::fs::write(toy.dir.join("allow_exit1"), b"").unwrap();
            crate::testwait::until("reopened job started", || toy.dir.join("reopened").exists());
            // The waiting check hits free_ms and falls back to ordinary jobs before the reopened room connects.
            toy.jobs.0 .0.fetch_add(FREE_MS / 2, Ordering::SeqCst);
            first.join().unwrap()
        });
        assert!(said1.iter().all(|p| p.runner == "a job"), "{said1:?}");
        let (shut, idle_now) = {
            let free = held(&far.shared.free);
            (free.shut, free.idle(&far.conf, &*far.time))
        };
        assert!(!shut && !idle_now, "reopened job was re-killed before its room connected");
        std::fs::write(toy.dir.join("allow_connect"), b"").unwrap();
        crate::testwait::until("reopened room connected", || far.at_once() == Some(1));
        // Another half idle window elapses after connect (a full idle_ms since spawn): greet() refresh keeps it alive.
        toy.jobs.0 .0.fetch_add(FREE_MS / 2, Ordering::SeqCst);
        assert!(!held(&far.shared.free).idle(&far.conf, &*far.time), "reopened room lost its fresh idle window after connect");
        by_a_room(&toy, &far, 2);
    }

    /// danger: stuck: a room job that ignores SIGTERM during idle shutdown must be escalated to SIGKILL so rooms can reopen
    #[test]
    fn idle_job_ignoring_sigterm_is_killed_and_reopens() {
        let toy = toy("sigterm_ignored", 0);
        let _kill = KillPids(toy.dir.join("pids"));
        let start = r#"trap '' TERM
cd "$3" && echo $$ >> pids && echo up >> starts && FAB_CACHE_HOME="$3/cache" exec python3 -I "$4" "$1" "$2" 1 1 one"#;
        let far = with_job_script(&toy, Some(FREE_MS), start, Duration::from_millis(400));
        toy.jobs.0 .0.fetch_add(FREE_MS, Ordering::SeqCst);
        crate::testwait::until("the idle job's room is gone", || far.at_once().is_none());
        let got = std::thread::scope(|s| {
            let (tx, rx) = channel();
            let asks = toy.asks();
            let far_ref = &far;
            s.spawn(move || {
                let _ = tx.send(far_ref.run(&asks));
            });
            let got = rx.recv_timeout(PATIENCE);
            if got.is_err() {
                far.shared.over.store(true, Ordering::SeqCst);
                far.shared.back.notify_all();
            }
            got
        });
        let said = got.expect("keep() stayed stuck on SIGTERM-ignoring job and never reopened");
        far.shared.over.store(true, Ordering::SeqCst);
        assert!(said.len() == 2 && said.iter().all(|p| p.runner == "rooms:one" && p.answer == Answer::Passed), "{said:?}");
        assert_eq!(std::fs::read_to_string(toy.dir.join("starts")).unwrap().lines().count(), 2);
    }

    #[test]
    fn greet_refuses_unnamed_and_unknown_rooms() {
        let toy = toy("greet", 0);
        let door = TcpListener::bind(("127.0.0.1", 0)).unwrap();
        let say = |hello: &str| {
            let mut room = TcpStream::connect(door.local_addr().unwrap()).unwrap();
            room.write_all(hello.as_bytes()).unwrap();
            greet(door.accept().unwrap().0, "word", &toy.head)
        };
        for bad in ["word\n", "word   \n", "word unknown\n", "word fab\n", "word one two\n", "wrong alpha\n"] {
            assert!(say(bad).is_none(), "expected refusal for {bad:?}");
        }
        let line = say("word alpha\n").expect("named box must be admitted");
        assert_eq!(line.on, "alpha");
    }

    #[test]
    fn either_ends_promptly_and_closes_room_when_over_is_set() {
        let toy = toy("over", 0);
        let room = toy.room();
        let asks = toy.asks();
        let (done_tx, done_rx) = channel();
        let (asked_tx, asked_rx) = channel();
        std::thread::scope(|s| {
            let far = &toy.far;
            s.spawn(move || {
                let _ = done_tx.send(far.run(&asks));
            });
            let room_eof = s.spawn(move || {
                room.set_read_timeout(Some(Duration::from_secs(2))).unwrap();
                let mut room = BufReader::new(room);
                question(&mut room);
                let _ = asked_tx.send(());
                let n = room.read_line(&mut String::new());
                drop(room);
                n
            });
            asked_rx.recv_timeout(PATIENCE).expect("room received question");
            toy.far.shared.over.store(true, Ordering::SeqCst);
            let got = done_rx.recv_timeout(Duration::from_secs(2));
            let eof = room_eof.join().unwrap();
            assert!(got.is_ok(), "either() hung instead of exiting when over was set");
            let proofs = got.unwrap();
            assert!(proofs.iter().all(|p| matches!(p.answer, Answer::NotAnswered(_))), "{proofs:?}");
            assert_eq!(eof.ok(), Some(0), "room socket must be shut down when over is set");
            assert!(held(&toy.jobs.1).is_empty(), "must not start ordinary jobs during shutdown");
        });
    }

    #[test]
    fn lone_scan_goes_to_ordinary_job_at_once_while_rooms_are_busy() {
        let mut toy = toy("lone_busy", 0);
        Arc::get_mut(&mut toy.far).unwrap().conf.silent_ms = u64::MAX;
        let room = toy.room();
        let [_, types_ask] = toy.asks();
        git(&toy.dir, &["commit", "-q", "--allow-empty", "-m", "rescan"]);
        let scan_commit = Oid::try_from(git(&toy.dir, &["rev-parse", "HEAD"])).unwrap();
        let scan_ask = Ask { check: Check::Secrets, place: Place { commit: scan_commit, ..types_ask.place.clone() }, why: For::Door, change: Some(ChangeId("rescan".into())), wall_ms: WALL_MS };
        let ((busy_tx, busy_rx), (release_tx, release_rx), (scan_tx, scan_rx)) = (channel(), channel(), channel());
        let (types_proofs, scan_got) = std::thread::scope(|s| {
            s.spawn(move || {
                let mut room = BufReader::new(room);
                question(&mut room);
                let _ = busy_tx.send(());
                let _ = release_rx.recv();
                let one = serde_json::json!([{"code": 0, "ms": 1, "core_ms": 1, "said": "fine"}]);
                let _ = room.get_mut().write_all(format!("{one}\n").as_bytes());
            });
            let far = &toy.far;
            let types_handle = s.spawn(move || far.run(std::slice::from_ref(&types_ask)));
            busy_rx.recv_timeout(PATIENCE).expect("type check took the room");
            assert!(far.full(), "the only room is taken");
            s.spawn(move || {
                let _ = scan_tx.send(far.run(std::slice::from_ref(&scan_ask)));
            });
            let scan_got = scan_rx.recv_timeout(Duration::from_secs(2));
            let _ = release_tx.send(());
            (types_handle.join().unwrap(), scan_got)
        });
        let scan_proofs = scan_got.expect("lone scan waited for busy room instead of going to ordinary job at once");
        assert!(scan_proofs.len() == 1 && scan_proofs[0].answer == Answer::Passed && scan_proofs[0].runner == "a job", "{scan_proofs:?}");
        assert!(types_proofs.len() == 1 && types_proofs[0].answer == Answer::Passed && types_proofs[0].runner == "rooms:one", "{types_proofs:?}");
        assert_eq!(held(&toy.jobs.1).len(), 1);
        let told = held(&toy.told);
        assert!(told.len() == 1 && told[0].starts_with("rescan: ") && told[0].contains("no room was free at once"), "{told:?}");
        assert_eq!(held(&toy.far.shared.free).lines.len(), 1);
    }

    #[test]
    fn lone_scan_uses_free_room_at_once_without_ordinary_job() {
        let toy = toy("lone_free", 0);
        let room = toy.room();
        let [scan_ask, _] = toy.asks();
        let said = std::thread::scope(|s| {
            s.spawn(move || {
                let mut room = BufReader::new(room);
                question(&mut room);
                let one = serde_json::json!([{"code": 0, "ms": 1, "core_ms": 1, "said": "fine"}]);
                room.get_mut().write_all(format!("{one}\n").as_bytes()).unwrap();
            });
            toy.far.run(std::slice::from_ref(&scan_ask))
        });
        assert!(said.len() == 1 && said[0].answer == Answer::Passed && said[0].runner == "rooms:one", "{said:?}");
        assert!(held(&toy.jobs.1).is_empty() && held(&toy.told).is_empty());
        assert_eq!(held(&toy.far.shared.free).lines.len(), 1);
    }

    #[test]
    fn group_scans_beside_type_check_wait_for_room_instead_of_bursting_jobs() {
        let mut toy = toy("group_room", 0);
        Arc::get_mut(&mut toy.far).unwrap().conf.silent_ms = u64::MAX;
        let room = toy.room();
        let [scan_tpl, types_tpl] = toy.asks();
        let commits: Vec<Oid> = (0..3).map(|n| {
            git(&toy.dir, &["commit", "-q", "--allow-empty", "-m", &format!("g{n}")]);
            Oid::try_from(git(&toy.dir, &["rev-parse", "HEAD"])).unwrap()
        }).collect();
        let top = commits[2].clone();
        let mut asks = vec![Ask { place: Place { commit: top.clone(), ..types_tpl.place.clone() }, ..types_tpl }];
        asks.extend(commits.iter().enumerate().map(|(n, commit)| Ask {
            place: Place { commit: commit.clone(), ..scan_tpl.place.clone() },
            change: Some(ChangeId(format!("g{n}"))),
            ..scan_tpl.clone()
        }));
        let said = std::thread::scope(|s| {
            let far = &toy.far;
            let top = top.to_string();
            s.spawn(move || {
                let mut room = BufReader::new(room);
                for turn in 0..3 {
                    let (commit, _) = question(&mut room);
                    if turn == 0 {
                        crate::testwait::until("group places wait for the room", || held(&far.shared.free).wait.len() == 2);
                    }
                    let count = if commit == top { 2 } else { 1 };
                    let one = serde_json::json!({"code": 0, "ms": 1, "core_ms": 1, "said": "fine"});
                    let replies: Vec<_> = (0..count).map(|_| one.clone()).collect();
                    room.get_mut().write_all(format!("{}\n", serde_json::Value::Array(replies)).as_bytes()).unwrap();
                }
            });
            toy.far.run(&asks)
        });
        assert!(said.len() == 4 && said.iter().all(|p| p.answer == Answer::Passed && p.runner == "rooms:one"), "{said:?}");
        assert!(held(&toy.jobs.1).is_empty() && held(&toy.told).is_empty());
        assert_eq!(held(&toy.far.shared.free).lines.len(), 1);
    }

    /// Answers a single check as passed.
    fn pass_one(room: &mut BufReader<TcpStream>) {
        let one = serde_json::json!([{"code": 0, "ms": 1, "core_ms": 1, "said": "fine"}]);
        room.get_mut().write_all(format!("{one}\n").as_bytes()).unwrap();
    }

    /// Runs a `For::Main` check on room "one" that sends early `"red"`, waits for `second_ready`, snapshots `far.at(commit)`, then answers green.
    fn run_early_red_then_green(toy: &Toy, room1: TcpStream, second_ready: Receiver<()>) -> (Oid, Option<String>) {
        let [_, types_ask] = toy.asks();
        let main_ask = Ask { why: For::Main, change: None, ..types_ask };
        let commit = main_ask.place.commit.clone();
        let (at_during_tx, at_during_rx) = channel();
        let said = std::thread::scope(|s| {
            let far = &toy.far;
            let commit_ref = &commit;
            s.spawn(move || {
                let mut room1 = BufReader::new(room1);
                assert_eq!(question_hdr(&mut room1).0["early"], true);
                room1.get_mut().write_all(b"\"red\"\n").unwrap();
                second_ready.recv_timeout(PATIENCE).expect("second box was asked");
                let _ = at_during_tx.send(far.at(commit_ref));
                pass_one(&mut room1);
            });
            toy.far.run(std::slice::from_ref(&main_ask))
        });
        assert!(said.len() == 1 && said[0].answer == Answer::Passed && said[0].runner == "rooms:one", "{said:?}");
        (commit, at_during_rx.recv().unwrap())
    }

    #[test]
    fn early_red_then_green_stops_second_room_clears_at_and_returns_room() {
        let mut toy = toy("early_green_room", 0);
        Arc::get_mut(&mut toy.far).unwrap().conf.silent_ms = u64::MAX;
        let (room1, room2) = (toy.room_on("one"), toy.room_on("two"));
        let (second_tx, second_rx) = channel();
        let ((commit, at_during), room2_eof) = std::thread::scope(|s| {
            let room2_eof = s.spawn(move || {
                room2.set_read_timeout(Some(Duration::from_secs(2))).unwrap();
                let mut room2 = BufReader::new(room2);
                assert_eq!(question_hdr(&mut room2).0["early"], false);
                let _ = second_tx.send(());
                room2.read_line(&mut String::new())
            });
            // Its end stays open here: a room that closed its line is no free room any more.
            let got = run_early_red_then_green(&toy, room1.try_clone().unwrap(), second_rx);
            (got, room2_eof.join().unwrap())
        });
        assert_eq!(at_during.as_deref(), Some("on one"), "background second must not overwrite at(commit)");
        assert_eq!(room2_eof.ok(), Some(0), "second room must be stopped at once when first box ends green");
        crate::testwait::until("second room line is dropped cleanly", || toy.far.at_once() == Some(1));
        assert_eq!(held(&toy.far.shared.free).lines.len(), 1, "first room came back");
        assert!(toy.far.at(&commit).is_none(), "at(commit) must be empty after green");
        assert!(held(&toy.far.second).is_none(), "second must be cleared after green");
        assert!(held(&toy.jobs.1).is_empty(), "must not fall back to ordinary jobs when stopped");
        let _room2_back = toy.room_on("two");
        assert_eq!(toy.far.at_once(), Some(2));
        assert_eq!(held(&toy.far.shared.free).lines.len(), 2);
    }

    #[test]
    fn early_red_then_green_cancels_second_job_and_keeps_at_empty() {
        let mut toy = toy("early_green_job", 0);
        Arc::get_mut(&mut toy.far).unwrap().conf.silent_ms = u64::MAX;
        let room1 = toy.room_on("one");
        let ((asked, hear), (end, ends), (called, off)) = (channel(), channel(), channel());
        *held(&toy.jobs.2) = Some((asked, ends, called));
        let (commit, at_during) = run_early_red_then_green(&toy, room1, hear);
        assert_eq!(at_during.as_deref(), Some("on one"), "background second job must not overwrite at(commit)");
        assert!(toy.far.at(&commit).is_none(), "at(commit) must be empty after green");
        assert!(held(&toy.far.second).is_none(), "second must be cleared after green");
        drop(end);
        assert_eq!(off.recv_timeout(PATIENCE), Ok(true), "second ordinary job must be called off when first box ends green");
        assert!(toy.far.at(&commit).is_none(), "at(commit) must stay empty after second job exits");
        assert_eq!(held(&toy.far.shared.free).lines.len(), 1);
    }

    #[test]
    fn retry_with_unknown_box_in_not_on_does_not_request_early_red() {
        let toy = toy("unknown_not_on", 0);
        let room = toy.room_on("one");
        let [_, types_ask] = toy.asks();
        let main_ask = Ask { why: For::Main, change: None, ..types_ask };
        let early = std::thread::scope(|s| {
            let early = s.spawn(move || {
                let mut room = BufReader::new(room);
                let hdr = question_hdr(&mut room).0;
                pass_one(&mut room);
                hdr["early"].as_bool()
            });
            let said = toy.far.run_but(std::slice::from_ref(&main_ask), &BTreeSet::from(["fab".to_owned()]));
            assert!(said.len() == 1 && said[0].answer == Answer::Passed, "{said:?}");
            early.join().unwrap()
        });
        assert_eq!(early, Some(false), "retry with non-empty not_on must never arm early red");
    }

    fn commit_on(toy: &Toy, msg: &str) -> Place {
        let parent = Oid::try_from(git(&toy.dir, &["rev-parse", "HEAD"])).unwrap();
        git(&toy.dir, &["commit", "-q", "--allow-empty", "-m", msg]);
        let commit = Oid::try_from(git(&toy.dir, &["rev-parse", "HEAD"])).unwrap();
        let tree = Oid::try_from(git(&toy.dir, &["rev-parse", "HEAD^{tree}"])).unwrap();
        Place { commit, tree, parent }
    }

    #[test]
    fn types_picks_exact_parent_warm_room_over_colder_fifo_room() {
        let toy = toy("warm_parent", 0);
        let p1 = commit_on(&toy, "c1");
        let p2 = commit_on(&toy, "c2");
        let (room1, room2) = (toy.room_on("one"), toy.room_on("two"));
        let [_, tpl] = toy.asks();
        let ask1 = Ask { place: p1.clone(), ..tpl.clone() };
        let ask2 = Ask { place: p2.clone(), ..tpl };
        let (r1, r2) = std::thread::scope(|s| {
            for room in [room1, room2] {
                s.spawn(move || {
                    let mut room = BufReader::new(room);
                    while !room.fill_buf().unwrap().is_empty() {
                        question(&mut room);
                        pass_one(&mut room);
                    }
                });
            }
            let r1 = toy.far.run(std::slice::from_ref(&ask1)).pop().unwrap().runner;
            let r2 = toy.far.run(std::slice::from_ref(&ask2)).pop().unwrap().runner;
            held(&toy.far.shared.free).lines.clear();
            (r1, r2)
        });
        assert_eq!(r1, "rooms:one");
        assert_eq!(r2, "rooms:one", "c2 whose parent is c1 must reuse the warm room already built at c1, not rotate to cold room two");
    }

    #[test]
    fn types_picks_exact_commit_warm_room_over_parent_room() {
        let toy = toy("warm_exact", 0);
        let p1 = commit_on(&toy, "c1");
        let p2 = commit_on(&toy, "c2");
        let (room1, room2) = (toy.room_on("one"), toy.room_on("two"));
        let [_, tpl] = toy.asks();
        let ask1 = Ask { place: p1.clone(), ..tpl.clone() };
        let ask2 = Ask { place: p2.clone(), ..tpl };
        let runner = std::thread::scope(|s| {
            for room in [room1, room2] {
                s.spawn(move || {
                    let mut room = BufReader::new(room);
                    while !room.fill_buf().unwrap().is_empty() {
                        question(&mut room);
                        pass_one(&mut room);
                    }
                });
            }
            // Warm room "one" on c1, and force room "two" onto c2 via not_on=["one"].
            assert_eq!(toy.far.run(std::slice::from_ref(&ask1))[0].runner, "rooms:one");
            assert_eq!(toy.far.run_but(std::slice::from_ref(&ask2), &BTreeSet::from(["one".into()]))[0].runner, "rooms:two");
            // Re-checking c2 must prefer "two" (exact commit built) over "one" (only parent built).
            let got = toy.far.run(std::slice::from_ref(&ask2)).pop().unwrap().runner;
            held(&toy.far.shared.free).lines.clear();
            got
        });
        assert_eq!(runner, "rooms:two", "exact commit match must beat parent match");
    }

    #[test]
    fn lone_secrets_picks_coldest_room_preserving_warm_type_cache() {
        let toy = toy("cold_secrets", 0);
        let p0 = commit_on(&toy, "c0");
        let p1 = commit_on(&toy, "c1");
        let p2 = commit_on(&toy, "c2");
        let (room1, room2) = (toy.room_on("one"), toy.room_on("two"));
        let [scan_tpl, types_tpl] = toy.asks();
        let types1 = Ask { place: p1.clone(), ..types_tpl.clone() };
        let scan0 = Ask { place: p0, ..scan_tpl.clone() };
        let scan2 = Ask { place: p2.clone(), ..scan_tpl };
        let types2 = Ask { place: p2, ..types_tpl };
        let (scan_runner, types2_runner) = std::thread::scope(|s| {
            for room in [room1, room2] {
                s.spawn(move || {
                    let mut room = BufReader::new(room);
                    while !room.fill_buf().unwrap().is_empty() {
                        question(&mut room);
                        pass_one(&mut room);
                    }
                });
            }
            assert_eq!(toy.far.run(std::slice::from_ref(&types1))[0].runner, "rooms:one");
            // Run a scan on "two" so warm room "one" sits at the FRONT of free.lines (FIFO would clobber "one").
            assert_eq!(toy.far.run_but(std::slice::from_ref(&scan0), &BTreeSet::from(["one".into()]))[0].runner, "rooms:two");
            let scan_runner = toy.far.run(std::slice::from_ref(&scan2))[0].runner.clone();
            let types2_runner = toy.far.run(std::slice::from_ref(&types2))[0].runner.clone();
            held(&toy.far.shared.free).lines.clear();
            (scan_runner, types2_runner)
        });
        assert_eq!(scan_runner, "rooms:two", "lone secrets must take cold room instead of clobbering warm type room at front of queue");
        assert_eq!(types2_runner, "rooms:one", "warm room at parent c1 must stay intact for next type check");
    }

    #[test]
    fn kept_room_swaps_to_warmer_exact_parent_room_when_place_is_known() {
        let toy = toy("kept_swap", 0);
        let p1 = commit_on(&toy, "c1");
        let p2 = commit_on(&toy, "c2");
        let (room1, room2) = (toy.room_on("one"), toy.room_on("two"));
        let [_, tpl] = toy.asks();
        let ask1 = Ask { place: p1.clone(), ..tpl.clone() };
        let ask2 = Ask { place: p2.clone(), ..tpl };
        let (warm_started_tx, warm_started_rx) = channel();
        let (warm_go_tx, warm_go_rx) = channel();
        let runner = std::thread::scope(|s| {
            let far = &toy.far;
            s.spawn(move || {
                let mut r1 = BufReader::new(room1);
                let mut first = true;
                while !r1.fill_buf().unwrap().is_empty() {
                    question(&mut r1);
                    if first {
                        first = false;
                        warm_started_tx.send(()).unwrap();
                        warm_go_rx.recv().unwrap();
                    }
                    pass_one(&mut r1);
                }
            });
            s.spawn(move || {
                let mut r2 = BufReader::new(room2);
                while !r2.fill_buf().unwrap().is_empty() {
                    question(&mut r2);
                    pass_one(&mut r2);
                }
            });
            // Start c1 on room "one" and hold it busy while reserving a Kept room (gets cold room "two").
            let h1 = s.spawn(move || far.run(std::slice::from_ref(&ask1)));
            warm_started_rx.recv_timeout(PATIENCE).unwrap();
            let kept = far.room(For::Door, WALL_MS).expect("reserved room two");
            warm_go_tx.send(()).unwrap();
            assert_eq!(h1.join().unwrap()[0].runner, "rooms:one");
            // Now room "one" is free and warm at c1 (parent of c2), while Kept holds cold room "two".
            let got = kept.run(std::slice::from_ref(&ask2)).pop().unwrap().runner;
            held(&toy.far.shared.free).lines.clear();
            got
        });
        assert_eq!(runner, "rooms:one", "Kept room must swap to free exact-parent room once place is known");
    }

    /// danger: stuck: a try takes the last room, or the one that is warm for main's newest head, and the next change waits for it
    #[test]
    fn a_try_has_only_a_room_to_spare_and_leaves_no_trace() {
        let toy = toy("try", 5_000);
        let (head, tried) = (commit_on(&toy, "head"), commit_on(&toy, "tried"));
        let rooms = [toy.room_on("one"), toy.room_on("two")];
        let [_, tpl] = toy.asks();
        let on_main = Ask { place: head.clone(), ..tpl.clone() };
        let ask = Ask { place: tried, why: For::Try, change: None, ..tpl };
        std::thread::scope(|s| {
            for room in rooms {
                s.spawn(move || {
                    let mut room = BufReader::new(room);
                    while !room.fill_buf().unwrap().is_empty() {
                        question(&mut room);
                        pass_one(&mut room);
                    }
                });
            }
            let seen = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                assert_eq!(toy.far.run(std::slice::from_ref(&on_main))[0].runner, "rooms:one");
                let known = || held(&toy.far.usual).0["types"].len();
                assert_eq!(known(), 1);
                let said = toy.far.spare(&ask).unwrap();
                assert!(said.answer == Answer::Passed && said.runner == "rooms:two", "never the one that main's head was built in: {said:?}");
                assert_eq!(known(), 1, "no usual time");
                assert_eq!(held(&toy.far.shared.free).latest_types.as_ref().unwrap().place, head, "nothing is made warm for it");
                assert!(held(&toy.far.shared.free).lines.iter().all(|l| l.built.as_ref() != Some(&ask.place.commit)));

                held(&toy.far.shared.free).wait.insert((2, 99), Waiter { not_on: BTreeSet::new(), want: Want::Warm });
                assert!(toy.far.to_spare(&ask.place).is_none(), "somebody waits");
                held(&toy.far.shared.free).wait.clear();
                let one = toy.far.trying.lock().unwrap();
                let not = |said: Proof| matches!(said.answer, Answer::NotAnswered(why) if why.contains("no room was to spare"));
                assert!(not(toy.far.spare(&ask).unwrap()), "one at a time");
                drop(one);
                let at_work = toy.far.line(None, 2, &BTreeSet::new(), None, Want::Warm).unwrap();
                assert!(not(toy.far.spare(&ask).unwrap()), "the last free room is the next change's");
                toy.far.back(at_work);
                assert!(held(&toy.jobs.1).is_empty(), "it is no ordinary job");
            }));
            held(&toy.far.shared.free).lines.clear();
            seen.unwrap_or_else(|why| std::panic::resume_unwind(why));
        });
    }

    #[test]
    fn stale_idle_room_prewarms_in_background_without_delaying_idle_or_retrying_failures() {
        let mut toy = toy("prewarm", 0);
        {
            let far = Arc::get_mut(&mut toy.far).unwrap();
            far.prewarm = true;
            far.conf.idle_ms = Some(FREE_MS);
        }
        let p1 = commit_on(&toy, "c1");
        let (room1, room2, room3) = (toy.room_on("one"), toy.room_on("two"), toy.room_on("three"));
        let [_, tpl] = toy.asks();
        let ask1 = Ask { place: p1.clone(), ..tpl };
        let (r2_tx, r2_rx) = channel();
        let (r3_tx, r3_rx) = channel();
        std::thread::scope(|s| {
            s.spawn(move || {
                let mut r1 = BufReader::new(room1);
                while !r1.fill_buf().unwrap().is_empty() {
                    question(&mut r1);
                    pass_one(&mut r1);
                }
            });
            s.spawn(move || {
                let mut r2 = BufReader::new(room2);
                while !r2.fill_buf().unwrap().is_empty() {
                    let (commit, objs) = question(&mut r2);
                    let _ = r2_tx.send((commit, objs));
                    pass_one(&mut r2);
                }
            });
            s.spawn(move || {
                let mut r3 = BufReader::new(room3);
                while !r3.fill_buf().unwrap().is_empty() {
                    let (commit, _) = question(&mut r3);
                    let _ = r3_tx.send(commit);
                    // Simulate a transient compile failure on box three: must not retry in a loop.
                    let one = serde_json::json!([{"code": 1, "ms": 1, "core_ms": 1, "said": "fail"}]);
                    r3.get_mut().write_all(format!("{one}\n").as_bytes()).unwrap();
                }
            });
            let wanted_before = {
                toy.jobs.0 .0.store(1_000, Ordering::SeqCst);
                let said = toy.far.run(std::slice::from_ref(&ask1));
                assert_eq!(said[0].runner, "rooms:one");
                held(&toy.far.shared.free).wanted_ms
            };
            // Advance clock slightly while prewarm runs on two (succeeds) and three (fails once, no retry).
            toy.jobs.0 .0.store(5_000, Ordering::SeqCst);
            let (warmed_commit, _) = r2_rx.recv_timeout(PATIENCE).expect("room two received background prewarm");
            assert_eq!(warmed_commit, p1.commit.as_str());
            let failed_commit = r3_rx.recv_timeout(PATIENCE).expect("room three received background prewarm");
            assert_eq!(failed_commit, p1.commit.as_str());
            crate::testwait::until("both prewarms finished and rooms returned", || {
                let free = held(&toy.far.shared.free);
                free.prewarming == 0 && free.lines.len() == 3
            });
            assert_eq!(held(&toy.far.shared.free).wanted_ms, wanted_before, "prewarm must not refresh wanted_ms");
            assert!(r3_rx.try_recv().is_err(), "failed box three must not be prewarmed again for the same commit");
            // Asking c1 excluding box one now hits prewarmed room two with 0 new git objects!
            let said2 = toy.far.run_but(std::slice::from_ref(&ask1), &BTreeSet::from(["one".into()]));
            assert_eq!(said2[0].runner, "rooms:two");
            let (reused_commit, reused_objs) = r2_rx.recv_timeout(PATIENCE).unwrap();
            assert_eq!(reused_commit, p1.commit.as_str());
            assert_eq!(reused_objs, 0, "prewarmed room two already has commit c1");
            held(&toy.far.shared.free).lines.clear();
        });
    }

    /// danger: stuck: a slow place in Far::run_each holds back an already-deciding fast place and is not called off.
    #[test]
    fn run_each_delivers_fast_place_first_and_calls_off_slow_neighbour() {
        let toy = toy("run_each", 0);
        let (p1, p2) = (commit_on(&toy, "fast"), commit_on(&toy, "slow"));
        let asks = vec![
            Ask { check: Check::Types(["app".into()].into()), place: p1.clone(), why: For::Blame, change: None, wall_ms: WALL_MS },
            Ask { check: Check::Types(["app".into()].into()), place: p2.clone(), why: For::Blame, change: None, wall_ms: WALL_MS },
        ];
        let room1 = toy.room_on("one");
        let room2 = toy.room_on("two");
        let slow_cancelled = Arc::new(AtomicBool::new(false));
        let both_asked = Arc::new(std::sync::Barrier::new(2));
        let (heard_tx, heard_rx) = channel();
        std::thread::scope(|s| {
            // Both rooms wait at the barrier once each has received its question, guaranteeing both are in flight when `p1` answers fast.
            let p1_fast = p1.commit.clone();
            let handle_room = |mut stream: TcpStream, is_fast_commit: Oid, cancelled: Arc<AtomicBool>, barrier: Arc<std::sync::Barrier>| {
                let mut reader = BufReader::new(stream.try_clone().unwrap());
                let (commit, _) = question(&mut reader);
                barrier.wait();
                if commit == is_fast_commit.as_str() {
                    let one = serde_json::json!([{"code": 0, "ms": 1, "core_ms": 1, "said": "ok"}]);
                    let _ = stream.write_all(format!("{one}\n").as_bytes());
                } else {
                    // Slow neighbour: wait until the room TCP connection is shut down (called off).
                    let _ = stream.set_read_timeout(Some(PATIENCE));
                    let mut buf = [0u8; 16];
                    if matches!(stream.read(&mut buf), Ok(0) | Err(_)) {
                        cancelled.store(true, Ordering::SeqCst);
                    }
                }
            };
            let (c1, b1, p1_a) = (Arc::clone(&slow_cancelled), Arc::clone(&both_asked), p1_fast.clone());
            s.spawn(move || handle_room(room1, p1_a, c1, b1));
            let (c2, b2) = (Arc::clone(&slow_cancelled), Arc::clone(&both_asked));
            s.spawn(move || handle_room(room2, p1_fast, c2, b2));

            let delivered = Mutex::new(Vec::new());
            toy.far.run_each(&asks, &BTreeSet::new(), true, &|batch| {
                let mut got = held(&delivered);
                got.extend(batch.iter().map(|(i, p)| (*i, p.place.commit.clone(), p.answer.clone())));
                let _ = heard_tx.send(got.len());
                // Decide immediately on the first answer and call off the slow neighbour.
                false
            });
            assert_eq!(heard_rx.recv_timeout(PATIENCE).unwrap(), 1);
            let got = held(&delivered).clone();
            assert_eq!(got, vec![(0, p1.commit.clone(), Answer::Passed)], "only the fast place should be delivered");
            crate::testwait::until("slow room connection shut down", || slow_cancelled.load(Ordering::SeqCst));
            held(&toy.far.shared.free).lines.clear();
        });
    }
}
