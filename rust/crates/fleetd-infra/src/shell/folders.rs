//! The folders each command of a text may run in: a may-analysis over the shell's own list grammar, so that one cd it
//! cannot settle leaves only the commands after it unknown, never the whole call.
//!
//! An and-or list holds two sets, the folders it may be in when its last status is zero and when it is not: a cd that
//! ran leaves its target, a cd that failed the folder it started in. A subshell, a pipeline's members and a background
//! list keep theirs to themselves; a branch leaves the folders of every way through it. What this grammar does not
//! follow (a function, a case, an eval, an unclosed construct) is marked `opaque`, and the reader then names no folder.

use std::rc::Rc;

use super::model::{join, normpath};

pub(super) type Dir = Option<String>;

/// One set of folders. The states below hold the same few sets many times over and this runs on every tool call, so a set
/// is shared, and only a cd or a join that adds a folder makes a new one.
type Set = Rc<Vec<Dir>>;

/// Past this many folders a set is unknown: the reading stays linear in the text.
const MOST: usize = 64;

/// The folders one point of the text may be in.
#[derive(Clone)]
pub(super) struct Dirs {
    /// Whichever cd failed. None: a folder that cannot be said, which stands for any.
    pub(super) may: Set,
    /// When every cd before it that ran succeeded. Empty where no command runs then (`cd A || here`).
    reached: Set,
    /// The `cd` target spelling (e.g. `"$d"`) that made this point's folder unknown, when `may` holds `None`.
    pub(super) unknown_cd: Option<String>,
    /// True when an unknown `cd` was joined with a concrete fallback folder (`cd "$d"; cmd` without `set -e`),
    /// so a failed `cd` may leave the script in the old folder.
    pub(super) unknown_may_stay: bool,
}

/// Whether a set of these folders says no more than "unknown".
fn unknown(dirs: &[Dir]) -> bool {
    dirs.len() > MOST || dirs.contains(&None)
}

fn union(a: &Set, b: &Set) -> Set {
    let mut all = Rc::clone(a);
    if !Rc::ptr_eq(a, b) {
        for dir in b.iter().filter(|dir| !a.contains(dir)) {
            Rc::make_mut(&mut all).push(dir.clone());
        }
    }
    if all.len() > 1 && unknown(&all) {
        return Rc::new(vec![None]);
    }
    all
}

/// Where a cd to `target` leads from `from`: a relative one from each folder of it.
fn moved(from: &[Dir], target: Option<&str>) -> Set {
    let to = |base: &Dir| {
        let (base, t) = (base.as_deref(), target?);
        match base {
            _ if t.starts_with('/') => Some(normpath(t)),
            Some(base) => Some(normpath(&join(if base.is_empty() { "/" } else { base }, t))),
            None => None,
        }
    };
    let mut at = Vec::with_capacity(from.len());
    for dir in from.iter().map(to) {
        if !at.contains(&dir) {
            at.push(dir);
        }
    }
    Rc::new(if unknown(&at) { vec![None] } else { at })
}

impl Dirs {
    pub(super) fn of(may: Vec<Dir>) -> Self {
        let may = Rc::new(may);
        Self { reached: Rc::clone(&may), may, unknown_cd: None, unknown_may_stay: false }
    }

    fn or(&self, other: &Dirs) -> Self {
        let may = union(&self.may, &other.may);
        let reached = union(&self.reached, &other.reached);
        let is_unk = may.contains(&None);
        let unknown_cd = if is_unk {
            self.unknown_cd.clone().or_else(|| other.unknown_cd.clone())
        } else {
            None
        };
        let self_has_concrete = self.may.iter().any(Option::is_some);
        let other_has_concrete = other.may.iter().any(Option::is_some);
        let unknown_may_stay = is_unk
            && (self.unknown_may_stay
                || other.unknown_may_stay
                || (self.unknown_cd.is_some() && other_has_concrete)
                || (other.unknown_cd.is_some() && self_has_concrete));
        Self { may, reached, unknown_cd, unknown_may_stay }
    }
}

#[derive(Clone, Copy, PartialEq)]
enum Op {
    Then,
    And,
    Or,
}

/// The and-or list being read.
struct List {
    start: Dirs,
    yes: Dirs,
    no: Dirs,
    op: Op,
    /// The member just read, not yet joined: where it leaves the shell when it succeeds and when it fails.
    last: Option<(Dirs, Dirs)>,
    /// Where the pipeline being read started.
    pipe: Option<Dirs>,
    not: bool,
    /// Whether `errexit` was active when this list started (restored on `|` or `&`, which run earlier members in subshells).
    errexit: bool,
}

impl List {
    fn new(start: &Dirs, errexit: bool) -> Self {
        Self {
            start: start.clone(),
            yes: start.clone(),
            no: start.clone(),
            op: Op::Then,
            last: None,
            pipe: None,
            not: false,
            errexit,
        }
    }

    fn pending(&self) -> bool {
        self.last.is_none() && (self.op != Op::Then || self.pipe.is_some())
    }
}

#[derive(Clone, Copy, PartialEq)]
pub(super) enum Kind {
    Subshell,
    Brace,
    If,
    Loop,
}

