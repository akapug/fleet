//! The core of `enter`: a change is merged onto the head in memory and becomes main by compare-and-swap.
//!
//! One `git merge-tree` stays open per repository: a merge writes a tree into the object store and touches no worktree.
//! Between merge and swap stands one call, `Before::pass`, outside every lock: a change waits there for its own type check
//! and for nothing of another change. The loser of a swap merges again onto the new head, and its pass still counts there
//! when `Before::counts` says so. One whose pass was lost is checked again and holds nobody back meanwhile; with its new pass it
//! gets a turn: until it is in or out, nobody goes in before it who touches what it touches. All others go on.
//!
//! Its look (`Before::scan`) is of one merge, and another that lands can make it owe a new one. Those that have passed and wait
//! stand one on another for that, in the order of their turns, and are looked at there side by side. Who goes in after one that
//! its look depends on (`Before::crosses`) waits for it, and stands in the line right behind it: one push brings them all.
//!
//! A check that takes longer than the time between two landings would so never count. After `road_after` lost passes a change
//! has the road: until it is in or out, or its time is over, nobody else goes in. A take-out waits for none of this.
//!
//! Those that count only on the exact tree would each start the others over. They stand in a chain: each is merged onto the one
//! before it and checked there, all at once, and goes in right behind it. The road is the chain's, with one time for all of it;
//! then all go in that waited. Where one drops out, those on top of it are checked again.
//!
//! `Repo` comes from the project's settings. An answer that Git did not give is `Unknown`: never clean, never a conflict.

use crate::enter::{history, squash};
use crate::kinds::{held, Fault, Oid, Place};
use crate::seams::Road;
use fleetd_infra::child;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet, HashSet};
use std::io::{BufRead, BufReader, Write};
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicU8, Ordering};
#[cfg(test)]
use std::sync::atomic::AtomicUsize;
use std::sync::mpsc::{channel, Receiver, RecvTimeoutError};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant};

mod join;
mod line;
mod memory;
pub(crate) use memory::Asked;
pub use join::{Join, Json};
pub use line::Passing;
pub(crate) use line::{Push, Sent};

/// What became of one that had passed with others ([Merger::join_all]).
pub(crate) enum Stood {
    In(Merged),
    /// It does not go onto main as it is now, or its pass does not count there.
    Clashes,
    /// It was checked on top of one that is not in.
    OnOne,
    Unknown(String),
}

/// One that passed with others and is not on main: what it touches, its commit, and whether nobody is apart from it.
#[derive(Clone)]
pub(crate) struct Gone {
    pub paths: BTreeSet<String>,
    pub tip: Oid,
    pub whole: bool,
}

/// One repository, as its project's settings give it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Repo {
    /// A bare repository of our own, which holds the tips and where merges are written.
    pub store: PathBuf,
    /// Where main lives. None: in `store` itself.
    #[serde(default)]
    pub remote: Option<String>,
    pub trunk: String,
    /// Path patterns (`*` within a folder, `**` across folders) and how such a file is joined.
    #[serde(default)]
    pub joins: BTreeMap<String, Join>,
    /// Who commits the merge. Both empty: the author of the change.
    pub name: String,
    pub email: String,
    /// So many swaps may be lost before the answer is `Unknown`.
    pub swaps: u32,
    /// The folder with the Git hook `pre-push` that sees everything before it leaves this machine. Our store has none itself.
    #[serde(default)]
    pub guard: Option<PathBuf>,
}

/// What is to be merged onto the head.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Take {
    pub tip: Oid,
    /// Merge over this commit and not over the one history gives. A change that was taken out and comes back needs it (the
    /// head it was first made on): its old commits are still behind main, so Git would take them for landed and drop them.
    /// Taking a landed merge M out is `over` M with `tip` M's first parent.
    pub over: Option<Oid>,
    /// Whether the tip becomes a parent. Not when a change is taken out.
    pub joins_history: bool,
    pub message: String,
}

/// A clean merge that is not on main yet.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Merged {
    pub place: Place,
    /// Every path that differs from the head.
    pub paths: BTreeSet<String>,
    /// Generated files both sides changed: the head's copy stands and must be made again.
    pub stale: BTreeSet<String>,
    /// Where a rule chose between two values, and which it took: `file: place: value, why`.
    pub chosen: Vec<String>,
}

/// Each path as Git knows it, and what a rule of the project said of the file, such as the key both sides changed. Else nothing.
pub type Clashes = BTreeMap<String, String>;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Merge {
    Clean(Merged),
    Conflict(Clashes),
    /// The head already holds all of it.
    AlreadyIn,
    Unknown(String),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Pass {
    Yes,
    /// As this commit, and it is on main already: it went in with others that were checked with it.
    In(Box<Merged>),
    /// Nothing was asked: it is merged onto the head once more.
    Again,
    /// It passed as this merge, checked with others, and goes on main by itself.
    On(Box<Merged>),
    Red(String),
    Unknown(String),
}

/// What stands between merge and swap.
pub trait Before: Send + Sync {
    /// Called as soon as the tree is there. The type check answers here, and nothing is built for this change alone. Only a
    /// change that is read first also waits here for its chosen tests.
    fn pass(&self, merged: &Merged) -> Pass;
    /// The same for one that nobody stands on and that stands on nobody: it may be checked with others that wait.
    fn pass_with_others(&self, merged: &Merged) -> Pass {
        self.pass(merged)
    }
    /// Its way to main, if it has had one since it passed.
    fn way(&self) -> Option<Passing<'_>> {
        None
    }
    /// Whether `merged` and what others changed (`theirs`) touch nothing of each other. No, unless the project can say so.
    fn apart(&self, _merged: &Merged, _theirs: &BTreeSet<String>) -> bool {
        false
    }
    /// Whether this commit changed the project's part graph itself; if it drops out, nothing in the group is apart from it.
    fn changes_parts(&self, _was: &Merged) -> bool {
        false
    }
    /// Whether this goes before every other: a take-out does, because main is red until it is in. What touches the same waits.
    fn first(&self) -> bool {
        false
    }

    /// Whether it is not to be pushed yet, however far it is.
    fn held_back(&self) -> bool {
        false
    }

    /// Returns when [Self::held_back] no longer says so. It holds no turn and is not on its way meanwhile.
    fn wait_out(&self) {}
    /// Whether this change waits for one that has a turn and changes `theirs`.
    fn stands_back(&self, merged: &Merged, theirs: &BTreeSet<String>) -> bool {
        !theirs.is_disjoint(&merged.paths) || !self.apart(merged, theirs)
    }
    /// The same between two that have passed and wait only for a look and the push: whether one of them would take away what the
    /// look at the other said. No less than [Self::stands_back], unless the project says that a pass counts on a newer head.
    fn crosses(&self, merged: &Merged, theirs: &BTreeSet<String>) -> bool {
        self.stands_back(merged, theirs)
    }
    /// So many that have passed are looked at at once. None: all that wait.
    fn looks_at_once(&self) -> Option<usize> {
        None
    }
    /// Whether the pass of `was` still counts for `next`, the same change on a newer head, after others changed `theirs`.
    /// `strange`: it brings what no check of it has seen, and not by the lines of others in a file that both change.
    fn counts(&self, was: &Merged, next: &Merged, theirs: &BTreeSet<String>, strange: bool) -> bool {
        !strange && next.paths == was.paths && next.paths.is_disjoint(theirs) && self.apart(next, theirs)
    }
    /// Whether its pass counts on no tree but the one it was checked on. Then it stands in the chain from the start.
    fn exact(&self, _merged: &Merged) -> bool {
        false
    }
    /// How often this very commit has lost its pass before now.
    fn lost(&self) -> u32 {
        0
    }
    /// Whose change this is, for those who wait behind it.
    fn name(&self) -> String {
        String::new()
    }
    /// Called when it begins to wait for this one.
    fn behind(&self, _who: &str, _take_out: bool) {}
    /// Called when that wait is over.
    fn waited(&self, _who: &str, _ms: u64) {}
    /// The longest that this change may have the road.
    fn road_ms(&self) -> u64 {
        0
    }
    /// Asked when the merge that would go in holds what nobody has looked at yet: its secrets, before main has it.
    fn scan(&self, _merged: &Merged) -> Pass {
        Pass::Yes
    }
    /// Whether `theirs` (paths changed on main since a previous scan) may have changed the scan rules, patterns, or allow
    /// list so that a prior scan can no longer certify the change without re-running `scan`.
    fn scan_changed(&self, _theirs: &BTreeSet<String>) -> bool {
        false
    }
    /// Whether a clean 3-way re-merge of `paths` whose added lines were already scanned (after `theirs` landed on main)
    /// still needs `scan` to run again on the merged blob. True by default (fail closed for whole-file checks).
    fn rescan_same_lines(&self, _paths: &BTreeSet<String>, _theirs: &BTreeSet<String>) -> bool {
        true
    }
    /// A time-limited pass may expire even without a move of main. Recheck outside the line lock.
    fn expired(&self, _merged: &Merged) -> Result<bool, String> {
        Ok(false)
    }
    /// Whether this change has been superseded (e.g., an innocent put-back whose author entered a newer commit)
    /// and must not be pushed to main. Checked under the line lock right before merging/pushing onto `head`.
    fn superseded(&self, _head: &Oid) -> Result<bool, String> {
        Ok(false)
    }
    /// Called right before each try to make it main.
    fn going(&self, _merged: &Merged) {}
    /// What makes it main in place of our push. It goes alone, onto main itself, and nobody else moves main meanwhile.
    fn call(&self) -> Option<&dyn Call> {
        None
    }
}

/// Another hand that makes a merge main: a forge, for its own pull request.
pub trait Call: Send + Sync {
    /// An error: nobody knows whether it is main.
    fn call(&self, merged: &Merged) -> Said<Called>;
}

pub enum Called {
    /// As this commit, which is not the one that was merged here.
    In(Merged),
    /// Main is another one, and nothing was done.
    Again,
    /// Whoever was asked says why.
    Red,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Went {
    /// On main, after so many lost swaps and so long behind the turns of others.
    In { merged: Merged, lost: u32, behind: Behind },
    Conflict(Clashes),
    AlreadyIn,
    Red(String),
    /// The project's own pre-push refuses this change, in these words. Asking again would get the same.
    Refused(String),
    /// Nobody's fault and no verdict. Main may be asked again.
    Unknown(String),
}

pub type Said<T> = Result<T, String>;

struct NoCheck;

impl Before for NoCheck {
    fn pass(&self, _: &Merged) -> Pass {
        Pass::Yes
    }
}

/// `fleet land merge`: what the way in would answer for this tip now, on the code that lands.
pub fn say(repo: &Path, tip: &str) -> Result<Vec<String>, Fault> {
    rehearse(repo, tip).map_err(Fault)
}

fn rehearse(repo: &Path, tip: &str) -> Said<Vec<String>> {
    // fail-open-allow: the error is the answer (this crate has no fleetd-infra)
    let text = std::fs::read(repo).map_err(|e| format!("{}: {e}", repo.display()))?;
    let real = Merger::new(serde_json::from_slice(&text).map_err(|e| format!("{}: {e}", repo.display()))?);
    let take = Take { tip: oid(tip)?, over: None, joins_history: true, message: format!("merge {tip}") };
    let head = real.head()?;
    let trunk = format!("land-trial-{}-{tip}", std::process::id());
    let trial = Merger::new(Repo { remote: None, trunk: trunk.clone(), ..real.repo.clone() });
    trial.git(&["update-ref", &format!("refs/heads/{trunk}"), head.as_str()])?;
    let went = trial.enter(&take, &NoCheck);
    trial.git(&["update-ref", "-d", &format!("refs/heads/{trunk}")])?;
    Ok(vec![match went {
        Went::In { merged: m, .. } => format!("clean onto {head}: tree {}, {} paths, to be made again: {:?}, chosen: {:?}", m.place.tree, m.paths.len(), m.stale, m.chosen),
        Went::Conflict(paths) => format!("conflict onto {head}: {paths:?}"),
        Went::AlreadyIn => format!("already in: {head} holds all of it"),
        Went::Red(why) | Went::Refused(why) | Went::Unknown(why) => return Err(why),
    }])
}

/// Set to 1 for the hooks when they are only asked, by a dry run from the author's folder ([Merger::hook_says]). The installed
/// pre-push reads it: it turns away a push by hand to the landing system's own folder, and this is none.
pub const ONLY_ASKS: &str = "FLEET_LAND_ONLY_ASKS";

/// Stands in each line with which Fleet's pre-push refuses for one cause alone: it could not read who can see the remote. The hook
/// prints it and [only_blind] reads it, both from here.
pub const BLIND: &str = "[who can see the remote: not read]";

/// Whether that is all these words of a hook refuse for: each line that refuses has the mark. A hook installed by a release that did
/// not know the mark prints none, and its no stays the no it always was.
pub fn only_blind(said: &str) -> bool {
    let mut refuses = said.lines().filter(|l| l.contains("REFUSED")).peekable();
    refuses.peek().is_some() && refuses.all(|l| l.contains(BLIND))
}

/// The words by which main is refused where people keep it, None where it may move, or why that is not known: then it stays too.
pub type Keeps = dyn Fn() -> Result<Option<String>, String> + Send + Sync;

pub struct Merger {
    repo: Repo,
    /// A git that says nothing for so long is ended and the answer is `Unknown`: every other change waits behind it. The
    /// longest answer measured on a busy box is under a second; a first fetch takes longer.
    pub limit: Duration,
    /// Clock of its own for asking where main stands (`ls-remote`, normally under a second), retried once on timeout.
    pub head_limit: Duration,
    /// The startup ask of the merge-tree has this long for its first word: a git that answers `--stdin` a line at a
    /// time answers a merge of a commit with itself well inside it; one that answers only at the end of its input never does.
    pub merge_probe: Duration,
    git: Mutex<Option<Open>>,
    look: Mutex<Option<Look>>,
    history: Mutex<memory::History>,
    /// The last main whose every object was seen in the store, where a git was killed in it ([Self::whole]).
    whole: Mutex<Option<Oid>>,
    temp: AtomicU64,
    /// Whether `git merge-tree --stdin` was found to answer only when its input ends: then each merge is a process of its own.
    merge_eof: AtomicBool,
    /// `git merge-tree --attr-source`, which Git 2.41 added: 0 unasked, 1 it knows it, 2 it does not.
    attr_git: AtomicU8,
    lines: line::Lines,
    /// The pushes since the last time somebody took them to write them down.
    pushes: Mutex<Vec<Push>>,
    turns: Mutex<Turns>,
    gone: Condvar,
    /// Held while one that has passed is merged on top of those before it, so that the next one sees it there.
    stacks: Mutex<()>,
    looks: Mutex<Looks>,
    looked: Condvar,
    /// Who has passed is looked at only after those before it, one after the other ([crate::enter::Looks::wait]).
    pub looks_wait: bool,
    /// After so many lost passes a change has the road. 0: never, and it keeps its turn after [KEEPS_ITS_TURN].
    pub road_after: u32,
    /// A landing has no second parent: the change's tip is not on main ([crate::kinds::Commits::Squash]).
    pub squash: bool,
    /// Whether people keep this main, asked anew before each push of it. None: nobody asks.
    pub keeps: Option<Arc<Keeps>>,
    noting: Mutex<()>,
    #[cfg(test)]
    pub(crate) squashed_calls: AtomicUsize,
    /// How often a git was started and waited for.
    #[cfg(test)]
    pub(crate) started: AtomicUsize,
    /// How often `head()` queried the remote or trunk ref.
    #[cfg(test)]
    pub(crate) head_calls: AtomicUsize,
    /// A stand-in git, in tests only.
    #[cfg(test)]
    pub(crate) git_bin: Option<PathBuf>,
}

#[derive(Default)]
struct Turns {
    /// Who has a turn, the first first.
    all: Vec<Stands>,
    road: Option<Holder>,
    /// Whose time was over before its check had an end, and how long it had the road. Until it is in or out, or another has it.
    over: Option<(u64, Road)>,
    /// Who had passed and had a turn below this number when the road was given back goes in before it is given again.
    waited: u64,
}

#[derive(Clone)]
struct Stands {
    id: u64,
    paths: BTreeSet<String>,
    who: String,
    /// It stands in the chain, and nobody waits for its turn alone.
    chained: bool,
    /// It has passed, and waits for its look or for those before it.
    passed: bool,
    /// Nothing is left to do for it but to go, when those before it are gone.
    ready: bool,
    /// What the next one in the chain is merged onto, and what one that has passed is looked at as. None: it is being made.
    commit: Option<Oid>,
}

/// Who is looked at now, and who waits for that, by their turns.
#[derive(Default)]
struct Looks {
    now: usize,
    wait: BTreeSet<u64>,
}

/// A look that goes on, until this is dropped.
struct Looking<'a>(&'a Merger);

impl Drop for Looking<'_> {
    fn drop(&mut self) {
        held(&self.0.looks).now -= 1;
        self.0.looked.notify_all();
    }
}

struct Holder {
    id: u64,
    who: String,
    since: Instant,
    most: Duration,
}

impl Turns {
    fn authors(&self) -> usize {
        self.all.iter().filter(|t| t.id >= AUTHORS).count()
    }
    fn chain(&self) -> impl DoubleEndedIterator<Item = &Stands> {
        self.all.iter().filter(|t| t.chained)
    }
    /// The one that this one is merged onto.
    fn under(&self, mine: u64) -> Option<&Stands> {
        self.chain().rfind(|t| t.id < mine)
    }
    /// The time that is left goes with it.
    fn pass_road(&mut self, (id, who): (u64, String)) {
        if let Some(road) = &mut self.road {
            (road.id, road.who) = (id, who);
        }
    }
}

impl Holder {
    fn left(&self) -> Duration {
        self.most.saturating_sub(self.since.elapsed())
    }
    fn said(&self, wait: usize, over: bool) -> Road {
        Road { who: self.who.clone(), for_ms: u64::try_from(self.since.elapsed().as_millis()).unwrap_or(u64::MAX), wait, over }
    }
}

/// The turns of authors begin here. Those of take-outs are below.
const AUTHORS: u64 = u64::MAX / 2;

/// A place among the turns, until this is dropped.
struct Turn<'a>(&'a Merger, u64);

/// What a change stood behind others, on its way in.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct Behind {
    pub ms: u64,
    /// Of `ms`, after the pass that stood: it is in the time since that pass too, and counts once.
    pub after_pass_ms: u64,
    /// Of `ms`, behind a take-out.
    pub take_out_ms: u64,
}

