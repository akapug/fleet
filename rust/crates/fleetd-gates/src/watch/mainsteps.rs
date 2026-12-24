//! A declared native trunk-source change gives us a pinned tip. The explicitly adopted predecessor
//! cache is updated first, for every tip, without another network read. Its acknowledged cursor and
//! the one room summary are separate: settle, classify, save pending, post by key, then acknowledge.
//! A step is LANDED when the landing system's own record (fleetd-land log.rs) names its commit, else UNKNOWN.

mod handoff;

use super::{Conf, Held, Where, SOURCE};
use crate::land::ports::RoomPost;
use fleetd_infra::pyjson::{self, PyJson};
use fleetd_infra::time::{epoch_ts, Zone};
use fleetd_land::lands::Every;
use handoff::{sweep_key, Git, Handoff, VerifiedIdle};
use fleetd_bones::clock::{hold, Body, Ctx, Input, Mount, Outcome};
use fleetd_bones::kernel::secs;
use fleetd_bones::Mounter;
use serde_json::{json, Value};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, OnceLock};
use std::time::Duration;

pub const MAIN_STEPS: &str = "timer:kernel:sub:main-steps";
const ROOM: &str = "fleet-main";

/// Each `main_watch.*` setting's shipped default (fleetd-store shipped_fleet.json), read by `Conf::read`.
pub mod defaults {
    pub const ENABLED: bool = true;
    /// Shipped default: empty; an estate subscribes specific seats to path globs in `main_watch.seat_paths`.
    pub const SEAT_PATHS: &[&str] = &[];
    pub const SETTLE_S: f64 = 60.0;
    pub const RETRY_S: f64 = 300.0;
    pub const MAX_STEPS: f64 = 500.0;
    pub const MAX_DETAILS: f64 = 12.0;
}
/// The body a seat is told: the lead line and the sweep's JSON, cut to this many bytes.
const BODY_BYTES: usize = 8192;
const MAX_PATHS: usize = 8;
const MAX_TEXT_CHARS: usize = 160;

/// One main step: the commit, main's parent, and the other parents it merged (one for a land's --no-ff merge).
#[derive(Clone, Debug, PartialEq)]
pub struct Step {
    pub commit: String,
    pub main: String,
    pub merged: Vec<String>,
}

fn bound(conf: &Conf) -> Duration {
    Duration::from_secs(conf.git_timeout_s.clamp(1, 300))
}

fn git(repo: &Path, args: &[&str], conf: &Conf) -> crate::land::git::Ran {
    Git::new(bound(conf), None).evidence(repo, args)
}