struct Frame {
    kind: Kind,
    outer: List,
    entry: Dirs,
    /// Every folder a part of it already read may have left the shell in.
    seen: Dirs,
    first: usize,
    /// Whether `errexit` was active when this frame opened (restored when a subshell closes).
    errexit: bool,
}

pub(super) struct Folders {
    /// Where the next command runs.
    pub(super) here: Dirs,
    pub(super) opaque: bool,
    /// Whether `set -e` (`errexit`) is active in this shell scope.
    pub(super) errexit: bool,
    /// Whether this is a shell of its own (`bash -c`, a here-document), which `set -e` can end. The call itself is not:
    /// its tool runs it as `eval '...' && pwd`, and bash passes over `set -e` before a `&&`, in a substitution there
    /// too.
    pub(super) own: bool,
    list: List,
    frames: Vec<Frame>,
    cd: Option<(Dirs, Dirs)>,
    /// A `|` was just read: the `&` of a `|&` starts no background list.
    bar: bool,
}

impl Folders {
    pub(super) fn new(here: Dirs) -> Self {
        Self {
            list: List::new(&here, false),
            here,
            opaque: false,
            errexit: false,
            own: false,
            frames: Vec::new(),
            cd: None,
            bar: false,
        }
    }

    /// Whether this point is outside every construct, with nothing before it that this grammar does not follow.
    pub(super) fn settled_so_far(&self) -> bool {
        self.frames.is_empty() && !self.opaque
    }

    /// True inside a conditional branch, loop, pipeline, or `&&`/`||` tail where an assignment or `set -e` may not
    /// execute unconditionally in this shell.
    pub(super) fn in_conditional(&self) -> bool {
        self.list.op != Op::Then
            || self.list.pipe.is_some()
            || self.frames.iter().any(|f| {
                matches!(f.kind, Kind::If | Kind::Loop)
                    || f.outer.op != Op::Then
                    || f.outer.pipe.is_some()
            })
    }

    /// Update `errexit` (`set -e` / `set +e`). Turning it off is always conservative; turning it on only takes effect
    /// outside conditional branches and loops.
    pub(super) fn set_errexit(&mut self, on: bool) {
        if !on {
            self.errexit = false;
        } else if self.own && !self.in_conditional() {
            self.errexit = true;
        }
    }

    /// The simple command just read is a cd; `sure` when a cd that succeeds moved this shell (not `env cd A`).
    /// Returns its target as far as every cd before it succeeded; where it runs only after one that failed, every target.
    /// `on_disk`: from where its target is a folder that is there (or `probe`, the parent of a `mktemp -d` folder), it does not fail.
    pub(super) fn cd(
        &mut self,
        target: Option<&str>,
        unknown_label: Option<&str>,
        sure: bool,
        on_disk: bool,
        probe: Option<&str>,
    ) -> Vec<Dir> {
        let at = moved(&self.here.may, target);
        let reached = moved(&self.here.reached, target);
        let needed = if reached.is_empty() { at.to_vec() } else { reached.to_vec() };
        let is_unk = at.contains(&None);
        let unknown_cd = if is_unk {
            if target.is_none() {
                unknown_label.map(str::to_string).or_else(|| self.here.unknown_cd.clone())
            } else {
                self.here.unknown_cd.clone()
            }
        } else {
            None
        };
        let unknown_may_stay = is_unk && target.is_some() && self.here.unknown_may_stay;
        let yes = Dirs { may: at, reached, unknown_cd, unknown_may_stay };
        self.cd = Some(if sure {
            let mut may = Rc::clone(&self.here.may);
            if on_disk {
                Rc::make_mut(&mut may).retain(|from| {
                    moved(std::slice::from_ref(from), target)[0]
                        .as_ref()
                        .is_none_or(|to| !std::path::Path::new(probe.unwrap_or(to)).is_dir())
                });
            }
            (
                yes,
                Dirs {
                    may,
                    reached: Set::default(),
                    unknown_cd: self.here.unknown_cd.clone(),
                    unknown_may_stay: self.here.unknown_may_stay,
                },
            )
        } else {
            (yes.or(&self.here), self.here.clone())
        });
        needed
    }

    /// A simple command ended (a compound's own redirections, after its close, are part of it).
    pub(super) fn simple(&mut self) {
        self.bar = false;
        let member = self.cd.take();
        if self.list.last.is_none() {
            self.list.last = Some(member.unwrap_or_else(|| (self.here.clone(), self.here.clone())));
        } else if member.is_some() {
            self.opaque = true;
        }
    }

    /// Join the member just read to its list; false when there is none.
    fn settle(&mut self) -> bool {
        let list = &mut self.list;
        let Some((mut yes, mut no)) = list.last.take() else { return false };
        if let Some(start) = list.pipe.take() {
            // The last member runs in this shell under lastpipe, else in its own.
            let any = start.or(&yes).or(&no);
            (yes, no) = (any.clone(), any);
        }
        if std::mem::take(&mut list.not) {
            let any = yes.or(&no);
            (yes, no) = (any.clone(), any);
        }
        match list.op {
            Op::Then => (list.yes, list.no) = (yes, no),
            Op::And => {
                list.yes = yes;
                list.no = list.no.or(&no);
            }
            Op::Or => {
                list.yes = list.yes.or(&yes);
                list.no = no;
            }
        }
        true
    }

