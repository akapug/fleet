//! `fab work list` (op work.list): the lane board.

use crate::boardgate::Answer;
use crate::custody::{Book, Grants};
use crate::git::{Git, How, Ran};
use crate::kept::{self, Bounds, Kept};
use crate::settings::Settings;
use crate::text::{ascii, clip, repr, scrub};
use crate::vcs::{self, shlex_join, Repo, Verdict, LANE_LANDED};
use crate::verbs::Say;
use fleetd_infra::pyjson::{self, PyJson};
use serde_json::{Map, Value};
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::path::{Path, PathBuf};

const PROG: &str = "fab work list";
const USAGE: &str = "work list [LANE] [--json] [--all] [--repo PATH]";
const SWITCHES: [&str; 2] = ["--json", "--all"];
const VALUED: [&str; 2] = ["--repo", "--seat"];
const NO_ROOMS: &str = "fab work: no lane rooms";
pub(crate) const CLAIMS_UNREAD: &str = "fab work: lane board UNKNOWN — claims ledger unreadable";
const NO_ROOT: &str = "fab work: not inside a git repo (--repo PATH names one)";
const RECENT_WRITE_S: u64 = 15 * 60;
const STATUS_BYTES: usize = 160;
const HOLDER_BYTES: usize = 40;
const LEASE_BYTES: usize = 64;
pub(crate) const PROC: &str = "/proc";
const ANCESTRY_HOPS: usize = 32;
const GEN_KEY: &str = "fableasegeneration";
const HOLDER_KEY: &str = "fableaseholder";
const LEASE_KEY: &str = "fableaseid";
const MOVE_KEY: &str = "fableasemove";
const LEFT_KEY: &str = "fableaseleft";
pub(crate) const OP_MARKERS: [(&str, &str); 7] = [
    ("MERGE_HEAD", "merge"), ("CHERRY_PICK_HEAD", "cherry-pick"), ("REVERT_HEAD", "revert"), ("BISECT_LOG", "bisect"),
    ("rebase-merge", "rebase"), ("rebase-apply", "rebase"), ("sequencer", "sequencer"),
];
const TERMINAL: [&str; 5] = ["completed", "failed", "cancelled", "canceled", "stopped"];
const RUNNING: [&str; 4] = ["running", "pending", "queued", "in_progress"];

const DANGLING_NOTE: &str = "    !! DANGLING CONFLICT: {n} unmerged path(s) with NO git operation in
       progress — the shape a conflicted `git stash apply/pop` leaves.
       `git merge --abort` WILL REFUSE (git sees no merge in progress), so
       do NOT reach for it. Before anything else, check that every
       conflicted file still has its <<<<<<< markers: if any are resolved,
       that is SOMEONE'S WORK and clearing it would destroy it.
       Then clear ONLY THE CONFLICTED PATHS, one at a time:
         git -C {path} restore --staged --worktree -- <conflicted-path>
       and re-apply the stash in ITS OWN room.
       Do NOT use `reset --hard HEAD` — the prohibition is on this line on
       purpose, so grepping for the command cannot surface a line that
       reads like an instruction. The marker check above covers the
       CONFLICTED paths, but a hard reset discards every OTHER uncommitted
       change in the tree too, which the check never looked at. The mismatch
       is not hypothetical — it nearly destroyed an unrelated modified test
       file in a lane whose conflict had nothing to do with it (2026-07-24).
       Refer to a stash by MESSAGE, never `stash@{N}`: an index is a
       POSITION and shifts under everyone when any stash is dropped.";

pub(crate) fn warming(waited: std::time::Duration, held_by: &str, left: std::time::Duration) -> String {
    format!(
        "fab work: lane board UNKNOWN — the resident's room fold is warming ({held_by} holds its kept git answers; this read waited {}ms for it; {}ms of the caller's --timeout budget remain, --timeout is in milliseconds); UNKNOWN, not absent",
        waited.as_millis(),
        left.as_millis()
    )
}

#[derive(Clone, Debug)]
pub struct Worktree {
    pub path: String,
    pub branch: Option<String>,
    pub head: Option<String>,
    pub locked: bool,
    pub reason: String,
}

pub fn worktrees(ran: &Ran) -> Result<Vec<Worktree>, String> {
    if !ran.ok() {
        return Err(if ran.err.is_empty() { "git worktree list failed".into() } else { ran.err.clone() });
    }
    if !ran.out.is_empty() && !ran.out.ends_with('\0') {
        return Err("truncated git worktree porcelain".into());
    }
    let mut rows: Vec<Worktree> = Vec::new();
    let mut open = false;
    for field in ran.out.split('\0') {
        if field.is_empty() {
            open = false;
        } else if let Some(path) = field.strip_prefix("worktree ") {
            rows.push(Worktree { path: path.into(), branch: None, head: None, locked: false, reason: String::new() });
            open = true;
        } else if !open {
            return Err("invalid git worktree porcelain: worktree field before record".into());
        } else if let Some(row) = rows.last_mut() {
            if let Some(b) = field.strip_prefix("branch ") {
                row.branch = Some(b.into());
            } else if let Some(h) = field.strip_prefix("HEAD ") {
                row.head = Some(h.trim().to_lowercase());
            } else if field == "locked" || field.starts_with("locked ") {
                row.locked = true;
                row.reason = field.get(7..).unwrap_or("").into();
            }
        }
    }
    Ok(rows)
}

/// The kept answers this duty's resident holds for every board.
pub struct Resident {
    kept: Kept,
}

impl Resident {
    pub fn new(st: &Settings) -> Resident {
        Resident { kept: Kept::new(bounds(st)) }
    }

    /// The kept answers, under the bounds the settings name now: the lane-branch board (`lanes`) reads through them too.
    pub(crate) fn kept(&mut self, st: &Settings) -> &mut Kept {
        self.kept.set_bounds(bounds(st));
        &mut self.kept
    }
}

fn bounds(st: &Settings) -> Bounds {
    Bounds {
        watch_max: st.board.watch_max,
        kept_for: st.board.kept_for,
        kept_bytes: st.board.kept_bytes,
        buffer: st.board.inotify_buffer,
        file_bytes: st.board.git_file_bytes,
    }
}

/// What a board walk reads of its duty beside the repositories: the state root and the task record, owned, so a walk
/// runs on its own thread past the read that started it (crate::boardgate).
#[derive(Clone)]
pub(crate) struct Env {
    root: PathBuf,
    folds: std::sync::Arc<crate::Folds>,
}

impl Env {
    pub(crate) fn new(root: &Path, folds: &std::sync::Arc<crate::Folds>) -> Env {
        Env { root: root.to_path_buf(), folds: std::sync::Arc::clone(folds) }
    }

    pub(crate) fn root(&self) -> &Path {
        &self.root
    }

    /// `Tasks::with_record`, over the same fold.
    #[track_caller]
    fn with_record<T>(&self, f: impl FnOnce(&mut crate::record::Record) -> Result<T, String>) -> Result<T, String> {
        let settings = Settings::load(&self.root)?;
        self.folds.with_record(&self.root, settings, f)
    }
}

/// What one call reads beside the repositories: the state root, the gate, the settings, the custody book's grants, the caller.
struct Ctx<'a> {
    env: &'a Env,
    gate: &'a crate::boardgate::Gate,
    what: &'a str,
    st: &'a Settings,
    grants: Grants,
    git: Git,
    walk: Git,
    err: Vec<String>,
    /// When this walk last saved what it read.
    saved: std::cell::Cell<std::time::Instant>,
}

/// A walk that reads every room of a cold board takes minutes, and a release may end the process inside it.
const SAVE_EVERY: std::time::Duration = std::time::Duration::from_secs(60);

impl Ctx<'_> {
    /// Save the settled answers a long walk has read so far, at most once a minute.
    fn save_now_and_then(&self) {
        if self.saved.get().elapsed() >= SAVE_EVERY {
            self.gate.save_settled(self.env.root(), self.what, self.st);
            self.saved.set(std::time::Instant::now());
        }
    }

    /// Briefly acquire the shared resident lock for one bounded repository step, then release it back between worktrees.
    fn with_repo<T>(&self, root: &Path, common: &Path, f: impl FnOnce(&mut Repo) -> T) -> T {
        let caps = crate::vcs::CAPS;
        let (git, walk) = (Git { timeout: self.git.timeout }, Git { timeout: self.walk.timeout });
        self.gate.with_resident(self.what, self.st, |resident| {
            let mut repo = Repo::new(
                resident.kept(self.st),
                &git,
                &walk,
                root.to_path_buf(),
                common.to_path_buf(),
                caps,
                self.st.board.watch_max,
            );
            f(&mut repo)
        })
    }
}

/// The lane a bare word names, whole or without its `lane/` prefix: `lane/foo` and `foo` are one lane, `foo`.
fn lane_word(word: &str) -> Option<String> {
    // A lane name is a path's last piece: it holds no slash, is not empty, and is not a flag.
    let bare = word.strip_prefix("lane/").unwrap_or(word);
    (!bare.is_empty() && !bare.contains('/') && !bare.starts_with('-')).then(|| bare.to_owned())
}

/// What a read asks, whoever asks it from wherever in the checkout: the checkout ("" for `--all`), its scope, whether the caller asked for the JSON rendering, and the ONE lane a bare word named; or the answer that needs no walk.
pub(crate) fn question(args: &[String], cwd: &str) -> Result<(String, bool, bool, Option<String>), Say> {
    if let Some((code, line, out)) = guard(args) {
        let mut say = Say::default();
        if out {
            say.out(&line);
            return Err(say);
        }
        return Err(say.fail(code, &line));
    }
    let lane = lane_of(args);
    let json = args.iter().any(|a| a == "--json");
    if args.iter().any(|a| a == "--all") {
        return Ok((String::new(), true, json, None));
    }
    match crate::work::checkout_root(&Path::new(cwd).join(flag(args, "--repo").unwrap_or(cwd))) {
        Some(root) => Ok((root.display().to_string(), false, json, lane)),
        None => Err(Say::default().fail(2, &flag(args, "--repo").map_or_else(|| NO_ROOT.to_owned(), |named| format!("fab work: --repo {named} is not inside a git repo")))),
    }
}

/// One walk of `fab work list`, answering BOTH renderings from the same rows: the text board and the `--json` document,
/// with the lines beside them. For no seat in particular ([`seen_by`] fits an answer to one): one walk, yielding the
/// resident lock between worktrees (and during per-worktree git subprocesses) so no concurrent reader is stalled behind
/// a multi-worktree refill.
pub(crate) struct Walked {
    pub text: Answer,
    pub json: Answer,
}

/// `fab work list` for the `--all` scope (`everywhere`) or the one checkout in `cwd`, for no seat in particular.
pub(crate) fn list_gated(
    env: &Env,
    gate: &crate::boardgate::Gate,
    what: &str,
    st: &Settings,
    everywhere: bool,
    cwd: &str,
) -> Walked {
    crate::git::with_scoped_bin(env.root(), st.git_bin.as_deref(), || {
        list_inner(env, gate, what, st, everywhere, cwd)
    })
}

fn list_inner(env: &Env, gate: &crate::boardgate::Gate, what: &str, st: &Settings, everywhere: bool, cwd: &str) -> Walked {
    let root = crate::work::checkout_root(Path::new(cwd));
    if root.is_none() && !everywhere {
        let answer = Answer::of(&Say::default().fail(2, NO_ROOT));
        return Walked { text: answer.clone(), json: answer };
    }
    let read = Book::open(env.root(), st).read();
    let unread = read.as_ref().err().cloned();
    let mut ctx = Ctx {
        env,
        gate,
        what,
        st,
        grants: read.unwrap_or(Grants { rows: Map::new(), now: crate::clock::now() }),
        git: Git { timeout: st.git_timeout },
        walk: Git { timeout: st.board.walk_timeout },
        err: Vec::new(),
        saved: std::cell::Cell::new(std::time::Instant::now()),
    };
    let room = if everywhere {
        all(&mut ctx, unread.as_deref())
    } else {
        one(&mut ctx, &root.expect("checked above"), unread.as_deref())
    };
    let notes = ctx.err.join("\n");
    let notes = if notes.is_empty() { String::new() } else { format!("{notes}\n") };
    Walked {
        text: Answer { stdout: room.text, stderr: notes.clone(), code: room.code },
        json: Answer { stdout: room.json, stderr: notes, code: room.json_code },
    }
}

fn guard(args: &[String]) -> Option<(i32, String, bool)> {
    let (mut junk, mut help, mut seen, mut lanes) = (Vec::new(), false, BTreeSet::new(), 0);
    let mut i = 0;
    while i < args.len() {
        let a = args[i].as_str();
        if a == "-h" || a == "--help" {
            help = true;
        } else if VALUED.contains(&a) {
            if !seen.insert(a) {
                return Some((2, format!("{PROG}: duplicate {a}"), false));
            }
            if args.get(i + 1).is_none_or(|v| v.starts_with('-')) {
                return Some((2, format!("{PROG}: {a} wants a value"), false));
            }
            i += 1;
        } else if SWITCHES.contains(&a) {
            // A switch is not a lane word.
        } else if lane_word(a).is_some() {
            lanes += 1;
            if lanes > 1 {
                return Some((2, format!("{PROG}: unknown arg '{a}' (one lane only) ({USAGE})"), false));
            }
        } else {
            junk.push(a);
        }
        i += 1;
    }
    if let Some(first) = junk.first() {
        let known: Vec<&str> = SWITCHES.iter().chain(VALUED.iter()).copied().collect();
        let hint = crate::argv::suggest(first, &known);
        return Some((2, format!("{PROG}: unknown arg '{first}'{hint} ({USAGE})"), false));
    }
    help.then(|| (0, USAGE.to_owned(), true))
}

fn lane_of(args: &[String]) -> Option<String> {
    if guard(args).is_some() {
        return None;
    }
    let mut lane = None;
    let mut i = 0;
    while i < args.len() {
        let a = args[i].as_str();
        if VALUED.contains(&a) {
            i += 2;
        } else if SWITCHES.contains(&a) || a == "-h" || a == "--help" {
            i += 1;
        } else if let Some(name) = lane_word(a) {
            lane = Some(name);
            i += 1;
        } else {
            return None;
        }
    }
    lane
}

fn flag<'a>(args: &'a [String], name: &str) -> Option<&'a str> {
    let at = args.iter().position(|a| a == name)?;
    args.get(at + 1).map(String::as_str).filter(|v| !v.starts_with('-'))
}