impl Drop for Turn<'_> {
    fn drop(&mut self) {
        let mut turns = held(&self.0.turns);
        turns.all.retain(|t| t.id != self.1);
        if turns.road.as_ref().is_some_and(|r| r.id == self.1) {
            let next = turns.chain().next().map(|t| (t.id, t.who.clone()));
            match next {
                Some(next) => turns.pass_road(next),
                None => self.0.give_back(&mut turns),
            }
        }
        turns.over.take_if(|(id, _)| *id == self.1);
        drop(turns);
        self.0.gone.notify_all();
        // A push may wait for it to come ([Merger::settled]).
        self.0.wake();
    }
}

/// The open merge process and the `.gitattributes` it was started with.
struct Open {
    merge: Talk,
    attributes: Option<String>,
    /// The folder of attributes an old git reads instead of `--attr-source`; outlives the process.
    _attrs: Option<AttrDir>,
}

/// A folder holding one head's `.gitattributes` files, removed when the merge that reads them ends.
struct AttrDir(PathBuf);

impl Drop for AttrDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

/// The open processes that read the store: what an object is and holds, and which paths two trees differ in.
struct Look {
    objects: Talk,
    trees: Talk,
}

struct Talk {
    child: Child,
    say: Option<ChildStdin>,
    hear: Receiver<Vec<u8>>,
    limit: Duration,
}

impl Talk {
    /// `end` closes each piece of an answer.
    fn open(mut cmd: Command, end: u8, limit: Duration, name: &'static str) -> Said<Self> {
        let mut child = cmd.stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::null()).spawn().map_err(|e| format!("git does not start: {e}"))?;
        let (Some(say), Some(out)) = (child.stdin.take(), child.stdout.take()) else { return Err("git started without its pipes".into()) };
        let (tell, hear) = channel();
        std::thread::Builder::new()
            .name(name.into())
            .spawn(move || {
                let mut out = BufReader::new(out);
                loop {
                    let done = fleetd_infra::dutyio::fold(name, || {
                        let mut got = Vec::new();
                        // An end in the middle of a piece, like any end, closes the channel.
                        out.read_until(end, &mut got).is_err() || got.pop() != Some(end) || tell.send(got).is_err()
                    });
                    if done {
                        return;
                    }
                }
            })
            .expect("spawn the git pipe reader");
        Ok(Self { child, say: Some(say), hear, limit })
    }

    fn ask(&mut self, line: &str) -> Said<()> {
        let say = self.say.as_mut().ok_or("git's input is closed")?;
        say.write_all(line.as_bytes()).and_then(|()| say.flush()).map_err(|e| format!("git stopped listening: {e}"))
    }

    /// End of input: a `merge-tree --stdin` that answers only then (`git` before it read a line at a time) answers now.
    fn close_input(&mut self) {
        self.say = None;
    }

    fn next(&mut self) -> Said<Vec<u8>> {
        self.hear.recv_timeout(self.limit).map_err(|e| match e {
            RecvTimeoutError::Timeout => format!("git said nothing for {} s", self.limit.as_secs()),
            RecvTimeoutError::Disconnected => "git ended in the middle of an answer".into(),
        })
    }
}

impl Drop for Talk {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

/// One side of an unmerged path.
struct Side {
    mode: String,
    blob: String,
}

/// What a rule made of an unmerged path: the index entry, whether it must be made again, what was chosen.
struct Entry {
    entry: Vec<u8>,
    stale: bool,
    chosen: Vec<String>,
}

/// What `merge-tree` said: the tree, and per unmerged path its sides (1 the base, 2 the head, 3 the change).
struct Raw {
    clean: bool,
    tree: Oid,
    left: BTreeMap<Vec<u8>, BTreeMap<u8, Side>>,
}

/// Without a road: after so many lost passes a change keeps its turn while it is checked once more, however long that takes.
const KEEPS_ITS_TURN: u32 = 3;

impl Merger {
    pub fn new(repo: Repo) -> Self {
        Self {
            repo,
            limit: Duration::from_secs(120),
            head_limit: Duration::from_secs(20),
            merge_probe: Duration::from_secs(5),
            git: Mutex::new(None),
            look: Mutex::new(None),
            history: Mutex::default(),
            whole: Mutex::default(),
            temp: AtomicU64::new(0),
            merge_eof: AtomicBool::new(false),
            attr_git: AtomicU8::new(0),
            lines: line::Lines::default(),
            pushes: Mutex::default(),
            turns: Mutex::default(),
            gone: Condvar::new(),
            stacks: Mutex::default(),
            looks: Mutex::default(),
            looked: Condvar::new(),
            looks_wait: false,
            road_after: 0,
            squash: false,
            keeps: None,
            noting: Mutex::default(),
            #[cfg(test)]
            squashed_calls: AtomicUsize::new(0),
            #[cfg(test)]
            started: AtomicUsize::new(0),
            #[cfg(test)]
            head_calls: AtomicUsize::new(0),
            #[cfg(test)]
            git_bin: None,
        }
    }

    /// Merges, asks `before`, publishes. Safe to call from many threads at once.
    pub fn enter(&self, take: &Take, before: &dyn Before) -> Went {
        self.try_enter(take, before).unwrap_or_else(Went::Unknown)
    }

    fn try_enter(&self, take: &Take, before: &dyn Before) -> Said<Went> {
        let mut merged = match self.merge(&self.head()?, take) {
            Merge::Clean(m) => m,
            other => return Ok(ended(other)),
        };
        let (mut lost, mut behind) = (0, Behind::default());
        let first = before.first();
        // One that passes on one tree alone loses with every landing beside it, so it has the road after the first.
        let keeps = match self.road_after {
            0 => KEEPS_ITS_TURN,
            _ if before.exact(&merged) => 1,
            n => n,
        };
        let mut turn = first.then(|| self.take_turn(&merged.paths, true, before));
        // How often main took the pass away again, also before this process.
        let mut again = before.lost();
        let mut passed = false;
        // The merges of it that were looked at, and whether this one brings what none of them had.
        let (mut looked, mut fresh) = (Vec::new(), false);
        // As it stands on top of those before it.
        let mut on_top: Option<Merged> = None;
        if !first && self.road_after > 0 && again >= keeps && !before.held_back() {
            if let Some(end) = self.line_up(take, before, &mut turn, &mut merged, &mut behind)? {
                return Ok(end);
            }
        }
        loop {
            if !passed {
                let (mut chained, mut under) = (None, None);
                if !first && self.road_after > 0 && (again >= keeps || before.exact(&merged)) && !before.held_back() {
                    let mine = turn.get_or_insert_with(|| self.take_turn(&merged.paths, false, before)).1;
                    self.chain(mine);
                    under = self.under(mine);
                    if let Some(under) = &under {
                        // What does not fit there is checked from main, and waits for it below all the same.
                        if let Merge::Clean(on_it) = self.merge(under, take) {
                            merged = on_it;
                        }
                    }
                    self.made(mine, Some(&merged.place.commit));
                    chained = Some(mine);
                }
                let end = if chained.is_some() || first { before.pass(&merged) } else { before.pass_with_others(&merged) };
                // A new pass: what was waited before it is not in the time since it.
                if matches!(end, Pass::Yes | Pass::On(_)) {
                    behind.after_pass_ms = 0;
                }
                if chained.is_some() && !matches!(end, Pass::Unknown(_)) {
                    let ms = self.wait_under(under.as_ref().unwrap_or(&merged.place.parent), before);
                    behind.ms += ms;
                    if matches!(end, Pass::Yes) {
                        behind.after_pass_ms += ms;
                    }
                }
                let end = match end {
                    Pass::On(made) => {
                        merged = *made;
                        Pass::Yes
                    }
                    end => end,
                };
                match end {
                    Pass::Yes => {
                        passed = true;
                        (looked, fresh, on_top) = (vec![merged.place.clone()], false, None);
                    }
                    Pass::On(_) => return Ok(Went::Unknown("a pass is one merge".into())),
                    Pass::In(merged) => return Ok(Went::In { merged: *merged, lost, behind }),
                    Pass::Again => {
                        merged = match self.merge(&self.head()?, take) {
                            Merge::Clean(m) => m,
                            other => return Ok(ended(other)),
                        };
                        continue;
                    }
                    // Red on top of one that is not in: that says nothing of this change.
                    Pass::Red(_) if chained.is_some() && !self.is_in(&merged.place.parent)? => {
                        merged = match self.merge(&self.head()?, take) {
                            Merge::Clean(m) => m,
                            other => return Ok(ended(other)),
                        };
                        continue;
                    }
                    Pass::Red(why) => return Ok(Went::Red(why)),
                    Pass::Unknown(why) => return Ok(Went::Unknown(why)),
                }
                if again > 0 {
                    let mine = turn.get_or_insert_with(|| self.take_turn(&merged.paths, false, before)).1;
                    self.has_turn(mine, true);
                }
            }
            // It waits before it comes to the push: nobody stands behind it, and main is merged again after.
            if before.held_back() {
                turn = None;
                drop(before.way());
                before.wait_out();
                continue;
            }
            // One of ours at a time merges onto the end of the line. No check runs under this lock, and no push.
            {
                let _way = (!first).then(|| before.way().unwrap_or_else(|| self.on_the_way()));
                let (me, mut line) = self.comes_by(turn.as_ref().map(|t| t.1));
                // A push of ours that was split moved nothing: it is no lost swap.
                let mut split = false;
                let mut waited = false;
                loop {
                    let (guard, head, on_its_way) = self.end_of(line, &me)?;
                    line = guard;
                    if let Some(load) = on_its_way.as_ref().filter(|_| line.full() || before.call().is_some()) {
                        line = self.settled(line, &me, load).0;
                        continue;
                    }
                    if before.superseded(&head)? {
                        // What stops it may be on its way still, and main can not be asked about that yet: once, what becomes of it
                        // is waited for.
                        if let Some(load) = on_its_way.as_ref().filter(|_| !waited) {
                            waited = true;
                            line = self.settled(line, &me, load).0;
                            continue;
                        }
                        return Ok(Went::Red(String::new()));
                    }
                    // The line can end where this was merged, and nobody has looked at it: then it does not go.
                    let mut goes = !fresh;
                    let as_looked_at = on_top.take_if(|m| m.place.parent == head);
                    if head == merged.place.parent {
                        // It can have been looked at on top of another since.
                        if fresh {
                            fresh = self.unseen(&looked, &merged, &merged, &BTreeSet::new(), before)?.fresh;
                            goes = !fresh;
                        }
                    } else {
                        lost += u32::from(!split);
                        if lost > self.repo.swaps {
                            return Ok(Went::Unknown(format!("main moved {lost} times under this change")));
                        }
                        let next = match as_looked_at.map_or_else(|| self.merge(&head, take), Merge::Clean) {
                            Merge::Clean(m) => m,
                            // What it does not fit has to be on main before that is an answer.
                            other => match on_its_way {
                                None => return Ok(ended(other)),
                                Some(load) => {
                                    let (guard, sent) = self.settled(line, &me, &load);
                                    if sent == Sent::In {
                                        return Ok(ended(other));
                                    }
                                    (line, split) = (guard, sent == Sent::Split);
                                    continue;
                                }
                            },
                        };
                        let theirs = self.between(&merged.place.parent, &head)?;
                        let unseen = self.unseen(&looked, &merged, &next, &theirs, before)?;
                        fresh = unseen.fresh;
                        passed = before.counts(&merged, &next, &theirs, unseen.strange);
                        goes = passed && !fresh;
                        merged = next;
                    }
                    if goes && before.expired(&merged)? {
                        passed = false;
                        goes = false;
                    }
                    if !goes || self.before_me(turn.as_ref().map_or(u64::MAX, |t| t.1), &merged, before, true).is_some() {
                        if let Some(load) = on_its_way {
                            drop(self.settled(line, &me, &load));
                        }
                        break;
                    }
                    before.going(&merged);
                    if let Some(call) = before.call() {
                        let (guard, called) = self.called(line, || call.call(&merged));
                        match called? {
                            Called::In(merged) => return Ok(Went::In { merged, lost, behind }),
                            Called::Again => (line, split) = (guard, false),
                            Called::Red => return Ok(Went::Red(String::new())),
                        }
                        continue;
                    }
                    // Under the line's lock: whoever waited for it stands right behind it.
                    let gave = turn.as_ref().filter(|t| self.gives_turn(t.1));
                    let (guard, sent) = self.stand(line, &me, &merged.place.commit);
                    match sent {
                        Sent::In => return Ok(Went::In { merged, lost, behind }),
                        Sent::Again | Sent::Split => {
                            (line, split) = (guard, sent == Sent::Split);
                            if let Some(t) = gave {
                                self.stand_again(t.1, &merged.paths, before);
                                self.has_turn(t.1, true);
                            }
                        }
                        Sent::Refused(why) => return Ok(Went::Refused(why)),
                        Sent::Unknown(why) => return Ok(Went::Unknown(why)),
                    }
                }
            }
            // It had the road and its time is over: it stands where it stood, before all that came after it.
            if let Some(t) = &turn {
                self.stand_again(t.1, &merged.paths, before);
                self.made(t.1, passed.then_some(&merged.place.commit));
                self.has_turn(t.1, passed);
            }
            if passed {
                if let Some(end) = self.on_those_before(take, before, &mut turn, &merged, &mut looked, &mut on_top, &mut behind)? {
                    return Ok(end);
                }
                continue;
            }
            again += 1;
            // In its check it holds nobody back, until it has lost so often that it would never get in.
            if !first && again < keeps {
                turn = turn.filter(|t| self.turns_now().chain().any(|c| c.id == t.1));
                continue;
            }
            if let Some(end) = self.line_up(take, before, &mut turn, &mut merged, &mut behind)? {
                return Ok(end);
            }
        }
    }

    /// One that has passed and is not to go yet: it is merged on top of those before it that have passed too, and looked at there
    /// beside their looks where it owes one. Then it waits for whoever goes before it. Some: it ends here.
    #[allow(clippy::too_many_arguments)]
    fn on_those_before<'t>(
        &'t self,
        take: &Take,
        before: &dyn Before,
        turn: &mut Option<Turn<'t>>,
        merged: &Merged,
        looked: &mut Vec<Place>,
        on_top: &mut Option<Merged>,
        behind: &mut Behind,
    ) -> Said<Option<Went>> {
        let mine = turn.get_or_insert_with(|| self.take_turn(&merged.paths, false, before)).1;
        self.has_turn(mine, true);
        let mut waits = |all: bool| {
            let from = Instant::now();
            behind.take_out_ms += self.wait_behind(mine, merged, before, all);
            let ms = u64::try_from(from.elapsed().as_millis()).unwrap_or(u64::MAX);
            behind.ms += ms;
            behind.after_pass_ms += ms;
        };
        // One that is checked again is in or out only after a check, and by then a look at this one is old.
        waits(self.looks_wait);
        let (below, on_it) = {
            let _one = held(&self.stacks);
            let below = match self.top_below(mine) {
                Some(commit) => commit,
                None => self.line_end()?,
            };
            let on_it = match merged.place.parent == below {
                true => Merge::Clean(merged.clone()),
                false => self.merge(&below, take),
            };
            if let Merge::Clean(on_it) = &on_it {
                self.is_on_top(mine, &on_it.place.commit);
            }
            (below, on_it)
        };
        // What does not fit there may fit on main. That is asked when they are in or out.
        let Merge::Clean(on_it) = on_it else {
            let from = Instant::now();
            self.wait_gone(&below);
            let ms = u64::try_from(from.elapsed().as_millis()).unwrap_or(u64::MAX);
            behind.ms += ms;
            behind.after_pass_ms += ms;
            return Ok(None);
        };
        let theirs = self.between(&merged.place.parent, &below)?;
        if self.unseen(looked, merged, &on_it, &theirs, before)?.fresh {
            // What the line asks of this commit takes long the first time, and there all others would wait for it.
            let end = std::thread::scope(|s| {
                // The one below may need this slot before a red look can wait for it.
                let _look = self.turn_to_look(mine, before.looks_at_once());
                s.spawn(|| before.apart(&on_it, &BTreeSet::new()));
                before.scan(&on_it)
            });
            match end {
                Pass::Yes => looked.push(on_it.place.clone()),
                Pass::Red(why) => {
                    if !self.is_in(&below)? {
                        self.wait_gone(&below);
                        self.line_sent()?;
                    }
                    // On top of one that did not get in: that says nothing of this change.
                    return Ok(self.is_in(&below)?.then_some(Went::Red(why)));
                }
                Pass::Unknown(why) => return Ok(Some(Went::Unknown(why))),
                Pass::In(_) | Pass::Again | Pass::On(_) => return Ok(Some(Went::Unknown("a scan says yes or no".into()))),
            }
        }
        *on_top = Some(on_it);
        if self.before_me(mine, merged, before, true).is_some() {
            // Whoever is checked together may begin meanwhile.
            drop(before.way());
        }
        self.is_ready(mine);
        waits(true);
        Ok(None)
    }