fn is_oid(s: &str) -> bool {
    (s.len() == 40 || s.len() == 64) && s.bytes().all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

/// Main's own steps from `cursor` to `tip`, oldest first (the example-project script's `Cache.mainline`): main's parent is the first
/// parent that holds the cursor, except that a merge whose other parent IS the cursor merged main into another branch, so
/// main's parent is the cursor and the branch is the step's merged material.
pub fn mainline(repo: &Path, cursor: &str, tip: &str, max_steps: usize, conf: &Conf) -> Result<Vec<Step>, String> {
    let max_ancestry = max_steps.saturating_mul(20);
    let count = format!("--max-count={}", max_ancestry + 1);
    let not = format!("^{cursor}");
    let got = git(repo, &["rev-list", "--ancestry-path", "--parents", &count, tip, &not], conf);
    if !got.ok() {
        return Err(format!("git rev-list {}..{} failed: {}", &cursor[..12.min(cursor.len())], &tip[..12.min(tip.len())], got.said(200)));
    }
    let rows: Vec<Vec<String>> = got.out.lines().map(|l| l.split_whitespace().map(str::to_owned).collect()).filter(|r: &Vec<String>| !r.is_empty()).collect();
    if rows.len() > max_ancestry {
        return Err(format!("more than {max_ancestry} commits descend from the cursor; main_watch.max_steps bounds a sweep"));
    }
    let held: BTreeMap<&str, &[String]> = rows.iter().map(|r| (r[0].as_str(), &r[1..])).collect();
    let mut steps = Vec::new();
    let mut commit = tip.to_owned();
    while commit != cursor {
        let parents: &[String] = held.get(commit.as_str()).copied().unwrap_or(&[]);
        let main = if parents.iter().skip(1).any(|p| p == cursor) && parents.first().map(String::as_str) != Some(cursor) {
            Some(cursor.to_owned())
        } else {
            parents.iter().find(|p| p.as_str() == cursor || held.contains_key(p.as_str())).cloned()
        };
        let Some(main) = main else {
            return Err("first-parent history loss or a non-fast-forward; the cursor stays".into());
        };
        if steps.len() == max_steps {
            return Err(format!("more than {max_steps} unseen main steps (main_watch.max_steps)"));
        }
        steps.push(Step { commit: commit.clone(), main: main.clone(), merged: parents.iter().filter(|p| **p != main).cloned().collect() });
        commit = main;
    }
    steps.reverse();
    Ok(steps)
}

/// A checkout may gain or lose GitHub's optional `.git` without changing repositories.
/// Only plain HTTPS URLs have this alias. Never normalize a local path, user, port or query.
fn github_alternate(url: &str) -> Option<String> {
    let path = url.strip_prefix("https://github.com/")?;
    let slug = crate::commitguard::hostpath::github_slug(url)?;
    if slug.ends_with(".git") { return None; }
    if path == slug {
        Some(format!("{url}.git"))
    } else {
        url.strip_suffix(".git").map(str::to_owned)
    }
}

/// The commits the landing system put on a main, each with the change it entered or took out, by the one reader of the
/// landing logs. No record yet is none; a record that does not read is an error, so no step is called UNKNOWN by it.
fn engine_commits(lands: &mut Every, fleet_home: &Path) -> Result<BTreeMap<String, Value>, String> {
    lands.read(&fleet_home.join(fleetd_land::desk::DIR)).map_err(|e| format!("main-steps: {}", e.0))?;
    let mut out = BTreeMap::new();
    for (_, l) in lands.landed() {
        out.insert(l.commit.as_str().to_owned(), json!({"change": l.change.0}));
        if let Some(by) = &l.out {
            out.insert(by.as_str().to_owned(), json!({"takes_out": l.change.0}));
        }
    }
    Ok(out)
}

/// `fnmatch.fnmatchcase`: `*` any run (slashes included), `?` one character, `[...]` a set (`!` negates).
pub fn glob_match(pattern: &str, text: &str) -> bool {
    let (p, t): (Vec<char>, Vec<char>) = (pattern.chars().collect(), text.chars().collect());
    fn set(p: &[char], c: char) -> Option<(bool, usize)> {
        let mut i = 1;
        let neg = p.get(i) == Some(&'!');
        if neg {
            i += 1;
        }
        let first = i;
        let mut hit = false;
        while i < p.len() && (p[i] != ']' || i == first) {
            if i + 2 < p.len() && p[i + 1] == '-' && p[i + 2] != ']' {
                hit |= p[i] <= c && c <= p[i + 2];
                i += 3;
            } else {
                hit |= p[i] == c;
                i += 1;
            }
        }
        (i < p.len()).then_some((hit != neg, i + 1))
    }
    fn go(p: &[char], t: &[char]) -> bool {
        match p.first() {
            None => t.is_empty(),
            Some('*') => (0..=t.len()).any(|k| go(&p[1..], &t[k..])),
            Some('?') => !t.is_empty() && go(&p[1..], &t[1..]),
            Some('[') => match (t.first(), set(p, t.first().copied().unwrap_or('\0'))) {
                (Some(_), Some((true, n))) => go(&p[n..], &t[1..]),
                (Some(c), None) => *c == '[' && go(&p[1..], &t[1..]),
                _ => false,
            },
            Some(c) => t.first() == Some(c) && go(&p[1..], &t[1..]),
        }
    }
    go(&p, &t)
}

/// The seats (in `main_watch.seat_paths` order) owning any of `paths`.
pub fn owners_of(paths: &[String], seat_paths: &[(String, String)]) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    for (seat, g) in seat_paths {
        if !out.contains(seat) && paths.iter().any(|p| glob_match(g, p)) {
            out.push(seat.clone());
        }
    }
    out
}

/// A durable room post waiting for acknowledgement. Its text and key never change on retry.
#[derive(Clone, Debug, PartialEq)]
struct Pending {
    from: String,
    to: String,
    key: String,
    text: String,
}

fn object<const N: usize>(fields: [(&str, PyJson); N]) -> PyJson {
    PyJson::Object(fields.into_iter().map(|(key, value)| (key.into(), value)).collect())
}