fn all(ctx: &mut Ctx, unread: Option<&str>) -> Room {
    let path = ctx.env.root().join("registry.json");
    let mut unread_registry = |why: String| {
        ctx.err.push(why);
        Room::unreadable()
    };
    let projects = match fleetd_infra::fs::shared_target(&path)
        .and_then(|p| fleetd_infra::fs::read_regular(&p))
        .map_err(|e| crate::text::strerror(&e))
        .and_then(|b| fleetd_infra::json::decode::<Value>(&b).map_err(|e| e.to_string()))
    {
        Ok(doc) => doc.get("projects").cloned(),
        Err(why) => {
            return unread_registry(format!(
                "fab work: the project registry is UNREADABLE ({why}), so `--all` has no projects to walk; nothing read"
            ));
        }
    };
    let Some(Value::Object(projects)) = projects else {
        return unread_registry("fab work: the project registry is UNREADABLE (not a mapping of projects); nothing read".into());
    };
    let mut every = Payload::default();
    let (mut json_read, mut text_read, mut failed, mut out) = (0, 0, 0, String::new());
    for (key, record) in &projects {
        let Some(path) = record.get("path").and_then(Value::as_str) else { continue };
        if !path.starts_with('/') || !Path::new(path).join(".git").is_dir() {
            continue;
        }
        let mark = ctx.err.len();
        let room = render(ctx, Path::new(path), unread);
        match room.doc {
            Some(doc) => {
                json_read += 1;
                every.lanes.extend(doc.lanes);
                every.peeks.extend(doc.peeks);
                every.unguarded.extend(doc.unguarded);
                every.errors.extend(doc.errors);
            }
            None => {
                failed += 1;
                let why = ctx.err.get(mark).and_then(|e| e.lines().next()).map(str::to_owned).unwrap_or(format!("exit {}", room.code));
                every.errors.push(format!("{key}: its lane board UNKNOWN — {why}"));
            }
        }
        failed += (room.code != 0) as usize;
        if room.code != 0 || room.text.starts_with(NO_ROOMS) {
            continue;
        }
        out.push_str(&format!("== {key}  {path}\n{}", room.text));
        text_read += 1;
    }
    every.root = None;
    let json = format!("{}\n", every.dump());
    if text_read == 0 {
        if failed == 0 {
            ctx.err.push("fab work: no registered project reads as a shared checkout, so `--all` walked no lane room".into());
        }
        return Room { code: 1, text: out, json, json_code: i32::from(json_read > 0), doc: None };
    }
    Room { code: 0, text: out, json, json_code: 0, doc: None }
}

fn one(ctx: &mut Ctx, root: &Path, unread: Option<&str>) -> Room {
    render(ctx, root, unread)
}

struct Row {
    lane: String,
    branch: String,
    path: String,
    holder: Option<String>,
    remaining: Option<i64>,
    landed: Option<Verdict>,
    status: Status,
    locked: bool,
    reason: String,
    ahead: String,
    behind: String,
}

#[derive(Clone, Default)]
struct Status {
    dirty: bool,
    wrote_ago: Option<u64>,
    clock_skew: bool,
    unknown: Option<String>,
    conflicts: usize,
    operation: Option<String>,
    dangling: bool,
    kept_age: Option<u64>,
}

impl Status {
    fn word(&self) -> &'static str {
        if self.dangling {
            "DANGLING"
        } else if self.conflicts > 0 {
            "CONFLICT"
        } else if self.dirty {
            "dirty"
        } else {
            "clean"
        }
    }

    fn unsafe_room(issue: &str) -> Status {
        Status { dirty: true, unknown: Some(issue.into()), operation: None, ..Status::default() }
    }
}

#[derive(Default)]
struct Payload {
    seat: Option<String>,
    root: Option<String>,
    lanes: Vec<PyJson>,
    peeks: Vec<PyJson>,
    unguarded: Vec<PyJson>,
    errors: Vec<String>,
}

impl Payload {
    fn dump(&self) -> String {
        let doc = PyJson::Object(vec![
            ("seat".into(), PyJson::opt(self.seat.as_deref())),
            ("root".into(), PyJson::opt(self.root.as_deref())),
            ("lanes".into(), PyJson::Array(self.lanes.clone())),
            ("peeks".into(), PyJson::Array(self.peeks.clone())),
            ("unguarded".into(), PyJson::Array(self.unguarded.clone())),
            ("discovery_errors".into(), PyJson::Array(self.errors.iter().cloned().map(PyJson::Str).collect())),
        ]);
        pyjson::dumps_spaced(&doc)
    }
}

fn int(n: impl ToString) -> PyJson {
    PyJson::Int(n.to_string())
}

struct Room {
    code: i32,
    text: String,
    /// The same board as the `--json` document.
    json: String,
    /// The exit code the `--json` form gave for the same walk.
    json_code: i32,
    /// The document itself, for `--all` to aggregate; None when the room did not read.
    doc: Option<Payload>,
}

impl Room {
    fn unreadable() -> Room {
        Room { code: 1, text: String::new(), json: String::new(), json_code: 1, doc: None }
    }
}

fn render(ctx: &mut Ctx, root: &Path, unread: Option<&str>) -> Room {
    let root_text = root.display().to_string();
    let Some((_, common)) = vcs::common_of(root) else {
        ctx.err.push(format!("fab work: lane board UNKNOWN — {} is no readable checkout", root_text));
        return Room::unreadable();
    };
    let listed = ctx.with_repo(root, &common, |repo| repo.text_raw(&["worktree", "list", "--porcelain", "-z"]));
    let (registered, registry_error) = match worktrees(&listed) {
        Ok(rows) => (rows, None),
        Err(why) => (Vec::new(), Some(why)),
    };
    if unread.is_some() {
        ctx.err.push(CLAIMS_UNREAD.into());
        return Room::unreadable();
    }
    let rows = rows(ctx, root, &common, &registered);
    let area = format!("{root_text}-wt/peeks");
    let peeks: Vec<&Worktree> = registered.iter().filter(|w| parent(&w.path) == area).collect();
    let (loose, errors) = unguarded(ctx, root, &common, &registered, registry_error);
    let doc = payload(Some(root_text.clone()), &rows, &peeks, &loose, errors.clone());
    let json = format!("{}\n", doc.dump());
    if rows.is_empty() && peeks.is_empty() && loose.is_empty() && errors.is_empty() {
        return Room {
            code: 0,
            text: format!("{NO_ROOMS} — `fab work claim <lane>` opens one at {root_text}-wt/<lane>\n"),
            json,
            json_code: 0,
            doc: Some(doc),
        };
    }
    let mut out = String::new();
    let mut put = |line: String| {
        out.push_str(&line);
        out.push('\n');
    };
    if !rows.is_empty() {
        put(guarded_head(&root_text));
        let w = rows.iter().map(|r| r.lane.chars().count()).max().unwrap_or(0);
        let holds: Vec<String> = rows
            .iter()
            .map(|r| match (&r.holder, r.remaining) {
                (Some(h), Some(left)) => format!("{h} {left}s left"),
                _ => "-".into(),
            })
            .collect();
        let hw = holds.iter().map(|h| h.chars().count()).chain([6]).max().unwrap_or(6);
        for r in &rows {
            put(guarded_line(&r.lane, &r.path, r.status.word(), (&r.ahead, &r.behind), r.locked, (w, hw), r.status.kept_age));
            if r.status.dangling {
                put(DANGLING_NOTE.replace("{n}", &r.status.conflicts.to_string()).replace("{path}", &ascii(&r.path)));
            }
            if let Some(v) = r.landed.as_ref().filter(|v| v.state == LANE_LANDED) {
                put(format!("      LANDED — {}; {}", v.proof, landed_clause(r)));
            }
        }
        let (behind_n, days) = (ctx.st.board.stale_behind, ctx.st.board.stale_idle_days);
        let mut staled = Vec::new();
        for r in &rows {
            let Ok(behind) = r.behind.parse::<u64>() else { continue };
            if behind < behind_n {
                continue;
            }
            if let Some(age) = commit_age(ctx, &common, r, ctx.grants.now) {
                if age >= days * 86_400.0 {
                    staled.push((r, behind, age));
                }
            }
        }
        if !staled.is_empty() {
            put(format!("STALED LANES — >= {behind_n} behind main with no commit in >= {days:.1} days:"));
            for (r, behind, age) in staled {
                put(format!("  {:<w$}  -{behind}  last commit {:.1} days ago (check `git -C {} log -1`)", r.lane, age / 86_400.0, ascii(&r.path)));
            }
        }
        let holderless: Vec<&Row> = rows.iter().filter(|r| r.holder.is_none() && r.ahead.parse::<i64>().unwrap_or(0) > 0).collect();
        if !holderless.is_empty() {
            put("HOLDERLESS WITH DELTA — nobody holds these and their branches carry commits; check for your subject here BEFORE claiming a new lane:".into());
            let mut custody = Custody::new(root, &common);
            let (gate, what, st) = (ctx.gate, ctx.what, ctx.st);
            let (git, walk) = (Git { timeout: ctx.git.timeout }, Git { timeout: ctx.walk.timeout });
            let caps = crate::vcs::CAPS;
            for r in holderless {
                let words = gate.with_resident(what, st, |resident| {
                    let mut repo = Repo::new(resident.kept(st), &git, &walk, root.to_path_buf(), common.clone(), caps, st.board.watch_max);
                    let tip = registered.iter().find(|w| w.path == r.path).and_then(|w| w.head.as_deref());
                    let settled = tip.and_then(|tip| {
                        custody.record(&mut repo, &r.lane).ok()
                            .and_then(|rec| rec.holder)
                            .map(|seat| {
                                let mut rows = BTreeMap::new();
                                rows.insert((r.branch.as_str(), tip), 0i64);
                                crate::retire::superseded_tips(ctx.env.root(), &common, &seat, &rows, ctx.grants.now)
                                    .iter()
                                    .any(|(l, h, _)| l == &r.branch && h == tip)
                            })
                    }).unwrap_or(false);
                    if settled {
                        return None;
                    }
                    Some(resume_words(ctx, &mut repo, &mut custody, root, r, &registered))
                });
                if let Some(words) = words {
                    put(format!("  {:<w$}  +{}/-{}  {words}", r.lane, r.ahead, r.behind));
                }
            }
        }
        let overlaps = overlaps(ctx, root, &common, &registered);
        if !overlaps.is_empty() {
            put("OVERLAPPING LANES — a lease guards a ROOM, not a DEFECT; these touch the same files:".into());
            for (a, b, shared) in overlaps {
                let more = if shared.len() > 4 { format!(" +{} more", shared.len() - 4) } else { String::new() };
                put(format!("  {a} x {b} — {}{more}", shared.iter().take(4).cloned().collect::<Vec<_>>().join(", ")));
            }
            put("  file overlap is a PROXY for 'same defect', not proof — check with the other holder before building".into());
        }
    }
    if !peeks.is_empty() {
        put("PEEK rooms — read-only, disposable (`fab work peek --drop <path>` retires):".into());
        for p in &peeks {
            let on = match short_branch(p.branch.as_deref()) {
                None => "DETACHED".to_owned(),
                Some(b) => format!("!! on branch {b} (no longer a clean peek)"),
            };
            put(format!("  PEEK {}  {on}  path={}{}", base(&p.path), ascii(&p.path), if p.locked { "  locked" } else { "" }));
        }
    }
    for e in &errors {
        put(format!("WARNING: UNGUARDED discovery UNKNOWN — {}; retain and inspect manually.", ascii(e)));
    }
    if !loose.is_empty() {
        put(format!(
            "WARNING: {} UNGUARDED Agent/Workflow room{} — visibility and advisory evidence only. No claim/lease protects these rooms, and this output never authorizes cleanup:",
            loose.len(),
            if loose.len() != 1 { "s" } else { "" }
        ));
        for r in &loose {
            let (state, evidence) = r.verdict();
            put(format!(
                "  UNGUARDED {:<16} id={:<30} tree={:<8} lock={:<8} branch={} path={} evidence={}",
                state,
                r.id,
                if r.status.dirty { "DIRTY" } else { "CLEAN" },
                if r.locked { "LOCKED" } else { "UNLOCKED" },
                ascii(if r.branch.is_empty() { "(detached)" } else { &r.branch }),
                ascii(&r.path),
                ascii(&evidence)
            ));
        }
    }
    Room { code: 0, text: out, json, json_code: 0, doc: Some(doc) }
}

fn payload(root: Option<String>, rows: &[Row], peeks: &[&Worktree], loose: &[Loose], errors: Vec<String>) -> Payload {
    let mut doc = Payload { root, errors, ..Payload::default() };
    for r in rows {
        let mut lane = vec![
            ("lane".into(), PyJson::Str(r.lane.clone())),
            ("branch".into(), PyJson::Str(r.branch.clone())),
            ("holder".into(), PyJson::opt(r.holder.as_deref())),
            ("lease".into(), PyJson::Null),
            ("ttl_s".into(), r.remaining.map_or(PyJson::Null, int)),
            ("clean".into(), PyJson::Bool(r.status.word() == "clean")),
            ("section".into(), PyJson::str("GUARDED")),
            ("path".into(), PyJson::Str(r.path.clone())),
        ];
        if let Some(age) = r.status.kept_age {
            lane.push(("status_age_s".into(), int(age)));
        }
        doc.lanes.push(PyJson::Object(lane));
    }
    for w in peeks {
        doc.peeks.push(PyJson::Object(vec![
            ("name".into(), PyJson::Str(base(&w.path).into())),
            ("path".into(), PyJson::Str(w.path.clone())),
            ("branch".into(), PyJson::opt(short_branch(w.branch.as_deref()))),
            ("locked".into(), PyJson::Bool(w.locked)),
        ]));
    }
    doc.unguarded = loose.iter().map(Loose::json).collect();
    doc
}

fn parent(path: &str) -> &str {
    Path::new(path).parent().and_then(Path::to_str).unwrap_or("")
}

fn base(path: &str) -> &str {
    Path::new(path).file_name().and_then(|n| n.to_str()).unwrap_or("")
}

fn short_branch(branch: Option<&str>) -> Option<&str> {
    branch.map(|b| b.strip_prefix("refs/heads/").unwrap_or("")).filter(|b| !b.is_empty())
}

fn release_command(r: &Row) -> String {
    let asked = format!("<{}'s lease, on its `fab work list`>", r.holder.as_deref().unwrap_or("its holder"));
    format!("fab work release {} --lease {}", r.lane, mark(WANTS, &r.path, asked))
}

/// The LANDED line's tail.
fn landed_clause(r: &Row) -> String {
    let dirty = if r.status.dirty { " and the room is DIRTY (commit or --park first)" } else { "" };
    match &r.holder {
        Some(_) => format!("the lease is still held{dirty}: {}", release_command(r)),
        None => format!("landed, no lease{dirty}; fab work gc takes the folder"),
    }
}

fn seat_home(template: &str, root: &str, w: &Worktree) -> bool {
    let seat = base(w.path.trim_end_matches('/'));
    let branch = w.branch.as_deref().unwrap_or("");
    let branch = branch.strip_prefix("refs/heads/").unwrap_or(branch);
    if seat.is_empty() || branch.is_empty() {
        return false;
    }
    let render = |t: &str| t.replace("{repo}", root).replace("{repo_name}", base(root)).replace("{seat}", seat);
    let shipped = render("seat/{seat}");
    let configured = if template.contains("{seat}") && !template.replace("{repo}", "").replace("{repo_name}", "").replace("{seat}", "").contains(['{', '}']) {
        render(template)
    } else {
        shipped.clone()
    };
    branch == configured || branch == shipped
}