    /// Those that passed their one check together, each merged onto the one before it, onto main as it is now: in their order,
    /// with one push, and by the rules for one that passed alone. Who stood on one of `gone` does not go, and whoever does not
    /// go now is put there. `waits` is called before they wait for a take-out or a road. None: main did not take them like
    /// this, and each goes alone.
    pub(crate) fn join_all(&self, all: &[(&Take, &Merged, &dyn Before)], gone: &mut Vec<Gone>, waits: &dyn Fn()) -> Said<Option<Vec<Stood>>> {
        if all.is_empty() {
            return Ok(Some(Vec::new()));
        }
        let mut lost = 0;
        // One turn for all of them, from when they have to wait: whoever passes after that stands behind them.
        let paths = all.iter().flat_map(|(_, was, _)| was.paths.iter().cloned()).collect();
        let mut turn: Option<Turn> = None;
        let mine = |turn: &Option<Turn>| turn.as_ref().map_or(u64::MAX, |t| t.1);
        // For each the merges of it that were looked at, and None when that look did not end well.
        let mut looked: Vec<Option<Vec<Place>>> = all.iter().map(|(_, was, _)| Some(vec![was.place.clone()])).collect();
        // The merges made so far, by the member's place in the group. One onto the same commit again is that one.
        let mut made: BTreeMap<usize, Merged> = BTreeMap::new();
        'again: loop {
            for &(_, was, before) in all {
                if self.before_me(mine(&turn), was, before, true).is_some() {
                    waits();
                    self.turn_of_all(&mut turn, &paths, all[0].2);
                    let _ = self.wait_behind(mine(&turn), was, before, true);
                }
            }
            let (me, line) = self.comes();
            let (line, mut below, on_its_way) = self.end_of(line, &me)?;
            if let Some(load) = on_its_way.as_ref().filter(|_| line.full()) {
                drop(self.settled(line, &me, load));
                continue;
            }
            // One that does not go takes with it whoever is not apart from it, below it as much as above: the check said of
            // all of them together that they build. So the chain is made again without it, until nobody else drops out.
            let (mut going, mut missing) = (Vec::new(), gone.clone());
            let mut out: Vec<Option<Stood>> = all.iter().map(|_| None).collect();
            'chain: loop {
                going.clear();
                self.make_ahead(all, &looked, &out, &below, &mut made);
                let mut top = below.clone();
                for (n, (&(take, was, before), stood)) in all.iter().zip(&mut out).enumerate() {
                    if stood.is_some() {
                        continue;
                    }
                    let on_one = missing.iter().try_fold(false, |found, gone| {
                        let apart = !gone.whole && was.paths.is_disjoint(&gone.paths) && before.apart(was, &gone.paths);
                        Ok::<_, String>(found || !apart || history::holds(self, &take.tip, &gone.tip)?)
                    })?;
                    let next = match &looked[n] {
                        _ if on_one => Err(Stood::OnOne),
                        None => Err(Stood::Clashes),
                        _ if was.place.parent == top => Ok((was.clone(), false)),
                        Some(looked) => match made.get(&n).filter(|made| made.place.parent == top).cloned().map_or_else(|| self.merge(&top, take), Merge::Clean) {
                            Merge::Clean(next) => {
                                let theirs = self.between(&was.place.parent, &top)?;
                                let unseen = self.unseen(looked, was, &next, &theirs, before)?;
                                // It passed on top of one that is not there: what it brings now can be of that one.
                                let of_one = unseen.fresh && unseen.diff_changed && !missing.is_empty();
                                match before.counts(was, &next, &theirs, unseen.strange || of_one) {
                                    true => Ok((next, unseen.fresh)),
                                    false if of_one => Err(Stood::OnOne),
                                    false => Err(Stood::Clashes),
                                }
                            }
                            _ => Err(Stood::Clashes),
                        },
                    };
                    match next {
                        Ok((next, _)) if self.before_me(mine(&turn), &next, before, true).is_some() => {
                            drop((line, me));
                            waits();
                            self.turn_of_all(&mut turn, &paths, all[0].2);
                            let _ = self.wait_behind(mine(&turn), &next, before, true);
                            continue 'again;
                        }
                        Ok((next, new)) => {
                            top = next.place.commit.clone();
                            going.push((n, next, new));
                        }
                        Err(why) => {
                            *stood = Some(why);
                            missing.push(Gone { paths: was.paths.clone(), tip: take.tip.clone(), whole: before.changes_parts(was) });
                            continue 'chain;
                        }
                    }
                }
                below = top;
                break;
            }
            // Others changed the same files beside them: that is looked at first, side by side, and nobody waits for it.
            if going.iter().any(|(_, _, new)| *new) {
                if lost >= self.repo.swaps {
                    return Ok(None);
                }
                drop((line, me));
                waits();
                self.turn_of_all(&mut turn, &paths, all[0].2);
                if let Some(t) = &turn {
                    self.is_on_top(t.1, &below);
                }
                lost += 1;
                let ends: Vec<(usize, Place, Pass)> = std::thread::scope(|s| {
                    let scan = |(n, next, _): (usize, Merged, bool)| {
                        let (at, mine) = (next.place.clone(), AUTHORS + self.temp.fetch_add(1, Ordering::Relaxed));
                        let look = move || {
                            let _look = self.turn_to_look(mine, all[n].2.looks_at_once());
                            all[n].2.scan(&next)
                        };
                        (n, at, s.spawn(look))
                    };
                    let all: Vec<_> = going.into_iter().filter(|(_, _, new)| *new).map(scan).collect();
                    all.into_iter().map(|(n, at, t)| (n, at, t.join().unwrap_or_else(|_| Pass::Unknown("the scan ended".into())))).collect()
                });
                for (n, at, end) in ends {
                    looked[n] = looked[n].take().filter(|_| end == Pass::Yes).map(|all| all.into_iter().chain([at]).collect());
                }
                continue;
            }
            let sent = if going.is_empty() {
                drop(line);
                Sent::In
            } else {
                for (n, next, _) in &going {
                    if all[*n].2.expired(next)? {
                        return Ok(None);
                    }
                }
                going.iter().for_each(|(n, next, _)| all[*n].2.going(next));
                line.holds(&me, going.len());
                if let Some(t) = &turn {
                    self.gives_turn(t.1);
                }
                self.stand(line, &me, &below).1
            };
            match sent {
                Sent::In => {}
                Sent::Again | Sent::Split if lost < self.repo.swaps => {
                    // What main does not take all at once it may not take for one of them: then each finds that out alone.
                    if sent == Sent::Split {
                        return Ok(None);
                    }
                    lost += 1;
                    continue;
                }
                Sent::Unknown(why) => {
                    let unknown = |stood: Option<Stood>| stood.unwrap_or_else(|| Stood::Unknown(why.clone()));
                    return Ok(Some(out.into_iter().map(unknown).collect()));
                }
                Sent::Again | Sent::Split | Sent::Refused(_) => return Ok(None),
            }
            *gone = missing;
            let mut going = going.into_iter();
            return Ok(Some(out.into_iter().filter_map(|stood| stood.or_else(|| going.next().map(|(_, next, _)| Stood::In(next)))).collect()));
        }
    }

    /// The turn of those that go together, who have all passed.
    fn turn_of_all<'t>(&'t self, turn: &mut Option<Turn<'t>>, paths: &BTreeSet<String>, first: &dyn Before) {
        if self.looks_wait {
            return;
        }
        let id = turn.get_or_insert_with(|| self.take_turn(paths, false, first)).1;
        self.stand_again(id, paths, first);
        self.has_turn(id, true);
    }

    /// What [join_all](Self::join_all) will merge, each onto the one before it, made before it judges them one after the other: what
    /// the project says of each new commit (its parts, above all) takes longer than all the rest of that, and main waits, so it is
    /// asked of all of them side by side. What the answers say is judged there, not here; this only has them asked.
    fn make_ahead(&self, all: &[(&Take, &Merged, &dyn Before)], looked: &[Option<Vec<Place>>], out: &[Option<Stood>], below: &Oid, made: &mut BTreeMap<usize, Merged>) {
        let mut top = below.clone();
        let mut new = Vec::new();
        for (n, &(take, was, _)) in all.iter().enumerate().filter(|(n, _)| out[*n].is_none()) {
            // What is on top of one that drops out is made again, onto what is there then.
            if looked[n].is_none() {
                break;
            }
            top = if was.place.parent == top {
                was.place.commit.clone()
            } else if let Some(next) = made.get(&n).filter(|made| made.place.parent == top) {
                next.place.commit.clone()
            } else {
                let Merge::Clean(next) = self.merge(&top, take) else { break };
                let commit = next.place.commit.clone();
                made.insert(n, next);
                new.push(n);
                commit
            };
        }
        // Eight at a time: each starts a shell and git, on the machine that lands for every project.
        for some in new.chunks(8) {
            std::thread::scope(|s| {
                for n in some {
                    let (before, next) = (all[*n].2, &made[n]);
                    s.spawn(move || before.apart(next, &BTreeSet::new()));
                }
            });
        }
    }

    /// Before its next check: behind those who came first, and with the road. Some: it does not fit on main any more.
    fn line_up<'t>(&'t self, take: &Take, before: &dyn Before, turn: &mut Option<Turn<'t>>, merged: &mut Merged, behind: &mut Behind) -> Said<Option<Went>> {
        let from = Instant::now();
        let mine = turn.get_or_insert_with(|| self.take_turn(&merged.paths, false, before)).1;
        let road = !before.first() && self.road_after > 0;
        if road {
            self.chain(mine);
            if self.turns_now().under(mine).is_some() {
                return Ok(None);
            }
        }
        behind.take_out_ms += self.wait_behind(mine, merged, before, true);
        if road {
            self.take_road(mine, before);
            // Those that are checked together began before it was in the chain, and go in first.
            drop(self.on_the_way());
            // Whoever stood in the line before that goes in first; nobody comes to it any more.
            self.line_sent()?;
        }
        behind.ms += u64::try_from(from.elapsed().as_millis()).unwrap_or(u64::MAX);
        let head = self.head()?;
        if head != merged.place.parent {
            *merged = match self.merge(&head, take) {
                Merge::Clean(m) => m,
                other => return Ok(Some(ended(other))),
            };
        }
        Ok(None)
    }

    fn take_turn(&self, paths: &BTreeSet<String>, first: bool, before: &dyn Before) -> Turn<'_> {
        let id = self.temp.fetch_add(1, Ordering::Relaxed) + if first { 0 } else { AUTHORS };
        self.stand_again(id, paths, before);
        Turn(self, id)
    }

    fn stand_again(&self, id: u64, paths: &BTreeSet<String>, before: &dyn Before) {
        let mut turns = self.turns_now();
        // By number, so that of two there is always one that waits for nobody.
        let at = turns.all.partition_point(|t| t.id < id);
        if turns.all.get(at).is_none_or(|t| t.id != id) {
            turns.all.insert(at, Stands { id, paths: paths.clone(), who: before.name(), chained: false, passed: false, ready: false, commit: None });
        }
    }

    /// Whether it has passed. Those in the chain go by the rules of the chain. It keeps what it was looked at as until it is
    /// merged again: who stands on that has been looked at with it.
    fn has_turn(&self, id: u64, passed: bool) {
        for t in held(&self.turns).all.iter_mut().filter(|t| t.id == id && !t.chained) {
            (t.passed, t.ready) = (passed, false);
            t.commit.take_if(|_| !passed);
        }
        self.gone.notify_all();
    }

    fn is_on_top(&self, id: u64, commit: &Oid) {
        let passed = |t: &&mut Stands| t.id == id && t.passed && !self.looks_wait;
        held(&self.turns).all.iter_mut().filter(passed).for_each(|t| t.commit = Some(commit.clone()));
    }

    fn is_ready(&self, id: u64) {
        held(&self.turns).all.iter_mut().filter(|t| t.id == id && t.passed && !self.looks_wait).for_each(|t| t.ready = true);
    }

    /// It stands in the line now, and its turn is over: who comes after it stands behind it there. A take-out keeps its turn
    /// until main has it, and so does whoever is in the chain.
    fn gives_turn(&self, id: u64) -> bool {
        let mut turns = held(&self.turns);
        let before = turns.all.len();
        turns.all.retain(|t| t.id != id || !t.passed || t.id < AUTHORS || self.looks_wait);
        self.gone.notify_all();
        turns.all.len() < before
    }

    /// The last of those before this one that have passed: what this one is merged onto for its look.
    fn top_below(&self, mine: u64) -> Option<Oid> {
        let turns = held(&self.turns);
        let me = turns.all.iter().find(|t| t.id == mine).filter(|t| t.passed)?;
        turns.all.iter().rfind(|t| t.id < me.id && t.passed && t.commit.is_some()).and_then(|t| t.commit.clone())
    }

    /// Waits until nobody has a turn as this commit.
    fn wait_gone(&self, commit: &Oid) {
        let stands = |t: &mut Turns| t.all.iter().any(|t| t.passed && t.commit.as_ref() == Some(commit));
        drop(self.gone.wait_while(self.turns_now(), stands).unwrap_or_else(PoisonError::into_inner));
    }

    /// Whether the first of all that have a turn took it before `due` and has nothing left to do but to go: then it comes at once.
    fn next_comes(&self, due: u64) -> bool {
        let turns = held(&self.turns);
        turns.road.is_none() && turns.all.iter().find(|t| !t.chained).is_some_and(|t| t.ready && t.id.checked_sub(AUTHORS).is_some_and(|n| n < due))
    }

    /// Waits until fewer than `most` are looked at and nobody with an earlier turn waits for that.
    fn turn_to_look(&self, mine: u64, most: Option<usize>) -> Looking<'_> {
        let mut looks = held(&self.looks);
        looks.wait.insert(mine);
        let full = |l: &mut Looks| most.is_some_and(|most| l.now >= most.max(1)) || l.wait.first() != Some(&mine);
        looks = self.looked.wait_while(looks, full).unwrap_or_else(PoisonError::into_inner);
        looks.wait.remove(&mine);
        looks.now += 1;
        self.looked.notify_all();
        Looking(self)
    }

    /// Who has the road, else the first turn before this one that touches what this change touches. A take-out sees no road,
    /// and who stands in the chain waits here for take-outs alone. Of two that have passed the later waits only where one takes
    /// away the look at the other ([Before::crosses]), and not at all if not `all` are asked for.
    fn before_me(&self, mine: u64, merged: &Merged, before: &dyn Before, all: bool) -> Option<u64> {
        let both = |t: &Stands, passed: bool| passed && t.passed && t.id >= AUTHORS && !self.looks_wait;
        let (others, passed): (Vec<Stands>, bool) = {
            let turns = self.turns_now();
            // Who has no turn comes to the line, so it has passed.
            let passed = !turns.all.iter().any(|t| t.id == mine && !t.passed);
            let chained = turns.chain().any(|t| t.id == mine);
            if let Some(road) = turns.road.as_ref().filter(|_| mine >= AUTHORS && !chained) {
                return Some(road.id);
            }
            let until = if chained { AUTHORS } else { mine };
            (turns.all.iter().take_while(|t| t.id < until).filter(|t| !t.chained).cloned().collect(), passed)
        };
        let waits = |t: &Stands| match both(t, passed) {
            true => all && before.crosses(merged, &t.paths),
            false => before.stands_back(merged, &t.paths),
        };
        others.into_iter().find(waits).map(|t| t.id)
    }

    /// How long of it was behind a take-out.
    fn wait_behind(&self, mine: u64, merged: &Merged, before: &dyn Before, all: bool) -> u64 {
        let mut take_out_ms = 0;
        while let Some(other) = self.before_me(mine, merged, before, all) {
            let turns = held(&self.turns);
            let who = turns.all.iter().find(|t| t.id == other).map(|t| t.who.clone());
            if let Some(who) = &who {
                before.behind(who, other < AUTHORS);
            }
            let from = Instant::now();
            if let Some(left) = turns.road.as_ref().filter(|r| r.id == other).map(Holder::left) {
                drop(self.gone.wait_timeout_while(turns, left, |t| t.road.as_ref().is_some_and(|r| r.id == other)));
            } else {
                let passed = turns.all.iter().any(|t| t.id == other && t.passed);
                drop(self.gone.wait_while(turns, |t| t.all.iter().any(|t| t.id == other && !t.chained && t.passed == passed)));
            }
            let ms = u64::try_from(from.elapsed().as_millis()).unwrap_or(u64::MAX);
            if let Some(who) = &who {
                before.waited(who, ms);
            }
            if other < AUTHORS {
                take_out_ms += ms;
            }
        }
        take_out_ms
    }

    /// The turns, with a road whose time is over given back. Every look at them comes through here, so its holder need not do it.
    fn turns_now(&self) -> MutexGuard<'_, Turns> {
        let mut turns = held(&self.turns);
        if let Some(r) = turns.road.take_if(|r| r.left().is_zero()) {
            turns.all.retain(|t| t.id != r.id);
            let wait = turns.authors();
            turns.over = Some((r.id, r.said(wait, true)));
            self.give_back(&mut turns);
            self.gone.notify_all();
        }
        turns
    }

    fn give_back(&self, turns: &mut Turns) {
        turns.road = None;
        turns.waited = AUTHORS + self.temp.load(Ordering::Relaxed);
    }

    fn chain(&self, mine: u64) {
        held(&self.turns).all.iter_mut().filter(|t| t.id == mine).for_each(|t| t.chained = true);
        self.gone.notify_all();
    }

    pub(crate) fn chained(&self) -> bool {
        self.turns_now().chain().next().is_some()
    }

    pub(crate) fn in_chain(&self, who: &str) -> bool {
        self.turns_now().chain().any(|t| t.who == who)
    }

    fn made(&self, mine: u64, commit: Option<&Oid>) {
        held(&self.turns).all.iter_mut().filter(|t| t.id == mine).for_each(|t| t.commit = commit.cloned());
        self.gone.notify_all();
    }

    /// The commit of the one before this one in the chain, as soon as it is made. None: this one is the first.
    fn under(&self, mine: u64) -> Option<Oid> {
        let making = |t: &mut Turns| t.under(mine).is_some_and(|t| t.commit.is_none());
        let turns = self.gone.wait_while(self.turns_now(), making).unwrap_or_else(PoisonError::into_inner);
        turns.under(mine).and_then(|t| t.commit.clone())
    }

    /// Waits until the one that is this commit is in, is out or is made anew. One whose time is over leaves the chain.
    fn wait_under(&self, commit: &Oid, before: &dyn Before) -> u64 {
        let (from, most) = (Instant::now(), Duration::from_millis(before.road_ms()));
        let mut behind = None;
        loop {
            let mut turns = self.turns_now();
            let Some((id, who)) = turns.chain().find(|t| t.commit.as_ref() == Some(commit)).map(|t| (t.id, t.who.clone())) else { break };
            before.behind(&who, false);
            behind = Some(who);
            let left = most.saturating_sub(from.elapsed());
            if left.is_zero() {
                turns.all.retain(|t| t.id != id);
                self.gone.notify_all();
                break;
            }
            let left = turns.road.as_ref().map_or(left, |r| r.left().min(left));
            drop(self.gone.wait_timeout(turns, left));
        }
        let ms = u64::try_from(from.elapsed().as_millis()).unwrap_or(u64::MAX);
        if let Some(who) = &behind {
            before.waited(who, ms);
        }
        ms
    }

    fn is_in(&self, commit: &Oid) -> Said<bool> {
        history::holds(self, &self.head()?, commit)
    }

    /// Waits until the road is this change's, the first of the chain.
    fn take_road(&self, mine: u64, before: &dyn Before) {
        let most = Duration::from_millis(before.road_ms());
        let mut turns = self.turns_now();
        // Its time ended while it waited for a take-out, or one that stands before it came back: it goes on without the road.
        while turns.under(mine).is_none() && turns.chain().any(|t| t.id == mine) {
            if turns.road.is_some() {
                return turns.pass_road((mine, before.name()));
            }
            if !turns.all.iter().any(|t| t.id >= AUTHORS && t.id < turns.waited && !t.chained) {
                turns.road = Some(Holder { id: mine, who: before.name(), since: Instant::now(), most });
                turns.over = None;
                return;
            }
            turns = self.gone.wait(turns).unwrap_or_else(PoisonError::into_inner);
        }
    }

    /// Who has the road now, for how long, and how many wait behind it. Else whose time was over.
    pub(crate) fn road(&self) -> Option<Road> {
        let turns = self.turns_now();
        turns.road.as_ref().map(|r| r.said(turns.authors().saturating_sub(1), false)).or_else(|| turns.over.as_ref().map(|(_, r)| r.clone()))
    }

    pub(crate) fn holds_commit(&self, id: &Oid) -> Said<bool> {
        Ok(self.known(id.as_str())?.is_some_and(|(_, what)| what == "commit"))
    }

    /// Ends the processes that stay open and drops what was remembered, so that the next question starts them again.
    pub(crate) fn forget(&self) {
        *held(&self.git) = None;
        *held(&self.look) = None;
        held(&self.history).forget();
    }

    /// Main as it is now.
    pub fn head(&self) -> Said<Oid> {
        #[cfg(test)]
        self.head_calls.fetch_add(1, Ordering::SeqCst);
        let seq = self.next_head_seq();
        let trunk = format!("refs/heads/{}", self.repo.trunk);
        let head = match &self.repo.remote {
            None => oid(&self.git(&["rev-parse", "--verify", &trunk])?)?,
            Some(remote) => {
                let limit = self.head_limit.min(self.limit);
                let ask = || self.run_within(self.command(&["ls-remote", "--exit-code", remote, &trunk]), None, limit);
                let out = match ask() {
                    Ok(out) => out,
                    Err(RunErr::TimedOut(_)) => ask().map_err(RunErr::into_msg)?,
                    Err(err) => return Err(err.into_msg()),
                };
                let line = String::from_utf8_lossy(&out).trim().to_string();
                let head = oid(line.split_whitespace().next().unwrap_or_default())?;
                if !self.whole(&head)? {
                    self.git(&["fetch", "--quiet", "--no-tags", "--no-write-fetch-head", remote, &trunk])?;
                    *held(&self.whole) = Some(head.clone());
                }
                head
            }
        };
        self.observe_main(seq, &head);
        Ok(head)
    }

    /// Whether the store has this commit of main with all it names. A git that is killed as it moves in what it fetched leaves
    /// the commit without its files, and its folder beside the objects: only then git is asked to follow every name.
    fn whole(&self, head: &Oid) -> Said<bool> {
        if self.known(&format!("{head}^{{commit}}"))?.is_none() {
            return Ok(false);
        }
        let store = &self.repo.store;
        let objects = [store.join(".git/objects"), store.join("objects")];
        // fail-open-allow: one of the two is never there, and a store that does not read is named by the next git
        let cut_short = objects.iter().filter_map(|dir| std::fs::read_dir(dir).ok()).flatten().flatten().any(|e| e.file_name().to_string_lossy().starts_with("tmp_objdir-"));
        if !cut_short || held(&self.whole).as_ref() == Some(head) {
            return Ok(true);
        }
        let last = held(&self.whole).clone();
        let mut ask = vec!["rev-list", "--objects", "--quiet", head.as_str(), "--not", "--all"];
        ask.extend(last.as_ref().map(Oid::as_str));
        let whole = self.git(&ask).is_ok();
        if whole {
            *held(&self.whole) = Some(head.clone());
        }
        Ok(whole)
    }

    /// Merges onto one exact head and publishes nothing.
    pub fn merge(&self, head: &Oid, take: &Take) -> Merge {
        self.try_merge(head, take).unwrap_or_else(Merge::Unknown)
    }

    /// Whether merging `take` onto `head` conflicts (by Git or by a project join rule), without calling `squashed()`
    /// or writing a throwaway commit object.
    pub(crate) fn conflicts(&self, head: &Oid, take: &Take) -> bool {
        self.try_conflicts(head, take).unwrap_or(false)
    }

    fn try_conflicts(&self, head: &Oid, take: &Take) -> Said<bool> {
        let Built { tree, stale, .. } = match self.merged_tree(head, take)? {
            Ok(built) => built,
            Err(_) => return Ok(true),
        };
        let head_tree = self.tree(head)?;
        if tree == head_tree && stale.is_empty() {
            return Ok(false);
        }
        if self.repo.joins.is_empty() {
            return Ok(false);
        }
        let paths = self.between_trees(&head_tree, &tree)?;
        let tip_tree = self.tree(&take.tip)?;
        Ok(!self.twice_trees(&head_tree, &tip_tree, &tree, &paths)?.is_empty())
    }

    fn try_merge(&self, head: &Oid, take: &Take) -> Said<Merge> {
        let first = self.merge_over(head, take)?;
        if take.over.is_some() || !matches!(first, Merge::Conflict(_)) {
            return Ok(first);
        }
        let Some(seen) = self.squashed(head, &take.tip)? else { return Ok(first) };
        let mut again = self.merge_over(head, &Take { over: Some(seen.clone()), ..take.clone() })?;
        if let Merge::Clean(m) = &mut again {
            m.chosen.push(format!("merged over {seen}: main took this change up to there as one commit"));
        }
        Ok(again)
    }

    /// The newest commit behind the tip whose whole tree main has had: a project that lands a change as one commit leaves the
    /// change's own commits out of main's history, and Git then merges all of it a second time.
    fn squashed(&self, head: &Oid, tip: &Oid) -> Said<Option<Oid>> {
        #[cfg(test)]
        self.squashed_calls.fetch_add(1, Ordering::SeqCst);
        let own = self.git(&["log", "--format=%T %H", tip.as_str(), "--not", head.as_str()])?;
        let own: BTreeMap<&str, &str> = own.lines().rev().filter_map(|l| l.split_once(' ')).collect();
        if own.is_empty() {
            return Ok(None);
        }
        // Only commits touching a file changed by `own` can recreate an `own` tree via a squash landing.
        // Filter first by pathspec so an ordinary conflict never lists all of main's history.
        let paths_raw = self.run(self.command(&["log", "-m", "--no-renames", "-z", "--format=", "--name-only", tip.as_str(), "--not", head.as_str()]), None)?;
        let mut paths = BTreeSet::new();
        let mut utf8_ok = true;
        for part in paths_raw.split(|b| *b == 0).filter(|p| !p.is_empty()) {
            match std::str::from_utf8(part) {
                Ok(path) => {
                    paths.insert(path);
                }
                Err(_) => {
                    utf8_ok = false;
                    break;
                }
            }
        }
        if utf8_ok && paths.is_empty() {
            return Ok(None);
        }
        if utf8_ok && paths.len() <= 256 {
            let mut args = vec!["--literal-pathspecs", "log", "--format=%T", head.as_str(), "--not", tip.as_str(), "--"];
            args.extend(paths.iter().copied());
            if !self.git(&args)?.lines().any(|tree| own.contains_key(tree)) {
                return Ok(None);
            }
        }
        let main = self.git(&["log", "--format=%T", head.as_str(), "--not", tip.as_str()])?;
        let main: Vec<&str> = main.lines().collect();
        let Some(at) = main.iter().position(|tree| own.contains_key(tree)) else { return Ok(None) };
        // Main went back to an older tree since then: the change was taken out, and leaving it out would lose it.
        let older: HashSet<&str> = main[at + 1..].iter().copied().collect();
        if main[..at].iter().any(|newer| older.contains(newer)) {
            return Ok(None);
        }
        own.get(main[at]).map(|id| oid(id)).transpose()
    }

    fn merge_over(&self, head: &Oid, take: &Take) -> Said<Merge> {
        let Built { tree, stale, chosen } = match self.merged_tree(head, take)? {
            Ok(built) => built,
            Err(conflict) => return Ok(Merge::Conflict(conflict)),
        };
        let head_tree = self.tree(head)?;
        if tree == head_tree && stale.is_empty() {
            return Ok(Merge::AlreadyIn);
        }
        let paths = self.between_trees(&head_tree, &tree)?;
        let twice = self.twice_trees(&head_tree, &self.tree(&take.tip)?, &tree, &paths)?;
        if !twice.is_empty() {
            return Ok(Merge::Conflict(twice));
        }
        // Where the project squashes, main's message says a number and the author's tip, and the record stays here.
        let parted = if self.squash {
            let count = self.git(&["rev-list", "--count", "--first-parent", head.as_str()])?;
            let number = count.parse::<u64>().map_err(|e| format!("git counts {count:?}: {e}"))? + 1;
            squash::parted(&take.message, number, take.joins_history.then_some(&take.tip))
        } else {
            None
        };
        let message = parted.as_ref().map_or(take.message.as_str(), |(said, _)| said);
        let mut args = vec!["commit-tree", tree.as_str(), "-p", head.as_str(), "-m", message];
        if take.joins_history && !self.squash {
            args.extend(["-p", take.tip.as_str()]);
        }
        let mut make = self.command(&args);
        if self.repo.name.is_empty() {
            let by = if take.joins_history { &take.tip } else { take.over.as_ref().unwrap_or(&take.tip) };
            let by = self.contents(by.as_str())?;
            let by = String::from_utf8_lossy(&by);
            let by = by.lines().find_map(|l| l.strip_prefix("author ")).ok_or("a commit without an author")?;
            let (name, email) = by.split_once(" <").and_then(|(name, rest)| Some((name, rest.split_once('>')?.0))).ok_or("an author without an address")?;
            for who in ["AUTHOR", "COMMITTER"] {
                make.env(format!("GIT_{who}_NAME"), name).env(format!("GIT_{who}_EMAIL"), email);
            }
        }
        let commit = oid(String::from_utf8_lossy(&self.run(make, None)?).trim())?;
        // Before the push, so that no commit is on main and its record nowhere.
        if let Some((_, record)) = parted {
            self.note(squash::NOTES, &commit, record)?;
        }
        Ok(Merge::Clean(Merged { place: Place { commit, tree, parent: head.clone() }, paths, stale, chosen }))
    }

    pub(crate) fn note(&self, notes: &str, commit: &Oid, record: &str) -> Said<()> {
        // Two at once would both write the one ref of the notes.
        let _one = held(&self.noting);
        let notes = format!("--ref={notes}");
        let mut add = self.command(&["notes", &notes, "add", "-f", "-F", "-", commit.as_str()]);
        // The repository's own name can be empty, which stands for the change's author.
        for who in ["AUTHOR", "COMMITTER"] {
            add.env(format!("GIT_{who}_NAME"), "land").env(format!("GIT_{who}_EMAIL"), "land@localhost");
        }
        self.run(add, Some(record.as_bytes())).map(drop)
    }

    /// Files that both sides changed and that now hold one key twice, though the head did not.
    fn twice_trees(&self, head_tree: &Oid, tip_tree: &Oid, merged_tree: &Oid, paths: &BTreeSet<String>) -> Said<Clashes> {
        let mut found = Clashes::new();
        if paths.iter().all(|p| self.rule(p).is_none()) {
            return Ok(found);
        }
        for path in paths.intersection(&self.between_trees(tip_tree, merged_tree)?) {
            let Some(rule) = self.rule(path) else { continue };
            let read = |at: &Oid| self.contents(&format!("{at}:{path}"));
            if let Err(why) = rule.holds_once(&read(merged_tree)?) {
                if rule.holds_once(&read(head_tree)?).is_ok() {
                    found.insert(path.clone(), why);
                }
            }
        }
        Ok(found)
    }

    fn rule(&self, path: &str) -> Option<&Join> {
        self.repo.joins.iter().find(|(p, _)| matches(p.as_bytes(), path.as_bytes())).map(|(_, how)| how)
    }

    /// The tree of merging `take` onto `head`, with the project's own join rules where Git conflicts.
    fn merged_tree(&self, head: &Oid, take: &Take) -> Said<Result<Built, Clashes>> {
        let raw = self.raw(head, take)?;
        let (mut stale, mut chosen) = (BTreeSet::new(), Vec::new());
        if raw.clean {
            return Ok(Ok(Built { tree: raw.tree, stale, chosen }));
        }
        let mut joined = Vec::new();
        let mut conflict = Clashes::new();
        for (path, sides) in &raw.left {
            match self.join(head, &take.tip, path, sides)? {
                Ok(Entry { entry, stale: again, chosen: told }) => {
                    joined.push(entry);
                    chosen.extend(told.into_iter().map(|t| format!("{}: {t}", shown(path))));
                    if again {
                        stale.insert(shown(path));
                    }
                }
                Err(why) => drop(conflict.insert(shown(path), why)),
            }
        }
        if !conflict.is_empty() {
            return Ok(Err(conflict));
        }
        if joined.is_empty() {
            return Err("git says conflict and names no path".into());
        }
        Ok(Ok(Built { tree: self.with_entries(&raw.tree, &joined)?, stale, chosen }))
    }

    /// Whether `next` brings a change of a file that none of the merges `looked` at had, down to its mode and both its
    /// contents: main can move under a change so that a line comes back which its own merge did not show. And whether one of
    /// them is strange: not solely the clean join of `was` (`was.parent..was.commit`) and `theirs` (`was.parent..next.parent`).
    /// A prior scan in `looked` certifies `next` for `Check::Secrets` only when main did not touch a scan-definition file
    /// (`before.scan_changed`) between that scan's parent and `next.place.parent` (even for disjoint files). For non-generated
    /// `Join`-rule files where `!strange`, a re-scan is skipped when every added line in `next` was already scanned in some
    /// scan-valid `place` of `looked` (same regular mode, valid text) and `before.rescan_same_lines` permits it.
    fn unseen(&self, looked: &[Place], was: &Merged, next: &Merged, theirs: &BTreeSet<String>, before: &dyn Before) -> Said<Unseen> {
        let mut valid_seen_diffs = Vec::with_capacity(looked.len());
        let mut since_cache: BTreeMap<&Oid, BTreeSet<String>> = BTreeMap::new();
        let next_diff = self.raw_diff(&next.place)?;
        let mut unseen_any = next_diff.clone();
        let mut unseen_scan = next_diff;
        for place in looked.iter().rev() {
            if unseen_any.is_empty() && unseen_scan.is_empty() {
                break;
            }
            let seen = self.raw_diff(place)?;
            unseen_any.retain(|path, entry| seen.get(path) != Some(entry));
            let scan_valid = if place.parent == next.place.parent {
                true
            } else if place.parent == was.place.parent {
                !before.scan_changed(theirs)
            } else {
                if !since_cache.contains_key(&place.parent) {
                    since_cache.insert(&place.parent, self.between(&place.parent, &next.place.parent)?);
                }
                !before.scan_changed(&since_cache[&place.parent])
            };
            if scan_valid {
                unseen_scan.retain(|path, entry| seen.get(path) != Some(entry));
                valid_seen_diffs.push((place, seen));
            }
        }
        if unseen_any.is_empty() && unseen_scan.is_empty() {
            return Ok(Unseen { fresh: false, strange: false, diff_changed: false });
        }
        // `strange` depends only on whether `next` brought content unseen by `was` + `theirs`, never on scan-rule changes.
        let mut strange = false;
        if !unseen_any.is_empty() {
            // On a second hop after a skipped join-file scan, `was` is not in `looked`, so only entries that changed since
            // `was` itself can make `next` strange relative to `was` and `theirs`.
            let mut since_was;
            let check_strange = if looked.contains(&was.place) {
                &unseen_any
            } else {
                let was_diff = self.raw_diff(&was.place)?;
                since_was = unseen_any.clone();
                since_was.retain(|path, entry| was_diff.get(path) != Some(entry));
                &since_was
            };
            strange = check_strange.keys().map(shown).any(|p| !was.paths.contains(&p) || !theirs.contains(&p));
            if !strange && !check_strange.is_empty() {
                let take = Take { tip: was.place.commit.clone(), over: Some(was.place.parent.clone()), joins_history: false, message: String::new() };
                strange = !matches!(self.merged_tree(&next.place.parent, &take)?, Ok(built) if built.stale.is_empty() && built.tree == next.place.tree);
            }
        }
        if strange {
            return Ok(Unseen { fresh: true, strange: true, diff_changed: true });
        }
        let fresh = !unseen_scan.is_empty()
            && !self.same_lines_covered(&unseen_scan, &valid_seen_diffs, &mut since_cache, was, next, theirs, before)?;
        Ok(Unseen { fresh, strange: false, diff_changed: !unseen_any.is_empty() })
    }

    /// Whether every path in `new` is a non-generated `Join`-rule file whose added lines in `next` were already scanned in
    /// some scan-valid `place` of `looked` with matching regular modes, and `before` permits skipping a whole-file re-scan.
    #[allow(clippy::too_many_arguments)]
    fn same_lines_covered<'p>(
        &self,
        new: &RawDiff,
        seen_diffs: &[(&'p Place, RawDiff)],
        since_cache: &mut BTreeMap<&'p Oid, BTreeSet<String>>,
        was: &Merged,
        next: &Merged,
        theirs: &BTreeSet<String>,
        before: &dyn Before,
    ) -> Said<bool> {
        if seen_diffs.is_empty() {
            return Ok(false);
        }
        let empty = BTreeSet::new();
        for (raw_path, next_entry) in new {
            let path = shown(raw_path);
            let Some(rule) = self.rule(&path).filter(|r| **r != Join::Generated) else {
                return Ok(false);
            };
            if !next_entry[0].starts_with("100") || !next_entry[1].starts_with("100") {
                return Ok(false);
            }
            let (n0_bytes, n1_bytes) = (self.contents(&next_entry[2])?, self.contents(&next_entry[3])?);
            if n0_bytes.contains(&0) || n1_bytes.contains(&0) {
                return Ok(false);
            }
            let (Ok(n0), Ok(n1)) = (std::str::from_utf8(&n0_bytes), std::str::from_utf8(&n1_bytes)) else {
                return Ok(false);
            };
            let n0_lines: HashSet<&str> = n0.split('\n').collect();
            let json = matches!(rule, Join::Json(_));
            let mut covered = false;
            for (place, seen) in seen_diffs {
                let Some(seen_entry) = seen.get(raw_path) else { continue };
                if seen_entry[0] != next_entry[0] || seen_entry[1] != next_entry[1] {
                    continue;
                }
                let (w0_bytes, w1_bytes) = (self.contents(&seen_entry[2])?, self.contents(&seen_entry[3])?);
                if w0_bytes.contains(&0) || w1_bytes.contains(&0) {
                    continue;
                }
                let (Ok(w0), Ok(w1)) = (std::str::from_utf8(&w0_bytes), std::str::from_utf8(&w1_bytes)) else {
                    continue;
                };
                let w0_lines: HashSet<&str> = w0.split('\n').collect();
                let w_added: HashSet<&str> = w1.split('\n').filter(|l| !w0_lines.contains(l)).collect();
                let lines_ok = n1.split('\n').all(|line| {
                    n0_lines.contains(line)
                        || w_added.contains(line)
                        || (json && line.strip_suffix(',').is_some_and(|stem| n0_lines.contains(stem) || w_added.contains(stem)))
                });
                if !lines_ok {
                    continue;
                }
                let paths = BTreeSet::from([path.clone()]);
                let since = if place.parent == next.place.parent {
                    &empty
                } else if place.parent == was.place.parent {
                    theirs
                } else {
                    if !since_cache.contains_key(&place.parent) {
                        since_cache.insert(&place.parent, self.between(&place.parent, &next.place.parent)?);
                    }
                    &since_cache[&place.parent]
                };
                if !before.rescan_same_lines(&paths, since) {
                    covered = true;
                    break;
                }
            }
            if !covered {
                return Ok(false);
            }
        }
        Ok(true)
    }

    /// Raw diff entries `[src_mode, dst_mode, src_oid, dst_oid]` per path for `place.parent..place.commit`.
    pub(crate) fn raw_diff(&self, place: &Place) -> Said<RawDiff> {
        self.raw_diff_trees(&self.tree(&place.parent)?, &self.tree(&place.commit)?)
    }

    pub(crate) fn raw_diff_trees(&self, a: &Oid, b: &Oid) -> Said<RawDiff> {
        let out = self.run(
            self.command(&["diff-tree", "-r", "--raw", "--no-renames", "--no-abbrev", "--no-commit-id", "-z", a.as_str(), b.as_str()]),
            None,
        )?;
        let mut parts = out.split(|&b| b == 0);
        let mut map = BTreeMap::new();
        while let Some(meta) = parts.next() {
            if meta.is_empty() {
                break;
            }
            let Some(path) = parts.next() else {
                return Err("diff-tree ended without a path".into());
            };
            let meta = std::str::from_utf8(meta).map_err(|_| "diff-tree gave non-utf8 metadata")?;
            let meta = meta.strip_prefix(':').ok_or_else(|| format!("diff-tree said {meta:?}"))?;
            let cols: Vec<&str> = meta.split(' ').collect();
            let [src_mode, dst_mode, src_oid, dst_oid, _status] = cols[..] else {
                return Err(format!("diff-tree said {meta:?}"));
            };
            map.insert(path.to_vec(), [src_mode.into(), dst_mode.into(), src_oid.into(), dst_oid.into()]);
        }
        Ok(map)
    }

    /// Every path that differs between two commits.
    pub(crate) fn between(&self, a: &Oid, b: &Oid) -> Said<BTreeSet<String>> {
        self.between_trees(&self.tree(a)?, &self.tree(b)?)
    }

    fn between_trees(&self, a: &Oid, b: &Oid) -> Said<BTreeSet<String>> {
        if a == b {
            return Ok(BTreeSet::new());
        }
        self.look(|look| {
            // A line that names no object comes back as it is: the end of the answer.
            look.trees.ask(&format!("{a} {b}\n.\n"))?;
            let mut paths = BTreeSet::new();
            let first = look.trees.next()?;
            if first != format!("{a} {b}").as_bytes() {
                return Err(format!("diff-tree said {:?}", String::from_utf8_lossy(&first)));
            }
            loop {
                match look.trees.next()?.as_slice() {
                    b"." => return Ok(paths),
                    path => paths.insert(shown(unquoted(path))),
                };
            }
        })
    }

    /// The id and the type of what a name leads to. None: nothing there.
    fn known(&self, name: &str) -> Said<Option<(String, String)>> {
        self.look(|look| object(&mut look.objects, name))
    }

    fn tree(&self, of: &Oid) -> Said<Oid> {
        oid(&self.known(&format!("{of}^{{tree}}"))?.ok_or_else(|| format!("{of} is not in the store"))?.0)
    }

    pub(crate) fn parents(&self, of: &Oid) -> Said<Vec<Oid>> {
        let line = self.git(&["rev-list", "--parents", "--max-count=1", of.as_str()])?;
        line.split_whitespace().skip(1).map(oid).collect()
    }

    /// Two commits, `a`'s tree and `b`'s tree each over `base`: what a merge over a named base asks of
    /// merge-tree (`--merge-base`, Git 2.40), for every git that reads two names a line. The one merge
    /// base of these two is `base`, so they merge as `base -- a b` does.
    pub(crate) fn over_sides(&self, a: &Oid, b: &Oid, base: &Oid) -> Said<(Oid, Oid)> {
        let side = |of: &Oid| -> Said<Oid> {
            let tree = self.tree(of)?;
            let mut make = self.command(&["commit-tree", tree.as_str(), "-p", base.as_str(), "-m", "land merge over"]);
            for who in ["AUTHOR", "COMMITTER"] {
                make.env(format!("GIT_{who}_NAME"), "land").env(format!("GIT_{who}_EMAIL"), "land@localhost");
            }
            oid(String::from_utf8_lossy(&self.run(make, None)?).trim())
        };
        Ok((side(a)?, side(b)?))
    }

    pub(crate) fn contents(&self, name: &str) -> Said<Vec<u8>> {
        if name.contains('\n') {
            return self.run(self.command(&["cat-file", "blob", name]), None);
        }
        self.look(|look| {
            look.objects.ask(&format!("contents {name}\n"))?;
            let line = String::from_utf8_lossy(&look.objects.next()?).into_owned();
            let size: usize = line.rsplit_once(' ').and_then(|(_, n)| n.parse().ok()).ok_or_else(|| format!("cat-file said {line:?} of {name}"))?;
            let mut text = Vec::with_capacity(size + 1);
            while text.len() <= size {
                text.extend(look.objects.next()?);
                text.push(b'\n');
            }
            text.truncate(size);
            Ok(text)
        })
    }

    /// Returns `Some(size)` if the blob holds a NUL byte (`0x00`), or `None` if it has none.
    /// Streams chunks from the open `cat-file --batch-command` process without buffering the whole blob.
    pub(crate) fn blob_binary_size(&self, oid: &str) -> Said<Option<usize>> {
        if oid.contains('\n') {
            let raw = self.run(self.command(&["cat-file", "blob", oid]), None)?;
            return Ok(raw.contains(&0).then_some(raw.len()));
        }
        self.look(|look| {
            look.objects.ask(&format!("contents {oid}\n"))?;
            let line = String::from_utf8_lossy(&look.objects.next()?).into_owned();
            let size: usize = line.rsplit_once(' ').and_then(|(_, n)| n.parse().ok()).ok_or_else(|| format!("cat-file said {line:?} of {oid}"))?;
            let (mut seen, mut has_nul) = (0usize, false);
            while seen <= size {
                let chunk = look.objects.next()?;
                if !has_nul && chunk.contains(&0) {
                    has_nul = true;
                }
                seen = seen.saturating_add(chunk.len()).saturating_add(1);
            }
            Ok(has_nul.then_some(size))
        })
    }

    /// What `name` leads to, `None` where nothing is there. An error is a read that failed, never an empty file.
    pub(crate) fn contents_or_none(&self, name: &str) -> Said<Option<Vec<u8>>> {
        // `info` says "missing" where the contents answer fails its size line; the batch protocol takes no newline.
        if !name.contains('\n') && self.known(name)?.is_none() {
            return Ok(None);
        }
        self.contents(name).map(Some)
    }

    /// Asks the open process. It is started again, once, when it ended or main has other `.gitattributes`.
    fn raw(&self, head: &Oid, take: &Take) -> Said<Raw> {
        let mut held = held(&self.git);
        let first = self.raw_once(&mut held, head, take);
        if first.is_ok() || held.is_some() {
            return first;
        }
        let second = self.raw_once(&mut held, head, take);
        second.map_err(|e| format!("{e} (asked twice)"))
    }

    /// An error of the pipe itself closes the process (`held` is empty); an answer about an object leaves it open.
    fn raw_once(&self, held: &mut MutexGuard<'_, Option<Open>>, head: &Oid, take: &Take) -> Said<Raw> {
        // A commit that is not here ends merge-tree. It is asked of another process first.
        for id in [Some(head), Some(&take.tip), take.over.as_ref()].into_iter().flatten() {
            if self.known(id.as_str())?.is_none_or(|(_, what)| what != "commit") {
                return Err(format!("{id} is not a commit in the store"));
            }
        }
        let attributes = self.known(&format!("{head}:.gitattributes"))?.map(|(id, _)| id);
        // cat-file has one word for a file that main does not have and for one whose content is gone, and merge-tree
        // then merges without attributes and says clean. The tree itself knows.
        if attributes.is_none() && !self.git(&["ls-tree", head.as_str(), ".gitattributes"])?.is_empty() {
            return Err(format!("the .gitattributes of {head} do not read"));
        }
        // An old git's open merge is keyed by the head: the attributes it reads are the head's whole tree of them.
        let key = if self.attr_git() { attributes } else { Some(head.to_string()) };
        // `over` names the merge's base. A line of two names has no room for it before Git 2.40, so the
        // sides go as commits over it: their one merge base is `over`, and every git merges them alike.
        let (left, right) = match &take.over {
            Some(over) => self.over_sides(head, &take.tip, over)?,
            None => (head.clone(), take.tip.clone()),
        };
        let line = format!("{left} {right}\n");
        // A git whose merge-tree answers `--stdin` only when its input ends gets a process per merge.
        if self.merge_eof.load(Ordering::SeqCst) {
            return self.raw_each(head, &line);
        }
        let mut open = match held.take().filter(|open| open.attributes == key) {
            Some(open) => open,
            None => {
                let mut merge = self.command(&[]);
                let attrs = self.attr_source(head, &mut merge)?;
                merge.args(["merge-tree", "--write-tree", "--stdin", "--no-messages", "-z"]);
                let mut talk = Talk::open(merge, 0, self.merge_probe, "land-merge-tree-read")?;
                // Asked once, briefly: a git that answers a line at a time answers a merge of a commit with itself;
                // one that waits for its input to end does not, and every merge then gets a process of its own.
                talk.ask(&format!("{head} {head}\n"))?;
                match talk.next() {
                    Ok(first) => {
                        read_merge_from(&mut talk, first)?;
                        talk.limit = self.limit;
                        Open { merge: talk, attributes: key, _attrs: attrs }
                    }
                    Err(_) => {
                        eprintln!("git merge-tree --stdin answers only when its input ends: one merge-tree per merge");
                        self.merge_eof.store(true, Ordering::SeqCst);
                        return self.raw_each(head, &line);
                    }
                }
            }
        };
        open.merge.ask(&line)?;
        let raw = read_merge(&mut open.merge)?;
        **held = Some(open);
        Ok(raw)
    }

    /// The merge of `line` on a merge-tree process of its own, its input ended: for a git whose `--stdin` answers only
    /// then. Slower than the one that stays open, and it answers the same.
    fn raw_each(&self, head: &Oid, line: &str) -> Said<Raw> {
        let mut merge = self.command(&[]);
        let attrs = self.attr_source(head, &mut merge)?;
        merge.args(["merge-tree", "--write-tree", "--stdin", "--no-messages", "-z"]);
        let mut talk = Talk::open(merge, 0, self.limit, "land-merge-tree-read")?;
        talk.ask(line)?;
        talk.close_input();
        let raw = read_merge(&mut talk);
        drop(talk);
        drop(attrs);
        raw
    }

    /// Whether `git merge-tree` knows `--attr-source` (Git 2.41), asked once of `git --version`. An answer
    /// that does not parse is taken as yes: the flag's own error says what is wrong.
    fn attr_git(&self) -> bool {
        match self.attr_git.load(Ordering::Relaxed) {
            0 => {}
            n => return n == 1,
        }
        let has = self
            .git(&["--version"])
            .ok()
            .and_then(|v| {
                let v = v.strip_prefix("git version ")?;
                let v: String = v.chars().take_while(|c| c.is_ascii_digit() || *c == '.').collect();
                let mut it = v.split('.');
                let (major, minor) = (it.next()?.parse::<u32>().ok()?, it.next()?.parse::<u32>().ok()?);
                Some(major > 2 || (major == 2 && minor >= 41))
            })
            .unwrap_or(true);
        self.attr_git.store(if has { 1 } else { 2 }, Ordering::Relaxed);
        has
    }

    /// Gives `merge` the attributes of `head`'s tree and answers the folder holding them when the git is
    /// too old for `--attr-source`: it reads `.gitattributes` from the folder it runs in, so they are
    /// written there, and `core.bare=false` has a bare store read them too.
    fn attr_source(&self, head: &Oid, merge: &mut Command) -> Said<Option<AttrDir>> {
        if self.attr_git() {
            merge.arg(format!("--attr-source={head}"));
            return Ok(None);
        }
        let dir = self.attr_dir(head)?;
        merge.arg("-c").arg("core.bare=false").current_dir(&dir.0);
        Ok(Some(dir))
    }

    /// The `.gitattributes` files of `head`'s tree under a fresh folder in the store, removed when the
    /// merge process that reads them ends.
    fn attr_dir(&self, head: &Oid) -> Said<AttrDir> {
        let n = self.temp.fetch_add(1, Ordering::Relaxed);
        let dir = self.repo.store.join(format!("land-attrs-{}-{n}", std::process::id()));
        std::fs::create_dir(&dir).map_err(|e| format!("{}: {e}", dir.display()))?;
        // Only once the folder is ours: its Drop removes it, and a folder that was already there is not ours.
        let dir = AttrDir(dir);
        let out = self.run(self.command(&["ls-tree", "-r", "-z", "--format=%(objectmode) %(objectname) %(path)", head.as_str()]), None)?;
        for record in out.split(|b| *b == 0) {
            let Some(first) = record.iter().position(|b| *b == b' ') else { continue };
            let Some(second) = record[first + 1..].iter().position(|b| *b == b' ').map(|p| first + 1 + p) else { continue };
            let (mode, path) = (&record[..first], &record[second + 1..]);
            if !(mode.starts_with(b"100") || mode == b"120000") {
                continue;
            }
            let Ok(path) = std::str::from_utf8(path) else { continue };
            if path.starts_with('/') || path.split('/').any(|p| p.is_empty() || p == "..") {
                continue;
            }
            // An old git reads attribute files by name: the head's other files are not written here.
            if path.rsplit('/').next() != Some(".gitattributes") {
                continue;
            }
            let blob = std::str::from_utf8(&record[first + 1..second]).map_err(|_| "ls-tree gave a non-utf8 blob")?;
            let text = self.contents(blob)?;
            let at = dir.0.join(path);
            if let Some(parent) = at.parent() {
                std::fs::create_dir_all(parent).map_err(|e| format!("{}: {e}", parent.display()))?;
            }
            std::fs::write(&at, text).map_err(|e| format!("{}: {e}", at.display()))?;
        }
        Ok(dir)
    }

    /// Asks the processes that read the store. After an error they are started again, once.
    fn look<T>(&self, ask: impl Fn(&mut Look) -> Said<T>) -> Said<T> {
        let mut held = held(&self.look);
        let mut once = || -> Said<T> {
            let mut look = match held.take() {
                Some(look) => look,
                None => {
                    let open = |args: &[&str], name: &'static str| Talk::open(self.command(args), b'\n', self.limit, name);
                    Look {
                        objects: open(&["cat-file", "--batch-command=%(objectname) %(objecttype) %(objectsize)"], "land-cat-file-read")?,
                        trees: open(&["-c", "core.quotePath=true", "diff-tree", "--stdin", "-r", "--name-only", "--no-renames"], "land-diff-tree-read")?,
                    }
                }
            };
            let answer = ask(&mut look)?;
            *held = Some(look);
            Ok(answer)
        };
        once().or_else(|_| once())
    }

    /// The entry an unmerged path gets by the project's own rule. The inner `Err` is a conflict and what clashes.
    fn join(&self, head: &Oid, tip: &Oid, path: &[u8], sides: &BTreeMap<u8, Side>) -> Said<Result<Entry, String>> {
        let no_rule = Ok(Err(String::new()));
        let Ok(name) = std::str::from_utf8(path) else { return no_rule };
        let Some(how) = self.rule(name) else { return no_rule };
        let (Some(ours), Some(theirs)) = (sides.get(&2), sides.get(&3)) else { return Ok(Err("gone on one side".into())) };
        let file = |s: &Side| s.mode.starts_with("100");
        if !file(ours) || !file(theirs) {
            return no_rule;
        }
        let entry = |blob: &str| format!("{} {blob}\t{name}\0", ours.mode).into_bytes();
        if *how == Join::Generated {
            return Ok(Ok(Entry { entry: entry(&ours.blob), stale: true, chosen: Vec::new() }));
        }
        let read = |s: &Side| self.contents(&s.blob);
        let mut base = sides.get(&1).map(read).transpose()?.unwrap_or_default();
        // Two histories that took each other in have more than one base. Git merges those first and leaves its marks in the
        // file where they clash; one of them is a base too.
        if base.split(|c| *c == b'\n').any(|l| l.starts_with(b"<<<<<<<")) {
            let one = self.git(&["merge-base", head.as_str(), tip.as_str()])?;
            let there = self.git(&["ls-tree", "--format=%(objectname)", &one, "--", &format!(":(literal){name}")])?;
            base = if there.is_empty() { Vec::new() } else { self.contents(&there)? };
        }
        let joined = match how.join(&base, &read(ours)?, &read(theirs)?) {
            Ok(joined) => joined,
            Err(why) => return Ok(Err(why)),
        };
        let id = self.run(self.command(&["hash-object", "-w", "--stdin"]), Some(&joined.text))?;
        Ok(Ok(Entry { entry: entry(String::from_utf8_lossy(&id).trim()), stale: false, chosen: joined.chosen }))
    }

    /// The tree with these entries in place of its own, through an index of its own.
    pub(crate) fn with_entries(&self, tree: &Oid, entries: &[Vec<u8>]) -> Said<Oid> {
        let n = self.temp.fetch_add(1, Ordering::Relaxed);
        let index = self.repo.store.join(format!("land-index-{}-{n}", std::process::id()));
        let git = |args: &[&str], input: Option<&[u8]>| {
            let mut cmd = self.command(args);
            cmd.env("GIT_INDEX_FILE", &index);
            self.run(cmd, input)
        };
        let made = git(&["read-tree", tree.as_str()], None)
            .and_then(|_| git(&["update-index", "-z", "--index-info"], Some(&entries.concat())))
            .and_then(|_| git(&["write-tree"], None));
        let _ = std::fs::remove_file(&index);
        oid(String::from_utf8_lossy(&made?).trim())
    }

    /// The hooks every push goes through. Git passes over a hook it does not find in silence, so it is looked for each time.
    /// None: main is a folder of this machine and the project names no guard.
    pub fn guard(&self) -> Said<Option<&Path>> {
        let to = self.repo.remote.as_deref().unwrap_or("/");
        let Some(guard) = self.repo.guard.as_deref() else {
            let near = to.starts_with('/') || to.starts_with("file://");
            return if near { Ok(None) } else { Err(format!("nothing is published to {to}: the project names no guard. Next: add \"guard\" to its row in {}, the folder of its Git hooks with a pre-push that scans what leaves", crate::project::PROJECTS)) };
        };
        let hook = guard.join("pre-push");
        let runs = std::fs::metadata(&hook).is_ok_and(|m| m.is_file() && m.permissions().mode() & 0o111 != 0); // fail-open-allow: not readable is no guard
        if guard.is_absolute() && runs { Ok(Some(guard)) } else { Err(format!("nothing is published to {to}: its guard {} is not there or does not run. Next: install the hooks of that checkout again", hook.display())) }
    }

    /// What the guard says of pushing `new` onto main `old`, sent nowhere: Git runs pre-push on a dry run too, and only for a
    /// commit that descends from main. `from` is the folder the hooks run in. Some: it refuses, in its own words. None: it
    /// does not, or there is no guard, or main moved and nothing was judged. A push that was not answered is an error.
    pub fn hook_says(&self, old: &Oid, new: &Oid, from: &Path) -> Said<Option<String>> {
        let (Some(remote), Some(guard)) = (&self.repo.remote, self.guard()?) else { return Ok(None) };
        let trunk = format!("refs/heads/{}", self.repo.trunk);
        let mut push = self.command(&["push", "--quiet", "--dry-run", remote, &format!("{new}:{trunk}")]);
        push.current_dir(from).env_remove("GIT_CONFIG_PARAMETERS").env("GIT_CONFIG_COUNT", "1").env("GIT_CONFIG_KEY_0", "core.hooksPath").env("GIT_CONFIG_VALUE_0", guard);
        push.env(ONLY_ASKS, "1");
        let what = command_label(&push);
        let ran = child::bounded(&mut push, None, self.limit).map_err(|e| format!("{what} does not start: {e}"))?;
        match ran.status {
            Some(status) if status.success() => Ok(None),
            Some(_) if self.head()? != *old => Ok(None),
            Some(_) => Ok(Some(ran.err_text().trim().to_owned())),
            None => Err(format!("the pre-push hook ({what}) did not end in {} s", self.limit.as_secs())),
        }
    }

    /// Main as the store knows it is `old`: the hooks look for what is new against that. The folder they run in: a hook may look at
    /// the repository it stands in, and not at the one Git names to it.
    fn ready_for_hooks(&self, old: &str) -> Said<&Path> {
        let known = format!("option no-deref\nupdate HEAD {old}\nupdate refs/remotes/origin/{} {old}\n", self.repo.trunk);
        self.run(self.command(&["update-ref", "--stdin"]), Some(known.as_bytes()))?;
        Ok(self.hooks_folder())
    }

    fn hooks_folder(&self) -> &Path {
        let store = self.store();
        if store.ends_with(".git") { store.parent().unwrap_or(store) } else { store }
    }

    /// Whether the guard still judges nothing of what waits ([only_blind]), asked of it on main as it is now. It writes no ref, for
    /// the push of another change can be under way in this store. No answer is no sight.
    pub(crate) fn still_blind(&self, take: &Take) -> bool {
        let ask = || -> Said<bool> {
            let head = self.head()?;
            let Merge::Clean(m) = self.merge(&head, take) else { return Ok(false) };
            Ok(self.hook_says(&head, &m.place.commit, self.hooks_folder())?.is_some_and(|said| only_blind(&said)))
        };
        ask().unwrap_or(true)
    }

    /// [Self::hook_says], of a commit that is about to be main and that no push of ours brings there.
    pub(crate) fn hooks_say(&self, old: &Oid, new: &Oid) -> Said<Option<String>> {
        self.guard()?.map_or(Ok(None), |_| self.hook_says(old, new, self.ready_for_hooks(old.as_str())?))
    }

    /// What [Self::keeps] says now.
    pub(crate) fn kept(&self) -> Said<Option<String>> {
        self.keeps.as_ref().map_or(Ok(None), |ask| ask()).map_err(|why| format!("whether people keep main is not known, so nothing was pushed: {why}"))
    }

    pub(crate) fn store(&self) -> &Path {
        &self.repo.store
    }

    /// In: this commit is main now. Again: main is another one. Split: main is as it was and does not take this. What Git
    /// said decides nothing: main itself is read, and the observed remote head is returned so callers need not poll it again.
    fn swap(&self, old: &Oid, new: &Oid) -> Said<(Sent, String, Option<Oid>)> {
        let trunk = format!("refs/heads/{}", self.repo.trunk);
        // A push under a lease is a forced one: what does not descend from main would take commits out of it.
        if !history::holds(self, new, old)? {
            let why = format!("nothing was pushed: {new} does not descend from {old}, and no push takes a commit out of main");
            eprintln!("{why}");
            return Ok((Sent::Again, why, Some(self.head()?)));
        }
        let (new_str, old) = (new.as_str(), old.as_str());
        let said = match &self.repo.remote {
            None => self.git(&["update-ref", &trunk, new_str, old]).map(drop),
            Some(remote) => {
                let mut push = self.command(&["push", "--quiet", &format!("--force-with-lease={trunk}:{old}"), remote, &format!("{new_str}:{trunk}")]);
                if let Some(guard) = self.guard()? {
                    push.current_dir(self.ready_for_hooks(old)?);
                    push.env_remove("GIT_CONFIG_PARAMETERS").env("GIT_CONFIG_COUNT", "1").env("GIT_CONFIG_KEY_0", "core.hooksPath").env("GIT_CONFIG_VALUE_0", guard);
                }
                self.run(push, None).map(drop)
            }
        };
        let Err(why) = said else { return Ok((Sent::In, String::new(), Some(new.clone()))) };
        let now = self.head().map_err(|e| format!("{new_str} may be main or not: {why}; {e}"))?;
        if now.as_str() == old {
            return Ok((Sent::Split, format!("main did not take the change: {why}"), Some(now)));
        }
        // The word of a swap that went through can be lost, and others may already stand on it.
        let mut asked = self.command(&["merge-base", "--is-ancestor", new_str, now.as_str()]);
        match child::bounded(&mut asked, None, self.limit).ok().and_then(|b| b.code()) {
            Some(0) => Ok((Sent::In, why, Some(now))),
            Some(1) => Ok((Sent::Again, why, Some(now))),
            _ => Err(format!("{new_str} may be main or not: {why}")),
        }
    }

    pub(crate) fn command(&self, args: &[&str]) -> Command {
        // A stand-in git, in tests only.
        #[cfg(test)]
        let program = self.git_bin.as_deref().unwrap_or_else(|| Path::new("git"));
        #[cfg(not(test))]
        let program = "git";
        let mut cmd = Command::new(program);
        for name in ["GIT_DIR", "GIT_WORK_TREE", "GIT_INDEX_FILE", "GIT_OBJECT_DIRECTORY", "GIT_ALTERNATE_OBJECT_DIRECTORIES", "GIT_NAMESPACE", "GIT_NO_REPLACE_OBJECTS"] {
            cmd.env_remove(name);
        }
        for who in ["AUTHOR", "COMMITTER"] {
            cmd.env(format!("GIT_{who}_NAME"), &self.repo.name).env(format!("GIT_{who}_EMAIL"), &self.repo.email);
        }
        cmd.env("LC_ALL", "C").env("GIT_TERMINAL_PROMPT", "0").arg("--git-dir").arg(&self.repo.store).args(args);
        cmd
    }

    /// A command of the project itself, run in the store.
    pub(crate) fn project(&self, program: &str, args: impl Iterator<Item = String>) -> Said<Vec<u8>> {
        let mut cmd = Command::new(program);
        cmd.args(args).current_dir(&self.repo.store).env("GIT_DIR", &self.repo.store).env_remove("GIT_WORK_TREE").env_remove("GIT_INDEX_FILE");
        self.run(cmd, None)
    }

    pub(crate) fn git(&self, args: &[&str]) -> Said<String> {
        let out = self.run(self.command(args), None)?;
        Ok(String::from_utf8_lossy(&out).trim().to_string())
    }

    pub(crate) fn run(&self, cmd: Command, input: Option<&[u8]>) -> Said<Vec<u8>> {
        self.run_within(cmd, input, self.limit).map_err(RunErr::into_msg)
    }

    fn run_within(&self, mut cmd: Command, input: Option<&[u8]>, limit: Duration) -> Result<Vec<u8>, RunErr> {
        let what = command_label(&cmd);
        #[cfg(test)]
        self.started.fetch_add(1, Ordering::SeqCst);
        let out = child::bounded(&mut cmd, input, limit).map_err(|e| RunErr::Other(format!("{what} does not start: {e}")))?;
        match out.status {
            Some(status) if status.success() => Ok(out.out),
            Some(status) => {
                // A command of the project can say why on either.
                let (err, said) = (out.err_text(), String::from_utf8_lossy(&out.out));
                Err(RunErr::Other(format!("{what} {status}: {}", if err.trim().is_empty() { said.trim() } else { err.trim() })))
            }
            None => Err(RunErr::TimedOut(format!("{what} did not end in {} s", limit.as_secs()))),
        }
    }
}