fn render(lead: &str, summary: &PyJson) -> String {
    format!("{lead}{}\n", pyjson::dumps_spaced(summary).replace('@', "\\u0040"))
}

fn pacific(at: i64) -> Result<String, String> {
    static LA: OnceLock<Option<Zone>> = OnceLock::new();
    let zone = LA.get_or_init(|| Zone::load(Path::new("/usr/share/zoneinfo"), "America/Los_Angeles").ok())
        .as_ref().ok_or("main-steps: Pacific timezone data is unavailable")?;
    let local = at.checked_add(zone.offset_at(at)).ok_or("main-steps: commit time outside supported range")?;
    let iso = epoch_ts(local);
    let (date, clock) = iso.strip_suffix('Z').and_then(|s| s.split_once('T')).ok_or("main-steps: invalid commit time")?;
    Ok(format!("{date} {clock} {}", zone.abbr_at(at)))
}

fn sweep(repo: &Path, steps: &[Step], landed: &BTreeMap<String, Value>, cursor: &str, tip: &str, scope: &str, conf: &Conf) -> Result<(Pending, PyJson), String> {
    let mut changed = Vec::with_capacity(steps.len());
    for s in steps {
        let got = git(repo, &["diff-tree", "-r", "--no-commit-id", "--no-renames", "--name-only", "-z", &s.main, &s.commit], conf);
        if !got.ok() {
            return Err("main-steps: cannot read changed paths; cursor unchanged".into());
        }
        changed.push(got.out.split('\0').filter(|p| !p.is_empty()).map(str::to_owned).collect::<Vec<String>>());
    }
    let owners: Vec<Vec<String>> = changed.iter().map(|p| owners_of(p, &conf.main_watch_seat_paths)).collect();
    let mut woken: Vec<String> = Vec::new();
    for (seat, _) in &conf.main_watch_seat_paths {
        let wakes = steps.iter().zip(&owners).any(|(s, o)| !landed.contains_key(&s.commit) && o.contains(seat));
        if wakes && !woken.contains(seat) {
            woken.push(seat.clone());
        }
    }
    let unknown = steps.len() - landed.len();
    let key = sweep_key(scope, cursor, tip);
    let lead = format!("{}origin/main: {} new main steps; {} LANDED, {unknown} UNKNOWN.\n",
        woken.iter().map(|s| format!("@{s} ")).collect::<String>(), steps.len(), landed.len());
    let val = |v: Value| PyJson::from(&v);
    let make = |rows: &[PyJson]| object([
        ("id", val(json!(key))), ("from", val(json!(cursor))), ("to", val(json!(tip))),
        ("counts", object([("LANDED", val(json!(landed.len()))), ("UNKNOWN", val(json!(unknown)))])),
        ("commits", PyJson::Array(rows.to_vec())), ("commits_omitted", val(json!(steps.len() - rows.len()))),
        ("room", val(json!(ROOM))), ("targets", val(json!(woken))), ("pusher_seat", PyJson::Null),
    ]);
    let detail_steps: Vec<&Step> = steps.iter().take(conf.main_watch_max_details).collect();
    let mut detail_meta: Vec<(String, String, i64)> = Vec::with_capacity(detail_steps.len());
    if !detail_steps.is_empty() {
        let mut show_args = Vec::with_capacity(3 + detail_steps.len());
        show_args.extend(["show", "-s", "--format=%x1e%H%x00%T%x00%an%x00%ct"]);
        show_args.extend(detail_steps.iter().map(|s| s.commit.as_str()));
        let info = git(repo, &show_args, conf);
        if !info.ok() {
            return Err("main-steps: cannot read commit details; cursor unchanged".into());
        }
        let records: Vec<&str> = info.out.split('\x1e').filter(|r| !r.is_empty()).collect();
        if records.len() != detail_steps.len() {
            return Err("main-steps: cannot read commit details; cursor unchanged".into());
        }
        for (rec, step) in records.into_iter().zip(&detail_steps) {
            let mut fields = rec.trim_end_matches('\n').split('\0');
            let (Some(oid), Some(tree), Some(author), Some(at_str), None) =
                (fields.next(), fields.next(), fields.next(), fields.next(), fields.next())
            else {
                return Err("main-steps: cannot read commit details; cursor unchanged".into());
            };
            if oid != step.commit || !is_oid(tree) {
                return Err("main-steps: cannot read commit tree; cursor unchanged".into());
            }
            let at = at_str.parse::<i64>().map_err(|_| "main-steps: invalid committer time")?;
            detail_meta.push((tree.to_owned(), author.to_owned(), at));
        }
    }
    let mut rows = Vec::new();
    for (i, (s, (tree, author, at))) in detail_steps.iter().zip(detail_meta).enumerate() {
        let paths = &changed[i];
        let files: Vec<String> = paths.iter().take(MAX_PATHS).map(|p| p.chars().take(MAX_TEXT_CHARS).collect()).collect();
        let status = if landed.contains_key(&s.commit) { "LANDED" } else { "UNKNOWN" };
        let mut row = object([
            ("commit", val(json!(s.commit))), ("tree", val(json!(tree))), ("status", val(json!(status))),
            ("git_author", val(json!(author.chars().take(MAX_TEXT_CHARS).collect::<String>()))),
            ("git_author_truncated", val(json!(author.chars().count() > MAX_TEXT_CHARS))),
            ("git_committer_time_pacific", val(json!(pacific(at)?))), ("files", val(json!(files))),
            ("files_truncated", val(json!(paths.len() > MAX_PATHS || paths.iter().any(|p| p.chars().count() > MAX_TEXT_CHARS)))),
            ("owners", val(json!(owners[i]))),
        ]);
        if let Some(proof) = landed.get(&s.commit) {
            row.set("evidence", val(proof.clone()));
        }
        rows.push(row);
        if render(&lead, &make(&rows)).len() > BODY_BYTES {
            rows.pop();
        }
    }
    let summary = make(&rows);
    let text = render(&lead, &summary);
    if text.len() > BODY_BYTES {
        return Err("main-steps: configured mentions exceed the summary bound".into());
    }
    Ok((Pending { from: cursor.into(), to: tip.into(), key, text }, summary))
}