    pub(super) fn and(&mut self) {
        self.opaque |= !self.settle();
        self.list.op = Op::And;
        self.here = self.list.yes.clone();
    }

    pub(super) fn or(&mut self) {
        self.opaque |= !self.settle();
        self.list.op = Op::Or;
        self.here = self.list.no.clone();
    }

    pub(super) fn pipe(&mut self) {
        self.opaque |= self.list.last.take().is_none();
        self.bar = true;
        self.errexit &= self.list.errexit;
        self.list.pipe.get_or_insert_with(|| self.here.clone());
    }

    /// `&`: the whole list ran in its own shell.
    pub(super) fn background(&mut self) {
        if std::mem::take(&mut self.bar) {
            return;
        }
        self.opaque |= !self.settle();
        self.errexit &= self.list.errexit;
        self.here = self.list.start.clone();
        self.list = List::new(&self.here, self.errexit);
    }

    /// `;`, a newline or the text's end. A newline after `&&`, `||` or `|` continues the list.
    /// Under `set -e`, only an unconditional top-level single command (`frames.is_empty()` and `op == Op::Then`)
    /// is guaranteed to exit on failure: bash does not exit when a non-final member of `&&`/`||` fails
    /// (e.g. `set -e; cd /nope && true; cmd`), nor inside a compound command that may be followed by `&&`/`||`.
    pub(super) fn end(&mut self, newline: bool) {
        if self.settle() {
            self.here = if self.errexit && self.frames.is_empty() && self.list.op == Op::Then {
                self.list.yes.clone()
            } else {
                self.list.yes.or(&self.list.no)
            };
            self.list = List::new(&self.here, self.errexit);
        } else if !newline && self.list.pending() {
            self.opaque = true;
        }
    }

    pub(super) fn finish(&mut self) {
        self.end(false);
        self.opaque |= !self.frames.is_empty();
    }

    pub(super) fn open(&mut self, kind: Kind, first: usize) {
        self.opaque |= self.list.last.is_some();
        self.bar = false;
        let outer = std::mem::replace(&mut self.list, List::new(&self.here, self.errexit));
        self.frames.push(Frame {
            kind,
            outer,
            entry: self.here.clone(),
            seen: self.here.clone(),
            first,
            errexit: self.errexit,
        });
    }

    /// The part of `kind` read so far ended and another begins, in any folder a part before it may have left.
    fn divide(&mut self, kind: Kind) {
        self.opaque |= self.list.pending();
        self.end(false);
        match self.frames.last_mut() {
            Some(frame) if frame.kind == kind => {
                frame.seen = frame.seen.or(&self.here);
                self.here = frame.seen.clone();
                self.list = List::new(&self.here, self.errexit);
            }
            _ => self.opaque = true,
        }
    }

    /// The construct closed. For a loop, the first command of its range: with a cd in it, a command before that cd runs
    /// again after it, so the caller names no folder for any of them.
    pub(super) fn close(&mut self, kind: Kind) -> Option<usize> {
        self.opaque |= self.list.pending();
        self.end(false);
        let frame = match self.frames.pop() {
            Some(frame) if frame.kind == kind => frame,
            _ => {
                self.opaque = true;
                return None;
            }
        };
        if kind == Kind::Subshell {
            self.errexit = frame.errexit;
        }
        let after = match kind {
            Kind::Subshell => frame.entry.clone(),
            Kind::Brace => self.here.clone(),
            Kind::If | Kind::Loop => frame.seen.or(&self.here),
        };
        let leaked = kind == Kind::Loop && after.may != frame.entry.may;
        let after = if leaked { Dirs::of(vec![None]) } else { after };
        self.list = frame.outer;
        self.list.last = Some((after.clone(), after));
        self.here = frame.entry;
        (kind == Kind::Loop).then_some(frame.first)
    }

    /// A reserved word in command position, `at` the index of the next command. As [`Folders::close`] for a `done`.
    pub(super) fn word(&mut self, word: &str, at: usize) -> Option<usize> {
        match word {
            "if" => self.open(Kind::If, at),
            "while" | "until" | "for" => self.open(Kind::Loop, at),
            "{" => self.open(Kind::Brace, at),
            "then" | "else" | "elif" => self.divide(Kind::If),
            "do" => self.divide(Kind::Loop),
            "fi" => return self.close(Kind::If),
            "}" => return self.close(Kind::Brace),
            "done" => return self.close(Kind::Loop),
            "!" => self.list.not = true,
            "case" | "esac" | "select" | "function" | "coproc" => self.opaque = true,
            _ => {}
        }
        None
    }

    /// The one folder this point is in when every cd before it ran, where some cd may have failed.
    pub(super) fn reached(&self) -> Option<&str> {
        match self.here.reached.as_slice() {
            [Some(dir)] if self.here.may.len() > 1 => Some(dir),
            _ => None,
        }
    }
}