enum RunErr {
    TimedOut(String),
    Other(String),
}

impl RunErr {
    fn into_msg(self) -> String {
        match self {
            Self::TimedOut(s) | Self::Other(s) => s,
        }
    }
}

/// Safe, credential-free label for `cmd` (e.g. `git fetch`, `git ls-remote`, `git push`),
/// skipping global git flags and never including URLs, paths, refspecs, or message text.
fn command_label(cmd: &Command) -> String {
    let program = Path::new(cmd.get_program()).file_name().and_then(|s| s.to_str()).unwrap_or("command");
    if program != "git" {
        return program.to_owned();
    }
    let mut skip_next = false;
    for arg in cmd.get_args() {
        if skip_next {
            skip_next = false;
            continue;
        }
        let Some(token) = arg.to_str() else { continue };
        if matches!(token, "-C" | "-c" | "--git-dir" | "--work-tree" | "--namespace" | "--config-env" | "--super-prefix" | "--exec-path") {
            skip_next = true;
            continue;
        }
        if token.starts_with('-') {
            continue;
        }
        let safe_subcommand = !token.is_empty() && token.len() <= 32 && token.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-');
        if safe_subcommand {
            return format!("git {token}");
        }
        break;
    }
    "git".to_owned()
}

type RawDiff = BTreeMap<Vec<u8>, [String; 4]>;

