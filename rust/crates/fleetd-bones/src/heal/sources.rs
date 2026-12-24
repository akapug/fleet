//! `Presence` answers where an item stands in the code that runs, at one commit: present, gone, or a refusal measured
//! from its source's last change. Its git runs in the `heal-presence` job, outside the lock `look`/`owner` readers
//! take; the answers are published under it in one assignment. Unbound (no git, no ref) or unreadable, every item reads
//! present: presence only ever quiets an item, so a doubt keeps it judged.

use super::pytop::PyTop;
use super::{Fold, HealNow};
use crate::clock::{hold, Body, Ctx, Input, Mount, Outcome};
use crate::land_passes::{Checkout, GitRun, Measured};
use crate::tails;
use crate::{Bones, Mounter};
use fleetd_infra::regex::{python, Regex};
use serde_json::json;
use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::PathBuf;
use std::sync::{Arc, Mutex};

const SEP: &str = "[^a-z0-9_]+";
const HOLE: &str = "%[-#0-9.]*[a-z]|%\\([a-z_]+\\)[-#0-9.]*[a-z]|\\{[a-z0-9_.!:]*\\}";

fn git_out(git: &GitRun, args: &[&str]) -> Result<String, String> {
    let a = (git)(args)?;
    if a.code == 0 {
        Ok(a.out)
    } else {
        let said = a.err.lines().map(str::trim).find(|l| !l.is_empty()).unwrap_or("");
        Err(format!("git {} exited {}{}", args.join(" "), a.code, if said.is_empty() { String::new() } else { format!(": {said}") }))
    }
}

fn git_show(git: &GitRun, spec: &str) -> Result<Option<String>, String> {
    let a = (git)(&["show", spec])?;
    Ok((a.code == 0).then_some(a.out))
}

fn module_file(module: &str) -> String {
    format!("{}.py", module.replace('.', "/"))
}

