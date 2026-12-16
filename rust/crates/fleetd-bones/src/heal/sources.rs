//! gen3 fleetd/bones/heal.py `Presence` (the `heal-presence` source) and `Deferred` (the `heal` deferred source that
//! resolves the measured checkout on the first pass and mounts the three checkout-bound heal jobs).
//!
//! `Presence` answers where an item stands in the code that runs, at one commit: present, gone, or a refusal measured
//! from its source's last change. Its git runs in the `heal-presence` job, outside the lock `look`/`owner` readers
//! take; the answers are published under it in one assignment. Unbound (no git, no ref) or unreadable, every item reads
//! present: presence only ever quiets an item, so a doubt keeps it judged.

use super::keeperlogs::{declared_owner, git_out, git_show, holds, module_file, slug_pattern};
use super::pytop::PyTop;
use super::{Fold, HealSettings};
use crate::clock::{hold, Body, Ctx, Input, Mount, Outcome};
use crate::land_passes::{Checkout, GitRun, Measured};
use crate::tails;
use crate::{Bones, Mounter};
use serde_json::json;
use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::PathBuf;
use std::sync::{Arc, Mutex};

/// gen3 `PENDING`: bound, not read yet — the item waits a pass, never opened and never discharged on a guess.
#[derive(Clone, Debug, PartialEq)]
pub enum Look {
    /// Present (gen3's None answer).
    Present,
    Pending,
    /// `{"gone": why}` / `{"absent": why}`: not in the code that runs.
    Gone(String),
    /// `{"since": epoch, "files": [...]}`: a refusal measured from its source's last change.
    Since { since: f64, files: Vec<String> },
}

/// gen3 `presence.owner(item)`: the declared owner seat, PENDING, or no declaration (the caller falls back).
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum OwnerAnswer {
    Pending,
    Seat(String),
    /// Read with no declaration (or unbound): the caller falls back.
    NoSeat,
}

/// One item's published answer (gen3's `held[2][item]` dict, as data).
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

/// gen3 `Presence`: shared between the `heal-presence` job (which polls) and the heal projection (which looks).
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

    /// gen3 `bind`: the git runner, the commit whose code runs, and the pathspecs a refusal's text is searched in.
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

    /// The published commit's generation: a re-read moves it, and the subscriptions' keys carry it (gen3's memo key).
    pub fn generation(&self) -> u64 {
        hold(&self.inner).generation
    }

    /// gen3 `look(item, last_fire)`.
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

    /// gen3 `owner(item)`: the seat a test's own `FLEET_TEST_OWNER` declares; PENDING while its file is unread.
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

    /// gen3 `show(path)`: the file's text at the published commit (one `git show`).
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

/// gen3 `_look`'s answer triple: the look, the owner declaration it read (applied at publish), and the grep count's
/// side channel lives in the caller. Runs with NO lock held (gen3's poll does its git outside the kernel's).
type Looked = Result<(Answer, Option<(String, Option<String>)>), String>;

/// gen3 `_look(item, sha)` -> the answer and the owner declaration it read (applied at publish).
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
        // gen3 `_top_names` reads None on an unparseable file and skips the check (present); pytop's tolerant scan
        // answers the names it can, so a file it cannot read at all scans empty and reads gone — the one divergence,
        // and only for a file that is not parseable Python at the running commit.
        return Ok((Answer::Gone(format!("{path} defines no {name} at {short}")), owner_update));
    }
    Ok((Answer::Present, owner_update))
}

/// The `guard:` arm of gen3 `_look`: grep the running commit's guard paths for the refusal's opening words.
fn look_guard(git: &GitRun, paths: &[String], item: &str, sha: &str, short: &str) -> Looked {
    // gen3 `item.split(":", 2)[-1]`: everything after the second colon when there are two, else after the first.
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
        // gen3 `(line.split(":", 2) + ["", ""])[:3]`: sha, path, text — text keeps its own colons.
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
    // `git log -1 --format=%ct sha -- <every file that holds it>` (gen3 passes all of `files`, not the shown four).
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

/// The `heal-presence` job: gen3 `Presence.poll`, its git outside the lock, its answers published under it.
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
        // Stage 2 (no lock): the ref read and the per-item greps/shows, as gen3's poll.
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
        // gen3 `_look` per todo item; a git fault drops the item so the SAME commit tries it again next pass.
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
        // Stage 3 (under the lock): publish in one assignment, exactly as gen3's `_publish`.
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
        // gen3 marks the unearned/drift-bar/unmeasured-record subscriptions dirty; the event wakes the same readers.
        ctx.emit("heal.presence", &format!("presence/{sha}"), json!({"sha": sha, "generation": generation}));
        Outcome::Changed
    }
}