/// Each live grant as the board prints it: its holder, the seconds left, and its lease when `actor` holds it.
fn live_rooms(grants: &Grants, actor: Option<&str>) -> HashMap<String, Live> {
    grants
        .all_live()
        .filter(|(r, _)| clip(scrub(r).trim(), STATUS_BYTES) == *r)
        .map(|(r, g)| {
            let raw = g.get("holder").and_then(Value::as_str).unwrap_or("");
            let own = (actor == Some(raw)).then(|| g.get("lease").and_then(Value::as_str).unwrap_or("")).filter(|l| !l.is_empty());
            let live = Live {
                holder: Some(clip(scrub(raw).trim(), HOLDER_BYTES)).filter(|h| !h.is_empty()),
                left: (Grants::end(g).unwrap_or(grants.now) - grants.now) as i64,
                lease: own.map(|l| clip(scrub(l).trim(), LEASE_BYTES)),
            };
            (r.to_owned(), live)
        })
        .collect()
}

struct Live {
    holder: Option<String>,
    left: i64,
    lease: Option<String>,
}

impl Live {
    fn hold(&self) -> String {
        self.holder.as_ref().map_or("-".into(), |h| format!("{h} {}s left", self.left))
    }
}

/// The custody resource of the room at `path`, which is `<checkout>-wt/<lane>`.
fn room_resource(path: &str) -> Option<String> {
    let checkout = base(parent(path)).strip_suffix("-wt")?;
    Some(format!("worktree:{checkout}:{}", base(path)))
}

/// A place in a text board that only its reader fills: `MARK kind PART resource PART rest MARK`.
const MARK: char = '\u{1}';
const PART: char = '\u{2}';
/// Who holds a room, padded to `rest`; its holder's own lease; the lease a release wants, else `rest`.
const HOLD: &str = "hold";
const LEASE: &str = "lease";
const WANTS: &str = "wants";

fn mark(kind: &str, path: &str, rest: impl std::fmt::Display) -> String {
    format!("{MARK}{kind}{PART}{}{PART}{rest}{MARK}", room_resource(path).unwrap_or_default())
}

/// A walked board as `actor` reads it now. The walk is the same for every seat and holds no lease; who holds each room, for
/// how long, and the reader's own leases come from `grants`, the custody book read as the board is answered.
pub(crate) fn seen_by(stdout: &str, json: bool, actor: Option<&str>, grants: &Grants) -> String {
    let actor = actor.filter(|n| !n.is_empty());
    let live = live_rooms(grants, actor);
    if json {
        let Some(mut doc) = pyjson::loads(stdout.trim_end()) else { return stdout.to_owned() };
        doc.set("seat", PyJson::opt(actor));
        if let PyJson::Object(fields) = &mut doc {
            if let Some((_, PyJson::Array(lanes))) = fields.iter_mut().find(|(k, _)| k == "lanes") {
                for lane in lanes {
                    let held = lane.get("path").and_then(PyJson::as_str).and_then(room_resource).and_then(|r| live.get(&r));
                    lane.set("holder", PyJson::opt(held.and_then(|l| l.holder.as_deref())));
                    lane.set("lease", PyJson::opt(held.and_then(|l| l.lease.as_deref())));
                    lane.set("ttl_s", held.map_or(PyJson::Null, |l| int(l.left)));
                }
            }
        }
        return format!("{}\n", pyjson::dumps_spaced(&doc));
    }
    let (mut out, mut rest) = (String::with_capacity(stdout.len()), stdout);
    while let Some(at) = rest.find(MARK) {
        out.push_str(&rest[..at]);
        rest = &rest[at + MARK.len_utf8()..];
        let Some((parts, after)) = rest.split_once(MARK) else { continue };
        let parts: Vec<&str> = parts.split(PART).collect();
        let [kind, resource, more] = parts[..] else { continue };
        let held = live.get(resource);
        let lease = held.and_then(|l| l.lease.as_deref());
        match kind {
            HOLD => out.push_str(&format!("{:<1$}", held.map_or("-".into(), Live::hold), more.parse().unwrap_or(0))),
            LEASE => out.push_str(&lease.map(|l| format!("  lease={l} (yours)")).unwrap_or_default()),
            WANTS => out.push_str(lease.unwrap_or(more)),
            _ => continue,
        }
        rest = after;
    }
    out.push_str(rest);
    out
}

pub(crate) fn filter_lane(stdout: &str, json: bool, lane: &str) -> Result<String, String> {
    if json {
        let Some(mut doc) = pyjson::loads(stdout.trim_end()) else { return Err(no_lane(lane, &json_lanes(&stdout))) };
        let found = if let PyJson::Object(fields) = &mut doc {
            if let Some((_, PyJson::Array(lanes))) = fields.iter_mut().find(|(k, _)| k == "lanes") {
                // The lane must STAND on the board: cutting every lane out (a name no lane carries) is not found,
                // and the refusal names the nearest ones instead of answering with an empty document.
                let matched = lanes.iter().any(|l| l.get("lane").and_then(PyJson::as_str) == Some(lane));
                if matched {
                    lanes.retain(|l| l.get("lane").and_then(PyJson::as_str) == Some(lane));
                }
                matched
            } else {
                false
            }
        } else {
            false
        };
        if !found {
            return Err(no_lane(lane, &json_lanes(&stdout)));
        }
        return Ok(format!("{}\n", pyjson::dumps_spaced(&doc)));
    }
    let mut out = String::new();
    let mut in_lane = false;
    let mut dropped_lane = false;
    let mut saw_lane = false;
    for line in stdout.split_inclusive('\n') {
        let body = line.trim_end_matches(['\n', '\r']);
        if body.starts_with("  GUARDED ") {
            // A lane row: its second word is the lane's name.
            let named = body.split_whitespace().nth(1).is_some_and(|w| w == lane);
            if named {
                saw_lane = true;
                in_lane = true;
                dropped_lane = false;
                out.push_str(line);
            } else {
                // Another lane's row: it and its indented continuation lines (a LANDED line, a DANGLING note)
                // are dropped, until the next GUARDED row or a section line.
                in_lane = false;
                dropped_lane = true;
            }
        } else if in_lane && body.starts_with("  ") {
            // A continuation of the lane's row (a LANDED line, a DANGLING note), kept with it.
            out.push_str(line);
        } else if dropped_lane && body.starts_with("    ") {
            // A continuation of a dropped lane's row: dropped with it.
        } else {
            // The header, blank lines and every other section pass through untouched; a section line ends a
            // dropped lane's block.
            in_lane = false;
            dropped_lane = false;
            out.push_str(line);
        }
    }
    if !saw_lane {
        return Err(no_lane(lane, &text_lanes(stdout)));
    }
    Ok(out)
}

fn json_lanes(stdout: &str) -> Vec<String> {
    let Some(doc) = pyjson::loads(stdout.trim_end()) else { return Vec::new() };
    let PyJson::Object(fields) = &doc else { return Vec::new() };
    let Some((_, PyJson::Array(lanes))) = fields.iter().find(|(k, _)| k == "lanes") else { return Vec::new() };
    lanes.iter().filter_map(|l| l.get("lane").and_then(PyJson::as_str).map(str::to_owned)).collect()
}

fn text_lanes(stdout: &str) -> Vec<String> {
    stdout
        .lines()
        .filter(|l| l.starts_with("  GUARDED "))
        .filter_map(|l| l.split_whitespace().nth(1).map(str::to_owned))
        .collect()
}

fn no_lane(lane: &str, lanes: &[String]) -> String {
    if lanes.is_empty() {
        return format!("fab work list: '{lane}' is no lane here");
    }
    let asked: Vec<char> = lane.chars().collect();
    let mut ranked: Vec<(f64, String)> = lanes
        .iter()
        .map(|l| (fleetd_infra::argv::flag::ratio(&asked, &l.chars().collect::<Vec<_>>()), l.clone()))
        .filter(|(score, _)| *score > 0.0)
        .collect();
    ranked.sort_by(|a, b| b.0.partial_cmp(&a.0).unwrap_or(std::cmp::Ordering::Equal).then_with(|| a.1.cmp(&b.1)));
    ranked.truncate(3);
    if ranked.is_empty() {
        return format!("fab work list: '{lane}' is no lane here");
    }
    let near: Vec<&str> = ranked.iter().map(|(_, l)| l.as_str()).collect();
    format!("fab work list: '{lane}' is no lane here; nearest: {}", near.join(", "))
}

fn guarded_head(root: &str) -> String {
    format!("GUARDED lane rooms — claims and leases apply (read from {root}):")
}

/// One room's line, with the places its reader fills.
fn guarded_line(lane: &str, path: &str, state: &str, moved: (&str, &str), locked: bool, widths: (usize, usize), kept_age: Option<u64>) -> String {
    format!(
        "  GUARDED {:<w$}  {}  {:<9}  +{}/-{}{}  path={}{}{}",
        lane,
        mark(HOLD, path, widths.1),
        state,
        moved.0,
        moved.1,
        if locked { "  locked" } else { "" },
        ascii(path),
        kept_age.map_or(String::new(), |s| format!("  (status kept {s}s)")),
        mark(LEASE, path, ""),
        w = widths.0,
    )
}

/// A text board with the room a claim opened since its walk; None when it has that room, or no place for it.
pub(crate) fn text_with_room(stdout: &str, root: &str, lane: &str, path: &str, moved: (&str, &str)) -> Option<String> {
    let line = guarded_line(lane, path, "clean", moved, true, (0, 6), None);
    let head = guarded_head(root);
    if stdout.contains(&format!("{MARK}{HOLD}{PART}{}{PART}", room_resource(path)?)) {
        return None;
    }
    if stdout.starts_with(NO_ROOMS) && stdout.trim_end().ends_with(&format!("at {root}-wt/<lane>")) {
        return Some(format!("{head}\n{line}\n"));
    }
    let (before, after) = stdout.split_once(&format!("{head}\n"))?;
    Some(format!("{before}{head}\n{line}\n{after}"))
}

/// A text board without the lines of a room that was retired since its walk; None when it has none.
pub(crate) fn text_without_room(stdout: &str, path: &str) -> Option<String> {
    let resource = room_resource(path)?;
    let its = [HOLD, WANTS].map(|kind| format!("{MARK}{kind}{PART}{resource}{PART}"));
    let kept: String = stdout.split_inclusive('\n').filter(|line| !its.iter().any(|m| line.contains(m))).collect();
    (kept.len() < stdout.len()).then_some(kept)
}

fn rows(ctx: &Ctx, root: &Path, common: &Path, registered: &[Worktree]) -> Vec<Row> {
    let root_text = root.display().to_string();
    let lanes_dir = format!("{root_text}-wt");
    let token = base(&root_text).to_owned();
    let rooms: Vec<&Worktree> = registered
        .iter()
        .filter(|w| parent(&w.path) == lanes_dir && !seat_home(&ctx.st.board.home_branch_template, &root_text, w))
        .collect();
    let live = live_rooms(&ctx.grants, None);
    let resource = |lane: &str| format!("worktree:{token}:{lane}");
    let base_ref = ctx.with_repo(root, common, |repo| repo.trunk_read(false).map(|t| t.0).unwrap_or_default());
    let asked: BTreeSet<String> = rooms
        .iter()
        .filter(|w| live.contains_key(&resource(base(&w.path))) && w.branch.as_deref() == Some(&format!("refs/heads/lane/{}", base(&w.path))))
        .map(|w| base(&w.path).to_owned())
        .collect();
    let mut landed = HashMap::new();
    let doc = crate::workgc::land_doc_for(ctx.env.root());
    let project = project_of(ctx, &root_text).ok();
    let first = ctx.st.land_record_first == "on";
    let shadow = (!first).then(|| ctx.env.root().join(".state/land-record-shadow.jsonl"));
    // The refs are one read for every lane, not one a lane: any ref that moves ends that answer.
    let mut at = (!asked.is_empty()).then(|| ctx.with_repo(root, common, |repo| repo.landing(&asked, &doc, project.as_deref(), first, shadow.as_deref())));
    for lane in &asked {
        if let Some(at) = at.as_mut() {
            landed.insert(lane.clone(), ctx.with_repo(root, common, |repo| repo.lane_landed(at, lane)));
        }
    }
    let tips: BTreeSet<String> = rooms.iter().filter_map(|w| short_branch(w.branch.as_deref())).map(str::to_owned).collect();
    let batch = if base_ref.is_empty() {
        HashMap::new()
    } else {
        ctx.with_repo(root, common, |repo| repo.ahead_behind_batch(&base_ref, &tips))
    };
    let mut out = Vec::new();
    for w in rooms {
        let lane = base(&w.path).to_owned();
        let held = live.get(&resource(&lane));
        let branch = short_branch(w.branch.as_deref()).unwrap_or("").to_owned();
        let counts = if base_ref.is_empty() {
            None
        } else if !branch.is_empty() {
            batch
                .get(&branch)
                .cloned()
                .or_else(|| ctx.with_repo(root, common, |repo| repo.ahead_behind(&base_ref, &branch, None)))
        } else {
            ctx.with_repo(root, common, |repo| repo.ahead_behind(&base_ref, "HEAD", Some(Path::new(&w.path))))
        };
        let (behind, ahead) = counts.unwrap_or(("?".into(), "?".into()));
        let status = room_status(ctx, common, Path::new(&w.path), ctx.grants.now, held.is_some());
        out.push(Row {
            landed: landed.remove(&lane),
            lane,
            branch,
            path: w.path.clone(),
            holder: held.and_then(|h| h.holder.clone()),
            remaining: held.map(|h| h.left),
            status,
            locked: w.locked,
            reason: w.reason.clone(),
            ahead,
            behind,
        });
    }
    out
}

const STATUS_ARGS: [&str; 5] = ["status", "--porcelain=v2", "-z", "--untracked-files=all", "--ignore-submodules=none"];
const STATUS_HOW: How = How { stdin: None, raw: true, read: true, unset: &[], env: &[] };
/// The kept fact of a room nobody holds: the marks it was read under, when (epoch seconds), then git's words, NUL between.
const ROOM_STATUS: &str = "room-status";
const ROOM_HEAD: &str = "room-head";

/// The status of a room nobody holds, kept on its marks (`kept::RoomMarks`) and across a restart. None when it has none.
fn quiet_status(ctx: &Ctx, common: &Path, gitdir: &Path, room: &Path) -> Option<Ran> {
    let marks = kept::RoomMarks::of(common, gitdir, room)?;
    let name = room.to_str()?;
    let (generation, held) = ctx.gate.with_resident(ctx.what, ctx.st, |r| r.kept(ctx.st).facts(common, ROOM_STATUS, &[name]));
    generation?;
    let read_at = crate::clock::now();
    if let Some((under, rest)) = held.first().and_then(Option::as_ref).and_then(|f| f.split_once('\0')) {
        if let Some((at, out)) = rest.split_once('\0').filter(|_| under == marks.name) {
            let age = at.parse::<f64>().map_or(f64::INFINITY, |at| read_at - at);
            if (0.0..marks.believed(ctx.st.board.kept_for).as_secs_f64()).contains(&age) {
                return Some(Ran { code: 0, out: out.to_owned(), err: String::new() });
            }
        }
    }
    let ran = ctx.git.call(room, &STATUS_ARGS, STATUS_HOW);
    // A room that moved while it was read is asked again.
    let still = kept::RoomMarks::of(common, gitdir, room).is_some_and(|m| m.name == marks.name);
    ctx.gate.with_resident(ctx.what, ctx.st, |r| {
        let kept = r.kept(ctx.st);
        kept.started += 1;
        if ran.ok() && still {
            kept.learn_room(common, ROOM_STATUS, generation, name, format!("{}\0{read_at}\0{}", marks.name, ran.out));
        }
    });
    ctx.save_now_and_then();
    Some(ran)
}