fn validate_owners(owners: &[(String, String)]) -> Result<(), String> {
    let mut per_seat = BTreeMap::new();
    for (seat, glob) in owners {
        if seat.len() > 64 || !seat.as_bytes().first().is_some_and(u8::is_ascii_alphanumeric)
            || !seat.bytes().all(|b| b.is_ascii_alphanumeric() || b"._-".contains(&b))
            || glob.is_empty() || glob.chars().count() > MAX_TEXT_CHARS
        {
            return Err("main-steps: invalid seat name or path glob".into());
        }
        *per_seat.entry(seat).or_insert(0) += 1;
    }
    if per_seat.len() > 64 || per_seat.values().any(|n| *n > 64) {
        return Err("main-steps: too many configured seats or globs".into());
    }
    Ok(())
}

struct Sub {
    land: Held,
    fleet_home: PathBuf,
    conf: Conf,
    room: Option<Arc<dyn RoomPost>>,
    lands: Every,
    seen: Option<(String, f64)>,
    idle: Option<VerifiedIdle>,
    settling: Option<VerifiedIdle>,
}

impl Sub {
    fn deliver(&self, state: &mut Handoff, p: &Pending, ctx: &mut Ctx) -> Result<(), String> {
        let room = self.room.as_ref().ok_or("main-steps: no room door is bound")?;
        // A previous pending rename may have returned a directory sync error. Make it durable before delivery.
        state.sync_pending()?;
        room.post(ROOM, &p.text, &p.key).map_err(|_| "main-steps: room did not acknowledge the pending summary")?;
        state.acknowledge(p)?;
        ctx.emit("main.steps.told", &p.key, json!({"key": p.key, "to": p.to, "room": ROOM}));
        Ok(())
    }

