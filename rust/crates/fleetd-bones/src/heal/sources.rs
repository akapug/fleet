//! `Presence` answers where an item stands in the code that runs, at one commit: present, gone, or a refusal measured
//! from its source's last change. Its git runs in the `heal-presence` job, outside the lock `look` readers
//! take; the answers are published under it in one assignment. Unbound (no git, no ref) or unreadable, every item reads
//! present: presence only ever quiets an item, so a doubt keeps it judged.

use super::{Fold, HealNow};
use crate::clock::{hold, Body, Ctx, Input, Mount, Outcome};
use crate::land_passes::{Checkout, GitRun, Measured};
use crate::{Bones, Mounter};
use fleetd_infra::regex::{python, Regex};
use serde_json::json;
use std::collections::{BTreeMap, HashSet};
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

#[derive(Clone, Debug, PartialEq)]
pub enum Look {
    Present,
    Pending,
    /// `{"gone": why}` / `{"absent": why}`: not in the code that runs.
    Gone(String),
    /// `{"since": epoch, "files": [...]}`: a refusal measured from its source's last change.
    Since { since: f64, files: Vec<String> },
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

    /// Register a waker called (outside the lock) whenever `look` adds a new `wanted` item.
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
}

type Looked = Result<Answer, String>;

fn look_item(git: &GitRun, paths: &[String], item: &str, sha: &str, greps: &mut u64) -> Looked {
    *greps += 1;
    let short: String = sha.chars().take(10).collect();
    if item.starts_with("guard:") {
        return look_guard(git, paths, item, sha, &short);
    }
    Ok(Answer::Present)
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
        return Ok(Answer::Present);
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
        return Ok(Answer::Gone(format!("no code at {short} holds its text ({})", slug.replace('-', " "))));
    }
    let mut largs: Vec<String> = vec!["log".into(), "-1".into(), "--format=%ct".into(), sha.to_string(), "--".into()];
    largs.extend(files.iter().cloned());
    let lrefs: Vec<&str> = largs.iter().map(String::as_str).collect();
    let changed = (git)(&lrefs)?.out.trim().to_string();
    if changed.is_empty() {
        return Ok(Answer::Present);
    }
    let since = changed.parse::<f64>().unwrap_or(0.0);
    let shown: Vec<String> = files.iter().take(4).cloned().collect();
    Ok(Answer::Since { since, files: shown })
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
        let mut failed: Vec<String> = Vec::new();
        for item in &todo {
            match look_item(&git, &paths, item, &sha, &mut greps) {
                Ok(answer) => fresh.push((item.clone(), answer)),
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
            // unread, not read-and-empty: drop it from the answers so the SAME commit retries it.
            answers.remove(item);
        }
        for (item, answer) in fresh {
            answers.insert(item.clone(), answer);
            inner.wanted.remove(&item);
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
        // Presence binds the checkout's git at the commit whose code runs, over the guard source paths.
        self.presence.bind(checkout.git.clone(), &checkout.present_ref, s.guard_source_paths.clone());
        // heal-presence: the code that runs at the published commit.
        let body = Box::new(PresenceJob::new(Arc::clone(&self.presence)));
        let inputs = vec![
            Input::Job("timer:kernel:tail:labels".into()),
            Input::Job("timer:kernel:tail:inject".into()),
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
    let doc = "resolve the measured checkout, then mount heal's presence".into();
    bones.mount("timer:kernel:deferred:heal", Mount { inputs, due_in: None, at_start: true, doc, body })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::land_passes::GitAnswer;
    use std::time::SystemTime;

    /// A git that answers rev-parse/log for one commit; `grep` finds `live-guard` and misses anything else.
    fn git() -> GitRun {
        Arc::new(|args: &[&str]| -> Result<GitAnswer, String> {
            match args[0] {
                "rev-parse" => Ok(GitAnswer { code: 0, out: "abc123def456\n".into(), err: String::new() }),
                "log" => Ok(GitAnswer { code: 0, out: "1700000000\n".into(), err: String::new() }),
                "grep" => {
                    let pat = args.get(4).copied().unwrap_or("");
                    if pat.contains("live") {
                        Ok(GitAnswer {
                            code: 0,
                            out: "abc123def456:guards.py:refuse: live guard\n".into(),
                            err: String::new(),
                        })
                    } else {
                        Ok(GitAnswer { code: 1, out: String::new(), err: String::new() })
                    }
                }
                _ => Ok(GitAnswer { code: 0, out: String::new(), err: String::new() }),
            }
        })
    }

    #[test]
    fn presence_pending_then_published() {
        let p = Presence::new();
        assert_eq!(p.look("store:noisy", None), Look::Present);
        assert_eq!(p.look("guard:x:live-guard", None), Look::Present);
        p.bind(git(), "HEAD", vec!["*.py".into()]);
        assert_eq!(p.look("store:noisy", None), Look::Pending);
        assert_eq!(p.look("guard:x:live-guard", None), Look::Pending);
        let mut ctx = Ctx::for_test(SystemTime::now());
        let mut job = PresenceJob::new(Arc::clone(&p));
        assert_eq!(job.run(&mut ctx), Outcome::Changed);
        assert_eq!(p.look("store:noisy", None), Look::Present);
        assert_eq!(
            p.look("guard:x:live-guard", None),
            Look::Since { since: 1_700_000_000.0, files: vec!["guards.py".into()] }
        );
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