fn marked_run(
    ctx: &Ctx,
    common: &Path,
    gitdir: Option<&Path>,
    room: &Path,
    deps: &dyn Fn() -> Vec<kept::Dep>,
) -> (Ran, Option<u64>) {
    let run = |pending: kept::PendingRun| {
        ctx.gate.kept_run_miss(ctx.what, ctx.st, &ctx.git, pending, room, &STATUS_ARGS, STATUS_HOW)
    };
    let (Some(gitdir), Some(name)) = (gitdir, room.to_str()) else {
        return (ctx.gate.kept_run(ctx.what, ctx.st, &ctx.git, room, &STATUS_ARGS, deps, STATUS_HOW), None);
    };
    let pending = match ctx.gate.kept_begin(ctx.what, ctx.st, room, &STATUS_ARGS, deps, STATUS_HOW) {
        kept::Begin::Hit(ran) => return (ran, None),
        kept::Begin::Miss(pending) => pending,
    };
    // A miss the watch holds is the watch's own kept read: its freshness gates the answer, never the stats.
    if pending.watched() {
        return (run(pending), None);
    }
    // The watch cannot hold the room: the three stats are the only keep it has. Nothing was claimed for the miss,
    // so a kept answer drops it unarmed.
    let Some(marks) = kept::HeadMarks::of(gitdir) else {
        return (run(pending), None);
    };
    let (generation, held) = ctx.gate.with_resident(ctx.what, ctx.st, |r| r.kept(ctx.st).facts(common, ROOM_HEAD, &[name]));
    let Some(generation) = generation else {
        return (run(pending), None);
    };
    let read_at = crate::clock::now();
    if let Some((under, rest)) = held.first().and_then(Option::as_ref).and_then(|f| f.split_once('\0')) {
        if under == marks.name {
            if let Some((at, out)) = rest.split_once('\0') {
                let age = at.parse::<f64>().map_or(f64::INFINITY, |at| read_at - at);
                if (0.0..ctx.st.board.answer_max.as_secs_f64()).contains(&age) {
                    return (Ran { code: 0, out: out.to_owned(), err: String::new() }, Some(age as u64));
                }
            }
        }
    }
    let ran = run(pending);
    // A room that moved while it was read is asked again — its marks are taken again, not the stale ones.
    let still = kept::HeadMarks::of(gitdir).is_some_and(|m| m.name == marks.name);
    ctx.gate.with_resident(ctx.what, ctx.st, |r| {
        let kept = r.kept(ctx.st);
        if ran.ok() && still {
            kept.learn_room(common, ROOM_HEAD, Some(generation), name, format!("{}\0{read_at}\0{}", marks.name, ran.out));
        }
    });
    ctx.save_now_and_then();
    (ran, None)
}

fn room_status(ctx: &Ctx, common: &Path, room: &Path, now: f64, held: bool) -> Status {
    let gitdir = vcs::gitdir_of(room);
    let limit = ctx.st.board.watch_max;
    let deps = || gitdir.as_deref().and_then(|g| kept::room_deps(common, g, room, limit)).unwrap_or_default();
    let quiet = gitdir.as_deref().filter(|_| !held).and_then(|g| quiet_status(ctx, common, g, room));
    if quiet.is_some() {
        // The watch it had while somebody worked in it ends with the work, not `work.git_kept_s` later.
        ctx.gate.with_resident(ctx.what, ctx.st, |r| r.kept(ctx.st).let_go(room, &STATUS_ARGS, STATUS_HOW));
    }
    let (ran, kept_age) = match quiet {
        Some(ran) => (ran, None),
        None => marked_run(ctx, common, gitdir.as_deref(), room, &deps),
    };
    if !ran.ok() {
        let why = if ran.err.is_empty() { "unknown error".into() } else { ran.err.clone() };
        return Status::unsafe_room(&format!("git status failed: {why}"));
    }
    if ran.out.is_empty() {
        return Status { kept_age, ..Status::default() };
    }
    let entries = match status_entries(&ran.out) {
        Ok(e) => e,
        Err(why) => return Status::unsafe_room(&format!("unsafe status record: {why}")),
    };
    let (mut newest, mut incomplete): (Option<f64>, BTreeSet<&str>) = (None, BTreeSet::new());
    for (rel, sub, _) in &entries {
        if rel.starts_with('/') || rel.split('/').any(|p| p == "..") {
            incomplete.insert("path escaped checkout");
            continue;
        }
        let Ok(meta) = std::fs::symlink_metadata(room.join(rel)) else {
            incomplete.insert("deleted or raced path");
            continue;
        };
        let mtime = meta.modified().ok().and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok()).map_or(0.0, |d| d.as_secs_f64());
        newest = Some(newest.map_or(mtime, |n: f64| n.max(mtime)));
        if sub.starts_with('S') && sub != "N..." {
            incomplete.insert("dirty submodule has no bounded file clock");
        }
    }
    let conflicts = entries.iter().filter(|e| e.2 == 'u').count();
    let operation = if conflicts > 0 { gitdir.as_deref().map(operation_in_progress) } else { Some(String::new()) };
    Status {
        dirty: true,
        wrote_ago: newest.map(|n| (now - n).max(0.0) as u64),
        clock_skew: newest.is_some_and(|n| n > now),
        unknown: Some(incomplete.into_iter().collect::<Vec<_>>().join("; ")).filter(|u| !u.is_empty()),
        conflicts,
        dangling: conflicts > 0 && operation.as_deref() == Some(""),
        operation,
        kept_age,
    }
}

fn operation_in_progress(gitdir: &Path) -> String {
    OP_MARKERS.iter().find(|(m, _)| gitdir.join(m).exists()).map(|(_, n)| n.to_string()).unwrap_or_default()
}

fn status_entries(raw: &str) -> Result<Vec<(String, String, char)>, &'static str> {
    if !raw.is_empty() && !raw.ends_with('\0') {
        return Err("truncated porcelain v2 record");
    }
    let fields: Vec<&str> = raw.split('\0').collect();
    let (mut out, mut i) = (Vec::new(), 0);
    while i + 1 < fields.len() {
        let field = fields[i];
        i += 1;
        if field.is_empty() {
            continue;
        }
        match field.as_bytes()[0] {
            b'1' => {
                let p: Vec<&str> = field.splitn(9, ' ').collect();
                if p.len() != 9 {
                    return Err("malformed ordinary record");
                }
                out.push((p[8].into(), p[2].into(), '1'));
            }
            b'2' => {
                let p: Vec<&str> = field.splitn(10, ' ').collect();
                if p.len() != 10 || p[9].is_empty() || i + 1 >= fields.len() || fields[i].is_empty() {
                    return Err("malformed rename/copy record");
                }
                out.push((p[9].into(), p[2].into(), '2'));
                i += 1;
            }
            b'u' => {
                let p: Vec<&str> = field.splitn(11, ' ').collect();
                if p.len() != 11 {
                    return Err("malformed unmerged record");
                }
                out.push((p[10].into(), p[2].into(), 'u'));
            }
            _ if field.starts_with("? ") => out.push((field[2..].into(), "N...".into(), '?')),
            _ if field.starts_with("! ") || field.starts_with("# ") => {}
            _ => return Err("non-v2 or unknown status record"),
        }
    }
    Ok(out)
}

fn commit_age(ctx: &Ctx, common: &Path, r: &Row, now: f64) -> Option<f64> {
    let room = Path::new(&r.path);
    // The commit's time rests on the room's HEAD, never on its files (`kept::head_deps`).
    let deps = || vcs::gitdir_of(room).map(|g| kept::head_deps(common, &g)).unwrap_or_default();
    let ran = ctx.gate.kept_run(ctx.what, ctx.st, &ctx.git, room, &["log", "-1", "--format=%ct"], deps, How { read: true, ..How::default() });
    if !ran.ok() || ran.out.is_empty() {
        return None;
    }
    ran.out.trim().parse::<i64>().ok().map(|ct| now - ct as f64)
}

struct Custody {
    root: String,
    common: PathBuf,
    config: Option<Result<HashMap<String, Vec<String>>, String>>,
}

struct Record {
    generation: i64,
    holder: Option<String>,
    lease: Option<String>,
    moves: Vec<Map<String, Value>>,
}

impl Custody {
    fn new(root: &Path, common: &Path) -> Custody {
        Custody { root: root.display().to_string(), common: common.to_path_buf(), config: None }
    }

    fn values(&mut self, repo: &mut Repo) -> Result<&HashMap<String, Vec<String>>, String> {
        if self.config.is_none() {
            let file = self.common.join("config");
            let file_text = file.display().to_string();
            let git = repo.git;
            let common = self.common.clone();
            let deps = || vec![kept::Dep::Entry(common.clone(), "config".into())];
            let ran = repo.kept.run(git, &self.common, &["config", "--file", &file_text, "-z", "--list"], deps, How { raw: true, read: true, ..How::default() });
            self.config = Some(if ran.ok() {
                let mut held: HashMap<String, Vec<String>> = HashMap::new();
                for record in ran.out.split('\0').filter(|r| !r.is_empty()) {
                    let (name, value) = record.split_once('\n').unwrap_or((record, ""));
                    held.entry(key_fold(name)).or_default().push(value.to_owned());
                }
                Ok(held)
            } else {
                Err(if ran.err.is_empty() { format!("rc {}", ran.code) } else { ran.err })
            });
        }
        self.config.as_ref().expect("read above").as_ref().map_err(Clone::clone)
    }

    fn key(lane: &str, key: &str) -> String {
        format!("branch.lane/{lane}.{key}")
    }

    fn record(&mut self, repo: &mut Repo, lane: &str) -> Result<Record, String> {
        let values = self.values(repo).map_err(|why| format!("the lane record {} did not read ({why})", Custody::key(lane, "fabLeaseGeneration")))?;
        let get = |k: &str| values.get(&Custody::key(lane, k)).cloned().unwrap_or_default();
        let generation = match get(GEN_KEY).last() {
            None => 0,
            Some(g) => g.trim().parse::<i64>().map_err(|_| format!("the lane record {} is not a number", Custody::key(lane, "fabLeaseGeneration")))?.max(0),
        };
        let moves = get(MOVE_KEY).iter().filter_map(|m| serde_json::from_str::<Value>(m).ok()).filter_map(|v| v.as_object().cloned()).collect();
        let _left = get(LEFT_KEY);
        Ok(Record {
            generation,
            holder: get(HOLDER_KEY).last().cloned().filter(|h| !h.is_empty()),
            lease: get(LEASE_KEY).last().cloned().filter(|l| !l.is_empty()),
            moves,
        })
    }

    fn tasks(&mut self, repo: &mut Repo, lane: &str) -> Result<Vec<String>, String> {
        let config = format!("{}/config", self.common.display());
        let values = self.values(repo).map_err(|why| format!("{config} could not be read ({why})"))?;
        let mut ids: BTreeSet<String> = BTreeSet::new();
        for key in ["fabtask", "fleettask"] {
            for v in values.get(&Custody::key(lane, key)).into_iter().flatten() {
                ids.insert(v.trim().to_owned());
            }
        }
        if ids.is_empty() {
            return Ok(Vec::new());
        }
        let branch = format!("refs/heads/lane/{lane}");
        let listed = repo.text(&["for-each-ref", "--format=%(refname)", &branch]);
        if !listed.ok() {
            return Err(format!("the lane branches could not be listed ({})", if listed.err.is_empty() { format!("rc {}", listed.code) } else { listed.err }));
        }
        Ok(if listed.out.lines().any(|l| l == branch) { ids.into_iter().collect() } else { Vec::new() })
    }
}

/// git's config key spelling: section and name fold case, a subsection keeps its own.
fn key_fold(name: &str) -> String {
    match (name.find('.'), name.rfind('.')) {
        (Some(first), Some(last)) if first != last => {
            format!("{}{}{}", name[..first].to_lowercase(), &name[first..last + 1], name[last + 1..].to_lowercase())
        }
        _ => name.to_lowercase(),
    }
}

fn resume_words(ctx: &mut Ctx, repo: &mut Repo, custody: &mut Custody, root: &Path, r: &Row, registered: &[Worktree]) -> String {
    let line = format!("resume: fab work claim {}", r.lane);
    if !r.locked {
        return line;
    }
    let root_text = root.display().to_string();
    let matches: Vec<&Worktree> = registered.iter().filter(|w| w.path == r.path).collect();
    let why = if matches.len() == 1 && matches[0].locked { ended_lease_lock(&matches[0].reason, &ctx.grants) } else { Some("native membership UNKNOWN".into()) };
    if let Some(why) = why {
        return format!("resume unavailable: {why}; next diagnostic: {}", shlex_join(&["git", "-C", &root_text, "worktree", "list", "--porcelain"]));
    }
    let resource = format!("worktree:{}:{}", base(&root_text), r.lane);
    let ended = ctx.grants.rows.get(&resource).and_then(Value::as_object).cloned();
    let (holders, owner, task, why_lease) = custodians(ctx, repo, custody, &r.lane, ended.as_ref(), &r.reason);
    let who = custodian_words(&holders, owner.as_deref(), task.as_deref());
    if who.is_empty() {
        return format!(
            "resume unavailable: {}; {}",
            why_lease.unwrap_or_else(|| "no unambiguous last lease holder or task owner is on record".into()),
            recovery_route(repo, custody, &root_text, &r.lane)
        );
    }
    format!("{line} (locked by an ended lease: re-granted to {who}; anyone else's claim names their route)")
}

fn ended_lease_lock(reason: &str, grants: &Grants) -> Option<String> {
    let prefix = reason.strip_prefix("lease:").filter(|p| p.len() == 8 && p.bytes().all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b)));
    let Some(prefix) = prefix else {
        return Some(format!("the room is locked with reason {}, which is not the lease:<8 hex> form a lease writes, so whoever locked it by hand unlocks it", repr(reason)));
    };
    let mut carriers: Vec<&str> = grants
        .all_live()
        .filter(|(_, g)| g.get("lease").and_then(Value::as_str).unwrap_or("").starts_with(prefix))
        .map(|(r, _)| r)
        .collect();
    carriers.sort();
    carriers.first().map(|c| format!("the room's lock {reason} belongs to live grant {c}, so that holder releases or renews it"))
}

type Custodians = (Vec<String>, Option<String>, Option<String>, Option<String>);