    fn pass(&mut self, dir: &Path, w: &Where, tip: &str, now: f64, ctx: &mut Ctx) -> Result<Outcome, String> {
        let uid = fleetd_infra::peer::effective_uid();
        let source = crate::land::lander::common_gitdir(&w.repo).ok_or("main-steps: no measured git directory")?
            .canonicalize().map_err(|e| format!("main-steps: measured git directory: {e}"))?;
        if self
            .idle
            .as_ref()
            .is_some_and(|cached| Handoff::verify_idle(cached, dir, &source, &w.trunk_ref, tip, uid))
        {
            return Ok(Outcome::Unchanged);
        }
        if let Some((seen_tip, seen_at)) = &self.seen {
            let due = seen_at + self.conf.main_watch_settle_s;
            if seen_tip == tip
                && now < due
                && self
                    .settling
                    .as_ref()
                    .is_some_and(|cached| Handoff::verify_idle(cached, dir, &source, &w.trunk_ref, tip, uid))
            {
                ctx.wake_in(fleetd_infra::time::safe_duration_secs(due - now + 0.001));
                return Ok(Outcome::Unchanged);
            }
        }
        self.idle = None;
        self.settling = None;
        let commands = Git::new(bound(&self.conf), ctx.job_budget_until);
        let before_origin = Handoff::source_config_stamp(&source);
        let origin = commands.origin(&source, &w.trunk_ref)?;
        let mut state = Handoff::open(dir, &commands, &origin, uid)?;
        let mut moved = state.mirror(&commands, &source, tip)?;
        if moved {
            ctx.emit("main.steps.fetched", tip, json!({"tip": tip, "ref": "refs/current-main-watch/fetched"}));
        }
        if let Some(p) = state.pending.take() {
            if p.to == state.cursor {
                state.clear_pending()?;
            } else {
                self.deliver(&mut state, &p, ctx)?;
            }
            moved = true;
        }
        let idle = if moved { Outcome::Changed } else { Outcome::Unchanged };
        if tip == state.cursor {
            self.idle = Handoff::capture_idle(dir, &source, &w.trunk_ref, tip, uid, before_origin);
            return Ok(idle);
        }
        if self.seen.as_ref().map(|s| s.0.as_str()) != Some(tip) {
            self.seen = Some((tip.into(), now));
        }
        let due = self.seen.as_ref().map_or(now, |s| s.1) + self.conf.main_watch_settle_s;
        if now < due {
            self.settling = Handoff::capture_idle(dir, &source, &w.trunk_ref, tip, uid, before_origin);
            ctx.wake_in(fleetd_infra::time::safe_duration_secs(due - now + 0.001));
            return Ok(idle);
        }
        validate_owners(&self.conf.main_watch_seat_paths)?;
        let repo = state.repo();
        let cursor = &state.cursor;
        let steps = mainline(repo, cursor, tip, self.conf.main_watch_max_steps, &self.conf)?;
        let engine = engine_commits(&mut self.lands, &self.fleet_home)?;
        let landed = steps.iter().filter_map(|s| Some((s.commit.clone(), engine.get(&s.commit)?.clone()))).collect();
        let (pending, summary) = sweep(repo, &steps, &landed, cursor, tip, &state.scope, &self.conf)?;
        state.store(&pending)?;
        let summary = serde_json::from_str(&pyjson::dumps(&summary)).map_err(|_| "main-steps: cannot encode summary event")?;
        ctx.emit("main.steps", &pending.key, summary);
        self.deliver(&mut state, &pending, ctx)?;
        self.idle = Handoff::capture_idle(dir, &source, &w.trunk_ref, tip, uid, before_origin);
        Ok(Outcome::Changed)
    }
}

impl Body for Sub {
    fn run(&mut self, ctx: &mut Ctx) -> Outcome {
        self.conf.refresh();
        let Some(dir) = self.conf.main_watch_handover_dir.clone().filter(|_| self.conf.main_watch_enabled) else {
            return Outcome::Unchanged;
        };
        let now = secs(ctx.now);
        let (where_, tip) = { let land = hold(&self.land); (land.where_.clone(), land.current_tip.clone()) };
        let (Some(w), Some(tip)) = (where_, tip) else { return Outcome::Unchanged };
        match self.pass(Path::new(&dir), &w, &tip, now, ctx) {
            Ok(o) => o,
            Err(why) => {
                ctx.wake_in(fleetd_infra::time::safe_duration_secs(self.conf.main_watch_retry_s));
                Outcome::Failed(why)
            }
        }
    }
}