struct Unseen {
    /// Needs `before.scan(&next)` before entering.
    fresh: bool,
    /// Not solely the clean join of `was` and `theirs` (invalidates `Check::Types`).
    strange: bool,
    /// At least one path in `next` differs in raw diff from every place in `looked`.
    diff_changed: bool,
}

struct Built {
    tree: Oid,
    stale: BTreeSet<String>,
    chosen: Vec<String>,
}

/// The end of a way that has nothing to publish.
fn ended(merge: Merge) -> Went {
    match merge {
        Merge::Conflict(paths) => Went::Conflict(paths),
        Merge::AlreadyIn => Went::AlreadyIn,
        Merge::Unknown(why) => Went::Unknown(why),
        Merge::Clean(_) => Went::Unknown("a clean merge ended before its swap".into()),
    }
}

/// The id and the type of what a name leads to. None: nothing there.
fn object(objects: &mut Talk, name: &str) -> Said<Option<(String, String)>> {
    objects.ask(&format!("info {name}\n"))?;
    let line = String::from_utf8_lossy(&objects.next()?).into_owned();
    match line.split(' ').collect::<Vec<_>>()[..] {
        [id, what, _] if oid(id).is_ok() => Ok(Some((id.into(), what.into()))),
        [.., "missing"] => Ok(None),
        _ => Err(format!("cat-file said {line:?} of {name}")),
    }
}