fn custodians(ctx: &mut Ctx, repo: &mut Repo, custody: &mut Custody, lane: &str, ended: Option<&Map<String, Value>>, lock: &str) -> Custodians {
    let (before, leases) = match prior(repo, custody, lane, ended) {
        Ok(p) => p,
        Err(why) => {
            ctx.err.push(format!("fab work: NOTE — lane {lane}'s prior custody is UNKNOWN ({why}), so its records authorize no own recovery"));
            return (Vec::new(), None, None, None);
        }
    };
    let mut holders: Vec<String> = before.1.iter().cloned().collect();
    let mut why_lease = None;
    if let Some(prefix) = lock.strip_prefix("lease:") {
        if !holders.is_empty() && !leases.iter().any(|l| l == prefix) && (!leases.is_empty() || !legacy_locked_it(ctx, repo, custody, lane, &before)) {
            let named = if leases.is_empty() {
                "none: an older runtime wrote it, and its granting move is not stamped within 2s of the lock file".to_owned()
            } else {
                leases.iter().map(|l| format!("lease:{l}")).collect::<Vec<_>>().join(", ")
            };
            why_lease = Some(format!("the room's lock {lock} is not the lease its last holder {}'s record carries ({named}), so that record may predate the lane's last grant and does not reclaim it", before.1.clone().unwrap_or_default()));
            holders.clear();
        }
    }
    let (mut owner, mut task) = (None, None);
    match custody.tasks(repo, lane) {
        Ok(ids) if ids.len() == 1 => match project_of(ctx, &custody.root) {
            Ok(project) => {
                let row = ctx.env.with_record(|rec| Ok(rec.get(&ids[0]).cloned())).ok().flatten();
                if let Some(row) = row.filter(|row| crate::record::s(row, "project") == project) {
                    let who = crate::record::owner_of(&row);
                    task = Some(ids[0].clone());
                    owner = (!who.is_empty()).then(|| who.to_owned());
                }
            }
            Err(why) => ctx.err.push(format!("fab work: NOTE — lane {lane}'s task owner did not read ({why}), so only its last lease holder may resume it")),
        },
        Ok(_) => {}
        Err(why) => ctx.err.push(format!("fab work: NOTE — lane {lane}'s task owner did not read ({why}), so only its last lease holder may resume it")),
    }
    (holders, owner, task, why_lease)
}

fn project_of(ctx: &Ctx, root: &str) -> Result<String, String> {
    let doc: Value = fleetd_infra::fs::shared_target(&ctx.env.root().join("registry.json"))
        .and_then(|p| fleetd_infra::fs::read_regular(&p))
        .map_err(|e| crate::text::strerror(&e))
        .and_then(|b| fleetd_infra::json::decode(&b).map_err(|e| e.to_string()))?;
    doc.get("projects")
        .and_then(Value::as_object)
        .and_then(|p| p.iter().find(|(_, r)| r.get("path").and_then(Value::as_str) == Some(root)))
        .map(|(k, _)| k.clone())
        .ok_or_else(|| "canonical repository project custody UNKNOWN".into())
}

type Pair = (i64, Option<String>);

fn prior(repo: &mut Repo, custody: &mut Custody, lane: &str, ended: Option<&Map<String, Value>>) -> Result<(Pair, Vec<String>), String> {
    let rec = custody.record(repo, lane)?;
    let recorded = (rec.generation, rec.holder.clone());
    let kept: Vec<String> = rec.lease.iter().cloned().collect();
    let Some(ended) = ended else { return Ok((recorded, kept)) };
    let common = custody.common.display().to_string();
    if ended.get("repo").and_then(Value::as_str) != Some(common.as_str()) {
        return Ok((recorded, kept));
    }
    let generation = match ended.get("generation") {
        None => Some(0),
        Some(g) => g.as_i64().filter(|g| *g >= 0),
    };
    let holder = ended.get("holder").and_then(Value::as_str).filter(|h| !h.is_empty());
    let (Some(generation), Some(holder)) = (generation, holder) else {
        return Err("the repository-bound prior grant has no usable generation/holder".into());
    };
    let raw: Vec<String> = ended.get("lease").and_then(Value::as_str).filter(|t| !t.is_empty()).map(|t| t.chars().take(8).collect()).into_iter().collect();
    if (recorded.0 == 0 && recorded.1.is_none()) || generation > recorded.0 {
        return Ok(((generation, Some(holder.to_owned())), raw));
    }
    if Some(holder) == recorded.1.as_deref() {
        return Ok((recorded, kept.into_iter().chain(raw).collect()));
    }
    if 0 < generation && generation < recorded.0 {
        return Ok((recorded, kept));
    }
    Err("the repository-bound prior grant and lane record disagree about the last holder".into())
}

fn legacy_locked_it(ctx: &Ctx, repo: &mut Repo, custody: &mut Custody, lane: &str, before: &Pair) -> bool {
    let Ok(rec) = custody.record(repo, lane) else { return false };
    if rec.lease.is_some() || (rec.generation, rec.holder.clone()) != *before {
        return false;
    }
    let stamps: Vec<Option<f64>> = rec
        .moves
        .iter()
        .filter(|m| m.get("generation").and_then(Value::as_i64) == Some(before.0) && m.get("to").and_then(Value::as_str) == before.1.as_deref())
        .map(|m| m.get("at").and_then(Value::as_str).and_then(crate::clock::parse_stamp))
        .collect();
    let room = PathBuf::from(format!("{}-wt/{lane}", custody.root));
    let Some(gitdir) = vcs::gitdir_of(&room) else { return false };
    let Ok(meta) = std::fs::symlink_metadata(gitdir.join("locked")) else { return false };
    let Some(locked) = meta.modified().ok().and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok()).map(|d| d.as_secs_f64()) else { return false };
    matches!(stamps.last(), Some(Some(at)) if (locked - at).abs() <= ctx.st.board.legacy_lock_skew_s)
}

fn custodian_words(holders: &[String], owner: Option<&str>, task: Option<&str>) -> String {
    let mut names = Vec::new();
    if !holders.is_empty() {
        names.push(format!("its last lease holder {}", holders.join(" or ")));
    }
    if let Some(owner) = owner {
        names.push(format!("the owner of {}, {owner}", task.unwrap_or("")));
    }
    names.join(" or ")
}

fn recovery_route(repo: &mut Repo, custody: &mut Custody, root: &str, lane: &str) -> String {
    let held_by = custody.record(repo, lane).ok().and_then(|r| r.holder).unwrap_or_else(|| "the lane's last holder".into());
    format!(
        "explicit recovery, run by {held_by} or the integrator: {} (it keeps the room, branch and every commit, and unlocks only on fresh evidence: an initial and a final typed observation that no process, session, pane or seat home still writes in the room, with its native lock and claim record unchanged between them), then {}",
        shlex_join(&["fab", "work", "release", lane, "--stale", "--repo", root]),
        shlex_join(&["fab", "work", "claim", lane, "--repo", root])
    )
}

fn overlaps(ctx: &Ctx, root: &Path, common: &Path, registered: &[Worktree]) -> Vec<(String, String, Vec<String>)> {
    let root_text = root.display().to_string();
    let lanes_dir = format!("{root_text}-wt");
    let token = base(&root_text);
    let trunk_sha = ctx.with_repo(root, common, |repo| {
        let trunk = repo.trunk_read(false).map(|t| t.0).unwrap_or_default();
        if trunk.is_empty() {
            String::new()
        } else {
            let resolved = repo.text(&["rev-parse", "--verify", "-q", "--end-of-options", &format!("{trunk}^{{commit}}")]);
            let s = resolved.out.trim();
            if resolved.ok() && s.len() == 40 && s.bytes().all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b)) {
                s.to_owned()
            } else {
                trunk
            }
        }
    });
    let order: Vec<(String, String, String)> = registered
        .iter()
        .filter(|w| parent(&w.path) == lanes_dir && !seat_home(&ctx.st.board.home_branch_template, &root_text, w))
        .filter_map(|w| {
            let branch = short_branch(w.branch.as_deref())?;
            let rev = w
                .head
                .as_deref()
                .filter(|h| h.len() == 40 && h.bytes().all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b)))
                .unwrap_or(branch);
            ctx.grants.live(&format!("worktree:{token}:{}", base(&w.path))).map(|_| (base(&w.path).to_owned(), branch.to_owned(), rev.to_owned()))
        })
        .collect();
    if order.len() < 2 {
        return Vec::new();
    }
    let mut files: HashMap<(String, String), BTreeSet<String>> = HashMap::new();
    let mut own: HashMap<String, Option<BTreeSet<String>>> = HashMap::new();
    // One walk names every lane's base, so a land beside the lanes costs the section one call and not one per lane.
    let revs: BTreeSet<String> = order.iter().map(|(_, _, rev)| rev.clone()).filter(|r| crate::gitread::oid(r)).collect();
    let stands = if crate::gitread::oid(&trunk_sha) { ctx.with_repo(root, common, |repo| repo.stands(&revs, &trunk_sha)) } else { HashMap::new() };
    // Each branch's own files are asked once, before the pairs, and settle every pair but one of lanes stacked on the same
    // unlanded commits, or of a lane git could not read: a merge base per pair was 1,075 runs in nine minutes, at 26
    // lanes, because one commit in one lane asked again about each lane beside it. A landed lane has nothing the trunk has
    // not, so it clashes with no lane.
    // Pass resolved 40-char commit SHAs so `merge-base` and `diff` stand as fixed answers (`Kept::run_fixed`) across unrelated commits.
    for (_, br, rev) in &order {
        if !own.contains_key(br) {
            let stand = stands.get(rev);
            // A lane with no commit off the trunk has nothing left to collide. Compared as "every file", it met each lane
            // whose files the trunk had touched since: 1,528 of the 1,545 pairs git was asked about in 15 minutes.
            let authored = if stand.is_some_and(|s| s.own.is_empty()) {
                Some(BTreeSet::new())
            } else {
                ctx.with_repo(root, common, |repo| authored_files(repo, &trunk_sha, stand.and_then(|s| s.base.as_ref()), br, rev, &mut files))
            };
            own.insert(br.clone(), authored);
        }
    }
    let mut out = Vec::new();
    for (i, (lane_a, br_a, rev_a)) in order.iter().enumerate() {
        if own[br_a].as_ref().is_some_and(BTreeSet::is_empty) {
            continue;
        }
        for (lane_b, br_b, rev_b) in &order[i + 1..] {
            match (&own[br_a], &own[br_b]) {
                (_, Some(b)) if b.is_empty() => continue,
                (Some(a), Some(b)) if a.is_disjoint(b) => continue,
                // Two lanes that share no commit off the trunk: what each did since the trunk is all its own. Asking git where the
                // two meet cost a merge base and two diffs a pair, 2,400 of each in one walk over 189 held lanes.
                (Some(a), Some(b)) if stands.get(rev_a).zip(stands.get(rev_b)).is_some_and(|(x, y)| x.own.is_disjoint(&y.own)) => {
                    out.push((lane_a.clone(), lane_b.clone(), a.intersection(b).cloned().collect()));
                    continue;
                }
                _ => {}
            }
            let mb = ctx.with_repo(root, common, |repo| repo.text(&["merge-base", "--end-of-options", rev_a, rev_b]));
            if !mb.ok() || mb.out.is_empty() {
                continue;
            }
            for (br, rev) in [(br_a, rev_a), (br_b, rev_b)] {
                if let std::collections::hash_map::Entry::Vacant(slot) = files.entry((br.clone(), mb.out.clone())) {
                    let diff = ctx.with_repo(root, common, |repo| {
                        repo.text(&["diff", "--name-only", "--end-of-options", &format!("{}..{rev}", mb.out), "--"])
                    });
                    slot.insert(if diff.ok() { diff.out.split('\n').filter(|l| !l.is_empty()).map(str::to_owned).collect() } else { BTreeSet::new() });
                }
            }
            let a = narrowed(&own[br_a], &files[&(br_a.clone(), mb.out.clone())]);
            let b = narrowed(&own[br_b], &files[&(br_b.clone(), mb.out.clone())]);
            let shared: Vec<String> = a.intersection(&b).cloned().collect();
            if !shared.is_empty() {
                out.push((lane_a.clone(), lane_b.clone(), shared));
            }
        }
    }
    out
}

/// Files the branch changed since its merge base with `trunk`, or None when git could not say and all pair-base files apply.
fn authored_files(
    repo: &mut Repo,
    trunk_rev: &str,
    base: Option<&String>,
    branch: &str,
    branch_rev: &str,
    files: &mut HashMap<(String, String), BTreeSet<String>>,
) -> Option<BTreeSet<String>> {
    if trunk_rev.is_empty() {
        return None;
    }
    let base = match base {
        Some(base) => base.clone(),
        None => {
            let mb = repo.text(&["merge-base", "--end-of-options", branch_rev, trunk_rev]);
            if !mb.ok() || mb.out.trim().is_empty() {
                return None;
            }
            mb.out.trim().to_owned()
        }
    };
    let diff = repo.text(&["diff", "--name-only", "--end-of-options", &format!("{base}..{branch_rev}"), "--"]);
    if !diff.ok() {
        return None;
    }
    let found: BTreeSet<String> = diff.out.split('\n').filter(|l| !l.is_empty()).map(str::to_owned).collect();
    files.insert((branch.to_owned(), base), found.clone());
    Some(found)
}

fn narrowed(own: &Option<BTreeSet<String>>, pair: &BTreeSet<String>) -> BTreeSet<String> {
    match own {
        None => pair.clone(),
        Some(set) => set.intersection(pair).cloned().collect(),
    }
}

struct Loose {
    id: String,
    path: String,
    branch: String,
    locked: bool,
    occupants: Option<Vec<String>>,
    status: Status,
    harness: &'static str,
    harness_note: String,
    hard_unknown: Option<String>,
    unknown: Option<String>,
}

impl Loose {
    fn json(&self) -> PyJson {
        PyJson::Object(vec![
            ("id".into(), PyJson::Str(self.id.clone())),
            ("path".into(), PyJson::Str(self.path.clone())),
            ("branch".into(), PyJson::Str(self.branch.clone())),
            ("locked".into(), PyJson::Bool(self.locked)),
            ("occupants".into(), self.occupants.as_ref().map_or(PyJson::Null, |o| PyJson::Array(o.iter().cloned().map(PyJson::Str).collect()))),
            ("dirty".into(), PyJson::Bool(self.status.dirty)),
            ("wrote_ago".into(), self.status.wrote_ago.map_or(PyJson::Null, int)),
            ("clock_skew".into(), PyJson::Bool(self.status.clock_skew)),
            ("conflicts".into(), int(self.status.conflicts)),
            ("operation".into(), PyJson::opt(self.status.operation.as_deref())),
            ("dangling_conflict".into(), PyJson::Bool(self.status.dangling)),
            ("harness".into(), PyJson::str(self.harness)),
            ("harness_note".into(), PyJson::Str(self.harness_note.clone())),
            ("hard_unknown".into(), PyJson::opt(self.hard_unknown.as_deref())),
            ("unknown".into(), PyJson::opt(self.unknown.as_deref())),
        ])
    }

    fn verdict(&self) -> (String, String) {
        let unknown = || self.unknown.clone().unwrap_or_default();
        match &self.occupants {
            None => ("UNKNOWN".into(), unknown()),
            Some(o) if !o.is_empty() => ("OCCUPIED".into(), format!("pid(s) {}", o.join(","))),
            _ if self.harness == "live" => ("LIVE-HARNESS".into(), self.harness_note.clone()),
            _ if self.hard_unknown.is_some() => ("UNKNOWN".into(), unknown()),
            _ if self.status.wrote_ago.is_some_and(|w| w <= RECENT_WRITE_S) => (
                "RECENT-WRITE".into(),
                format!("{}s ago{}; advisory, not ownership proof", self.status.wrote_ago.unwrap_or(0), if self.status.clock_skew { " (future mtime/clock skew)" } else { "" }),
            ),
            _ if self.status.dirty => (
                "DIRTY".into(),
                format!("uncommitted work; last timestamp {}", self.status.wrote_ago.map_or("unknown".into(), |w| format!("{}m ago", w / 60))),
            ),
            _ if self.unknown.is_some() => ("UNKNOWN".into(), unknown()),
            _ => ("CLEAN".into(), "no cwd or live harness evidence; this is not proof that no writer will resume".into()),
        }
    }
}