pub(super) fn mount(m: &Mounter, land: &Held, conf: &Conf, fleet_home: &Path, room: Option<Arc<dyn RoomPost>>) -> Result<(), String> {
    let body = Sub { land: Arc::clone(land), fleet_home: fleet_home.to_owned(), conf: conf.clone(), room, lands: Every::default(), seen: None, idle: None, settling: None };
    m.mount(MAIN_STEPS, Mount {
        inputs: vec![Input::Job(SOURCE.into())],
        due_in: None,
        at_start: false,
        doc: "each new main step read for land evidence; a step without it that touches main_watch.seat_paths tells that seat".into(),
        body: Box::new(body),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs::{self, OpenOptions};
    use std::sync::Mutex;
    use std::io::Write;

    #[test]
    fn settled_idle_pass_skips_redundant_handoff_git_subprocesses_and_invalidates_on_change() {
        use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
        use std::process::Command;

        let root = std::env::temp_dir().join(format!("g5-mainsteps-idle-git-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(&root).unwrap();
        let root = root.canonicalize().unwrap();
        let repo = root.join("repo");
        let state_dir = root.join("state");
        fs::create_dir_all(&repo).unwrap();
        fs::create_dir_all(&state_dir).unwrap();
        fs::set_permissions(&state_dir, fs::Permissions::from_mode(0o700)).unwrap();

        let origin = "https://github.com/example/fleet-repo.git";
        let run_git = |cwd: &Path, args: &[&str]| -> String {
            let out = Command::new("git")
                .args(["-c", "user.name=t", "-c", "user.email=t@example.com", "-c", "init.defaultBranch=main", "-c", "commit.gpgsign=false"])
                .args(args)
                .current_dir(cwd)
                .env("GIT_CONFIG_GLOBAL", "/dev/null")
                .env("GIT_CONFIG_NOSYSTEM", "1")
                .output()
                .expect("git runs");
            assert!(out.status.success(), "git {args:?}: {}", String::from_utf8_lossy(&out.stderr));
            String::from_utf8_lossy(&out.stdout).trim().to_owned()
        };

        run_git(&repo, &["init", "-q"]);
        run_git(&repo, &["remote", "add", "origin", origin]);
        fs::write(repo.join("README"), "base\n").unwrap();
        run_git(&repo, &["add", "README"]);
        run_git(&repo, &["commit", "-q", "-m", "base"]);
        let base = run_git(&repo, &["rev-parse", "HEAD"]);
        run_git(&repo, &["update-ref", "refs/remotes/origin/main", &base]);

        // Predecessor-shaped private state dir, lock, cursor.json, and bare cache.git.
        let lock_path = state_dir.join("lock");
        OpenOptions::new().create_new(true).write(true).mode(0o600).open(&lock_path).unwrap();
        let scope = fleetd_infra::crypto::sha256_hex(format!(r#"["{origin}", "refs/heads/main"]"#).as_bytes());
        let cursor_path = state_dir.join("cursor.json");
        let cursor_body = format!("{}\n", json!({"version": 1, "scope": scope, "commit": base}));
        OpenOptions::new().create_new(true).write(true).mode(0o600).open(&cursor_path).unwrap().write_all(cursor_body.as_bytes()).unwrap();
        let cache = state_dir.join("cache.git");
        run_git(&root, &["clone", "--bare", "-q", repo.to_str().unwrap(), cache.to_str().unwrap()]);
        run_git(&cache, &["remote", "set-url", "origin", origin]);
        run_git(&cache, &["update-ref", handoff::FETCHED, &base]);

        // Shift the test-only idle clock past the 2s racy-clean settle window without sleeping.
        let _clock_shift = handoff::shift_idle_clock_ns(10_000_000_000);

        let w = Where {
            repo: repo.clone(),
            trunk_ref: "refs/remotes/origin/main".into(),
            state: root.join(".state"),
            reflog: repo.join(".git/logs/refs/remotes/origin/main"),
        };
        let land = Arc::new(Mutex::new(crate::watch::Land {
            where_: Some(w),
            current_tip: Some(base.clone()),
            ..crate::watch::Land::default()
        }));
        let mut conf = Conf::read(&|_| None);
        conf.main_watch_handover_dir = Some(state_dir.display().to_string());
        let observed_calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let observed_c = Arc::clone(&observed_calls);
        let (tx, rx) = std::sync::mpsc::channel::<Outcome>();
        let replacement = root.join("replacement.config");
        struct CountedSub {
            inner: Sub,
            replacement: PathBuf,
            calls: Arc<std::sync::atomic::AtomicUsize>,
            tx: std::sync::mpsc::Sender<Outcome>,
        }
        impl Body for CountedSub {
            fn run(&mut self, ctx: &mut Ctx) -> Outcome {
                handoff::TEST_CONFIG_AFTER_ORIGIN.with(|slot| {
                    slot.set(self.replacement.exists().then(|| self.replacement.clone()));
                });
                let before = handoff::TEST_HANDOFF_GIT_CALLS.with(std::cell::Cell::get);
                let out = self.inner.run(ctx);
                let after = handoff::TEST_HANDOFF_GIT_CALLS.with(std::cell::Cell::get);
                self.calls
                    .fetch_add(after.saturating_sub(before), std::sync::atomic::Ordering::SeqCst);
                let _ = self.tx.send(out.clone());
                out
            }
        }
        let bones = fleetd_bones::Bones::start_in(&root, &|_| None).unwrap();
        bones
            .mount(
                MAIN_STEPS,
                Mount {
                    inputs: Vec::new(),
                    due_in: None,
                    at_start: false,
                    doc: "test main-steps idle cache".into(),
                    body: Box::new(CountedSub {
                        inner: Sub {
                            land: Arc::clone(&land),
                            fleet_home: PathBuf::new(),
                            conf,
                            room: None,
                            lands: Every::default(),
                            seen: None,
                            idle: None,
                            settling: None,
                        },
                        replacement: replacement.clone(),
                        calls: observed_c,
                        tx,
                    }),
                },
            )
            .unwrap();
        let ask = || -> Outcome {
            bones.ask(MAIN_STEPS).unwrap();
            rx.recv_timeout(Duration::from_secs(15)).expect("job ran")
        };
        let total_calls = || observed_calls.load(std::sync::atomic::Ordering::SeqCst);

        let c0 = total_calls();
        assert_eq!(ask(), Outcome::Unchanged);
        let c1 = total_calls();
        assert!(c1 - c0 >= 8, "cold settled pass must perform full git verification (ran {} calls)", c1 - c0);

        for _ in 0..5 {
            assert_eq!(ask(), Outcome::Unchanged);
        }
        let c2 = total_calls();
        assert_eq!(
            c2, c1,
            "5 unchanged settled passes must spawn 0 git subprocesses (spawned {} calls)",
            c2 - c1
        );

        // Creating a corrupt pending.json must invalidate the idle cache and fail closed.
        OpenOptions::new()
            .create_new(true)
            .write(true)
            .mode(0o600)
            .open(state_dir.join("pending.json"))
            .unwrap()
            .write_all(b"{bad")
            .unwrap();
        assert!(
            matches!(ask(), Outcome::Failed(_)),
            "adding pending.json must invalidate idle cache and fail closed"
        );
        fs::remove_file(state_dir.join("pending.json")).unwrap();

        // The failed pass cleared idle. Replace config after Git reads the old URL on retry.
        let other = "https://github.com/example/different-repo.git";
        let config = fs::read_to_string(repo.join(".git/config")).unwrap();
        fs::write(&replacement, config.replace(origin, other)).unwrap();
        assert_eq!(ask(), Outcome::Unchanged);
        assert_eq!(run_git(&repo, &["remote", "get-url", "origin"]), other);
        let raced = total_calls();
        let next = ask();
        assert!(
            matches!(&next, Outcome::Failed(reason) if reason.contains("watched origin changed")),
            "idle reused validation across origin replacement: {next:?}, {} git calls",
            total_calls() - raced
        );
        assert!(total_calls() > raced);
        run_git(&repo, &["remote", "set-url", "origin", origin]);
        assert_eq!(ask(), Outcome::Unchanged);
        let c3 = total_calls();
        assert_eq!(ask(), Outcome::Unchanged);
        assert_eq!(total_calls(), c3, "re-settled pass must return to 0 git spawns");

        // Tampering with cursor.json (invalid scope) must invalidate and fail closed.
        let bad_cursor = format!("{}\n", json!({"version": 1, "scope": "wrong", "commit": base}));
        fleetd_infra::fs::replace_atomic(
            &cursor_path,
            bad_cursor.as_bytes(),
            fleetd_infra::fs::ReplaceOptions { mode: 0o600 },
        )
        .unwrap();
        assert!(
            matches!(ask(), Outcome::Failed(_)),
            "tampered cursor.json must invalidate idle cache and fail closed"
        );

        bones.stop();
        let _ = fs::remove_dir_all(&root);
    }
}