/// gen3 `Deferred("heal", ...)`: resolve the measured checkout on a pass, then mount the three checkout-bound jobs —
/// the land-cost tail, the presence source and the keeper-logs source — and retire.
pub struct DeferredHeal {
    mounter: Mounter,
    measured: Arc<Mutex<Option<Measured>>>,
    presence: Arc<Presence>,
    fold: Fold,
    s: HealSettings,
    /// `bones.ledger_read_max_bytes`, read at mount for the land-cost tail.
    max_bytes: u64,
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
        s: HealSettings,
        max_bytes: u64,
        state_root: PathBuf,
    ) -> DeferredHeal {
        DeferredHeal { mounter, measured, presence, fold, s, max_bytes, state_root, mounted: false }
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
        // The projection's judge and the subscriptions read presence through the fold's state (gen3's `presence` arg).
        hold(&self.fold).presence = Some(Arc::clone(&self.presence));
        // Presence binds the checkout's git at the commit whose code runs, over heal.guard_source_paths.
        self.presence.bind(checkout.git.clone(), &checkout.present_ref, self.s.guard_source_paths.clone());
        let s = &self.s;
        // land-cost: the land ledger's tail folding `land.cost` into heal (gen3 sources()'s FileTail arm).
        if let Err(e) = tails::mount_land_cost(&self.mounter, &checkout.land_ledger, &self.fold, s.window_days, self.max_bytes) {
            return Outcome::Failed(format!("land-cost: {e}"));
        }
        // keeper-logs: the judge logs under the checkout's state.
        let body = Box::new(super::keeperlogs::Keeper::new(
            checkout.keeper_logs.clone(),
            checkout.git.clone(),
            Arc::clone(&self.fold),
            s.window_days,
            s.log_settle_s,
            s.drift_paths.clone(),
            s.product_paths.clone(),
        ));
        let inputs = vec![Input::Dir(checkout.keeper_logs.clone())];
        let m = Mount { inputs, due_in: None, at_start: true, doc: "the keeper's judge logs, as check.outcome and check.fixed".into(), body };
        if let Err(e) = self.mounter.mount("timer:kernel:source:keeper-logs", m) {
            return Outcome::Failed(format!("keeper-logs: {e}"));
        }
        // heal-presence: the code that runs at the published commit.
        let body = Box::new(PresenceJob::new(Arc::clone(&self.presence)));
        let inputs = vec![
            Input::Job("timer:kernel:source:keeper-logs".into()),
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

/// Mount `timer:kernel:deferred:heal` on `bones`: gen3's `Deferred` source — it resolves the measured checkout once
/// duty 4 binds it, mounts the checkout-bound heal jobs, and retires.
pub fn mount_deferred(bones: &Bones, presence: Arc<Presence>, fold: &Fold, s: &HealSettings) -> Result<(), String> {
    let body = Box::new(DeferredHeal::new(
        bones.mounter(),
        bones.measured_cell(),
        Arc::clone(&presence),
        Arc::clone(fold),
        s.clone(),
        bones.settings().ledger_read_max_bytes,
        bones.state_root().to_path_buf(),
    ));
    let inputs = vec![
        Input::File(bones.state_root().join("settings.json")),
        Input::Job("timer:kernel:deferred:land".into()),
        Input::Job("timer:kernel:deferred:lag".into()),
    ];
    let doc = "resolve the measured checkout, then mount heal's presence, keeper-logs and land-cost".into();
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

    /// gen3 `Presence`: unbound reads present; bound and unpublished reads PENDING and notes the item wanted; one poll
    /// publishes the answers, `owner` answers the declared seat, and a same-sha pass with nothing new is unchanged.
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
}