fn harness_room(room: &str) -> (bool, Option<&str>) {
    let word = |s: &str| s.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-');
    let agent = room.strip_prefix("agent-").is_some_and(|r| (8..=64).contains(&r.len()) && word(r));
    let workflow = room.rsplit_once('-').and_then(|(id, n)| {
        let ok = id.strip_prefix("wf_").is_some_and(|r| (3..=64).contains(&r.len()) && word(r))
            && !n.is_empty()
            && !n.starts_with('0')
            && n.bytes().all(|b| b.is_ascii_digit());
        ok.then_some(id)
    });
    (agent, workflow)
}

fn unguarded(ctx: &Ctx, root: &Path, common: &Path, registered: &[Worktree], registry_error: Option<String>) -> (Vec<Loose>, Vec<String>) {
    let mut errors: Vec<String> = registry_error.into_iter().collect();
    let root_text = root.display().to_string();
    let expected = format!("{root_text}/.claude/worktrees");
    let real = |p: &str| std::fs::canonicalize(p).unwrap_or_else(|_| PathBuf::from(p));
    let container_issue = (!real(&expected).starts_with(real(&root_text))).then_some("Agent/Workflow container escapes repository through a symlink");
    let mut candidates = Vec::new();
    let mut seen = BTreeSet::new();
    for w in registered {
        let room = base(&w.path);
        if parent(&w.path) != expected {
            continue;
        }
        let (agent, workflow) = harness_room(room);
        if !agent && workflow.is_none() {
            continue;
        }
        if !seen.insert(real(&w.path)) {
            errors.push(format!("duplicate Agent/Workflow worktree alias: {}", ascii(&w.path)));
            continue;
        }
        let issue = container_issue.map(str::to_owned).or_else(|| checkout_issue(Path::new(&w.path), common));
        candidates.push((w, issue));
    }
    let safe: Vec<&str> = candidates.iter().filter(|(_, i)| i.is_none()).map(|(w, _)| w.path.as_str()).collect();
    let census = if safe.is_empty() {
        Census::default()
    } else {
        // The board's own read stays a cwd walk: its 2 s budget does not carry a readlink per fd of every process.
        occupants_in(&safe, Path::new(PROC), CWD_CENSUS_PROCS, false)
    };
    let (occupants, census_ok) = (census.cwd, census.read);
    let homes = fleetd_seats::home::config_homes(&ctx.st.hook_homes, root_parent(ctx.env.root()));
    let mut sessions: Option<Option<BTreeSet<String>>> = None;
    let mut rows = Vec::new();
    for (w, issue) in candidates {
        let (status, harness, note, occ) = match &issue {
            Some(i) => (Status::unsafe_room(i), "unknown", "unsafe checkout not inspected".to_owned(), Some(Vec::new())),
            None => {
                // An Agent or Workflow room has no lease to say that somebody works in it.
                let status = room_status(ctx, common, Path::new(&w.path), ctx.grants.now, true);
                let (h, n) = harness_state(&root_text, &w.path, &homes, &mut sessions);
                (status, h, n, if census_ok { occupants.get(w.path.as_str()).cloned() } else { None })
            }
        };
        let hard: Vec<String> = [issue.clone(), if issue.is_some() { None } else { status.unknown.clone() }, (!census_ok && issue.is_none()).then(|| "cwd census unavailable".to_owned())]
            .into_iter()
            .flatten()
            .collect();
        let mut all = hard.clone();
        if harness == "unknown" {
            all.push(note.clone());
        }
        let dedup = |v: Vec<String>| {
            let mut seen = BTreeSet::new();
            Some(v.into_iter().filter(|x| seen.insert(x.clone())).collect::<Vec<_>>().join("; ")).filter(|s| !s.is_empty())
        };
        let branch = w.branch.clone().unwrap_or_default();
        rows.push(Loose {
            id: base(&w.path).to_owned(),
            path: w.path.clone(),
            branch: branch.strip_prefix("refs/heads/").map(str::to_owned).unwrap_or(branch),
            locked: w.locked,
            occupants: occ,
            status,
            harness,
            harness_note: note,
            hard_unknown: dedup(hard),
            unknown: dedup(all),
        });
    }
    (rows, errors)
}

fn root_parent(root: &Path) -> &Path {
    root.parent().unwrap_or(root)
}

pub(crate) fn checkout_issue(path: &Path, common: &Path) -> Option<String> {
    let meta = std::fs::symlink_metadata(path).ok().filter(|m| m.is_dir() && !m.file_type().is_symlink());
    if meta.is_none() {
        return Some("checkout path is missing or a symlink".into());
    }
    let dot = path.join(".git");
    match std::fs::symlink_metadata(&dot) {
        Ok(m) if m.is_file() => {}
        Ok(_) => return Some("checkout .git is not a regular worktree link".into()),
        Err(e) => return Some(format!("unreadable worktree metadata: {}", crate::text::strerror(&e))),
    }
    let Some(admin) = crate::gitread::gitdir_of(path) else {
        return Some("checkout .git link is malformed".into());
    };
    if admin.parent() != Some(&common.join("worktrees")) {
        return Some("checkout belongs to another repository".into());
    }
    match small(&admin.join("gitdir")) {
        Ok(back) if Path::new(back.trim()) == dot => None,
        Ok(_) => Some("stale or aliased worktree metadata".into()),
        Err(e) => Some(format!("unreadable worktree metadata: {e}")),
    }
}

fn small(path: &Path) -> Result<String, String> {
    let (bytes, _) = fleetd_infra::fs::read_no_follow(path, 4096, false).map_err(|e| {
        if matches!(e.kind(), std::io::ErrorKind::InvalidInput | std::io::ErrorKind::InvalidData) {
            format!("{} is not a small regular file", path.display())
        } else {
            crate::text::strerror(&e)
        }
    })?;
    String::from_utf8(bytes).map_err(|e| e.to_string())
}

/// The /proc cwd pass's bound: the most processes it reads a link for. A box with more processes than this reads as
/// incomplete rather than spending a second per thousand on a census whose answer is "none of them sit in my rooms".
const CWD_CENSUS_PROCS: usize = 4096;

/// What one pass answered, per room.
#[derive(Default)]
pub(crate) struct Census {
    pub cwd: HashMap<String, Vec<String>>,
    pub files: HashMap<String, Vec<String>>,
    pub read: bool,
    pub own_only: bool,
}

impl Census {
    fn unknown(paths: &[&str]) -> Self {
        Census { cwd: seeds(paths), files: seeds(paths), read: false, own_only: false }
    }
}

fn seeds(paths: &[&str]) -> HashMap<String, Vec<String>> {
    paths.iter().map(|p| (p.to_string(), Vec::new())).collect()
}

impl Census {
    /// Why a room is occupied, in the words its keeper reads, or None when nobody is in it. A cwd-only room keeps the
    /// wording every caller has always said; the open-file case names the pids that hold a file in it.
    pub(crate) fn why(&self, path: &str) -> Option<String> {
        let (cwd, files) = (self.cwd.get(path)?, self.files.get(path)?);
        match (cwd.is_empty(), files.is_empty()) {
            (true, true) => None,
            (false, true) => Some(format!("occupied: cwd of pid {}", cwd.join(","))),
            (true, false) => Some(format!("occupied: pid {} holds a file in it open", files.join(","))),
            _ => Some(format!("occupied: cwd of pid {}, and pid {} holds a file in it open", cwd.join(","), files.join(","))),
        }
    }

    pub(crate) fn held(&self, room: &Path, proc_root: &Path) -> Option<String> {
        let path = room.to_string_lossy();
        let why = self.why(&path)?;
        let units = units_of(&self.pids(&path), proc_root);
        Some(if units.is_empty() { why } else { format!("{why} (unit {})", units.into_iter().collect::<Vec<_>>().join(", ")) })
    }

    /// Every pid that sits in the room or holds a file in it, sorted and deduplicated.
    pub(crate) fn pids(&self, path: &str) -> Vec<String> {
        let mut all: Vec<String> = self.cwd.get(path).cloned().unwrap_or_default();
        all.extend(self.files.get(path).cloned().unwrap_or_default());
        all.sort_by_key(|p| p.parse::<i64>().unwrap_or(-1));
        all.dedup();
        all
    }
}

pub(crate) fn occupants(paths: &[&str]) -> Census {
    occupants_in(paths, Path::new(PROC), usize::MAX, true)
}

pub(crate) fn occupants_by(caller: Option<u32>, paths: &[&str]) -> Census {
    occupants_from(caller, paths, Path::new(PROC), usize::MAX, true)
}

/// Every process of the box, and every file each one holds open: the pass a release and the cleaner act on.
#[cfg(test)]
fn whole_box(paths: &[&str], proc_root: &Path) -> Census {
    occupants_in(paths, proc_root, usize::MAX, true)
}

/// The board's own pass ([`occupants_in`]) is bounded, so its cost does not ride on the box's process count: it
/// reads at most [`CWD_CENSUS_PROCS`] processes, and past that it answers incomplete rather than grinding on.
/// Reading every `/proc/<pid>/cwd` on a loaded box cost a board 1.4 s of its caller's 2 s budget. The walk is
/// unchanged below the bound: a box of this estate's size reads every process exactly as before, and only a box far
/// past it trades the census for the budget.
fn occupants_in(paths: &[&str], proc_root: &Path, limit: usize, files: bool) -> Census {
    occupants_from(None, paths, proc_root, limit, files)
}

/// The same pass, read as one CALLER's: `caller` is the pid the kernel attested for the connection that asked (the front's SO_PEERCRED read), so [`own_tree`] climbs from the caller and not from this program.
fn occupants_from(caller: Option<u32>, paths: &[&str], proc_root: &Path, limit: usize, files: bool) -> Census {
    let roots: Vec<(String, String)> = paths
        .iter()
        .map(|p| (p.to_string(), std::fs::canonicalize(p).map(|r| r.display().to_string()).unwrap_or_else(|_| p.to_string())))
        .collect();
    let mut out = Census { cwd: seeds(paths), files: seeds(paths), read: false, own_only: false };
    let Ok(names) = std::fs::read_dir(proc_root) else {
        return Census::unknown(paths);
    };
    let me = caller.map_or_else(|| std::process::id().to_string(), |pid| pid.to_string());
    let own = own_tree(&me, proc_root);
    let agent = caller.and_then(|pid| agent_of(&pid.to_string(), proc_root));
    let call = caller.and_then(|pid| call_unit(pid, proc_root));
    let (mut read, mut attempted) = (0, 0);
    for entry in names.flatten() {
        let pid = entry.file_name().to_string_lossy().into_owned();
        if pid.is_empty() || !pid.bytes().all(|b| b.is_ascii_digit()) {
            continue;
        }
        // A denied or vanished cwd costs a lookup too; read counts evidence, not work.
        if attempted >= limit {
            return Census::unknown(paths);
        }
        attempted += 1;
        let base = entry.path();
        let Ok(link) = std::fs::read_link(base.join("cwd")) else { continue };
        read += 1;
        if pid == me {
            continue;
        }
        let cwd = std::fs::canonicalize(&link).unwrap_or(link).display().to_string();
        let cwd = cwd.trim_end_matches('/');
        for (path, root) in &roots {
            if cwd == *root || cwd.starts_with(&format!("{root}/")) {
                out.cwd.get_mut(path).expect("seeded").push(pid.clone());
            }
        }
        if files {
            let fds = std::fs::read_dir(base.join("fd")).into_iter().flatten().flatten().map(|fd| fd.path());
            for held in fds.chain([base.join("exe")]) {
                let Ok(link) = std::fs::read_link(&held) else { continue };
                let target = link.display().to_string();
                let target = target.strip_suffix(" (deleted)").unwrap_or(&target);
                let target = target.trim_end_matches('/');
                for (path, root) in &roots {
                    if target == root || target.starts_with(&format!("{root}/")) {
                        if fleetd_infra::proc::is_own_copy(&pid, &held, &link) {
                            continue;
                        }
                        out.files.get_mut(path).expect("seeded").push(pid.clone());
                    }
                }
            }
        }
    }
    if attempted > 0 && read == 0 {
        return Census::unknown(paths);
    }
    out.read = true;
    let mut own_only = agent.is_some();
    for pids in out.cwd.values_mut().chain(out.files.values_mut()) {
        pids.retain(|p| pid_still_there(p, proc_root));
        pids.retain(|p| !git_housekeeping(p));
        pids.retain(|p| !git_read(p, proc_root));
        pids.retain(|p| !in_own_tree(p, &own));
        pids.retain(|p| !in_call_unit(p, call.as_deref(), proc_root));
        own_only &= pids.iter().all(|p| in_agent(p, agent.as_deref(), proc_root));
        pids.sort_by_key(|p| p.parse::<i64>().unwrap_or(-1));
        pids.dedup();
    }
    out.own_only = own_only;
    out
}

fn pid_still_there(pid: &str, proc_root: &Path) -> bool {
    match std::fs::metadata(proc_root.join(pid)) {
        Ok(_) => !pid_zombie(pid, proc_root),
        Err(e) => e.kind() != std::io::ErrorKind::NotFound,
    }
}

/// Whether `pid`'s state is Z (zombie), from the state letter of its `<proc>/<pid>/stat`. A read that fails for any
/// reason keeps the pid (err towards held).
fn pid_zombie(pid: &str, proc_root: &Path) -> bool {
    // fail-open-allow: a stat that does not read keeps the pid; only a plainly zombie pid is dropped.
    let stat = match fleetd_infra::fs::read_regular(&proc_root.join(pid).join("stat")) {
        Ok(stat) => stat,
        Err(_) => return false,
    };
    let Some(after_name) = stat.iter().rposition(|b| *b == b')') else { return false };
    // state is field 3, the first field after the comm's closing paren.
    String::from_utf8_lossy(&stat[after_name + 1..]).split_whitespace().next().is_some_and(|s| s == "Z")
}

/// The systemd units `pids` run in, each once, from the kernel's own record (`<proc>/<pid>/cgroup`): a unit made with
/// `systemd-run` is named like any other, and no command starts for it.
pub(crate) fn units_of(pids: &[String], proc_root: &Path) -> BTreeSet<String> {
    pids.iter()
        // fail-open-allow: the pid already keeps the room; without its unit's name the answer says the pid alone.
        .filter_map(|pid| std::fs::read_to_string(proc_root.join(pid).join("cgroup")).ok())
        .filter_map(|text| {
            let group = text.lines().find_map(|l| l.strip_prefix("0::"))?.to_owned();
            group.rsplit('/').find(|part| part.ends_with(".service") || part.ends_with(".scope")).map(str::to_owned)
        })
        .collect()
}

/// The kernel's own word for who started `pid` (`<proc>/<pid>/stat`, field 4), from the same proc root the census read.
fn parent_of(pid: &str, proc_root: &Path) -> Option<String> {
    let stat = fleetd_infra::fs::read_regular(&proc_root.join(pid).join("stat")).ok()?;
    let after_name = stat.iter().rposition(|b| *b == b')')?;
    String::from_utf8_lossy(&stat[after_name + 1..]).split_whitespace().nth(1).map(str::to_owned)
}