fn slug_pattern(slug: &str) -> Option<(Regex, Vec<String>)> {
    let words: Vec<String> = slug
        .split('-')
        .filter(|w| !w.is_empty() && w.bytes().all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_'))
        .map(str::to_owned)
        .collect();
    if words.is_empty() {
        return None;
    }
    let pattern = words.iter().map(|w| format!("({w}|{HOLE})")).collect::<Vec<_>>().join(SEP);
    python(&format!("(?i){pattern}")).ok().map(|re| (re, words))
}

fn holds(line: &str, pattern: &Regex, words: &[String]) -> bool {
    let need = words.len().div_ceil(2);
    for caps in pattern.captures_iter(line) {
        let mut n = 0usize;
        for (i, w) in words.iter().enumerate() {
            if let Some(m) = caps.get(i + 1) {
                if m.as_str().to_lowercase() == *w {
                    n += 1;
                }
            }
        }
        if n >= need {
            return true;
        }
    }
    false
}

fn owner_seat(s: &str) -> bool {
    !s.is_empty() && s.bytes().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-'))
}

fn declared_owner(source: Option<&str>) -> Option<String> {
    let top = PyTop::scan(source.unwrap_or(""));
    top.strings
        .iter()
        .find(|(k, _)| k == "FLEET_TEST_OWNER")
        .map(|(_, v)| v.clone())
        .filter(|v| owner_seat(v))
}

#[derive(Clone, Debug, PartialEq)]
pub enum Look {
    Present,
    Pending,
    /// `{"gone": why}` / `{"absent": why}`: not in the code that runs.
    Gone(String),
    /// `{"since": epoch, "files": [...]}`: a refusal measured from its source's last change.
    Since { since: f64, files: Vec<String> },
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum OwnerAnswer {
    Pending,
    Seat(String),
    /// Read with no declaration (or unbound): the caller falls back.
    NoSeat,
}

#[derive(Clone, Debug)]
enum Answer {
    Present,
    Gone(String),
    Since { since: f64, files: Vec<String> },
}

struct Inner {
    git: Option<GitRun>,
    git_ref: String,
    paths: Vec<String>,
    /// (sha, commit time, {item: answer}).
    published: Option<(String, f64, BTreeMap<String, Answer>)>,
    /// {item: declared owner seat} at the published commit, read in poll.
    owners: HashMap<String, Option<String>>,
    wanted: HashSet<String>,
    wake: Option<Arc<dyn Fn() + Send + Sync>>,
    greps: u64,
    generation: u64,
    why: Option<String>,
}

pub struct Presence {
    inner: Mutex<Inner>,
}

// `Inner` holds a `GitRun` (a trait object, not Debug): the census prints the type name only.
impl std::fmt::Debug for Presence {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Presence").finish_non_exhaustive()
    }
}

impl Presence {
    pub fn new() -> Arc<Presence> {
        Arc::new(Presence {
            inner: Mutex::new(Inner {
                git: None,
                git_ref: String::new(),
                paths: Vec::new(),
                published: None,
                owners: HashMap::new(),
                wanted: HashSet::new(),
                wake: None,
                greps: 0,
                generation: 0,
                why: None,
            }),
        })
    }

    pub fn bind(&self, git: GitRun, git_ref: &str, paths: Vec<String>) {
        let mut inner = hold(&self.inner);
        inner.git = Some(git);
        inner.git_ref = git_ref.to_string();
        inner.paths = paths;
    }

    /// Register a waker called (outside the lock) whenever `look`/`owner` adds a new `wanted` item.
    pub fn set_wake(&self, wake: Arc<dyn Fn() + Send + Sync>) {
        hold(&self.inner).wake = Some(wake);
    }

    fn bound(inner: &Inner) -> bool {
        inner.git.is_some() && !inner.git_ref.is_empty()
    }

    pub fn generation(&self) -> u64 {
        hold(&self.inner).generation
    }

    pub fn look(&self, item: &str, last_fire: Option<f64>) -> Look {
        let (out, wake) = {
            let mut inner = hold(&self.inner);
            if !Self::bound(&inner) {
                return Look::Present;
            }
            let answer = inner.published.as_ref().and_then(|(_, at, answers)| answers.get(item).map(|a| (*at, a.clone())));
            match answer {
                None => {
                    let wake = inner.wanted.insert(item.to_string()).then(|| inner.wake.clone()).flatten();
                    (Look::Pending, wake)
                }
                Some((_, Answer::Present)) => (Look::Present, None),
                Some((_, Answer::Since { since, files })) => (Look::Since { since, files }, None),
                Some((at, Answer::Gone(why))) => {
                    // Its text is not found, yet it fired on this code: an opening the search can't read.
                    let ans = if last_fire.is_some_and(|lf| lf >= at) { Look::Present } else { Look::Gone(why) };
                    (ans, None)
                }
            }
        };
        if let Some(w) = wake {
            w();
        }
        out
    }

    pub fn owner(&self, item: &str) -> OwnerAnswer {
        let (out, wake) = {
            let mut inner = hold(&self.inner);
            if !Self::bound(&inner) {
                return OwnerAnswer::NoSeat;
            }
            match inner.owners.get(item) {
                Some(Some(seat)) => (OwnerAnswer::Seat(seat.clone()), None),
                Some(None) => (OwnerAnswer::NoSeat, None),
                None => {
                    let wake = inner.wanted.insert(item.to_string()).then(|| inner.wake.clone()).flatten();
                    (OwnerAnswer::Pending, wake)
                }
            }
        };
        if let Some(w) = wake {
            w();
        }
        out
    }

    #[allow(dead_code)]
    pub fn show(&self, path: &str) -> Option<String> {
        let (git, sha) = {
            let inner = hold(&self.inner);
            if !Self::bound(&inner) {
                return None;
            }
            let Some((sha, _, _)) = &inner.published else { return None };
            (inner.git.clone().expect("bound"), sha.clone())
        };
        git_show(&git, &format!("{sha}:{path}")).ok().flatten()
    }
}

type Looked = Result<(Answer, Option<(String, Option<String>)>), String>;

fn look_item(git: &GitRun, paths: &[String], item: &str, sha: &str, greps: &mut u64) -> Looked {
    *greps += 1;
    let short: String = sha.chars().take(10).collect();
    if item.starts_with("guard:") {
        return look_guard(git, paths, item, sha, &short);
    }
    if item == "pinned-lane" || item.starts_with("store:") {
        return Ok((Answer::Present, None));
    }
    let (path, name) = item.split_once(':').map_or((item, ""), |(p, n)| (p, n));
    let path = if name.is_empty() { module_file(item) } else { path.to_string() };
    let source = match git_show(git, &format!("{sha}:{path}"))? {
        Some(s) => s,
        None => {
            // A file gone from the running tree declares no owner: record it as read with no declaration, so it falls
            // back (keeper's episode seat, then the lead) instead of reading PENDING forever.
            return Ok((Answer::Gone(format!("{path} is not in the tree at {short}")), Some((item.to_string(), None))));
        }
    };
    // Record the declared owner (None when the file declares none) so `owner()` answers for every item it has read.
    let owner = declared_owner(Some(&source));
    let owner_update = Some((item.to_string(), owner));
    if !name.is_empty() && !PyTop::scan(&source).names.contains(name) {
        return Ok((Answer::Gone(format!("{path} defines no {name} at {short}")), owner_update));
    }
    Ok((Answer::Present, owner_update))
}

fn look_guard(git: &GitRun, paths: &[String], item: &str, sha: &str, short: &str) -> Looked {
    let slug = {
        let mut parts = item.splitn(3, ':');
        parts.next();
        parts.next();
        match parts.next() {
            Some(rest) if !rest.is_empty() => rest,
            _ => item.split(':').nth(1).unwrap_or(item),
        }
    };
    let Some((pattern, words)) = slug_pattern(slug) else {
        return Ok((Answer::Present, None));
    };
    let pat = pattern.as_str().to_string();
    let mut args: Vec<String> = vec!["grep".into(), "-i".into(), "-E".into(), "-e".into(), pat, sha.to_string(), "--".into()];
    args.extend(paths.iter().cloned());
    let refs: Vec<&str> = args.iter().map(String::as_str).collect();
    let out = match (git)(&refs)? {
        a if a.code == 0 => a.out,
        a if a.code == 1 => String::new(), // no match is an answer, not a fault
        a => return Err(format!("git grep exited {}: {}", a.code, a.err.lines().next().unwrap_or(""))),
    };
    let mut files: Vec<String> = Vec::new();
    for line in out.lines() {
        let mut parts = line.splitn(3, ':');
        let _sha = parts.next().unwrap_or("");
        let path = parts.next().unwrap_or("");
        let text = parts.next().unwrap_or("");
        if !files.iter().any(|f| f == path) && holds(text, &pattern, &words) {
            files.push(path.to_string());
        }
    }
    if files.is_empty() {
        return Ok((
            Answer::Gone(format!("no code at {short} holds its text ({})", slug.replace('-', " "))),
            None,
        ));
    }
    let mut largs: Vec<String> = vec!["log".into(), "-1".into(), "--format=%ct".into(), sha.to_string(), "--".into()];
    largs.extend(files.iter().cloned());
    let lrefs: Vec<&str> = largs.iter().map(String::as_str).collect();
    let changed = (git)(&lrefs)?.out.trim().to_string();
    if changed.is_empty() {
        return Ok((Answer::Present, None));
    }
    let since = changed.parse::<f64>().unwrap_or(0.0);
    let shown: Vec<String> = files.iter().take(4).cloned().collect();
    Ok((Answer::Since { since, files: shown }, None))
}

pub struct PresenceJob {
    presence: Arc<Presence>,
}

impl PresenceJob {
    pub fn new(presence: Arc<Presence>) -> PresenceJob {
        PresenceJob { presence }
    }
}

impl Body for PresenceJob {
    fn run(&mut self, ctx: &mut Ctx) -> Outcome {
        // Stage 1 (under the lock): the binding and what is held/wanted.
        let (git, git_ref, paths, held, wanted) = {
            let inner = hold(&self.presence.inner);
            if !Presence::bound(&inner) {
                return Outcome::Unchanged;
            }
            (
                inner.git.clone().expect("bound"),
                inner.git_ref.clone(),
                inner.paths.clone(),
                inner.published.clone(),
                inner.wanted.clone(),
            )
        };
        let sha = match git_out(&git, &["rev-parse", "--verify", "-q", &format!("{git_ref}^{{commit}}")]) {
            Ok(s) => s.trim().to_string(),
            Err(e) => {
                hold(&self.presence.inner).why = Some(format!("rev-parse {git_ref}: {e}"));
                return Outcome::Unchanged;
            }
        };
        let same = held.as_ref().is_some_and(|(s, _, _)| *s == sha);
        let (at, todo): (f64, Vec<String>) = if same {
            let held = held.as_ref().expect("same sha implies held");
            let todo: Vec<String> = wanted.iter().filter(|i| !held.2.contains_key(*i)).cloned().collect();
            (held.1, todo)
        } else {
            let at = match git_out(&git, &["log", "-1", "--format=%ct", &sha]) {
                Ok(s) => s.trim().parse::<f64>().unwrap_or(0.0),
                Err(e) => {
                    hold(&self.presence.inner).why = Some(format!("log -1 {sha}: {e}"));
                    return Outcome::Unchanged;
                }
            };
            let mut t: Vec<String> = wanted.iter().cloned().collect();
            if let Some((_, _, answers)) = &held {
                t.extend(answers.keys().cloned());
            }
            t.sort();
            t.dedup();
            (at, t)
        };
        if same && todo.is_empty() {
            return Outcome::Unchanged;
        }
        let mut greps = 0u64;
        let mut fresh: Vec<(String, Answer)> = Vec::new();
        let mut owner_updates: Vec<(String, Option<String>)> = Vec::new();
        let mut failed: Vec<String> = Vec::new();
        for item in &todo {
            match look_item(&git, &paths, item, &sha, &mut greps) {
                Ok((answer, owner)) => {
                    if let Some(u) = owner {
                        owner_updates.push(u);
                    }
                    fresh.push((item.clone(), answer));
                }
                Err(_) => failed.push(item.clone()),
            }
        }
        let mut inner = hold(&self.presence.inner);
        if !Presence::bound(&inner) {
            return Outcome::Unchanged;
        }
        let mut answers: BTreeMap<String, Answer> = if same {
            held.expect("same sha implies held").2
        } else {
            BTreeMap::new()
        };
        for item in &failed {
            // unread, not read-and-empty: drop it from the answers and the owners so the SAME commit retries it.
            answers.remove(item);
            inner.owners.remove(item);
        }
        for (item, answer) in fresh {
            answers.insert(item.clone(), answer);
            inner.wanted.remove(&item);
        }
        for (item, owner) in owner_updates {
            inner.owners.insert(item, owner);
        }
        inner.published = Some((sha.clone(), at, answers));
        inner.generation += 1;
        inner.greps += greps;
        inner.why = None;
        let generation = inner.generation;
        drop(inner);
        ctx.emit("heal.presence", &format!("presence/{sha}"), json!({"sha": sha, "generation": generation}));
        Outcome::Changed
    }
}

pub struct DeferredHeal {
    mounter: Mounter,
    measured: Arc<Mutex<Option<Measured>>>,
    presence: Arc<Presence>,
    fold: Fold,
    now: HealNow,
    /// State root whose `settings.json` `heal-presence` watches for setting changes.
    state_root: PathBuf,
    mounted: bool,
}

impl DeferredHeal {
    pub fn new(
        mounter: Mounter,
        measured: Arc<Mutex<Option<Measured>>>,
        presence: Arc<Presence>,
        fold: Fold,
        now: HealNow,
        state_root: PathBuf,
    ) -> DeferredHeal {
        DeferredHeal { mounter, measured, presence, fold, now, state_root, mounted: false }
    }
}

impl Body for DeferredHeal {
    fn run(&mut self, ctx: &mut Ctx) -> Outcome {
        if self.mounted {
            ctx.retire();
            return Outcome::Unchanged;
        }
        let Some(measured) = hold(&self.measured).clone() else {
            return Outcome::Unchanged; // duty 4 has not bound the checkout yet: try again on the next input
        };
        let checkout: Checkout = match measured() {
            Ok(c) => c,
            Err(_) => return Outcome::Unchanged,
        };
        hold(&self.fold).presence = Some(Arc::clone(&self.presence));
        let s = (self.now)();
        // Presence binds the checkout's git at the commit whose code runs, over heal.guard_source_paths.
        self.presence.bind(checkout.git.clone(), &checkout.present_ref, s.guard_source_paths.clone());
        if let Err(e) = tails::mount_land_cost(&self.mounter, &checkout.land_ledger, &self.fold, s.window_days) {
            return Outcome::Failed(format!("land-cost: {e}"));
        }
        // heal-presence: the code that runs at the published commit.
        let body = Box::new(PresenceJob::new(Arc::clone(&self.presence)));
        let inputs = vec![
            Input::Job("timer:kernel:tail:labels".into()),
            Input::Job("timer:kernel:tail:inject".into()),
            Input::File(checkout.land_ledger.clone()),
            Input::File(self.state_root.join("settings.json")),
        ];
        let m = Mount { inputs, due_in: None, at_start: true, doc: "where each unearned item stands in the code that runs".into(), body };
        if let Err(e) = self.mounter.mount("timer:kernel:source:heal-presence", m) {
            return Outcome::Failed(format!("heal-presence: {e}"));
        }
        let wake_mounter = self.mounter.clone();
        self.presence.set_wake(Arc::new(move || {
            let _ = wake_mounter.ask("timer:kernel:source:heal-presence");
        }));
        self.mounted = true;
        ctx.retire();
        Outcome::Changed
    }
}

pub fn mount_deferred(bones: &Bones, presence: Arc<Presence>, fold: &Fold, now: &HealNow) -> Result<(), String> {
    let body = Box::new(DeferredHeal::new(
        bones.mounter(),
        bones.measured_cell(),
        Arc::clone(&presence),
        Arc::clone(fold),
        Arc::clone(now),
        bones.state_root().to_path_buf(),
    ));
    let inputs = vec![
        Input::File(bones.state_root().join("settings.json")),
        Input::Job("timer:kernel:deferred:land".into()),
    ];
    let doc = "resolve the measured checkout, then mount heal's presence and land-cost".into();
    bones.mount("timer:kernel:deferred:heal", Mount { inputs, due_in: None, at_start: true, doc, body })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::land_passes::GitAnswer;
    use std::time::SystemTime;

    /// A git that answers rev-parse/log/show for one commit; `grep` finds nothing (rc 1 is an answer, not a fault).
    fn git() -> GitRun {
        Arc::new(|args: &[&str]| -> Result<GitAnswer, String> {
            let out = match args[0] {
                "rev-parse" => "abc123def456\n".to_string(),
                "log" => "1700000000\n".to_string(),
                "show" => "FLEET_TEST_OWNER = \"seat-x\"\n\ndef helper():\n    pass\n".to_string(),
                _ => String::new(),
            };
            let code = if args[0] == "grep" { 1 } else { 0 };
            Ok(GitAnswer { code, out, err: String::new() })
        })
    }

    #[test]
    fn presence_pending_then_published() {
        let p = Presence::new();
        assert_eq!(p.look("tests/test_x.py:helper", None), Look::Present);
        assert_eq!(p.owner("tests/test_x.py:helper"), OwnerAnswer::NoSeat);
        p.bind(git(), "HEAD", vec!["*.py".into()]);
        assert_eq!(p.look("tests/test_x.py:helper", None), Look::Pending);
        assert_eq!(p.owner("tests/test_x.py:helper"), OwnerAnswer::Pending);
        let mut ctx = Ctx::for_test(SystemTime::now());
        let mut job = PresenceJob::new(Arc::clone(&p));
        assert_eq!(job.run(&mut ctx), Outcome::Changed);
        assert_eq!(p.look("tests/test_x.py:helper", None), Look::Present);
        assert_eq!(p.owner("tests/test_x.py:helper"), OwnerAnswer::Seat("seat-x".into()));
        assert_eq!(job.run(&mut ctx), Outcome::Unchanged);
        // A guard item whose text no commit holds reads gone, and discharges an obligation as earned out.
        p.look("guard:x:missing-guard", None);
        assert_eq!(job.run(&mut ctx), Outcome::Changed);
        match p.look("guard:x:missing-guard", None) {
            Look::Gone(_) => {}
            other => panic!("expected gone, got {other:?}"),
        }
    }

    #[test]
    fn slug_pattern_and_holds() {
        let (re, words) = slug_pattern("uncommitted-edits-in-worktree").unwrap();
        assert!(holds("refuse: uncommitted edits in worktree", &re, &words));
        assert!(holds("refuse: uncommitted edits in %s", &re, &words));
        assert!(!holds("refuse: %s %s %s %s", &re, &words));
    }
}