/// One answer: "1" clean or "0" conflict, the tree, one entry per side of an unmerged path, an empty field.
fn read_merge(merge: &mut Talk) -> Said<Raw> {
    let first = merge.next()?;
    read_merge_from(merge, first)
}

/// The same, its first word already read: the probe of the merge-tree reads that word on its own short deadline.
fn read_merge_from(merge: &mut Talk, first: Vec<u8>) -> Said<Raw> {
    let clean = match first.as_slice() {
        b"1" => true,
        b"0" => false,
        other => return Err(format!("merge-tree said {:?}", String::from_utf8_lossy(other))),
    };
    let tree = oid(&String::from_utf8_lossy(&merge.next()?))?;
    let mut left: BTreeMap<Vec<u8>, BTreeMap<u8, Side>> = BTreeMap::new();
    loop {
        let entry = merge.next()?;
        if entry.is_empty() {
            break;
        }
        let bad = || format!("merge-tree named a path as {:?}", String::from_utf8_lossy(&entry));
        let tab = entry.iter().position(|c| *c == b'\t').ok_or_else(bad)?;
        let (words, path) = (String::from_utf8_lossy(&entry[..tab]).into_owned(), entry[tab + 1..].to_vec());
        let words: Vec<&str> = words.split(' ').collect();
        let [mode, blob, stage] = words[..] else { return Err(bad()) };
        let stage = stage.parse().map_err(|_| bad())?;
        left.entry(path).or_default().insert(stage, Side { mode: mode.into(), blob: blob.into() });
    }
    if clean && !left.is_empty() {
        return Err("merge-tree said clean and named unmerged paths".into());
    }
    Ok(Raw { clean, tree, left })
}

/// `*` stands for anything within a folder, `**` for anything at all.
pub(crate) fn matches(pattern: &[u8], path: &[u8]) -> bool {
    match pattern {
        [] => path.is_empty(),
        [b'*', b'*', rest @ ..] => (0..=path.len()).any(|n| matches(rest, &path[n..])),
        [b'*', rest @ ..] => {
            let end = path.iter().position(|c| *c == b'/').unwrap_or(path.len());
            (0..=end).any(|n| matches(rest, &path[n..]))
        }
        [c, rest @ ..] => path.first() == Some(c) && matches(rest, &path[1..]),
    }
}

pub(crate) fn oid(text: &str) -> Said<Oid> {
    Oid::try_from(text.to_string())
}

/// A path as Git writes it in a line: one with a sign that would break the line stands in quotes, as in C.
pub(crate) fn unquoted(line: &[u8]) -> Vec<u8> {
    let Some(inner) = line.strip_prefix(b"\"").and_then(|l| l.strip_suffix(b"\"")) else { return line.to_vec() };
    let (mut path, mut rest) = (Vec::with_capacity(inner.len()), inner);
    while let [sign, after @ ..] = rest {
        let (sign, after) = match (sign, after) {
            (b'\\', [a @ b'0'..=b'3', b @ b'0'..=b'7', c @ b'0'..=b'7', after @ ..]) => ((a - b'0') * 64 + (b - b'0') * 8 + (c - b'0'), after),
            (b'\\', [sign, after @ ..]) => (match sign { b'n' => b'\n', b't' => b'\t', b'r' => b'\r', b'a' => 7, b'b' => 8, b'v' => 11, b'f' => 12, other => *other }, after),
            _ => (*sign, after),
        };
        path.push(sign);
        rest = after;
    }
    path
}