/// How far the caller's own chain is read above it: this program, the shell that ran it and the seat that spawned that
/// shell. Further up stands the fork the box shares — a seat's supervisor spawns the sibling agents of every seat, and
/// above them the box's own roots — so a chain read past this point would call every process of the box the caller's own.
const OWN_CHAIN_HOPS: usize = 2;

fn own_tree(me: &str, proc_root: &Path) -> BTreeSet<String> {
    let (mut own, mut hop) = (BTreeSet::from([me.to_owned()]), me.to_owned());
    for _ in 0..OWN_CHAIN_HOPS {
        match parent_of(&hop, proc_root).filter(|p| p != "1" && p != "0" && own.insert(p.clone())) {
            Some(parent) => hop = parent,
            None => break,
        }
    }
    own
}

fn in_own_tree(pid: &str, own: &BTreeSet<String>) -> bool {
    own.contains(pid)
}

/// The unit a fleet call runs its whole command in, `fleet-call-<pid>-<nonce>.scope`: the same test the seat's own
/// reading makes of a seat's children (`stack_pass::hub::sample_calls`), and the unit `systemd-run` makes one call in.
const CALL_UNIT: &str = "fleet-call-";

fn call_unit(caller: u32, proc_root: &Path) -> Option<String> {
    let unit = units_of(&[caller.to_string()], proc_root).into_iter().next()?;
    unit.starts_with(CALL_UNIT).then_some(unit)
}

fn in_call_unit(pid: &str, call: Option<&str>, proc_root: &Path) -> bool {
    call.is_some_and(|call| units_of(&[pid.to_owned()], proc_root).iter().any(|unit| unit == call))
}

/// How far a chain is climbed looking for the agent program a pid stands in. A command runs a few pids under its agent
/// (the shell that ran it, the shell above that, the agent program itself), and the climb stops at the first pid the
/// kernel does not place in an agent cgroup, so it never reaches the fork the whole box hangs under.
const AGENT_CLIMB_HOPS: usize = 24;

/// The cgroup component that says a process runs in an agent's own cgroup, and not in the terminal host's or the box's
/// own roots: `.../user@1000.service/agents.slice/agents-<seat>.slice/run-p<pid>-<id>.scope`. A read that does not
/// read, and any cgroup with no such component, is NOT an agent's (the refusal side).
const AGENT_CGROUP: &str = "agents-";

fn agent_cgroup(pid: &str, proc_root: &Path) -> Option<String> {
    // The same read [`units_of`] makes of the same file: the kernel's own record, one line per cgroup v2 controller.
    // fail-open-allow: an unreadable cgroup reads as no agent, which never widens what counts as the caller's own.
    let text = std::fs::read_to_string(proc_root.join(pid).join("cgroup")).ok()?;
    text.lines()
        .filter_map(|line| line.strip_prefix("0::"))
        .find_map(|group| group.split('/').find(|part| part.starts_with(AGENT_CGROUP)).map(str::to_owned))
}

fn in_agent_cgroup(pid: &str, proc_root: &Path) -> bool {
    agent_cgroup(pid, proc_root).is_some()
}

fn agent_of(pid: &str, proc_root: &Path) -> Option<String> {
    if !in_agent_cgroup(pid, proc_root) {
        return None;
    }
    let mut agent = pid.to_owned();
    for _ in 0..AGENT_CLIMB_HOPS {
        let parent = parent_of(&agent, proc_root)?;
        if !in_agent_cgroup(&parent, proc_root) {
            return Some(agent);
        }
        agent = parent;
    }
    None
}

fn in_agent(pid: &str, agent: Option<&str>, proc_root: &Path) -> bool {
    agent.is_some_and(|agent| agent_of(pid, proc_root).as_deref() == Some(agent) && agent_cgroup(pid, proc_root) == agent_cgroup(agent, proc_root))
}

/// Whether `pid` is git answering a READ (status, log, rev-list, diff,...), the question fleet itself asks of a room: a reader's own child, still alive when the census walks /proc.
fn git_read(pid: &str, proc_root: &Path) -> bool {
    const READS: [&str; 9] = ["status", "log", "rev-list", "rev-parse", "diff", "show", "ls-files", "ls-tree", "cat-file"];
    /// Options that take the next word as their value: it is not the subcommand (`git -C <dir> status`).
    const VALUED: [&str; 8] = ["-C", "-c", "--git-dir", "--work-tree", "--namespace", "--config-env", "--attr-source", "--super-prefix"];
    let read = fleetd_infra::fs::read_regular(&proc_root.join(pid).join("cmdline"));
    let argv: Vec<String> = read
        .as_ref()
        .map(|b| b.split(|c| *c == 0).filter(|a| !a.is_empty()).map(|a| String::from_utf8_lossy(a).into_owned()).collect())
        .unwrap_or_default();
    if argv.first().map(|a| base(a)) != Some("git") {
        if argv.is_empty() && read.as_ref().ok().is_some_and(|b| b.is_empty()) {
            return true;
        }
        return false;
    }
    let mut words = argv.iter().skip(1);
    while let Some(word) = words.next() {
        if VALUED.contains(&word.as_str()) {
            words.next();
            continue;
        }
        if word.starts_with('-') || word.contains('=') {
            continue;
        }
        return READS.contains(&word.as_str());
    }
    false
}

fn git_housekeeping(pid: &str) -> bool {
    let mut hop: i64 = pid.parse().unwrap_or(0);
    for _ in 0..ANCESTRY_HOPS {
        if hop <= 1 {
            return false;
        }
        let argv: Vec<String> = fleetd_infra::fs::read_regular(std::path::Path::new(&format!("{PROC}/{hop}/cmdline")))
            .map(|b| b.split(|c| *c == 0).filter(|a| !a.is_empty()).map(|a| String::from_utf8_lossy(a).into_owned()).collect())
            .unwrap_or_default();
        if argv.first().is_none_or(|a| base(a) != "git") {
            return false;
        }
        if argv.get(1..3) == Some(&["maintenance".to_owned(), "run".to_owned()][..]) || (argv.get(1).map(String::as_str) == Some("gc") && argv[2..].iter().any(|a| a == "--auto")) {
            return true;
        }
        hop = fleetd_infra::fs::read_regular(std::path::Path::new(&format!("{PROC}/{hop}/stat")))
            .ok()
            .and_then(|b| {
                let at = b.iter().rposition(|c| *c == b')')?;
                String::from_utf8_lossy(&b[at + 1..]).split_whitespace().nth(1)?.parse().ok()
            })
            .unwrap_or(0);
    }
    false
}

fn harness_state(root: &str, path: &str, homes: &[PathBuf], sessions: &mut Option<Option<BTreeSet<String>>>) -> (&'static str, String) {
    let room = base(path);
    let (agent, workflow) = harness_room(room);
    let slug = root.replace(['/', '.'], "-");
    let (mut found, mut uncertain) = (false, false);
    let mut live = |sid: &str| -> Option<bool> {
        let census = sessions.get_or_insert_with(|| {
            let census = fleetd_seats::census::walk(&fleetd_seats::census::RealProc::default(), &fleetd_seats::census::WalkOptions::default());
            census.complete().then(|| census.rows.iter().filter_map(|r| r.session.clone()).collect())
        });
        census.as_ref().map(|s| s.contains(sid))
    };
    for home in homes {
        let Ok(entries) = std::fs::read_dir(home.join("projects").join(&slug)) else { continue };
        for entry in entries.flatten() {
            if !entry.file_type().is_ok_and(|t| t.is_dir()) {
                continue;
            }
            let sid = entry.file_name().to_string_lossy().into_owned();
            let short: String = sid.chars().take(8).collect();
            if agent {
                let meta = entry.path().join("subagents").join(format!("{room}.meta.json"));
                if !meta.is_file() {
                    continue;
                }
                found = true;
                let recorded = small_json(&meta).and_then(|v| v.get("worktreePath").and_then(Value::as_str).map(str::to_owned));
                let same = recorded.as_deref().filter(|r| !r.is_empty()).is_some_and(|r| std::fs::canonicalize(r).ok() == std::fs::canonicalize(path).ok());
                if !same {
                    uncertain = true;
                    continue;
                }
                if fleetd_infra::transcript::in_folder(&entry.path().join("subagents"), room).is_some_and(|(p, _)| last_agent_terminal(&p)) {
                    continue;
                }
                match live(&sid) {
                    None => return ("unknown", "harness/process census unavailable".into()),
                    Some(true) => return ("live", format!("direct Agent active in session {short}")),
                    Some(false) => uncertain = true,
                }
            } else if let Some(id) = workflow {
                let meta = entry.path().join("workflows").join(format!("{id}.json"));
                if !meta.is_file() {
                    continue;
                }
                found = true;
                let Some(status) = small_json(&meta).map(|v| v.get("status").map(|s| s.as_str().map(str::to_owned).unwrap_or_else(|| if s.is_null() { String::new() } else { s.to_string() })).unwrap_or_default().to_lowercase()) else {
                    uncertain = true;
                    continue;
                };
                if TERMINAL.contains(&status.as_str()) {
                    continue;
                }
                if RUNNING.contains(&status.as_str()) {
                    match live(&sid) {
                        None => return ("unknown", "harness/process census unavailable".into()),
                        Some(true) => return ("live", format!("Workflow active in session {short}")),
                        Some(false) => {}
                    }
                }
                uncertain = true;
            }
        }
    }
    if found && !uncertain {
        return ("inactive", "harness metadata terminal".into());
    }
    ("unknown", if found { "harness metadata incomplete" } else { "no matching harness metadata" }.into())
}

fn small_json(path: &Path) -> Option<Value> {
    let (bytes, _) = fleetd_infra::fs::read_no_follow(path, 2 << 20, false).ok()?;
    serde_json::from_slice(&bytes).ok()
}

fn last_agent_terminal(path: &Path) -> bool {
    let Ok((bytes, _)) = fleetd_infra::transcript::tail(path, 512 * 1024) else {
        return false;
    };
    for raw in bytes.split(|b| *b == b'\n').rev().filter(|l| !l.is_empty()) {
        let Ok(row) = serde_json::from_slice::<Value>(raw) else { return false };
        let Some(row) = row.as_object() else { return false };
        if row.get("type").and_then(Value::as_str) == Some("user") {
            return false;
        }
        let msg = if row.get("type").and_then(Value::as_str) == Some("assistant") { row.get("message").and_then(Value::as_object) } else { None };
        let Some(msg) = msg else { continue };
        let text = msg.get("content").and_then(Value::as_array).is_some_and(|c| c.iter().any(|c| c.get("type").and_then(Value::as_str) == Some("text")));
        return msg.get("stop_reason").and_then(Value::as_str) == Some("end_turn") && text;
    }
    false
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_second_landed_lane_after_the_asked_one_drops_with_its_own_line() {
        let board = "  GUARDED lane/asked  .  held  +1/-0  path=/wt/asked\n      LANDED — the landing record holds this tip\n  GUARDED lane/other  .  held  +2/-0  path=/wt/other\n      LANDED — the landing record holds this tip\nPEEK rooms — read-only\n";
        let out = filter_lane(board, false, "lane/asked").expect("the asked lane stands");
        assert!(out.contains("GUARDED lane/asked") && out.contains("LANDED — the landing record holds this tip"), "the asked lane and its line stand: {out}");
        assert!(!out.contains("lane/other"), "the second lane is dropped whole: {out}");
        assert!(out.contains("PEEK rooms"), "the section line after the dropped lane still passes: {out}");
    }

    #[test]
    fn a_landed_lane_with_no_holder_names_gc_not_a_release_command() {
        let row = |holder: Option<&str>, dirty: bool| Row { lane: "lane/x".into(), branch: "lane/x".into(), path: "/repo-wt/lane/x".into(), holder: holder.map(str::to_owned), remaining: None, landed: Some(Verdict { state: LANE_LANDED, proof: "the landing record holds this tip".into() }), status: Status { dirty, ..Default::default() }, locked: false, reason: String::new(), ahead: "0".into(), behind: "0".into() };
        // No holder: no lease to give, so gc takes the folder, dirty or not, and no release command is named.
        for dirty in [false, true] {
            let s = landed_clause(&row(None, dirty));
            assert!(s.starts_with("landed, no lease") && s.contains("fab work gc takes the folder") && !s.contains("fab work release"), "a holderless landed lane names gc, not a release: {s}");
            assert_eq!(s.contains("DIRTY"), dirty, "the room's own dirt is still said: {s}");
        }
        // With a holder, the release command stands exactly as before, and gc is not named.
        let held = landed_clause(&row(Some("seat-a"), false));
        assert!(held.contains("the lease is still held") && held.contains("fab work release") && !held.contains("fab work gc"), "a held lane keeps its release line: {held}");
    }

    #[test]
    fn unreadable_cwds_consume_the_process_budget() {
        let dir = std::env::temp_dir().join(format!("board-census-{}", std::process::id()));
        std::fs::create_dir(&dir).unwrap();
        // Exactly one readable link, independent of directory order. Non-PIDs cost no lookups.
        for name in ["1", "2", "3", "self"] {
            std::fs::create_dir(dir.join(name)).unwrap();
        }
        std::os::unix::fs::symlink(&dir, dir.join("1/cwd")).unwrap();
        let room = dir.join("self");
        let paths = [room.to_str().unwrap()];
        let at_limit = occupants_in(&paths, &dir, 3, false);
        let over_limit = occupants_in(&paths, &dir, 2, false);
        std::fs::remove_dir_all(&dir).unwrap();
        assert!(at_limit.read && at_limit.cwd[paths[0]].is_empty());
        assert!(!over_limit.read, "missing cwd links must count against the limit");
    }

    #[test]
    fn a_release_and_the_cleaner_read_every_process_of_a_full_box() {
        let dir = std::env::temp_dir().join(format!("board-census-whole-{}", std::process::id()));
        let room = dir.join("room");
        std::fs::create_dir_all(&room).unwrap();
        for pid in 1..=CWD_CENSUS_PROCS + 1 {
            let at = dir.join((pid + 10_000_000).to_string());
            std::fs::create_dir(&at).unwrap();
            std::os::unix::fs::symlink(&room, at.join("cwd")).unwrap();
        }
        let paths = [room.to_str().unwrap()];
        let whole = whole_box(&paths, &dir);
        let bounded = occupants_in(&paths, &dir, CWD_CENSUS_PROCS, false);
        std::fs::remove_dir_all(&dir).unwrap();
        assert!(!bounded.read, "the board's own read stays bounded");
        assert!(whole.read, "a release reads them all");
        assert_eq!(whole.cwd[paths[0]].len(), CWD_CENSUS_PROCS + 1);
    }

    // danger: lost-data: without it the cleaner takes a room, with what was never committed, from under a running program.
    #[test]
    fn a_room_a_program_only_has_open_or_was_started_from_is_held_and_its_unit_named() {
        let dir = std::env::temp_dir().join(format!("board-census-open-{}", std::process::id()));
        let link = |to: String, at: &str| {
            let at = dir.join(at);
            std::fs::create_dir_all(at.parent().unwrap()).unwrap();
            std::os::unix::fs::symlink(to, at).unwrap();
        };
        let rooms = ["script", "build"].map(|r| dir.join(r).display().to_string());
        for (pid, held, room) in [("7", "fd/255", 0), ("8", "exe", 1)] {
            link("/".to_owned(), &format!("{pid}/cwd"));
            link(format!("{}/night_chain.sh (deleted)", rooms[room]), &format!("{pid}/{held}"));
        }
        std::fs::write(dir.join("8/cgroup"), "0::/user.slice/user@1000.service/c1-night.service/inner\n").unwrap();
        let census = whole_box(&[&rooms[0], &rooms[1]], &dir);
        let held = census.held(Path::new(&rooms[1]), &dir);
        std::fs::remove_dir_all(&dir).unwrap();
        for (room, pid) in rooms.iter().zip(["7", "8"]) {
            assert_eq!(census.why(room), Some(format!("occupied: pid {pid} holds a file in it open")));
        }
        // The room stays and the answer names pid AND unit: every keeper reads this one answer.
        assert_eq!(held, Some("occupied: pid 8 holds a file in it open (unit c1-night.service)".into()));
    }

    #[test]
    fn a_room_of_a_pid_that_died_is_not_occupied() {
        let dir = std::env::temp_dir().join(format!("board-census-dead-{}", std::process::id()));
        let room = dir.join("room");
        std::fs::create_dir_all(&room).unwrap();
        for pid in ["1", "999999999"] {
            let at = dir.join(pid);
            std::fs::create_dir(&at).unwrap();
            std::os::unix::fs::symlink(&room, at.join("cwd")).unwrap();
        }
        // The dead pid's folder is gone before the census reads, so the second look sees only the live pid's folder.
        std::fs::remove_dir_all(dir.join("999999999")).unwrap();
        let paths = [room.to_str().unwrap()];
        let census = whole_box(&paths, &dir);
        std::fs::remove_dir_all(&dir).unwrap();
        // pid 1's folder is still there at the second look, so the room stays; the dead pid is not named.
        assert_eq!(census.why(paths[0]), Some("occupied: cwd of pid 1".into()));
    }

    #[test]
    fn a_callers_own_shells_are_not_occupants_of_the_room_it_works_in() {
        let dir = std::env::temp_dir().join(format!("board-census-own-{}", std::process::id()));
        let room = dir.join("room");
        std::fs::create_dir_all(&room).unwrap();
        // pid state ppid ...: the census reads field 4, the kernel's own word for who started a pid.
        let pids: Vec<(String, &str)> = vec![("5000400".into(), "5000500"), ("5000500".into(), "5000501"), ("5000501".into(), "9999999"), ("5000900".into(), "5000400"), ("5000700".into(), "5000500"), ("5000600".into(), "5000500"), ("5000650".into(), "5000700")];
        // The fixture is built twice: once as it stands, and once with the kernel's own cgroup record beside it.
        let fixture = |pid: &str, parent: &str| {
            let at = dir.join(pid);
            std::fs::create_dir_all(&at).unwrap();
            std::fs::write(at.join("stat"), format!("{pid} (bash) S {parent} {pid} {pid} 0 -1\n")).unwrap();
            // 5000501 and 5000600 are only ancestry nodes: they stand outside the room.
            let stands_in = if pid == "5000501" || pid == "5000600" { dir.join("elsewhere") } else { room.clone() };
            std::os::unix::fs::symlink(&stands_in, at.join("cwd")).unwrap();
        };
        for (pid, parent) in &pids {
            fixture(pid, parent);
        }
        let paths = [room.to_str().unwrap()];
        let held = occupants_from(Some(5000400), &paths, &dir, usize::MAX, false);
        let by_this_program = occupants_from(None, &paths, &dir, usize::MAX, false);
        std::fs::remove_dir_all(&dir).unwrap();
        assert_eq!(held.cwd[paths[0]], vec!["5000650".to_owned(), "5000700".to_owned(), "5000900".to_owned()], "the caller's own chain is dropped; everything below or beside it holds the room");
        assert_eq!(by_this_program.cwd[paths[0]], vec!["5000400".to_owned(), "5000500".to_owned(), "5000650".to_owned(), "5000700".to_owned(), "5000900".to_owned()], "with no caller named, another seat's processes hold the room");
        std::fs::create_dir_all(&dir).unwrap();
        for (pid, parent) in &pids {
            fixture(pid, parent);
        }
        let agents = |slice: &str, name: &str| format!("0::/user.slice/user-1000.slice/user@1000.service/agents.slice/{slice}/{name}\n");
        let cgroup = |pid: &str, group: &str| std::fs::write(dir.join(pid).join("cgroup"), group).unwrap();
        cgroup("5000400", &agents("agents-mine.slice", "fleet-call-5000400-1.scope"));
        cgroup("5000500", &agents("agents-mine.slice", "run-p5000500-2.scope"));
        cgroup("5000650", &agents("agents-mine.slice", "run-p5000650-5.scope"));
        cgroup("5000700", &agents("agents-mine.slice", "fleet-call-5000700-3.scope"));
        cgroup("5000900", &agents("agents-theirs.slice", "run-p5000900-4.scope"));
        std::fs::create_dir_all(dir.join("5000800")).unwrap();
        std::fs::write(dir.join("5000800/stat"), "5000800 (cat) S 5000500 5000800 5000800 0 -1\n").unwrap();
        std::os::unix::fs::symlink(&room, dir.join("5000800/cwd")).unwrap();
        cgroup("5000800", &agents("agents-mine.slice", "fleet-call-5000400-1.scope"));
        let mixed = occupants_from(Some(5000400), &paths, &dir, usize::MAX, false);
        std::fs::remove_dir_all(dir.join("5000900")).unwrap();
        let all_own = occupants_from(Some(5000400), &paths, &dir, usize::MAX, false);
        assert_eq!(all_own.cwd[paths[0]], vec!["5000650".to_owned(), "5000700".to_owned()], "the caller's own chain is dropped; 5000650 and 5000700 of its agent hold the room");
        let no_caller = occupants_from(None, &paths, &dir, usize::MAX, false);
        std::fs::remove_dir_all(&dir).unwrap();
        assert!(mixed.cwd[paths[0]].contains(&"5000900".to_owned()), "a pid of another agent holds the room");
        assert!(mixed.cwd[paths[0]].contains(&"5000700".to_owned()), "a pid of ANOTHER unit of the caller's agent still holds the room");
        assert!(!mixed.cwd[paths[0]].contains(&"5000800".to_owned()), "a pid of the caller's own call unit is not an occupant, piped or not");
        assert!(!mixed.own_only, "a pid of another agent holds the room, so the room is not the caller's own agent's");
        assert!(all_own.own_only, "every pid left in the room runs in the caller's agent program");
        assert!(!no_caller.own_only, "a pass with no caller names no agent, so it never reads as the caller's own");
    }


    /// pid 800 is git answering a read from the room, pid 900 is a program working in it: only 900 holds the room.
    #[test]
    fn a_rooms_git_read_is_not_an_occupant_but_a_worker_in_it_is() {
        let dir = std::env::temp_dir().join(format!("board-census-gitread-{}", std::process::id()));
        let room = dir.join("room");
        std::fs::create_dir_all(&room).unwrap();
        let me = std::process::id().to_string();
        let pids: Vec<(String, String, String)> = vec![
            (me.clone(), "5000501".into(), "git -C room --no-optional-locks status --porcelain".into()),
            ("800".into(), me.clone(), "git -C room log --oneline".into()),
            ("5000900".into(), "5000600".into(), "claude --brief task/24902".into()),
        ];
        for (pid, parent, argv) in &pids {
            let at = dir.join(pid);
            std::fs::create_dir(&at).unwrap();
            std::fs::write(at.join("stat"), format!("{pid} (git) S {parent} {pid} {pid} 0 -1\n")).unwrap();
            std::fs::write(at.join("cmdline"), argv.split_whitespace().map(|a| format!("{a}\0")).collect::<String>()).unwrap();
            std::os::unix::fs::symlink(&room, at.join("cwd")).unwrap();
        }
        // git's own auto-maintenance is out of the census by another filter, which reads the real /proc, so a toy pid
        // is no candidate for it. Every pid here must read as itself, or the census would drop a real holder with the
        // read.
        for pid in ["1", "5000500", "5000600", "9999999"] {
            let at = dir.join(pid);
            if !at.exists() {
                std::fs::create_dir(&at).unwrap();
                std::fs::write(at.join("stat"), format!("{pid} (bash) S 5000600 {pid} {pid} 0 -1\n")).unwrap();
                std::fs::write(at.join("cmdline"), "bash\0-c\0true\0").unwrap();
                std::os::unix::fs::symlink(&room, at.join("cwd")).unwrap();
            }
        }
        let paths = [room.to_str().unwrap()];
        let census = occupants_in(&paths, &dir, usize::MAX, false);
        let held = census.cwd[paths[0]].clone();
        std::fs::remove_dir_all(&dir).unwrap();
        assert_eq!(held, vec!["1".to_owned(), "5000500".to_owned(), "5000600".to_owned(), "5000900".to_owned(), "9999999".to_owned()], "a read fleet itself asks is not an occupant, git's own maintenance is not either, and a program working in the room is");
    }

    /// The second look (item 59) asks the proc root it was given, not the real box: a folder plainly gone is dead and
    /// dropped, while a read that fails for any other reason keeps the pid, so a toy root of pids that do not live on the
    /// box still reads as held (danger: lost-data: a room with uncommitted work must not be cleared away).
    #[test]
    fn the_second_look_asks_the_root_it_was_given_not_the_real_box() {
        let dir = std::env::temp_dir().join(format!("board-census-second-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        // A pid whose folder is there: kept.
        let there = dir.join("4242");
        std::fs::create_dir(&there).unwrap();
        assert!(pid_still_there("4242", &dir), "a pid whose folder is there is kept");
        // A pid with no folder: plainly gone, dropped.
        assert!(!pid_still_there("999999999", &dir), "a pid with no folder is dropped");
        // A pid out of range still names a folder that is not there, so it is dropped too.
        assert!(!pid_still_there("0", &dir), "pid 0 has no folder and is dropped");
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn the_grammar_refuses_invalid_and_duplicate_flags() {
        let words = |w: &[&str]| w.iter().map(|s| s.to_string()).collect::<Vec<_>>();
        assert_eq!(guard(&words(&["--repo"])).map(|g| g.1), Some("fab work list: --repo wants a value".into()));
        assert_eq!(guard(&words(&["--repo", "a", "--repo", "b"])).map(|g| g.1), Some("fab work list: duplicate --repo".into()));
        assert!(guard(&words(&["--seat", "x", "--json", "--all"])).is_none());
        assert_eq!(guard(&words(&["-h"])), Some((0, USAGE.into(), true)));
        assert_eq!(lane_of(&words(&["my-lane"])).as_deref(), Some("my-lane"));
        assert_eq!(lane_of(&words(&["lane/my-lane"])).as_deref(), Some("my-lane"));
        assert_eq!(lane_of(&words(&["--seat", "my-lane"])), None);
        assert_eq!(lane_of(&words(&["--repo", "a", "my-lane"])).as_deref(), Some("my-lane"));
        assert_eq!(lane_of(&words(&["--all"])), None);
        // Two bare words, or a flag-shaped word, is still junk.
        assert_eq!(guard(&words(&["a", "b"])).map(|g| g.1), Some("fab work list: unknown arg 'b' (one lane only) (work list [LANE] [--json] [--all] [--repo PATH])".into()));
        assert_eq!(guard(&words(&["--bogus"])).map(|g| g.1), Some("fab work list: unknown arg '--bogus' (work list [LANE] [--json] [--all] [--repo PATH])".into()));
    }

    #[test]
    fn a_seat_home_at_a_lane_path_is_no_lane() {
        let w = |path: &str, branch: &str| Worktree { path: path.into(), branch: Some(branch.into()), head: None, locked: false, reason: String::new() };
        assert!(seat_home("seat/{seat}", "/r", &w("/r-wt/codex", "refs/heads/seat/codex")));
        assert!(!seat_home("seat/{seat}", "/r", &w("/r-wt/codex", "refs/heads/lane/codex")));
    }

    #[test]
    fn harness_rooms_parse_agent_and_workflow_names() {
        assert_eq!(harness_room("agent-abcdefgh12"), (true, None));
        assert_eq!(harness_room("agent-short"), (false, None));
        assert_eq!(harness_room("wf_abc-3"), (false, Some("wf_abc")));
        assert_eq!(harness_room("wf_abc-03"), (false, None));
    }

    #[test]
    fn config_keys_fold_as_git_spells_them() {
        assert_eq!(key_fold("branch.lane/Ended.fabLeaseHolder"), "branch.lane/Ended.fableaseholder");
        assert_eq!(key_fold("Core.Bare"), "core.bare");
    }

    #[test]
    fn fail_open_cure_last_agent_terminal_refuses_symlinked_transcript() {
        let dir = std::env::temp_dir().join(format!("fleetd-tasks-board-sym-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("create temp dir");
        let real = dir.join("real.jsonl");
        let link = dir.join("link.jsonl");
        std::fs::write(
            &real,
            "{\"type\":\"assistant\",\"message\":{\"stop_reason\":\"end_turn\",\"content\":[{\"type\":\"text\",\"text\":\"done\"}]}}\n",
        )
        .expect("write transcript");
        std::os::unix::fs::symlink(&real, &link).expect("create symlink");
        assert!(last_agent_terminal(&real), "regular terminal transcript should read true");
        assert!(!last_agent_terminal(&link), "symlinked transcript must fail closed to false");
        let _ = std::fs::remove_dir_all(&dir);
    }
}

#[cfg(test)]
mod hardening_w3_tests {
    use super::*;

    #[test]
    fn last_agent_terminal_refuses_symlink_transcript() {
        let dir = std::env::temp_dir().join(format!("g5-w3-board-sym-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let target = dir.join("real.jsonl");
        let link = dir.join("link.jsonl");
        let row = serde_json::json!({
            "type": "assistant",
            "message": {
                "stop_reason": "end_turn",
                "content": [{"type": "text", "text": "finished"}],
            },
        });
        std::fs::write(&target, format!("{row}\n")).unwrap();
        std::os::unix::fs::symlink(&target, &link).unwrap();
        assert!(last_agent_terminal(&target));
        assert!(!last_agent_terminal(&link), "last_agent_terminal must refuse symlinks");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_packed_subagent_transcript_reads_terminal() {
        use fleetd_infra::transcript::stored_frame;

        let dir = std::env::temp_dir().join(format!("g5-board-packed-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let row = serde_json::json!({
            "type": "assistant",
            "message": {
                "stop_reason": "end_turn",
                "content": [{"type": "text", "text": "finished"}],
            },
        });
        let plain = format!("{row}\n");
        let packed = dir.join("agent-abcdefgh12.jsonl.zst");
        std::fs::write(&packed, stored_frame(plain.as_bytes())).unwrap();
        assert!(last_agent_terminal(&packed), "packed terminal transcript must read true");
        std::fs::write(&packed, b"corrupt-zst").unwrap();
        assert!(!last_agent_terminal(&packed), "corrupt packed transcript must fail closed to false");
        let _ = std::fs::remove_dir_all(&dir);
    }
}