/// A path as text. One that is not UTF-8 is shown escaped, so two of them never read the same.
fn shown(path: impl AsRef<[u8]>) -> String {
    let path = path.as_ref();
    std::str::from_utf8(path).map_or_else(|_| path.escape_ascii().to_string(), String::from)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn timeout_error_names_git_subcommand_without_leaking_urls_or_messages() {
        let secret_url = "https://alice:top-secret-token@example.invalid/org/repo.git";
        let secret_msg = "confidential commit body text";

        let mut fetch = Command::new("git");
        fetch.args(["--git-dir", "/tmp/private-store.git", "fetch", "--quiet", secret_url, "refs/heads/main"]);
        assert_eq!(command_label(&fetch), "git fetch");

        let mut ls_remote = Command::new("git");
        ls_remote.args(["--git-dir", "/tmp/private-store.git", "ls-remote", "--exit-code", secret_url, "refs/heads/main"]);
        assert_eq!(command_label(&ls_remote), "git ls-remote");

        let mut commit = Command::new("git");
        commit.args(["-C", "/tmp/repo", "-c", "user.name=alice", "--git-dir=/tmp/repo/.git", "commit-tree", "-m", secret_msg]);
        let commit_label = command_label(&commit);
        assert_eq!(commit_label, "git commit-tree");
        assert!(!commit_label.contains(secret_msg));

        let mut push = Command::new("git");
        push.args(["--git-dir", "/tmp/store", "push", "--quiet", "--dry-run", secret_url, "abc:refs/heads/main"]);
        let push_label = command_label(&push);
        assert_eq!(push_label, "git push");
        assert!(!push_label.contains("top-secret-token"));
        assert!(!push_label.contains("example.invalid"));

        // Non-git command keeps only program basename and drops all args/URLs.
        let mut proj = Command::new("/opt/hooks/parts.sh");
        proj.args([secret_url, secret_msg]);
        assert_eq!(command_label(&proj), "parts.sh");

        // Live timeout through Merger::run names the git subcommand and never leaks URL/creds.
        let mut merger = Merger::new(Repo {
            store: PathBuf::from("/tmp"),
            remote: None,
            trunk: "main".into(),
            joins: BTreeMap::new(),
            name: "t".into(),
            email: "t@example.invalid".into(),
            swaps: 1,
            guard: None,
        });
        assert_eq!(merger.limit, Duration::from_secs(120));
        assert_eq!(merger.head_limit, Duration::from_secs(20));

        // ls-remote uses its own shorter `head_limit` (default 20 s) and retries at once on timeout,
        // without waiting for `limit` (120 s) and without leaking any remote/URL text.
        let dir = std::env::temp_dir().join(format!("fleetd-land-ls-remote-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let bare = dir.join("remote.git");
        let work = dir.join("work");
        let store = dir.join("store.git");
        std::fs::create_dir_all(&work).unwrap();
        let run_git = |cwd: &Path, args: &[&str]| {
            let out = Command::new("git").current_dir(cwd).args(args).output().unwrap();
            assert!(out.status.success(), "git {args:?} failed: {}", String::from_utf8_lossy(&out.stderr));
            String::from_utf8_lossy(&out.stdout).trim().to_owned()
        };
        run_git(&dir, &["init", "--bare", "-q", "-b", "main", bare.to_str().unwrap()]);
        run_git(&work, &["init", "-q", "-b", "main"]);
        run_git(&work, &["config", "user.name", "t"]);
        run_git(&work, &["config", "user.email", "t@example.invalid"]);
        std::fs::write(work.join("a.txt"), "hi\n").unwrap();
        run_git(&work, &["add", "a.txt"]);
        run_git(&work, &["commit", "-q", "-m", "init"]);
        run_git(&work, &["push", "-q", bare.to_str().unwrap(), "HEAD:refs/heads/main"]);
        let expected = oid(&run_git(&work, &["rev-parse", "HEAD"])).unwrap();
        run_git(&dir, &["clone", "--bare", "-q", bare.to_str().unwrap(), store.to_str().unwrap()]);

        // Fake upload-pack script: hangs on first call, answers on second call.
        let marker = dir.join("hung-once");
        let always = dir.join("hang-always");
        let script = dir.join("upload-pack.sh");
        std::fs::write(
            &script,
            format!(
                "#!/bin/sh\nif [ -f '{}' ]; then exec sleep 30; fi\nif [ ! -f '{}' ]; then : > '{}'; exec sleep 30; fi\nexec git-upload-pack \"$@\"\n",
                always.display(),
                marker.display(),
                marker.display(),
            ),
        )
        .unwrap();
        std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();
        run_git(&store, &["config", "remote.origin.uploadpack", script.to_str().unwrap()]);

        merger.repo.store = store.clone();
        merger.repo.remote = Some("origin".into());
        merger.head_limit = Duration::from_millis(300);

        assert_eq!(merger.head().unwrap(), expected, "ls-remote must retry at once after head_limit timeout and succeed");
        assert!(marker.exists(), "first ls-remote attempt must have hung before the immediate retry succeeded");

        // When both ls-remote attempts hang, head() fails using `head_limit` (0 s), not `limit` (120 s).
        std::fs::write(&always, "").unwrap();
        let err = merger.head().unwrap_err();
        assert_eq!(err, "git ls-remote did not end in 0 s", "ls-remote timeout must use head_limit and name git ls-remote");
        assert!(!err.contains("top-secret-token") && !err.contains("example.invalid") && !err.contains(secret_msg), "timeout leaked args: {err}");

        let _ = std::fs::remove_dir_all(&dir);
    }

    struct PassHook<F: Fn() + Send + Sync>(F);
    impl<F: Fn() + Send + Sync> Before for PassHook<F> {
        fn pass(&self, _: &Merged) -> Pass {
            (self.0)();
            Pass::Yes
        }
        fn apart(&self, _: &Merged, _: &BTreeSet<String>) -> bool {
            true
        }
    }

    fn git_in(cwd: &Path, args: &[&str]) -> String {
        let out = Command::new("git").current_dir(cwd).env("GIT_CONFIG_GLOBAL", "/dev/null").args(args).output().unwrap();
        assert!(out.status.success(), "git {args:?} failed: {}", String::from_utf8_lossy(&out.stderr));
        String::from_utf8_lossy(&out.stdout).trim().to_owned()
    }

    fn program(path: &Path, body: &str) {
        std::fs::write(path, body).unwrap();
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o755)).unwrap();
    }

    /// A remote, a checkout that makes changes, the engine's store and its guard, on real repositories.
    struct Stage {
        dir: PathBuf,
        bare: PathBuf,
        work: PathBuf,
        store: PathBuf,
        start: Oid,
        merger: Merger,
    }

    impl Stage {
        fn new(tag: &str) -> Self {
            let dir = std::env::temp_dir().join(format!("fleetd-land-line-{tag}-{}", std::process::id()));
            let _ = std::fs::remove_dir_all(&dir);
            let (bare, work, store, hooks) = (dir.join("remote.git"), dir.join("work"), dir.join("store.git"), dir.join("hooks"));
            std::fs::create_dir_all(&work).unwrap();
            std::fs::create_dir_all(&hooks).unwrap();
            program(&hooks.join("pre-push"), "#!/bin/sh\nexit 0\n");
            git_in(&dir, &["init", "--bare", "-q", "-b", "main", bare.to_str().unwrap()]);
            git_in(&work, &["init", "-q", "-b", "main"]);
            git_in(&work, &["config", "user.name", "t"]);
            git_in(&work, &["config", "user.email", "t@example.invalid"]);
            std::fs::write(work.join("base.txt"), "0\n").unwrap();
            git_in(&work, &["add", "base.txt"]);
            git_in(&work, &["commit", "-q", "-m", "init"]);
            git_in(&work, &["push", "-q", bare.to_str().unwrap(), "HEAD:refs/heads/main"]);
            let start = oid(&git_in(&work, &["rev-parse", "HEAD"])).unwrap();
            git_in(&dir, &["clone", "--bare", "-q", bare.to_str().unwrap(), store.to_str().unwrap()]);
            let merger = Merger::new(Repo { store: store.clone(), remote: Some("origin".into()), trunk: "main".into(), joins: BTreeMap::new(), name: "t".into(), email: "t@example.invalid".into(), swaps: 5, guard: Some(hooks) });
            Stage { dir, bare, work, store, start, merger }
        }

        fn change(&self, from: &Oid, file: &str) -> Take {
            let work = &self.work;
            git_in(work, &["fetch", "-q", self.bare.to_str().unwrap(), "main"]);
            git_in(work, &["checkout", "-q", "--detach", from.as_str()]);
            std::fs::write(work.join(file), file).unwrap();
            git_in(work, &["add", file]);
            git_in(work, &["commit", "-q", "-m", file]);
            git_in(work, &["push", "-q", self.store.to_str().unwrap(), "HEAD:refs/heads/tips/last", "--force"]);
            Take { tip: oid(&git_in(work, &["rev-parse", "HEAD"])).unwrap(), over: None, joins_history: true, message: format!("merge {file}") }
        }
    }

    /// Passes, and has its look made again after every landing of a "guard" file. `back` runs once, at the last moment before the push,
    /// when another has landed since its last merge.
    struct Late<P: Fn() + Send + Sync, B: Fn() -> bool + Send + Sync> {
        pass: P,
        back: B,
        waits: AtomicBool,
        waited: Mutex<Vec<String>>,
        looked: Mutex<Vec<Oid>>,
    }
    impl<P: Fn() + Send + Sync, B: Fn() -> bool + Send + Sync> Before for Late<P, B> {
        fn pass(&self, _: &Merged) -> Pass {
            (self.pass)();
            Pass::Yes
        }
        fn counts(&self, _: &Merged, _: &Merged, _: &BTreeSet<String>, strange: bool) -> bool {
            !strange
        }
        fn scan_changed(&self, theirs: &BTreeSet<String>) -> bool {
            theirs.iter().any(|p| p.starts_with("guard"))
        }
        fn scan(&self, merged: &Merged) -> Pass {
            held(&self.looked).push(merged.place.commit.clone());
            Pass::Yes
        }
        fn behind(&self, _: &str, _: bool) {
            self.waits.store(true, Ordering::SeqCst);
        }
        fn waited(&self, who: &str, _: u64) {
            held(&self.waited).push(who.into());
        }
        fn held_back(&self) -> bool {
            (self.back)()
        }
    }

    /// danger: secret: a merge that nobody looked at goes in, when the line comes back to where it was merged
    #[test]
    fn a_passed_change_is_looked_at_once_where_the_line_ends_and_never_goes_in_unlooked() {
        for (name, comes_back) in [("waits", false), ("comes-back", true)] {
            let at = Stage::new(name);
            let (merger, free) = (&at.merger, PassHook(|| ()));
            let [one, two, mine] = ["guard1.txt", "guard2.txt", "mine.txt"].map(|f| at.change(&at.start, f));
            let land = |take: &Take| {
                let Went::In { merged, .. } = merger.enter(take, &free) else { panic!("{name}: {} is not in", take.message) };
                merged.place.commit
            };
            // The first guard lands while it is checked, and then one stands before it that touches the same.
            let (first, turn) = (Mutex::new(None), Mutex::new(None));
            let pass = || {
                *held(&first) = Some(land(&one));
                *held(&turn) = Some(merger.take_turn(&BTreeSet::from(["mine.txt".into()]), false, &free));
            };
            let second = Mutex::new(None);
            // As when the push it was looked at on brings nothing: main is again where it was merged before that.
            let back = || {
                if held(&second).take().is_some_and(|_: Oid| comes_back) {
                    let first = held(&first).clone().unwrap();
                    git_in(&at.bare, &["update-ref", "refs/heads/main", first.as_str()]);
                    assert_eq!(merger.head().unwrap(), first);
                }
                false
            };
            let late = Late { pass, back, waits: AtomicBool::new(false), waited: Mutex::default(), looked: Mutex::default() };
            let went = std::thread::scope(|s| {
                let t = s.spawn(|| merger.enter(&mine, &late));
                crate::testwait::until("it waits for the turn before it", || late.waits.load(Ordering::SeqCst));
                *held(&second) = Some(land(&two));
                drop(held(&turn).take());
                t.join().unwrap()
            });
            let Went::In { merged, .. } = went else { panic!("{name}: {went:?}") };
            let looked = held(&late.looked).clone();
            assert_eq!((looked.last(), looked.len()), (Some(&merged.place.commit), 1 + usize::from(comes_back)), "{name}: the last look is at what went in");
            assert_eq!((held(&late.waited).len(), merger.take_pushes().iter().map(|p| (p.changes, p.landed)).collect::<Vec<_>>()), (1, vec![(1, Some(true)); 3]), "{name}");
            drop(turn);
            let _ = std::fs::remove_dir_all(&at.dir);
        }
    }

    /// One of a project where a pass counts on a newer head. What a look asks stands in "guard" files, and it owes a new one
    /// after every landing of such a file.
    struct Sees<'a> {
        passes: &'a (dyn Fn() + Sync),
        look: &'a (dyn Fn(&Merged) -> Pass + Sync),
        first: bool,
        one_way: bool,
        waits: AtomicBool,
        looked: Mutex<Vec<Oid>>,
    }
    impl<'a> Sees<'a> {
        fn new(passes: &'a (dyn Fn() + Sync), look: &'a (dyn Fn(&Merged) -> Pass + Sync)) -> Self {
            Self { passes, look, first: false, one_way: false, waits: AtomicBool::new(false), looked: Mutex::default() }
        }
    }
    impl Before for Sees<'_> {
        fn pass(&self, _: &Merged) -> Pass {
            (self.passes)();
            Pass::Yes
        }
        fn first(&self) -> bool {
            self.first
        }
        fn exact(&self, _: &Merged) -> bool {
            self.one_way
        }
        fn road_ms(&self) -> u64 {
            60_000
        }
        fn stands_back(&self, _: &Merged, _: &BTreeSet<String>) -> bool {
            !self.first
        }
        fn crosses(&self, merged: &Merged, theirs: &BTreeSet<String>) -> bool {
            !self.first && (self.scan_changed(theirs) || self.scan_changed(&merged.paths))
        }
        fn counts(&self, _: &Merged, _: &Merged, _: &BTreeSet<String>, strange: bool) -> bool {
            !strange && !self.one_way
        }
        fn scan_changed(&self, theirs: &BTreeSet<String>) -> bool {
            theirs.iter().any(|p| p.starts_with("guard"))
        }
        fn scan(&self, merged: &Merged) -> Pass {
            held(&self.looked).push(merged.place.commit.clone());
            (self.look)(merged)
        }
        fn behind(&self, _: &str, _: bool) {
            self.waits.store(true, Ordering::SeqCst);
        }
    }

    type Passes<'a> = Box<dyn Fn() + Sync + 'a>;
    type Looks<'a> = Box<dyn Fn(&Merged) -> Pass + Sync + 'a>;

    /// danger: secret: of those that wait and are looked at side by side one goes in that nobody looked at as it is, or takes others with it that its red does not concern
    #[test]
    fn those_that_wait_are_looked_at_one_on_another_and_go_in_with_one_push() {
        // Red, and what else happens while the first is still looked at.
        for case in ["all", "one by one", "red in the middle", "red with the one below it", "planted under a new rule", "refused by the hook", "a take-out", "one way"] {
            let mut at = Stage::new(&format!("side-{}", case.replace(' ', "-")));
            at.merger.road_after = 2;
            at.merger.looks_wait = case == "one by one";
            program(&at.dir.join("hooks/pre-push"), "#!/bin/sh\nwhile read -r _ new _ _; do git cat-file -e \"$new:guard-bad.txt\" 2>/dev/null && { echo 'no such file here' >&2; exit 1; }; done; exit 0\n");
            let merger = &at.merger;
            let files = ["guard-1.txt", if case == "refused by the hook" { "guard-bad.txt" } else { "guard-2.txt" }, "mine.txt"];
            let (zero, other) = (at.change(&at.start, "guard-0.txt"), at.change(&at.start, "other.txt"));
            let takes = files.map(|f| at.change(&at.start, f));
            let has = |m: &Merged, file: &str| merger.contents(&format!("{}:{file}", m.place.tree.as_str())).is_ok();
            let (passed, open, go) = (AtomicUsize::new(0), AtomicUsize::new(0), AtomicBool::new(false));
            let until = |what: &str, is: &dyn Fn() -> bool| crate::testwait::until(&format!("{case}: {what}"), is);
            let passes: Vec<Passes> = (0..3).map(|n| {
                let (passed, open, until) = (&passed, &open, &until);
                Box::new(move || {
                    passed.fetch_add(1, Ordering::SeqCst);
                    until("another lands while they are checked", &|| open.load(Ordering::SeqCst) > n);
                }) as Passes
            }).collect();
            let red = AtomicBool::new(false);
            let looks: Vec<Looks> = (0..3).map(|n| {
                let (go, red, until, has) = (&go, &red, &until, &has);
                Box::new(move |m: &Merged| {
                    if n == 0 {
                        until("the first is looked at as long as the others need", &|| go.load(Ordering::SeqCst));
                    }
                    let below = case == "red with the one below it";
                    let no = ((below || case == "red in the middle") && n == 1) || (below && n == 2 && has(m, "guard-2.txt")) || (case == "planted under a new rule" && n == 2 && has(m, "guard-1.txt"));
                    red.fetch_or(no, Ordering::SeqCst);
                    if no { Pass::Red("no".into()) } else { Pass::Yes }
                }) as Looks
            }).collect();
            let sees: Vec<Sees> = passes.iter().zip(&looks).map(|(p, l)| Sees::new(p, l)).collect();
            let looked = |n: usize| held(&sees[n].looked).clone();
            let free = PassHook(|| ());
            let land = |take: &Take, before: &dyn Before| match merger.enter(take, before) {
                Went::In { merged, .. } => merged,
                went => panic!("{case}: {}: {went:?}", take.message),
            };
            let (went, begun) = std::thread::scope(|s| {
                let all: Vec<_> = takes.iter().zip(&sees).map(|(take, sees)| s.spawn(move || merger.enter(take, sees))).collect();
                until("all three are checked", &|| passed.load(Ordering::SeqCst) == 3);
                let main = land(&zero, &free).place.commit;
                for (n, it) in sees.iter().enumerate() {
                    open.store(n + 1, Ordering::SeqCst);
                    until("it is looked at or waits", &|| !held(&it.looked).is_empty() || it.waits.load(Ordering::SeqCst));
                }
                if let "a take-out" | "one way" = case {
                    let unasked = |_: &Merged| panic!("{case}: it was checked on this very main");
                    let mut goes = Sees::new(&|| (), &unasked);
                    (goes.first, goes.one_way) = (case == "a take-out", case == "one way");
                    assert_eq!(land(&other, &goes).place.parent, main, "{case}: it stands on nobody who is still looked at");
                }
                until("the others have only the first before them", &|| (1..3).all(|n| sees[n].waits.load(Ordering::SeqCst) || red.load(Ordering::SeqCst) && looked(n).len() == 1));
                let begun = (0..3).filter(|n| !looked(*n).is_empty()).count();
                go.store(true, Ordering::SeqCst);
                (all.into_iter().map(|t| t.join().unwrap()).collect::<Vec<_>>(), begun)
            });
            let landed = |n: usize| match &went[n] {
                Went::In { merged, .. } => Some(merged.place.commit.clone()),
                _ => None,
            };
            let pushes: Vec<(usize, Option<bool>)> = merger.take_pushes().iter().skip(1).map(|p| (p.changes, p.landed)).collect();
            let counts = [0, 1, 2].map(|n| looked(n).len());
            let main = git_in(&at.bare, &["ls-tree", "--name-only", "main"]);
            let on_main = files.map(|f| main.lines().any(|l| l == f));
            assert_eq!(on_main, [0, 1, 2].map(|n| landed(n).is_some()), "{case}: {went:?}");
            assert_eq!(begun, if case == "one by one" { 1 } else { 3 }, "{case}: so many are looked at at once");
            match case {
                "all" => assert_eq!((pushes, counts, on_main), (vec![(3, Some(true))], [1, 1, 1], [true; 3]), "{case}"),
                "one by one" => assert_eq!((pushes, counts, on_main), (vec![(1, Some(true)); 3], [1, 1, 1], [true; 3]), "{case}"),
                // Whoever stood on the red one is looked at again without the rule that it brought.
                "red in the middle" | "red with the one below it" => assert_eq!((counts, on_main, &went[1]), ([1, 1, 2], [true, false, true], &Went::Red("no".into())), "{case}"),
                "planted under a new rule" => assert_eq!((counts, on_main, &went[2]), ([1, 1, 1], [true, true, false], &Went::Red("no".into())), "{case}"),
                "refused by the hook" => assert!(on_main == [true, false, true] && matches!(&went[1], Went::Refused(why) if why.contains("no such file here")), "{case}: {went:?}"),
                _ => assert_eq!((pushes, counts, on_main), (vec![(1, Some(true)), (3, Some(true))], [1, 1, 1], [true; 3]), "{case}"),
            }
            if !matches!(case, "a take-out" | "one way") {
                (0..3).filter(|n| on_main[*n]).for_each(|n| assert_eq!(landed(n), looked(n).last().cloned(), "{case}: {n} went in as it was looked at last"));
            }
            let _ = std::fs::remove_dir_all(&at.dir);
        }
    }

    #[test]
    fn no_more_are_looked_at_at_once_than_are_to_be_and_the_earlier_turn_goes_first() {
        let at = Stage::new("looks");
        let (merger, order) = (&at.merger, Mutex::new(Vec::new()));
        std::thread::scope(|s| {
            let first = merger.turn_to_look(9, Some(1));
            for id in [8, 7] {
                let order = &order;
                s.spawn(move || {
                    let _look = merger.turn_to_look(id, Some(1));
                    held(order).push((id, held(&merger.looks).now));
                });
            }
            crate::testwait::until("both wait", || held(&merger.looks).wait.len() == 2);
            drop(first);
        });
        assert_eq!(*held(&order), [(7, 1), (8, 1)]);
        let _ = std::fs::remove_dir_all(&at.dir);
    }

    #[test]
    fn end_of_reuses_known_main_preserves_swap_head_drops_lock_on_remote_poll_and_handles_rewind() {
        let at = Stage::new("head");
        let Stage { dir, bare, work, store, start, merger } = &at;
        let (run, start) = (git_in, start.clone());
        let change = |from: &Oid, file: &str| at.change(from, file);

        // 1. Moved main known in line.main: end_of reuses it without calling head().
        let (other, mine) = (change(&start, "other.txt"), change(&start, "mine.txt"));
        let mark = AtomicUsize::new(0);
        let hook1 = PassHook(|| {
            assert!(matches!(merger.enter(&other, &NoCheck), Went::In { .. }));
            mark.store(merger.head_calls.load(Ordering::SeqCst), Ordering::SeqCst);
        });
        let Went::In { merged: m1, lost: 1, .. } = merger.enter(&mine, &hook1) else { panic!("mine did not land") };
        assert_eq!(merger.head_calls.load(Ordering::SeqCst) - mark.load(Ordering::SeqCst), 0, "end_of polled remote head despite known advanced main");

        // 2. External push causing Sent::Again: swap's head() observation is reused by end_of (1 head call, not 2).
        let (ext, mine2) = (change(&m1.place.commit, "ext.txt"), change(&m1.place.commit, "mine2.txt"));
        let hook2 = PassHook(|| {
            run(work, &["push", "-q", bare.to_str().unwrap(), &format!("{}:refs/heads/main", ext.tip)]);
            mark.store(merger.head_calls.load(Ordering::SeqCst), Ordering::SeqCst);
        });
        assert!(matches!(merger.enter(&mine2, &hook2), Went::In { lost: 1, .. }));
        assert_eq!(merger.head_calls.load(Ordering::SeqCst) - mark.load(Ordering::SeqCst), 1, "end_of made a second ls-remote after swap Sent::Again");

        // 3. When end_of must poll remote head (line.main cleared), Mutex<Line> is dropped across the poll.
        let (c3, c4) = (change(&start, "three.txt"), change(&start, "four.txt"));
        let (entered, release, count_file, script) = (dir.join("entered"), dir.join("release"), dir.join("count"), dir.join("upload-pack.sh"));
        std::fs::write(&script, format!("#!/bin/sh\nn=0\n[ -f '{0}' ] && n=$(cat '{0}')\nn=$((n + 1))\nprintf '%s' \"$n\" > '{0}'\nif [ \"$n\" -eq 2 ]; then : > '{1}'; while [ ! -f '{2}' ]; do sleep 0.02; done; fi\nexec git-upload-pack \"$@\"\n", count_file.display(), entered.display(), release.display())).unwrap();
        std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();
        run(store, &["config", "remote.origin.uploadpack", script.to_str().unwrap()]);
        let hook3 = PassHook(|| held(&merger.lines.line).main = None);
        let went = std::thread::scope(|s| {
            let t = s.spawn(|| merger.enter(&c3, &hook3));
            crate::testwait::until("end_of entered remote head poll", || entered.exists());
            let lock_free = merger.lines.line.try_lock().is_ok();
            std::fs::write(&release, b"go").unwrap();
            let went = t.join().unwrap();
            assert!(lock_free, "end_of held Mutex<Line> across self.head()");
            went
        });
        assert!(matches!(went, Went::In { .. }), "{went:?}");

        // 4. Rewound remote diverging from line.main (both before enter and mid-pass) refreshes and lands cleanly without ping-pong.
        run(bare, &["update-ref", "refs/heads/main", start.as_str()]);
        let Went::In { merged: m4, .. } = merger.enter(&c4, &NoCheck) else { panic!("rewind enter failed") };
        assert_eq!(m4.place.parent, start);
        assert_eq!(run(bare, &["rev-parse", "refs/heads/main"]), m4.place.commit.as_str());
        let c5 = change(&start, "five.txt");
        let rewound = AtomicUsize::new(0);
        let hook5 = PassHook(|| {
            if rewound.fetch_add(1, Ordering::SeqCst) == 0 {
                run(bare, &["update-ref", "refs/heads/main", start.as_str()]);
            }
        });
        let Went::In { merged: m5, .. } = merger.enter(&c5, &hook5) else { panic!("mid-pass rewind enter failed") };
        assert_eq!(m5.place.parent, start);
        assert_eq!(run(bare, &["rev-parse", "refs/heads/main"]), m5.place.commit.as_str());

        // 5. Main as it is seen while somebody holds the line is what the next one stands on.
        let foreign = change(&m5.place.commit, "foreign.txt").tip;
        run(work, &["push", "-q", bare.to_str().unwrap(), &format!("{foreign}:refs/heads/main")]);
        let line = held(&merger.lines.line);
        assert_eq!(merger.head().unwrap(), foreign);
        assert_eq!(line.main, Some(m5.place.commit));
        drop(line);
        assert_eq!(merger.line_end().unwrap(), foreign);
        let _ = std::fs::remove_dir_all(dir);
    }

    /// danger: lost-data: a push that went in but answered with an error, with a foreign commit already on top of it, made the next push of the line a forced one that took that commit out of main
    #[test]
    fn a_lost_push_word_with_a_foreign_commit_on_top_keeps_that_commit_and_every_change_in_main() {
        let mut at = Stage::new("foreign");
        (at.merger.repo.guard, at.merger.repo.remote) = (None, Some(at.bare.to_str().unwrap().into()));
        let Stage { dir, bare, start, merger, .. } = &at;
        let (first, second) = (at.change(start, "first.txt"), at.change(start, "second.txt"));

        // The remote takes the first push, waits for the second change to stand in the line, gets a foreign commit on top and dies before its answer.
        let (pushing, release, lost, foreign) = (dir.join("pushing"), dir.join("release"), dir.join("lost"), dir.join("foreign"));
        program(&bare.join("hooks/reference-transaction"), &format!(
            "#!/bin/sh\ncat >/dev/null\n[ \"$1\" = committed ] && [ ! -f '{lost}' ] || exit 0\n: > '{lost}'\n: > '{pushing}'\nn=0\nwhile [ ! -f '{release}' ] && [ $n -lt 1500 ]; do sleep 0.02; n=$((n + 1)); done\nunset GIT_QUARANTINE_PATH\nf=$(GIT_AUTHOR_NAME=f GIT_AUTHOR_EMAIL=f@example.invalid GIT_COMMITTER_NAME=f GIT_COMMITTER_EMAIL=f@example.invalid git --git-dir '{bare}' commit-tree 'refs/heads/main^{{tree}}' -p refs/heads/main -m foreign) || exit 0\ngit --git-dir '{bare}' update-ref refs/heads/main $f\nprintf '%s' $f > '{foreign}'\nkill -9 $PPID\n",
            lost = lost.display(), pushing = pushing.display(), release = release.display(), bare = bare.display(), foreign = foreign.display(),
        ));
        git_in(bare, &["config", "core.hooksPath", bare.join("hooks").to_str().unwrap()]);
        let last = || held(&merger.lines.line).last.as_ref().map(|(commit, _)| commit.clone());
        let (one, two) = std::thread::scope(|s| {
            let one = s.spawn(|| merger.enter(&first, &NoCheck));
            crate::testwait::until("the first push began", || pushing.exists());
            let going = last();
            let two = s.spawn(|| merger.enter(&second, &NoCheck));
            crate::testwait::until("the second change stands on the first", || last() != going);
            std::fs::write(&release, b"go").unwrap();
            (one.join().unwrap(), two.join().unwrap())
        });
        assert!(matches!(one, Went::In { .. }), "{one:?}");
        assert!(matches!(two, Went::In { .. }), "{two:?}");
        let foreign = std::fs::read_to_string(&foreign).unwrap();
        let in_main = |commit: &str| Command::new("git").arg("--git-dir").arg(bare).args(["merge-base", "--is-ancestor", commit, "refs/heads/main"]).status().unwrap().success();
        assert!(in_main(&foreign), "the foreign commit {foreign} is out of main");
        assert!(in_main(first.tip.as_str()) && in_main(second.tip.as_str()), "a change is out of main");

        // No push of ours takes a commit out of main, whoever asks for it.
        let main = merger.head().unwrap();
        assert_eq!(merger.push_whole(&main, &first.tip, 1), Sent::Again);
        assert_eq!(merger.head().unwrap(), main);
        let local = Merger::new(Repo { store: bare.clone(), remote: None, trunk: "main".into(), joins: BTreeMap::new(), name: "t".into(), email: "t@example.invalid".into(), swaps: 5, guard: None });
        assert_eq!(local.push_whole(&main, start, 1), Sent::Again);
        assert_eq!(local.head().unwrap(), main);
        let _ = std::fs::remove_dir_all(dir);
    }

    /// A git whose `merge-tree --stdin` answers only when its input ends, as before it read a line at a time: the first
    /// merge is asked once, briefly, said in one line, and answered by a process of its own; the next ones never wait on it.
    #[test]
    fn a_merge_tree_that_answers_only_at_the_end_of_its_input_gets_one_process_per_merge() {
        let mut at = Stage::new("merge-eof");
        let log = at.dir.join("merge-tree-stdin");
        let bin = at.dir.join("bin");
        std::fs::create_dir_all(&bin).unwrap();
        program(&bin.join("git"), &format!(
            "#!/bin/sh\nmt=; sd=\nfor a in \"$@\"; do [ \"$a\" = merge-tree ] && mt=1; [ \"$a\" = --stdin ] && sd=1; done\nif [ -n \"$mt\" ] && [ -n \"$sd\" ]; then\n  echo merge-tree-stdin >> '{}'\n  f=$(mktemp)\n  cat > \"$f\"\n  git \"$@\" < \"$f\"\n  s=$?\n  rm -f \"$f\"\n  exit $s\nfi\nexec git \"$@\"\n",
            log.display()
        ));
        at.merger.git_bin = Some(bin.join("git"));
        at.merger.merge_probe = Duration::from_millis(300);
        for file in ["one.txt", "two.txt"] {
            let take = at.change(&at.start, file);
            assert!(matches!(at.merger.merge(&at.start, &take), Merge::Clean(_)), "{file} did not merge");
        }
        let calls = std::fs::read_to_string(&log).unwrap();
        assert_eq!(calls.lines().count(), 3, "one probe and one process per merge, got: {calls:?}");
        assert!(at.merger.merge_eof.load(Ordering::SeqCst));
        let _ = std::fs::remove_dir_all(&at.dir);
    }

    /// A git before `--attr-source` (2.41) merges with the head's `.gitattributes` all the same: they are
    /// written to the folder the merge runs in. The store here is bare, as a clone's is.
    /// danger: refusal: without the head's attributes where an old git reads them, its merge-tree dies on
    /// `--attr-source` and nothing lands
    #[test]
    fn a_git_before_attr_source_merges_with_the_heads_attributes() {
        let mut at = Stage::new("attrsrc");
        let work = at.work.clone();
        let store = at.store.clone();
        git_in(&work, &["checkout", "-q", "--detach", at.start.as_str()]);
        std::fs::write(work.join(".gitattributes"), "data.txt merge=pick\n").unwrap();
        std::fs::write(work.join("data.txt"), "base\n").unwrap();
        git_in(&work, &["add", ".gitattributes", "data.txt"]);
        git_in(&work, &["commit", "-q", "-m", "attrs"]);
        let base = oid(&git_in(&work, &["rev-parse", "HEAD"])).unwrap();
        std::fs::write(work.join("data.txt"), "head\n").unwrap();
        git_in(&work, &["commit", "-q", "-am", "head"]);
        let head = oid(&git_in(&work, &["rev-parse", "HEAD"])).unwrap();
        git_in(&work, &["checkout", "-q", "--detach", base.as_str()]);
        std::fs::write(work.join("data.txt"), "tip\n").unwrap();
        git_in(&work, &["commit", "-q", "-am", "tip"]);
        let tip = oid(&git_in(&work, &["rev-parse", "HEAD"])).unwrap();
        git_in(&work, &["push", "-q", "-f", store.to_str().unwrap(), &format!("{head}:refs/heads/tips/head"), &format!("{tip}:refs/heads/tips/tip")]);
        git_in(&store, &["config", "merge.pick.driver", "echo resolved > %A"]);
        // A git that is 2.39.5: it answers --version so and refuses --attr-source, as the real one does.
        let bin = at.dir.join("bin");
        std::fs::create_dir_all(&bin).unwrap();
        program(&bin.join("git"), "#!/bin/sh\nfor a in \"$@\"; do\n  [ \"$a\" = --version ] && { echo 'git version 2.39.5'; exit 0; }\n  case \"$a\" in --attr-source=*) echo \"error: unknown option: $a\" >&2; exit 129;; esac\ndone\nexec git \"$@\"\n");
        at.merger.git_bin = Some(bin.join("git"));
        let take = Take { tip, over: None, joins_history: true, message: "merge tip".into() };
        let Merge::Clean(merged) = at.merger.merge(&head, &take) else { panic!("the merge did not run the driver") };
        assert_eq!(at.merger.contents(&format!("{}:data.txt", merged.place.tree.as_str())).unwrap(), b"resolved\n");
        assert_eq!(at.merger.attr_git.load(Ordering::Relaxed), 2);
        // The folder the old git reads holds the head's `.gitattributes` files alone, not its other files.
        let attrs = std::fs::read_dir(&store).unwrap().map(|e| e.unwrap().path()).find(|p| p.file_name().unwrap().to_string_lossy().starts_with("land-attrs-")).expect("no folder of attributes");
        let laid = std::fs::read_dir(&attrs).unwrap().map(|e| e.unwrap().file_name().into_string().unwrap()).collect::<BTreeSet<_>>();
        assert_eq!(laid, BTreeSet::from([".gitattributes".to_string()]));
        let _ = std::fs::remove_dir_all(&at.dir);
    }

    /// A merge over a named base (`Take::over`) goes to merge-tree as two commits over it, whose one
    /// merge base is it: the `--merge-base` of Git 2.40, asked of every git as two names a line. The
    /// tree is the one `--merge-base` itself gives, and no line merge-tree reads holds a ` -- `.
    /// danger: refusal: a line of `base -- a b` is malformed input to a git before 2.40, and the merge dies
    #[test]
    fn a_merge_over_a_named_base_gives_the_tree_merge_base_gives() {
        let mut at = Stage::new("over");
        let work = at.work.clone();
        let mut sides = Vec::new();
        for file in ["over.txt", "head.txt", "tip.txt"] {
            git_in(&work, &["checkout", "-q", "--detach", at.start.as_str()]);
            std::fs::write(work.join(file), file).unwrap();
            git_in(&work, &["add", file]);
            git_in(&work, &["commit", "-q", "-m", file]);
            sides.push(oid(&git_in(&work, &["rev-parse", "HEAD"])).unwrap());
        }
        let [over, head, tip] = sides.try_into().unwrap();
        git_in(&work, &["push", "-q", "-f", at.store.to_str().unwrap(),
            &format!("{over}:refs/heads/tips/over"), &format!("{head}:refs/heads/tips/head"), &format!("{tip}:refs/heads/tips/tip")]);
        // The tree Git 2.40's own `--merge-base` gives for the same merge.
        let expected = git_in(&at.store, &["merge-tree", "--write-tree", &format!("--merge-base={over}"), head.as_str(), tip.as_str()]);
        let expected = expected.lines().next().unwrap();
        // A git that is 2.39.5, its merge-tree --stdin input written down as it is read.
        let log = at.dir.join("merge-tree-stdin");
        let bin = at.dir.join("bin");
        std::fs::create_dir_all(&bin).unwrap();
        program(&bin.join("git"), &format!(
            "#!/bin/sh\nfor a in \"$@\"; do\n  [ \"$a\" = --version ] && {{ echo 'git version 2.39.5'; exit 0; }}\n  case \"$a\" in --attr-source=*) echo \"error: unknown option: $a\" >&2; exit 129;; esac\ndone\nmt=; sd=\nfor a in \"$@\"; do [ \"$a\" = merge-tree ] && mt=1; [ \"$a\" = --stdin ] && sd=1; done\nif [ -n \"$mt\" ] && [ -n \"$sd\" ]; then\n  tee -a '{}' | git \"$@\"\n  exit $?\nfi\nexec git \"$@\"\n",
            log.display()
        ));
        at.merger.git_bin = Some(bin.join("git"));
        let take = Take { tip, over: Some(over), joins_history: true, message: "merge tip".into() };
        let Merge::Clean(merged) = at.merger.merge(&head, &take) else { panic!("the merge over a named base did not run") };
        assert_eq!(merged.place.tree.as_str(), expected);
        assert_eq!(at.merger.attr_git.load(Ordering::Relaxed), 2);
        // Every line merge-tree was asked is two names: the probe's `head head` and the merge's two commits.
        let asked = std::fs::read_to_string(&log).unwrap();
        assert!(asked.lines().count() >= 2, "the probe and the merge were not both asked: {asked:?}");
        for line in asked.lines() {
            let mut names = line.split(' ');
            assert!(names.next().is_some_and(|n| !n.is_empty() && n != "--") && names.next().is_some_and(|n| !n.is_empty()) && names.next().is_none(), "merge-tree was asked {line:?}");
        }
        assert!(asked.lines().any(|l| { let mut n = l.split(' '); n.next() != n.next() }), "no merge of two different commits was asked: {asked:?}");
        let _ = std::fs::remove_dir_all(&at.dir);
    }

    /// Main's commit was there without its files, nothing fetched it again, and no change of the project ever got an
    /// answer.
    #[test]
    fn a_main_whose_fetch_was_killed_half_way_is_fetched_again() {
        let at = Stage::new("half");
        let work = at.work.clone();
        let take = at.change(&at.start, "tip.txt");
        git_in(&work, &["checkout", "-q", "--detach", at.start.as_str()]);
        std::fs::write(work.join("main.txt"), "main\n").unwrap();
        git_in(&work, &["add", "main.txt"]);
        git_in(&work, &["commit", "-q", "-m", "main goes on"]);
        git_in(&work, &["push", "-q", at.bare.to_str().unwrap(), "HEAD:refs/heads/main"]);
        let main = oid(&git_in(&work, &["rev-parse", "HEAD"])).unwrap();
        // What the killed git leaves: the commit in its place, the rest in the folder it moved from.
        let commit = at.dir.join("commit");
        std::fs::write(&commit, git_in(&work, &["cat-file", "commit", main.as_str()]) + "\n").unwrap();
        assert_eq!(git_in(&at.store, &["hash-object", "-t", "commit", "-w", commit.to_str().unwrap()]), main.as_str());
        std::fs::create_dir_all(at.store.join("objects/tmp_objdir-bulk-fsync-OtcK2r/62")).unwrap();
        assert_eq!(at.merger.head().unwrap(), main);
        let said = at.merger.merge(&main, &take);
        assert!(matches!(said, Merge::Clean(_)), "the half that was missing is still missing: {said:?}");
        // It is whole now, so main is not fetched and not followed name by name at every look.
        let started = at.merger.started.load(Ordering::SeqCst);
        assert_eq!(at.merger.head().unwrap(), main);
        assert_eq!(at.merger.started.load(Ordering::SeqCst) - started, 1, "only where main stands is asked");
        let _ = std::fs::remove_dir_all(&at.dir);
    }
}
