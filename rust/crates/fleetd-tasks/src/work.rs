
use crate::boardgate::LaneChange;
use crate::custody::{Book, Grant, Grants};
use crate::retire::{Keep, Panes};
use crate::git::{Git, How};
use crate::settings::Settings;
use crate::gitread::oid;
use crate::verbs::Say;
use crate::Caller;
use fleetd_infra::plural::plural;
use fleetd_infra::refcheck::valid_full_ref;
use serde_json::{json, Map, Value};
use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

pub mod old;
pub mod unhanded;
pub(crate) mod claim;
pub(crate) mod release;
pub(crate) mod rooms;

pub(crate) use claim::*;
pub(crate) use release::*;
pub(crate) use rooms::*;

const CLAIM_FLAGS: [(&str, bool); 10] = [
    ("--ttl", true),
    ("--lease", true),
    ("--task", true),
    ("--whole", false),
    ("--part", false),
    ("--path", true),
    ("--repo", true),
    ("--seat", true),
    ("--at", true),
    ("--because", true),
];

const RELEASE_FLAGS: [(&str, bool); 11] = [
    ("--old", false),
    ("--tip", true),
    ("--by", true),
    ("--lease", true),
    ("--superseded", true),
    ("--stale", false),
    ("--park", false),
    ("--generation", true),
    ("--path", true),
    ("--repo", true),
    ("--seat", true),
];

const GC_FLAGS: [(&str, bool); 4] = [("--apply", false), ("--room", true), ("--repo", true), ("--seat", true)];

const GC_USAGE: &str =
    "usage: fab work gc [--apply] [--room PATH] [--repo PATH] | fab work reap [--apply] [--room PATH] [--repo PATH] (--room judges that one room by the same checks; dry without --apply)";

const CLAIM_DROPPED: [(&str, &str); 3] = [
    (
        "--adopt",
        "adopting an exact local branch commit needs the BUILD-row join, not in fleet 0.1",
    ),
    (
        "--assignment",
        "assignment ids need the dispatch fence, not in fleet 0.1",
    ),
    (
        "--start-anyway",
        "the lever-inversion gate is not in fleet 0.1, so there is nothing to start past",
    ),
];

const CLAIM_USAGE: &str = "usage: fab work claim <lane> [--ttl N|90m|4h|1d] [--lease ID] [--task task/N [--whole|--part]] [--at SHA] [--because TEXT] [--repo PATH] | fab work claim --path <relpath> [--ttl N|90m|4h|1d] [--repo PATH]";

const RELEASE_USAGE: &str = "usage: fab work release [<lane>] [--lease ID] (a lane its own seat holds releases on its name alone; --lease is for another seat's lane) [--park] [--superseded REASON] [--generation N|none] [--repo PATH] | fab work release <lane> --stale [--repo PATH] | fab work release <branch> --superseded REASON --tip SHA --by SHA-or-task/N [--repo PATH] (files the receipt alone: no lease, no room; --by names a commit, or a task row that is done or abandoned) | fab work release --path <relpath> [--lease ID] [--repo PATH] | fab work release --old [LANE...] (your own lanes that landed or are pushed and that nothing touched for 2 h)";

pub enum Stop {
    Refused(String, i32),
    Unknown(String),
}

impl From<String> for Stop {
    fn from(why: String) -> Stop {
        Stop::Unknown(why)
    }
}

fn refused<T>(line: impl Into<String>, code: i32) -> Result<T, Stop> {
    Err(Stop::Refused(line.into(), code))
}

type Opts = BTreeMap<&'static str, String>;

/// One lease verb. Err is the settings not reading: UNKNOWN, never a default.
pub fn work(
    tasks: &crate::Tasks,
    verb: &str,
    args: &[String],
    cwd: &str,
    caller: &Caller,
    caller_pid: Option<u32>,
    panes: Panes,
) -> Result<Say, String> {
    work_at(tasks, verb, args, cwd, caller, caller_pid, panes, std::time::SystemTime::now())
}

/// `work` at the instant `now`: the wall clock is read once, by `work`, and every pass of the call reads this one
/// instant, so a test hands a fixed one and its answer never rides a second boundary on a loaded node.
#[allow(clippy::too_many_arguments)]
pub fn work_at(
    tasks: &crate::Tasks,
    verb: &str,
    args: &[String],
    cwd: &str,
    caller: &Caller,
    caller_pid: Option<u32>,
    panes: Panes,
    now: std::time::SystemTime,
) -> Result<Say, String> {
    let root = tasks.root();
    let settings = Settings::load(root)?;
    crate::git::with_scoped_bin(root, settings.git_bin.as_deref(), || {
        work_at_inner(tasks, &settings, verb, args, cwd, caller, caller_pid, panes, now)
    })
}

#[allow(clippy::too_many_arguments)]
fn work_at_inner(
    tasks: &crate::Tasks,
    settings: &Settings,
    verb: &str,
    args: &[String],
    cwd: &str,
    caller: &Caller,
    caller_pid: Option<u32>,
    panes: Panes,
    now: std::time::SystemTime,
) -> Result<Say, String> {
    let root = tasks.root();
    let book = Book::open(root, settings);
    let mut notes = Vec::new();
    if verb == "stash" {
        return crate::stash::stash(tasks, args, cwd, caller);
    }
    let ran = match verb {
        "claim" => {
            let got = claim(tasks, &book, settings, args, cwd, caller, caller_pid, &mut notes);
            if got.is_ok() { notes.extend(short_ttl(args, epoch_s(now), settings.lease_ttl_s)); }
            got
        }
        "release" => release(tasks, &book, settings, args, cwd, caller, caller_pid, panes),
        "gc" | "reap" => gc_or_reap(tasks, settings, verb, args, cwd, panes, now),
        "current" | "show" => Err(Stop::Refused(
            format!(
                "fab work {verb}: not a lease verb fleet 0.1 serves; nothing changed. To ask which lane a folder is: \
                 git branch --show-current (the lane in this checkout) or fab work list --mine (every lane this seat holds)"
            ),
            2,
        )),
        _ => Err(Stop::Refused(
            format!("fab work {verb}: not a lease verb fleet 0.1 serves; nothing changed"),
            2,
        )),
    };
    if let Some(seat) = caller.name.filter(|_| matches!(verb, "claim" | "release")) {
        old::note_worked(root, seat);
    }
    let mut say = Say::default();
    let carried = |line: &str| match notes.is_empty() {
        true => line.to_owned(),
        false => format!("{line}\n{}", notes.join("\n")),
    };
    match ran {
        Ok(lines) => {
            say.out(&lines.join("\n"));
            if !notes.is_empty() {
                say.err(&notes.join("\n"));
            }
        }
        Err(Stop::Refused(line, 0)) => say.out(&carried(&line)),
        Err(Stop::Refused(line, code)) => say = say.fail(code, &carried(&line)),
        Err(Stop::Unknown(why)) => {
            say = say.fail(
                1,
                &format!("fab work {verb}: UNKNOWN: {why}; nothing past that point is proven"),
            )
        }
    }
    Ok(say)
}

pub fn parse(verb: &str, args: &[String]) -> Result<(Opts, Vec<String>), Stop> {
    let (flags, usage): (&[(&'static str, bool)], &str) = match verb {
        "claim" => (&CLAIM_FLAGS, CLAIM_USAGE),
        "gc" | "reap" => (&GC_FLAGS, GC_USAGE),
        _ => (&RELEASE_FLAGS, RELEASE_USAGE),
    };
    let (mut opts, mut pos) = (Opts::new(), Vec::new());
    let mut words = args.iter();
    while let Some(word) = words.next() {
        if verb == "release" {
            if let Some(reason) = word.strip_prefix("--superseded=") {
                opts.insert("--superseded", reason.to_owned());
                continue;
            }
        }
        if verb == "claim" {
            if let Some(reason) = word.strip_prefix("--because=") {
                if opts.contains_key("--because") {
                    return refused("fab work claim: --because given twice; nothing changed", 2);
                }
                opts.insert("--because", reason.to_owned());
                continue;
            }
        }
        let name = word.split('=').next().unwrap_or_default();
        if let Some((_, why)) = CLAIM_DROPPED
            .iter()
            .find(|(f, _)| verb == "claim" && *f == name)
        {
            return refused(
                format!("fab work {verb}: {name} is not carried: {why}; nothing changed"),
                2,
            );
        }
        if word == "-h" || word == "--help" {
            return refused(usage, 0);
        }
        if !word.starts_with('-') || word == "-" {
            pos.push(word.clone());
            continue;
        }
        let Some(&(flag, valued)) = flags.iter().find(|(f, _)| f == word) else {
            let mut known: Vec<&str> = flags.iter().map(|(f, _)| *f).collect();
            known.sort_unstable();
            return refused(
                format!(
                    "fab work {verb}: unknown flag {word}, REFUSED rather than dropped: this verb reads only {}\n{usage}",
                    known.join(", ")
                ),
                2,
            );
        };
        if opts.contains_key(flag) {
            return refused(
                format!("fab work {verb}: {flag} given twice; nothing changed"),
                2,
            );
        }
        let value = if valued {
            match words.next() {
                Some(v) if !v.starts_with("--") => v.clone(),
                _ => {
                    let hint = if flag == "--superseded" {
                        " (a reason that starts with a dash is --superseded=REASON)"
                    } else {
                        ""
                    };
                    return refused(
                        format!("fab work {verb}: {flag} needs a value{hint}; nothing changed"),
                        2,
                    );
                }
            }
        } else {
            "true".into()
        };
        opts.insert(flag, value);
    }
    Ok((opts, pos))
}

fn ttl_of(text: &str) -> Result<u64, Stop> {
    let digits = text.trim_end_matches(['s', 'm', 'h', 'd']);
    let unit = match &text[digits.len()..] {
        "" | "s" => 1,
        "m" => 60,
        "h" => 3600,
        "d" => 86_400,
        _ => 0,
    };
    match digits.parse::<u64>() {
        Ok(n) if n > 0 && unit > 0 && digits.bytes().all(|b| b.is_ascii_digit()) => {
            n.checked_mul(unit).map_or_else(ttl_refused, Ok)
        }
        _ => ttl_refused(),
    }
}

/// The ceiling on a wish (24 h): a `--ttl` longer than it is CUT to it and the claim's own note says so. Nothing is
/// refused — a long wish is a seat asking for a long lane, and the answer that says what it was given is the whole
/// cure (task/3167: the ceiling, not a nudge to the holder). A claim with no `--ttl` never comes here: it lives
/// `work.lease_ttl_s` (4 h), which sits under the ceiling.
fn ttl_capped(text: &str, max_s: u64, notes: &mut Vec<String>) -> Result<u64, Stop> {
    let ttl = ttl_of(text)?;
    if ttl <= max_s {
        return Ok(ttl);
    }
    let until = crate::clock::iso((epoch_s(std::time::SystemTime::now()) + max_s as i64) as f64);
    let hours = max_s / 3600;
    notes.push(format!(
        "fab work: NOTE --ttl {text} is over the {hours} h a lease may last, so it is cut to that and this lease ends {until}; for a longer lane claim it again before then (fab work claim LANE --lease ID)"
    ));
    Ok(max_s)
}

/// No work on a lane fits a shorter lease, so one is noted: a fact of the work, not of a machine, hence no setting.
const SHORT_LEASE_S: u64 = 60;

/// A lease under a minute is most often hours typed as seconds.
fn short_ttl(args: &[String], now: i64, default_s: u64) -> Option<String> {
    let text = parse("claim", args).ok()?.0.get("--ttl")?.clone();
    let ttl = ttl_of(&text).ok().filter(|t| *t < SHORT_LEASE_S)?;
    let until = crate::clock::iso((now + ttl as i64) as f64);
    Some(format!("fab work: NOTE --ttl {text} means {ttl} seconds, so this is yours until {until}; hours are written {ttl}h, and without --ttl a lease lives {default_s} seconds"))
}

fn ttl_refused<T>() -> Result<T, Stop> {
    refused(
        "fab work claim: --ttl takes positive seconds, bare or with one unit (3600, 3600s, 90m, 4h, 1d); nothing claimed",
        2,
    )
}

/// Resolve the starting path for repo discovery: `cwd` when `--repo` is omitted, or `--repo`
/// resolved against `cwd` (which keeps an absolute `--repo` as-is and joins a relative one onto `cwd`).
fn start_path(opts: &Opts, cwd: &str) -> PathBuf {
    opts.get("--repo")
        .map_or_else(|| PathBuf::from(cwd), |repo| Path::new(cwd).join(repo))
}

fn root_of(opts: &Opts, cwd: &str) -> Result<PathBuf, Stop> {
    let start = start_path(opts, cwd);
    checkout_root(&start).ok_or_else(|| {
        Stop::Refused(
            "fab work: not inside a registered git repo (--repo PATH names one)".into(),
            2,
        )
    })
}

pub(crate) fn checkout_root(start: &Path) -> Option<PathBuf> {
    let start = std::fs::canonicalize(start).ok()?;
    for dir in start.ancestors() {
        let dot = dir.join(".git");
        let Ok(meta) = std::fs::symlink_metadata(&dot) else {
            continue;
        };
        if meta.is_dir() {
            return Some(dir.to_path_buf());
        }
        let gitdir = crate::gitread::gitdir_of(dir)?;
        let common = crate::gitread::commondir_of(&gitdir);
        return match (common.file_name(), common.parent()) {
            (Some(n), Some(parent)) if n == ".git" && common.is_dir() => Some(parent.to_path_buf()),
            _ => None,
        };
    }
    None
}

fn actor<'a>(verb: &str, opts: &Opts, caller: &Caller<'a>) -> Result<&'a str, Stop> {
    let Some(seat) = caller.name.filter(|n| !n.is_empty()) else {
        return refused(
            format!("fab work {verb}: no proved acting seat (the seat key named none), so no lease can be yours; nothing changed"),
            2,
        );
    };
    match opts.get("--seat") {
        Some(said) if said != seat => refused(
            format!("fab work {verb}: --seat {said} is an assertion, and the proved acting seat is {seat}; nothing changed"),
            2,
        ),
        _ => Ok(seat),
    }
}

fn relpath(path: &str) -> Result<String, Stop> {
    if path.is_empty() || path.contains('\0') {
        return Err(Stop::Unknown(
            "path lease requires a non-empty relative path".into(),
        ));
    }
    if path.starts_with('/') {
        return Err(Stop::Unknown(format!(
            "path lease requires a repo-relative path, not {}",
            crate::text::repr(path)
        )));
    }
    let mut parts = Vec::new();
    for part in path.split(['/', '\\']) {
        match part {
            "" | "." => {}
            ".." => {
                return Err(Stop::Unknown(format!(
                    "path lease cannot contain '..' traversal: {}",
                    crate::text::repr(path)
                )))
            }
            p => parts.push(p),
        }
    }
    if parts.is_empty() {
        return Err(Stop::Unknown(
            "path lease requires a non-empty relative path".into(),
        ));
    }
    Ok(parts.join("/"))
}

fn path_resource(root: &Path, path: &str) -> Result<(String, String, String), Stop> {
    let token = root
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .filter(|t| !t.is_empty() && !t.contains(':'))
        .ok_or_else(|| {
            Stop::Unknown(format!(
                "invalid repository token for path lease: {}",
                crate::text::repr(&root.to_string_lossy())
            ))
        })?;
    let norm = relpath(path)?;
    Ok((format!("path:{token}:{norm}"), token, norm))
}

fn overlaps(a: &str, b: &str) -> bool {
    a == b || a.starts_with(&format!("{b}/")) || b.starts_with(&format!("{a}/"))
}

fn gc_or_reap(tasks: &crate::Tasks, settings: &Settings, verb: &str, args: &[String], cwd: &str, panes: Panes, now: std::time::SystemTime) -> Result<Vec<String>, Stop> {
    let (opts, pos) = parse(verb, args)?;
    if !pos.is_empty() { return refused(format!("fab work {verb}: takes no positional words; nothing changed"), 2); }
    let apply = opts.contains_key("--apply");
    let start = start_path(&opts, cwd);
    let Some(repo) = checkout_root(&start) else {
        return refused(
            format!("fab work {verb}: not inside a registered git repo (--repo PATH names one)"),
            2,
        );
    };
    let mut one = match opts.get("--room") {
        None => None,
        Some(room) => match std::fs::canonicalize(Path::new(cwd).join(room)) {
            Ok(path) => Some(crate::workgc::TrashPlan::of_one(path)),
            Err(e) => return refused(format!("fab work {verb}: --room {room}: {}; nothing changed", crate::text::strerror(&e)), 2),
        },
    };
    let got = crate::workgc::with_mountinfo(tasks.gc_mountinfo.as_deref(), || {
        crate::workgc::pass_in_step(tasks.root(), &repo, settings, apply, epoch_s(now), panes, one.as_mut())
    })
    .map_err(Stop::Unknown)?;
    Ok(got.get("lines").and_then(Value::as_array).map(|ls| ls.iter().filter_map(Value::as_str).map(str::to_owned).collect()).unwrap_or_default())
}

/// The pass's `now`, in SECONDS: `workgc` compares a room's idle span against `work.gc_landed_idle_s`, also seconds, so
/// a millisecond stamp would inflate every span 1000x and plan a just-moved, clean, landed room for the trash.
fn epoch_s(now: std::time::SystemTime) -> i64 {
    now.duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

fn repr(word: &str) -> String {
    crate::text::repr(word)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;

    fn git_in(dir: &Path, args: &[&str]) -> std::process::Output {
        std::process::Command::new("git")
            .args(args)
            .current_dir(dir)
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env("GIT_CONFIG_SYSTEM", "/dev/null")
            .env("GIT_AUTHOR_NAME", "t")
            .env("GIT_AUTHOR_EMAIL", "t@example.com")
            .env("GIT_COMMITTER_NAME", "t")
            .env("GIT_COMMITTER_EMAIL", "t@example.com")
            .output()
            .unwrap()
    }

    /// A state root and a one-commit repository beside it.
    fn estate(tag: &str) -> (PathBuf, PathBuf) {
        let nanos = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_nanos());
        let dir = std::env::temp_dir().join(format!("fleetd-work-{tag}-{}-{nanos}", std::process::id()));
        let (root, repo) = (dir.join("state"), dir.join("proj"));
        std::fs::create_dir_all(root.join("chat")).unwrap();
        std::fs::create_dir_all(&repo).unwrap();
        for args in [&["init", "-q", "-b", "main"][..], &["commit", "-q", "--allow-empty", "-m", "one"]] {
            assert!(git_in(&repo, args).status.success(), "git {args:?}");
        }
        (root, repo)
    }

    fn claim(root: &Path, repo: &Path) -> Say {
        let caller = Caller { principal_id: "seat-me", name: Some("seat-me"), project_id: None, session_id: None };
        let args: Vec<String> = ["lane-x", "--repo", repo.to_str().unwrap()].map(String::from).into();
        work_at(&crate::Tasks::open(root), "claim", &args, repo.to_str().unwrap(), &caller, None, &|| Ok(Default::default()), std::time::SystemTime::now())
            .expect("the work door answers")
    }

    /// Lay `.git/config.lock` in the throwaway repository `estate` made and hand the claim the wait it reads: another
    /// git's hold, as another seat's claim or a guard install lays it for the length of its own write. The lock is
    /// laid HERE and nowhere else: one laid in a living repository stops every other agent's git on this hub.
    ///
    /// danger: refusal: without the teeth under it a claim refuses on that momentary hold ("could not lock config
    /// file .git/config: File exists"), and past `work.config_lock_wait_s` it must name the lock and its age, or the
    /// reader has nothing to clear.
    fn hold_config_lock(root: &Path, repo: &Path, wait_s: u64) -> PathBuf {
        let lock = repo.join(".git").join("config.lock");
        std::fs::write(&lock, "").unwrap();
        std::fs::write(
            root.join("settings.json"),
            fleetd_infra::json::encode(&json!({"work.config_lock_wait_s": wait_s})).unwrap(),
        )
        .unwrap();
        lock
    }

    #[test]
    fn a_claim_names_who_already_builds_the_row_and_its_tip() {
        let (root, repo) = estate("who-builds");
        for args in [
            &["switch", "-q", "-c", "lane/newer-intent-16264"][..],
            &["commit", "-q", "--allow-empty", "-m", "test(release): every late intent", "-m", "Fleet-Seat: fleet-demoxc-qwen-2"],
            &["commit", "-q", "--allow-empty", "-m", "merge origin/main into the lane", "-m", "Fleet-Seat: fleet-demoxc-qwen-2"],
            &["switch", "-q", "main"],
        ] {
            assert!(git_in(&repo, args).status.success(), "git {args:?}");
        }
        let tip = String::from_utf8(git_in(&repo, &["rev-parse", "lane/newer-intent-16264"]).stdout).unwrap();
        let caller = Caller { principal_id: "seat-me", name: Some("seat-me"), project_id: None, session_id: None };
        let args: Vec<String> = ["codex-all-late-16264", "--repo", repo.to_str().unwrap()].map(String::from).into();
        let said = work_at(&crate::Tasks::open(&root), "claim", &args, repo.to_str().unwrap(), &caller, None, &|| Ok(Default::default()), std::time::SystemTime::now())
            .expect("the work door answers");
        std::fs::remove_dir_all(root.parent().unwrap()).ok();
        assert_eq!(said.code, 0, "the claim is still taken: {}", said.stderr());
        let want = format!("task/26264 is being built: fleet-demoxc-qwen-2, lane newer-intent-16264, tip {}, 0 min ago", &tip[..11]);
        assert!(said.stderr().contains(&want), "want {want:?} in: {}", said.stderr());
    }

    /// Another git's hold, lifted `after` on: a thread that looks for the lock's end through `testwait` (no wall-clock
    /// bound of its own) and takes it away, saying so on the flag it returns.
    fn lift_when(lock: &Path, after: std::time::Duration) -> (std::thread::JoinHandle<()>, std::sync::Arc<std::sync::atomic::AtomicBool>) {
        let lifted = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let (lock, seen) = (lock.to_path_buf(), std::sync::Arc::clone(&lifted));
        let lift = std::thread::spawn(move || {
            let began = std::time::Instant::now();
            crate::testwait::until("the hold's two seconds end", || began.elapsed() >= after);
            // A hold that is a directory (a room's unfilled index) goes with it, not just a file's.
            let shown = lock.display().to_string();
            let lifted = std::fs::remove_dir(&lock).or_else(|_| std::fs::remove_file(&lock));
            match lifted {
                Ok(()) => seen.store(true, std::sync::atomic::Ordering::SeqCst),
                Err(e) => panic!("the hold at {shown} did not lift: {e}"),
            }
        });
        (lift, lifted)
    }

    /// Two seconds of another git's hold on `.git/config.lock` is waited out: the claim stands.
    #[test]
    fn a_claim_waits_out_another_gits_hold_on_the_config_lock() {
        let (root, repo) = estate("config-lock");
        let lock = hold_config_lock(&root, &repo, 30);
        let (lift, lifted) = lift_when(&lock, std::time::Duration::from_secs(2));
        let said = claim(&root, &repo);
        lift.join().unwrap();
        assert!(lifted.load(std::sync::atomic::Ordering::SeqCst), "the hold was never lifted");
        assert_eq!(said.code, 0, "{}", said.stderr());
        assert!(!record(&repo).is_empty(), "the lane's record did not take");
    }

    /// Past `work.config_lock_wait_s` the hold is not waited out forever: the claim refuses, naming the lock file and how long it has stood.
    #[test]
    fn a_claim_past_the_config_lock_wait_refuses_naming_the_lock_and_its_age() {
        let (root, repo) = estate("config-lock-past");
        let lock = hold_config_lock(&root, &repo, 1);
        let (lift, lifted) = lift_when(&lock, std::time::Duration::from_secs(2));
        let said = claim(&root, &repo);
        lift.join().unwrap();
        assert!(lifted.load(std::sync::atomic::Ordering::SeqCst), "the hold was never lifted");
        assert_ne!(said.code, 0, "{}", said.stdout());
        let said = format!("{}{}", said.stdout(), said.stderr());
        assert!(said.contains("config.lock"), "the refusal names no lock file: {said}");
        assert!(said.contains("stood "), "the refusal names no age: {said}");
    }

    // danger: refusal: without it a standalone non-writable repo claims to be a read-only archive of itself and tells
    // the caller to re-run with the exact same non-writable `--repo` path.
    /// A standalone repository whose `.git` cannot be written takes no grant, prints the git permission error honestly,
    /// writes nothing there, and does not falsely tell the caller to re-claim with the same `--repo`.
    #[test]
    fn a_claim_in_a_read_only_repository_names_the_archive_and_the_living_one() {
        let (root, repo) = estate("read-only");
        let dot_git = repo.join(".git");
        std::fs::metadata(&dot_git).unwrap();
        std::fs::set_permissions(&dot_git, std::fs::Permissions::from_mode(0o555)).unwrap();
        let said = claim(&root, &repo);
        std::fs::set_permissions(&dot_git, std::fs::Permissions::from_mode(0o755)).unwrap();
        let code = said.code;
        let said = format!("{}{}", said.stdout(), said.stderr());
        let written = record(&repo);
        std::fs::remove_dir_all(root.parent().unwrap()).ok();
        assert_ne!(code, 0, "a read only repository took a grant: {said}");
        assert!(said.contains("Permission denied"), "the refusal hides the git permission error: {said}");
        assert!(!said.contains("read only archive"), "a standalone repo is not an archive of itself: {said}");
        assert!(
            !said.contains(&format!("--repo {}", repo.display())),
            "the refusal points back at the same non-writable repo: {said}"
        );
        assert!(written.is_empty(), "something was written to the read only repository: {said}");
    }

    #[test]
    fn read_only_archive_names_the_standalone_folder_and_the_living_repo_and_each_speaks_its_own_reason() {
        let (root, repo) = estate("read-only-archive");
        let base = root.parent().unwrap();
        let wt = base.join("linked");
        assert!(
            git_in(&repo, &["worktree", "add", "-q", "-b", "wt-branch", wt.to_str().unwrap()])
                .status
                .success(),
            "git worktree add"
        );
        let alias = base.join("repo-alias");
        std::os::unix::fs::symlink(&repo, &alias).unwrap();

        assert!(matches!(read_only_archive(&repo, "error: Permission denied"), ReadOnlyArchive::Standalone));
        assert!(matches!(read_only_archive(&repo, "error: Read-only file system"), ReadOnlyArchive::Standalone));
        assert!(matches!(read_only_archive(&alias, "error: Permission denied"), ReadOnlyArchive::Standalone));

        // Linked worktree pointing at a different living repo: names the living repo root.
        let living = std::fs::canonicalize(&repo).unwrap();
        assert!(matches!(read_only_archive(&wt, "error: Permission denied"), ReadOnlyArchive::Living(ref p) if *p == living));
        assert!(matches!(read_only_archive(&wt, "error: Read-only file system"), ReadOnlyArchive::Living(ref p) if *p == living));

        // Unrelated git error (e.g. config lock): the claim says what git said, even for a linked worktree.
        assert!(matches!(read_only_archive(&wt, "could not lock config file: File exists"), ReadOnlyArchive::NotAnArchive));

        std::fs::remove_dir_all(base).ok();
    }

    #[test]
    fn an_unknown_verb_current_or_show_names_the_command_that_asks_which_lane_a_folder_is() {
        let (root, repo) = estate("unknown-verb");
        let caller = Caller { principal_id: "seat-me", name: Some("seat-me"), project_id: None, session_id: None };
        let args: Vec<String> = ["--repo", repo.to_str().unwrap()].map(String::from).into();
        for verb in ["current", "show"] {
            let all = work_at(&crate::Tasks::open(&root), verb, &args, repo.to_str().unwrap(), &caller, None, &|| Ok(Default::default()), std::time::SystemTime::now()).expect("the work door answers").stderr();
            assert!(all.contains("git branch --show-current") && all.contains("fab work list --mine"), "{verb} names no command that asks which lane a folder is: {all}");
        }
        std::fs::remove_dir_all(root.parent().unwrap()).ok();
    }

    /// A claim of `lane` of `repo` for the row `task`, as a seat `seat` asks it.
    fn claim_task(root: &Path, repo: &Path, seat: &str, lane: &str, task: &str) -> Say {
        let caller = Caller { principal_id: seat, name: Some(seat), project_id: None, session_id: None };
        let args: Vec<String> = [lane, "--task", task, "--repo", repo.to_str().unwrap()].map(String::from).into();
        work_at(&crate::Tasks::open(root), "claim", &args, repo.to_str().unwrap(), &caller, None, &|| Ok(Default::default()), std::time::SystemTime::now())
            .expect("the work door answers")
    }

    /// A row of the record at `root`, the shape the task verbs read: a sibling project's own id stands as written.
    fn seed_row(root: &Path, id: &str, owner: &str) {
        seed_row_of(root, id, owner, "proj");
    }

    fn seed_row_of(root: &Path, id: &str, owner: &str, project: &str) {
        use std::io::Write;
        let now = crate::clock::now();
        std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(root.join("follow.jsonl"))
            .unwrap()
            .write_all(
                format!(
                    "{}\n",
                    json!({"id": id, "kind": "task", "project": project, "state": "open", "title": "t", "owner": owner, "refs": [],
                        "next": "do it", "due": now + 3600.0, "created": now - 60.0, "rev": 1, "ev": "add", "by": owner, "at": now - 30.0})
                )
                .as_bytes(),
            )
            .unwrap();
    }

    /// The grant a lane holds in the book, read as `fab work list` reads it.
    fn grant_of(root: &Path, lane: &str) -> Value {
        let book: Value = serde_json::from_slice(&std::fs::read(root.join("chat/.claims.json")).unwrap()).unwrap();
        book[format!("worktree:proj:{lane}")].clone()
    }

    /// danger: refusal: a seat pointing its lane at the row it works cannot tell a wrong name from one its claim
    /// never learned to read.
    #[test]
    fn a_claim_binds_every_task_name_the_task_verbs_read() {
        let (root, repo) = estate("task-name");
        // A bare N names the ONE record numbered N: a goal of the same number is not one, and the reader says so.
        seed_row(&root, "task/7", "seat-me");
        seed_row(&root, "sibling/44", "seat-me");
        seed_row(&root, "task/9", "seat-me");
        std::fs::write(root.join("settings.json"), fleetd_infra::json::encode(&json!({"work.index_read_wait_s": 0})).unwrap()).unwrap();

        let bound = |lane: &str| git_in(&repo, &["config", "--get", &format!("branch.lane/{lane}.fabTask")]).stdout;
        for (lane, task, want) in [
            ("own-project-row", "task/7", "task/7"),
            ("sibling-project-row", "sibling/44", "sibling/44"),
            ("bare-number", "9", "task/9"),
            ("goal", "goal/7", "goal/7"),
        ] {
            let said = claim_task(&root, &repo, "seat-me", lane, task);
            assert_eq!(said.code, 0, "{task}: {}", said.stderr());
            assert_eq!(String::from_utf8_lossy(&bound(lane)).trim(), want, "{task} bound {want:?}");
            assert_eq!(grant_of(&root, lane)["task"], json!(want), "{task} granted {want:?}");
        }

        // The control: a name no verb reads is still refused, and names the reader that read it.
        let said = claim_task(&root, &repo, "seat-me", "no-such-name", "not/an/id");
        assert_ne!(said.code, 0, "a name no verb reads stood");
        assert!(said.stderr().contains("not a task id"), "{}", said.stderr());
    }

    /// danger: lost-data: a room that reads every path as deleted is worked in, and its first commit deletes the tree.
    #[test]
    fn a_room_whose_index_did_not_read_is_read_again_before_the_claim_refuses_it() {
        let (root, repo) = estate("index-wait");
        std::fs::write(
            root.join("settings.json"),
            fleetd_infra::json::encode(&json!({"work.index_read_wait_s": 2})).unwrap(),
        )
        .unwrap();
        let room = repo.with_file_name("proj-wt").join("lane-x");
        // The room as the claim finds it: registered on this lane, so room_of reads it and the claim reads its index
        // as it stands instead of cutting a new room over it.
        assert!(
            git_in(&repo, &["worktree", "add", "-q", "-b", "lane/lane-x", room.to_str().unwrap(), "HEAD"]).status.success()
        );
        // A room whose index does not read: an index that is a directory, so `ls-files` fails on it, the first arm of
        // the read. The lift takes the directory away mid-wait, as a fill landing would.
        let dot = std::fs::read_to_string(room.join(".git")).unwrap();
        let dir = dot.strip_prefix("gitdir: ").unwrap().trim();
        let index = Path::new(dir).join("index");
        assert!(index.is_file(), "{} holds no index to fault ({dir})", room.display());
        std::fs::remove_file(&index).unwrap();
        std::fs::create_dir(&index).unwrap();
        let (lift, lifted) = lift_when(&index, std::time::Duration::from_millis(500));
        let said = claim(&root, &repo);
        lift.join().unwrap();
        assert!(lifted.load(std::sync::atomic::Ordering::SeqCst), "the empty index was never lifted");
        let why = format!("{}{}", said.stdout(), said.stderr());
        // The room that did not read is read again, and the claim stands on it.
        assert_eq!(said.code, 0, "{why}");
        assert!(why.contains("index"), "the room that read after the lift is not the one that did not: {why}");
        assert!(!why.contains("index_read_wait_s"), "the claim refused a room that read: {why}");
    }

    /// danger: lost-data: a room whose index is gone reads every file as deleted, and its first commit deletes the tree.
    /// The park is the one move that commits that reading, so it is refused and names the repair. RED before: the park
    /// ran `git add -A` over the empty index and committed the deletion of every file in the room.
    #[test]
    fn a_room_with_no_index_is_never_parked_and_is_told_to_reset_it() {
        let (_root, repo) = estate("no-park-index");
        let room = repo.with_file_name("proj-wt").join("lane-x");
        assert!(git_in(&repo, &["worktree", "add", "-q", "-b", "lane/lane-x", room.to_str().unwrap(), "HEAD"]).status.success());
        // A file the room holds, so the missing index has something to read as deleted: this is the whole tree.
        std::fs::write(room.join("tree.txt"), "tree\n").unwrap();
        assert!(git_in(&room, &["add", "tree.txt"]).status.success());
        assert!(git_in(&room, &["commit", "-q", "-m", "tree"]).status.success());
        let dot = std::fs::read_to_string(room.join(".git")).unwrap();
        let index = Path::new(dot.strip_prefix("gitdir: ").unwrap().trim()).join("index");
        assert!(index.is_file(), "{} holds no index to fault", room.display());
        std::fs::remove_file(&index).unwrap();
        let git = Git { timeout: std::time::Duration::from_secs(30) };
        let dirt = dirty_of(&git, room.to_str().unwrap());
        assert!(dirt.no_index, "the room's missing index did not read as missing");
        // The status still names every file as deleted; that is what the park would have committed.
        assert!(dirt.files.iter().any(|f| f.starts_with("D ")), "the empty index did not read as deletions: {:?}", dirt.files);
        assert!(dirt_words(&dirt).contains("git reset"), "the room with no index was not told to reset it: {}", dirt_words(&dirt));
        assert!(!dirt_words(&dirt).contains("tree.txt"), "the room with no index was named as a list of its files: {}", dirt_words(&dirt));
        // The park is the move that would commit those deletions. It is refused, and the room is untouched.
        let tip = git_in(&room, &["rev-parse", "HEAD"]);
        let parked = park_room(&git, room.to_str().unwrap(), "lane-x");
        let why = match parked {
            Err(Stop::Refused(line, _)) => line,
            Err(_) => panic!("the park stopped on a room with no index without refusing it"),
            Ok(line) => panic!("the park went through on a room with no index: {line}"),
        };
        assert!(why.contains("git reset"), "the park did not name the repair: {why}");
        assert!(!why.contains("commit in the room"), "the park told the seat to commit there: {why}");
        let after = git_in(&room, &["rev-parse", "HEAD"]);
        assert_eq!(String::from_utf8_lossy(&after.stdout), String::from_utf8_lossy(&tip.stdout), "the park committed on a room with no index");
        assert!(room.join(".git").is_file(), "the park removed the room's registration");
    }

    /// The lane's git lease record, every key that holds a value.
    fn record(repo: &Path) -> Vec<String> {
        LEASE_KEYS
            .iter()
            .filter(|k| git_in(repo, &["config", "--get-all", &format!("branch.lane/lane-x.{k}")]).status.success())
            .map(|k| (*k).to_owned())
            .collect()
    }

    /// The clock is read before any custody write: one that does not read leaves no lane record, no grant and no room.
    /// RED before: the lane's record was written, then the stamp failed, and the record stood with no grant behind it.
    #[test]
    fn a_clock_that_does_not_read_leaves_no_half_claim() {
        let (root, repo) = estate("clock");
        crate::custody::CLOCK_FAILS.with(|c| c.set(true));
        let said = claim(&root, &repo);
        crate::custody::CLOCK_FAILS.with(|c| c.set(false));
        assert_ne!(said.code, 0, "{}", said.stderr());
        assert!(said.stderr().contains("monotonic clock"), "{}", said.stderr());
        assert_eq!(record(&repo), Vec::<String>::new(), "a lane record stood with no grant");
        assert!(!root.join("chat/.claims.json").exists());
        assert!(!repo.with_file_name("proj-wt").join("lane-x").exists());
    }

    /// A remote whose address is the repository itself refuses the lane start and names the one command, which cures it;
    /// a normal origin beside a second real remote passes.
    #[test]
    fn a_lane_does_not_start_beside_a_remote_that_is_its_own_repository() {
        let (root, repo) = estate("own-remote");
        let at = |name: &str| repo.with_file_name(name).to_str().unwrap().to_owned();
        for bare in ["origin.git", "backup.git"] {
            assert!(git_in(&repo, &["clone", "-q", "--bare", ".", &at(bare)]).status.success());
        }
        assert!(git_in(&repo, &["remote", "add", "origin", &at("origin.git")]).status.success());
        assert!(git_in(&repo, &["remote", "add", "backup", &at("backup.git")]).status.success());
        assert!(git_in(&repo, &["worktree", "add", "-q", "--detach", &at("room")]).status.success());
        std::os::unix::fs::symlink(&repo, at("link")).unwrap();
        let own = repo.to_str().unwrap();
        for url in [own.to_owned(), format!("{own}/.git"), format!("file://{own}"), "../proj".into(), ".".into(), at("link"), at("room")] {
            assert!(git_in(&repo, &["remote", "add", "local", &url]).status.success());
            let said = claim(&root, &repo);
            assert_eq!(said.code, 1, "{url}: {}", said.stderr());
            let cure = format!("git -C {own} remote remove local");
            assert!(said.stderr().trim_end().ends_with(&cure), "{url}: {}", said.stderr());
            assert!(!repo.with_file_name("proj-wt").join("lane-x").exists() && record(&repo).is_empty(), "{url}: nothing is taken");
            assert!(git_in(&repo, &["remote", "remove", "local"]).status.success());
        }
        let said = claim(&root, &repo);
        assert_eq!(said.code, 0, "origin and a second real remote pass: {}", said.stderr());
    }

    #[test]
    fn a_second_lane_for_the_same_seats_standing_task_is_refused_once_and_admitted_with_because() {
        let (root, repo) = estate("standing-dup");
        let ask = |seat: &str, verb: &str, extra: &[&str]| {
            let caller = Caller { principal_id: seat, name: Some(seat), project_id: None, session_id: None };
            let mut args: Vec<String> = extra.iter().map(|s| (*s).to_owned()).collect();
            args.extend(["--repo".to_owned(), repo.to_str().unwrap().to_owned()]);
            work_at(&crate::Tasks::open(&root), verb, &args, repo.to_str().unwrap(), &caller, None, &|| Ok(Default::default()), std::time::SystemTime::now())
                .expect("the work door answers")
        };
        assert_eq!(ask("fleet-demopc", "claim", &["neon-14583-helper-count-agy-devin-1224"]).code, 0);

        let second = ask("fleet-demopc", "claim", &["helper-fleet-demopc-task-14583"]);
        assert_ne!(second.code, 0, "second lane without --because must be refused");
        assert!(second.stderr().contains("neon-14583-helper-count-agy-devin-1224"), "{}", second.stderr());
        assert!(second.stderr().contains("task/24583"), "{}", second.stderr());
        assert!(second.stderr().contains("--because"), "{}", second.stderr());
        assert!(second.stderr().contains("fab work release neon-14583-helper-count-agy-devin-1224"), "{}", second.stderr());
        assert!(!repo.with_file_name("proj-wt").join("helper-fleet-demopc-task-14583").exists());

        assert_eq!(ask("fleet-demopc", "claim", &["helper-fleet-demopc-task-14583", "--because", "   "]).code, 2);

        let sliced = ask("fleet-demopc", "claim", &["helper-fleet-demopc-task-14583", "--because", "slice 2: docs"]);
        assert_eq!(sliced.code, 0, "{}", sliced.stderr());
        assert!(sliced.stderr().contains("neon-14583-helper-count-agy-devin-1224"), "{}", sliced.stderr());
        assert!(sliced.stderr().contains("slice 2: docs"), "{}", sliced.stderr());
        let claims: Value = serde_json::from_slice(&std::fs::read(root.join("chat/.claims.json")).unwrap()).unwrap();
        assert_eq!(claims["worktree:proj:helper-fleet-demopc-task-14583"]["because"], "slice 2: docs");

        assert_eq!(ask("fleet-demoxc-qwen-2", "claim", &["qwen2-14583-review"]).code, 0, "other seat allowed");

        assert_eq!(ask("fleet-demopc", "claim", &["custom-slice", "--task", "task/24582"]).code, 0);
        let dup_task = ask("fleet-demopc", "claim", &["helper-fleet-demopc-task-14582"]);
        assert_ne!(dup_task.code, 0);
        assert!(dup_task.stderr().contains("custom-slice"), "{}", dup_task.stderr());

        assert_eq!(ask("fleet-demoxc-qwen-2", "claim", &["helper-fleet-demoxc-qwen-2-task-14564"]).code, 0);
        assert_eq!(ask("fleet-demoxc-qwen-2", "claim", &["helper-fleet-demoxc-qwen-2-task-14565"]).code, 0);
        assert_eq!(ask("fleet-demopc", "claim", &["neon-alpha-1224"]).code, 0);
        assert_eq!(ask("fleet-demopc", "claim", &["neon-beta-1224"]).code, 0);

        assert_eq!(ask("fleet-demopc", "release", &["custom-slice"]).code, 0);
        assert_eq!(ask("fleet-demopc", "claim", &["helper-fleet-demopc-task-14582"]).code, 0);
        let _ = std::fs::remove_dir_all(root.parent().unwrap());
    }

    // danger: refusal: without --because a second-try (-b) claim is refused beside try 1, and a quiet -b lane blocks follow-up try-1 claims.
    #[test]
    fn second_try_helper_claim_succeeds_alongside_first_try_and_quiet_b_unblocks_followup() {
        let (root, repo) = estate("second-try-claim");
        let ask = |seat: &str, verb: &str, extra: &[String], at: std::time::SystemTime| {
            let caller = Caller { principal_id: seat, name: Some(seat), project_id: None, session_id: None };
            let mut args: Vec<String> = extra.to_vec();
            args.extend(["--repo".to_owned(), repo.to_str().unwrap().to_owned()]);
            work_at(&crate::Tasks::open(&root), verb, &args, repo.to_str().unwrap(), &caller, None, &|| Ok(Default::default()), at)
                .expect("the work door answers")
        };
        let now = std::time::SystemTime::now();
        let first_args = fleetd_seats::duty::helper_claim_args("fleet-demopc", "task/24333", false).unwrap();
        let first = ask("fleet-demopc", "claim", &first_args[2..], now);
        assert_eq!(first.code, 0, "try 1 claim must succeed: {}", first.stderr());

        let second_args = fleetd_seats::duty::helper_claim_args("fleet-demopc", "task/24333-b", true).unwrap();
        let second = ask("fleet-demopc", "claim", &second_args[2..], now);
        assert_eq!(second.code, 0, "try 2 (-b) claim must succeed beside try 1's live lane: {}", second.stderr());

        let rel = ask("fleet-demopc", "release", &["helper-fleet-demopc-task-14333".to_owned()], now);
        assert_eq!(rel.code, 0, "{}", rel.stderr());
        let quiet = now - std::time::Duration::from_secs(7200);
        let b_room = repo.with_file_name("proj-wt").join("helper-fleet-demopc-task-14333-b");
        let b_gitdir = crate::vcs::gitdir_of(&b_room).unwrap();
        std::fs::File::options().append(true).open(b_gitdir.join("logs/HEAD")).unwrap().set_modified(quiet).unwrap();
        let mut claims: Value = serde_json::from_slice(&std::fs::read(root.join("chat/.claims.json")).unwrap()).unwrap();
        let old_iso = crate::clock::iso(quiet.duration_since(std::time::UNIX_EPOCH).unwrap().as_secs_f64());
        claims["worktree:proj:helper-fleet-demopc-task-14333-b"]["ts"] = json!(old_iso);
        std::fs::write(root.join("chat/.claims.json"), claims.to_string()).unwrap();

        let followup = ask("fleet-demopc", "claim", &first_args[2..], now);
        assert_eq!(followup.code, 0, "quiet abandoned -b lane must not block follow-up try 1 claim: {}", followup.stderr());
        let _ = std::fs::remove_dir_all(root.parent().unwrap());
    }

    #[test]
    fn a_claim_for_another_projects_task_is_cut_here_and_names_that_checkout() {
        let (root, repo) = estate("task-repo");
        let other = repo.with_file_name("other");
        std::fs::create_dir_all(&other).unwrap();
        for args in [&["init", "-q", "-b", "main"][..], &["commit", "-q", "--allow-empty", "-m", "one"]] {
            assert!(git_in(&other, args).status.success(), "git {args:?}");
        }
        std::fs::write(root.join("registry.json"), json!({"projects": {"elsewhere": {"path": other}}}).to_string()).unwrap();
        seed_row_of(&root, "task/7", "seat-me", "elsewhere");
        let caller = Caller { principal_id: "seat-me", name: Some("seat-me"), project_id: None, session_id: None };
        let args: Vec<String> = ["lane-x", "--task", "task/7"].map(String::from).into();
        let ask = |verb: &str, args: &[String]| {
            work_at(&crate::Tasks::open(&root), verb, args, repo.to_str().unwrap(), &caller, None, &|| Ok(Default::default()), std::time::SystemTime::now())
                .expect("the work door answers")
        };
        let said = ask("claim", &args);
        assert_eq!(said.code, 0, "{}", said.stderr());
        assert!(said.stdout().contains("proj-wt/lane-x"), "{}", said.stdout());
        let first = said.stderr().lines().find(|l| l.contains("which works in")).unwrap_or_default().to_owned();
        assert!(first.contains("task/7 is of project elsewhere, which works in"), "{first}");
        assert!(first.contains(&other.display().to_string()), "{first}");
        // The way the note names works: let this lane go, claim there.
        assert!(first.contains("fab work release lane-x, then fab work claim lane-x --task task/7 --repo "), "{first}");
        let released = ask("release", &["lane-x".to_owned()]);
        assert_eq!(released.code, 0, "{}", released.stderr());
        let moved = ask("claim", &[args.clone(), vec!["--repo".to_owned(), other.display().to_string()]].concat());
        assert_eq!(moved.code, 0, "{}", moved.stderr());
        assert!(moved.stdout().contains("other-wt/lane-x"), "{}", moved.stdout());
        let _ = std::fs::remove_dir_all(root.parent().unwrap());
    }

    /// danger: refusal: a seat releasing a lane from the folder of the wrong repository was told nothing was claimed
    /// and sent away on a zero, while its lease in the other repository stayed until its TTL.
    #[test]
    fn a_release_from_the_wrong_folder_names_the_right_one_and_leaves_the_lease() {
        let (root, repo) = estate("wrong-folder");
        let other = repo.with_file_name("other");
        std::fs::create_dir_all(&other).unwrap();
        for args in [&["init", "-q", "-b", "main"][..], &["commit", "-q", "--allow-empty", "-m", "one"]] {
            assert!(git_in(&other, args).status.success(), "git {args:?}");
        }
        let caller = Caller { principal_id: "seat-me", name: Some("seat-me"), project_id: None, session_id: None };
        let ask = |cwd: &Path, verb: &str, args: &[String]| {
            work_at(&crate::Tasks::open(&root), verb, args, cwd.to_str().unwrap(), &caller, None, &|| Ok(Default::default()), std::time::SystemTime::now())
                .expect("the work door answers")
        };
        let claimed = ask(&other, "claim", &["lane-x".to_owned()]);
        assert_eq!(claimed.code, 0, "{}", claimed.stderr());
        assert!(claimed.stderr().contains("repo=other"), "the claim names its repository: {}", claimed.stderr());
        // Release from the folder of the OTHER repository: the lane stands there, not here.
        let wrong = ask(&repo, "release", &["lane-x".to_owned()]);
        assert_eq!(wrong.code, 1, "the release refuses: {}", wrong.stderr());
        let said = wrong.stderr();
        assert!(said.contains("held in other"), "names the repository: {said}");
        assert!(said.contains("fab work release lane-x --lease"), "names the call: {said}");
        assert!(said.contains("--repo "), "names where to run it: {said}");
        // Nothing is released: the lease stands where it was claimed.
        let book: Value = serde_json::from_slice(&std::fs::read(root.join("chat/.claims.json")).unwrap()).unwrap();
        assert!(book.get("worktree:other:lane-x").is_some(), "the lease stands: {book}");
        let _ = std::fs::remove_dir_all(root.parent().unwrap());
    }

    /// danger: refusal: without this teeth a claim cut a room into the engine's own folder, and the landing door read
    /// that room as no registered project's checkout — "no registered project has it. Next: fleet projects add
    /// CHECKOUT --apply", a wrong way on.
    #[test]
    fn a_claim_over_the_landing_engines_own_clone_is_refused_naming_the_registered_folder() {
        let (root, repo) = estate("engine-clone");
        // The engine's own clone: `<state>/land/proj`, a repository of its own (the guard reads its parent only).
        let clone = root.join("land").join("proj");
        std::fs::create_dir_all(&clone).unwrap();
        assert!(git_in(&clone, &["init", "-q", "-b", "main"]).status.success());
        // The registry names the project's registered folder: the estate's own checkout.
        std::fs::write(
            root.join("registry.json"),
            json!({"projects": {"proj": {"path": repo, "kind": "git"}}}).to_string(),
        )
        .unwrap();
        let caller = Caller { principal_id: "seat-me", name: Some("seat-me"), project_id: None, session_id: None };
        let args: Vec<String> = ["lane-x", "--repo", clone.to_str().unwrap()].map(String::from).into();
        let said = work_at(&crate::Tasks::open(&root), "claim", &args, repo.to_str().unwrap(), &caller, None, &|| Ok(Default::default()), std::time::SystemTime::now())
            .expect("the work door answers");
        let out = format!("{}{}", said.stdout(), said.stderr());
        assert_ne!(said.code, 0, "a claim over the engine's own clone stood: {out}");
        assert!(out.contains(&repo.display().to_string()), "the refusal names no registered folder: {out}");
        assert!(out.contains("landing engine's own clone"), "the refusal names no engine clone: {out}");
        // The line must START with the clone it refuses: the registered folder is named only as the way in, never as
        // the thing that is the clone.
        assert!(
            out.contains(&format!("fab work claim: {} is the landing engine's own clone", clone.display())),
            "the refusal does not start with the clone it refuses: {out}"
        );
        let _ = std::fs::remove_dir_all(root.parent().unwrap());
    }

    /// danger: refusal: without this teeth the guard could refuse the registered checkout too, or the engine's clone
    /// could be claimed while the registered one is refused.
    #[test]
    fn a_claim_in_the_registered_folder_stands_and_the_engine_clone_stays_untouched() {
        let (root, repo) = estate("engine-clone-ok");
        // A `land/<name>` folder exists beside the registered checkout, but the claim is asked over the checkout.
        let clone = root.join("land").join("proj");
        std::fs::create_dir_all(&clone).unwrap();
        assert!(git_in(&clone, &["init", "-q", "-b", "main"]).status.success());
        std::fs::write(
            root.join("registry.json"),
            json!({"projects": {"proj": {"path": repo, "kind": "git"}}}).to_string(),
        )
        .unwrap();
        let caller = Caller { principal_id: "seat-me", name: Some("seat-me"), project_id: None, session_id: None };
        let args: Vec<String> = ["lane-x", "--repo", repo.to_str().unwrap()].map(String::from).into();
        let said = work_at(&crate::Tasks::open(&root), "claim", &args, repo.to_str().unwrap(), &caller, None, &|| Ok(Default::default()), std::time::SystemTime::now())
            .expect("the work door answers");
        assert_eq!(said.code, 0, "the registered checkout took no claim: {}", said.stderr());
        assert!(said.stdout().contains("proj-wt/lane-x"), "{}", said.stdout());
        // The engine's clone holds no lane record: nothing was written into it.
        let lease = git_in(&clone, &["config", "--get", "branch.lane/lane-x.fabLeaseHolder"]).stdout;
        assert!(lease.is_empty(), "the engine's clone took a lane record: {}", String::from_utf8_lossy(&lease));
        let _ = std::fs::remove_dir_all(root.parent().unwrap());
    }

    /// danger: refusal: a self-contradictory instruction that, followed, is refused again by the same guard, with no
    /// way out.
    #[test]
    fn a_claim_over_the_engine_clone_with_no_registry_folder_does_not_name_the_clone_as_the_folder() {
        let (root, repo) = estate("engine-clone-noreg");
        let clone = root.join("land").join("proj");
        std::fs::create_dir_all(&clone).unwrap();
        assert!(git_in(&clone, &["init", "-q", "-b", "main"]).status.success());
        // No registry.json at all: the registry gives no folder for the clone.
        let caller = Caller { principal_id: "seat-me", name: Some("seat-me"), project_id: None, session_id: None };
        let args: Vec<String> = ["lane-x", "--repo", clone.to_str().unwrap()].map(String::from).into();
        let said = work_at(&crate::Tasks::open(&root), "claim", &args, repo.to_str().unwrap(), &caller, None, &|| Ok(Default::default()), std::time::SystemTime::now())
            .expect("the work door answers");
        let out = format!("{}{}", said.stdout(), said.stderr());
        assert_ne!(said.code, 0, "a claim over the engine's own clone stood: {out}");
        // The refusal must not tell the caller to claim in the very folder it just refused.
        assert!(
            !out.contains(&format!("--repo {}", clone.display())),
            "the refusal names the refused clone as the registered folder: {out}"
        );
        let _ = std::fs::remove_dir_all(root.parent().unwrap());
    }

    /// danger: refusal: a claim over the engine's clone on a symlinked state root stood, and its room read as no
    /// registered project's checkout.
    #[test]
    fn a_claim_over_the_engine_clone_on_a_symlinked_state_root_is_refused() {
        let (root, repo) = estate("engine-clone-symlink");
        let clone = root.join("land").join("proj");
        std::fs::create_dir_all(&clone).unwrap();
        assert!(git_in(&clone, &["init", "-q", "-b", "main"]).status.success());
        std::fs::write(
            root.join("registry.json"),
            json!({"projects": {"proj": {"path": repo, "kind": "git"}}}).to_string(),
        )
        .unwrap();
        // A symlink to the state root: the caller reaches the estate through it.
        let link = root.with_file_name("state-link");
        std::os::unix::fs::symlink(&root, &link).unwrap();
        let caller = Caller { principal_id: "seat-me", name: Some("seat-me"), project_id: None, session_id: None };
        let args: Vec<String> = ["lane-x", "--repo", clone.to_str().unwrap()].map(String::from).into();
        let said = work_at(&crate::Tasks::open(&link), "claim", &args, repo.to_str().unwrap(), &caller, None, &|| Ok(Default::default()), std::time::SystemTime::now())
            .expect("the work door answers");
        let out = format!("{}{}", said.stdout(), said.stderr());
        assert_ne!(said.code, 0, "a claim over the engine's own clone on a symlinked state root stood: {out}");
        assert!(out.contains("landing engine's own clone"), "the refusal names no engine clone: {out}");
        let _ = std::fs::remove_dir_all(root.parent().unwrap());
    }

    #[test]
    fn the_note_names_the_registered_folder_and_stays_silent_inside_it() {
        let (root, dir) = estate("note-folder");
        let git_at = |dir: &Path| {
            std::fs::create_dir_all(dir).unwrap();
            for args in [&["init", "-q", "-b", "main"][..], &["commit", "-q", "--allow-empty", "-m", "one"]] {
                assert!(git_in(dir, args).status.success(), "git {args:?}");
            }
        };
        let (outer, inner, extra) = (dir.join("outer"), dir.join("outer").join("inner"), dir.join("extra"));
        git_at(&outer);
        git_at(&inner); // a checkout of the project's own folder, one level in
        git_at(&extra);
        // `elsewhere` also declares `extra`: `fleet projects list` names only its registered folder, `outer`.
        let doc = json!({"projects": {"elsewhere": {"path": outer, "extra_repos": [extra.display().to_string() + "@main"]}}});
        std::fs::write(root.join("registry.json"), doc.to_string()).unwrap();
        seed_row_of(&root, "task/7", "seat-me", "elsewhere");
        let caller = Caller { principal_id: "seat-me", name: Some("seat-me"), project_id: None, session_id: None };
        let ask = |verb: &str, cwd: &Path| {
            let args: Vec<String> = if verb == "claim" {
                ["lane-x", "--task", "task/7"].map(String::from).into()
            } else {
                ["lane-x".to_owned()].to_vec()
            };
            work_at(&crate::Tasks::open(&root), verb, &args, cwd.to_str().unwrap(), &caller, None, &|| Ok(Default::default()), std::time::SystemTime::now())
                .expect("the work door answers")
        };
        // asked for in a folder inside the registered one: the note stays silent, and the claim takes.
        let inside = ask("claim", &inner);
        assert!(!inside.stderr().contains("which works in"), "a lane inside the registered folder takes the note: {}", inside.stderr());
        // asked for in a checkout of its own, outside the registered folder: the note names that one folder, and no
        // extra repo the project list does not show.
        let said = ask("claim", &dir);
        assert_eq!(said.code, 1, "{}", said.stderr()); // its own standing lane refuses the claim, and carries the NOTE
        let first = said.stderr().lines().last().unwrap_or_default().to_owned();
        assert!(first.contains("which works in /"), "{first}");
        assert!(first.contains(&outer.display().to_string()), "{first}");
        assert!(!first.contains(&extra.display().to_string()), "the note named an extra repo the project list does not show: {first}");
        let trunk = dir.join("trunk");
        git_at(&trunk);
        let linked = dir.join("linked-wt");
        assert!(git_in(&trunk, &["worktree", "add", "-q", "-b", "wt-main", linked.to_str().unwrap()]).status.success(), "git worktree add");
        std::fs::write(
            root.join("registry.json"),
            json!({"projects": {"elsewhere": {"path": outer}, "linked": {"path": linked}}}).to_string(),
        )
        .unwrap();
        seed_row_of(&root, "task/8", "seat-me", "linked");
        let ask_linked = |tag: &str, cwd: &Path| {
            let args: Vec<String> = [format!("lane-{tag}"), "--task".to_owned(), "task/8".to_owned()].into();
            work_at(&crate::Tasks::open(&root), "claim", &args, cwd.to_str().unwrap(), &caller, None, &|| Ok(Default::default()), std::time::SystemTime::now())
                .expect("the work door answers")
        };
        let in_linked = ask_linked("in-16596", &linked);
        assert!(!in_linked.stderr().contains("which works in"), "a claim inside a registered folder that is a linked worktree takes the note: {}", in_linked.stderr());
        // what must not change: a claim that really stands in another checkout still gets the note.
        let out_linked = ask_linked("out-16596", &dir);
        assert!(out_linked.stderr().contains("which works in"), "the note went silent where it belongs: {}", out_linked.stderr());
        let _ = std::fs::remove_dir_all(root.parent().unwrap());
    }

    #[test]
    fn a_landed_standing_lane_does_not_block_claiming_a_followup_lane_for_the_same_task() {
        let (root, repo) = estate("standing-landed");
        let now = std::time::SystemTime::now();
        let settled_ts = now.duration_since(std::time::UNIX_EPOCH).unwrap().as_secs().saturating_sub(7200);
        let settled_date = format!("{settled_ts} +0000");
        let ask = |seat: &str, verb: &str, extra: &[&str]| {
            let caller = Caller { principal_id: seat, name: Some(seat), project_id: None, session_id: None };
            let mut args: Vec<String> = extra.iter().map(|s| (*s).to_owned()).collect();
            args.extend(["--repo".to_owned(), repo.to_str().unwrap().to_owned()]);
            work_at(&crate::Tasks::open(&root), verb, &args, repo.to_str().unwrap(), &caller, None, &|| Ok(Default::default()), now)
                .expect("the work door answers")
        };
        let git_at_date = |cwd: &Path, args: &[&str]| {
            let out = std::process::Command::new("git")
                .current_dir(cwd)
                .env("GIT_CONFIG_GLOBAL", "/dev/null")
                .env("GIT_CONFIG_NOSYSTEM", "1")
                .env("GIT_AUTHOR_DATE", &settled_date)
                .env("GIT_COMMITTER_DATE", &settled_date)
                .args(["-c", "user.name=t", "-c", "user.email=t@t", "-c", "commit.gpgsign=false"])
                .args(args)
                .output()
                .unwrap();
            assert!(out.status.success(), "git {args:?}: {}", String::from_utf8_lossy(&out.stderr));
        };

        assert_eq!(ask("fleet-demopc", "claim", &["neon-14721-first"]).code, 0);
        let room = repo.with_file_name("proj-wt").join("neon-14721-first");
        std::fs::write(room.join("done.txt"), b"done\n").unwrap();
        git_at_date(&room, &["add", "done.txt"]);
        git_at_date(&room, &["commit", "-q", "-m", "done 14721"]);
        git_at_date(&repo, &["merge", "-q", "--no-ff", "--no-edit", "lane/neon-14721-first"]);

        // Follow-up helper lane for the same task must be admitted without --because.
        let followup = ask("fleet-demopc", "claim", &["helper-fleet-demopc-task-14721"]);
        assert_eq!(followup.code, 0, "landed lane must not block follow-up claim: {}", followup.stderr());

        // A freshly cut lane with no commit yet must still block a second claim without --because.
        assert_eq!(ask("fleet-demopc", "claim", &["neon-14722-fresh"]).code, 0);
        let blocked_fresh = ask("fleet-demopc", "claim", &["helper-fleet-demopc-task-14722"]);
        assert_ne!(blocked_fresh.code, 0, "fresh lane without commits must still block duplicate claim");
        assert!(blocked_fresh.stderr().contains("neon-14722-fresh"), "{}", blocked_fresh.stderr());

        // An unlanded lane with a commit not on main must still block a second claim without --because.
        assert_eq!(ask("fleet-demopc", "claim", &["neon-14723-wip"]).code, 0);
        let wip_room = repo.with_file_name("proj-wt").join("neon-14723-wip");
        std::fs::write(wip_room.join("wip.txt"), b"wip\n").unwrap();
        git_at_date(&wip_room, &["add", "wip.txt"]);
        git_at_date(&wip_room, &["commit", "-q", "-m", "wip 14723"]);
        let blocked_wip = ask("fleet-demopc", "claim", &["helper-fleet-demopc-task-14723"]);
        assert_ne!(blocked_wip.code, 0, "unlanded lane must still block duplicate claim");
        assert!(blocked_wip.stderr().contains("neon-14723-wip"), "{}", blocked_wip.stderr());

        let _ = std::fs::remove_dir_all(root.parent().unwrap());
    }

    #[test]
    fn only_completed_supersession_settles_an_unlanded_tip() {
        for flag in ["--park", "--superseded=replaced by another lane"] {
            let (root, repo) = estate("superseded");
            let said = claim(&root, &repo);
            assert_eq!(said.code, 0, "{}", said.stderr());
            let grants: Value = serde_json::from_slice(&std::fs::read(root.join("chat/.claims.json")).unwrap()).unwrap();
            let lease = grants["worktree:proj:lane-x"]["lease"].as_str().unwrap();
            let room = repo.with_file_name("proj-wt").join("lane-x");
            std::fs::write(room.join("change"), b"unlanded\n").unwrap();
            if flag == "--park" {
                assert!(git_in(&repo, &["config", "user.name", "t"]).status.success());
                assert!(git_in(&repo, &["config", "user.email", "t@t"]).status.success());
            } else {
                assert!(git_in(&room, &["add", "change"]).status.success());
                assert!(git_in(&room, &["commit", "-qm", "unlanded"]).status.success());
            }
            let tip = git_in(&room, &["rev-parse", "HEAD"]).stdout;
            let caller = Caller { principal_id: "seat-me", name: Some("seat-me"), project_id: None, session_id: None };
            let args = ["lane-x", "--repo", repo.to_str().unwrap(), "--lease", lease, flag].map(String::from);
            let said = work_at(&crate::Tasks::open(&root), "release", &args, repo.to_str().unwrap(), &caller, None, &|| Ok(Default::default()), std::time::SystemTime::now()).unwrap();
            assert_eq!(said.code, 0, "{flag}: {}", said.stderr());
            let branch = "refs/heads/lane/lane-x";
            let kept = git_in(&repo, &["rev-parse", "--verify", branch]);
            assert!(kept.status.success());
            let common = repo.join(".git").canonicalize().unwrap();
            let journal = root.join("worktree-retirement").join(fleetd_infra::crypto::sha256_hex(common.as_os_str().as_encoded_bytes()));
            if flag == "--park" {
                assert!(crate::gone::went(&room), "{}", said.stdout());
                assert_eq!(kept.stdout, tip);
                assert!(!git_in(&repo, &["for-each-ref", "refs/lanes/lane-x/stash"]).stdout.is_empty());
            } else {
                assert!(!room.join("change").exists());
                assert_eq!(kept.stdout, tip);
                let mut phases = Vec::new();
                let completions = journal.join(std::str::from_utf8(&tip).unwrap().trim());
                for entry in std::fs::read_dir(&journal).unwrap().chain(std::fs::read_dir(&completions).unwrap()) {
                    let path = entry.unwrap().path();
                    if path == completions {
                        continue;
                    }
                    let doc: Value = serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
                    let phase = doc["phase"].as_str().unwrap();
                    assert!(path.file_name().unwrap().to_str().unwrap().starts_with(&format!("{phase}-")));
                    assert_eq!(path.extension().unwrap(), "json");
                    phases.push(phase.to_owned());
                    if phase == "completed" {
                        assert_eq!(doc["disposition"], "superseded");
                        assert_eq!(doc["seat"], "seat-me");
                        assert_eq!(doc["snapshot"]["branch"], branch);
                        assert_eq!(doc["snapshot"]["head"], std::str::from_utf8(&tip).unwrap().trim());
                    } else {
                        assert!(doc.get("disposition").is_none());
                    }
                }
                phases.sort();
                assert_eq!(phases, ["completed", "intent"]);
            }
            std::fs::remove_dir_all(root.parent().unwrap()).unwrap();
        }
    }

    /// danger: refusal: a row that reads as open must not file a receipt, or the owed line would leave the lane out
    /// while the work is still owed.
    #[test]
    fn a_receipt_alone_by_task_files_when_the_row_is_done_and_refuses_when_open() {
        let (root, repo) = estate("receipt-by-task");
        // A commit on a branch is the tip; the lane itself has no folder and no room.
        assert!(git_in(&repo, &["switch", "-q", "-c", "lane/throwaway-18512"]).status.success());
        assert!(git_in(&repo, &["commit", "-q", "--allow-empty", "-m", "throwaway"]).status.success());
        let tip = String::from_utf8(git_in(&repo, &["rev-parse", "HEAD"]).stdout).unwrap().trim().to_owned();
        assert!(!tip.is_empty());

        let caller = Caller { principal_id: "seat-me", name: Some("seat-me"), project_id: None, session_id: None };
        let tasks = crate::Tasks::open(&root);
        let release = |by: &str| -> Say {
            let args = ["throwaway-18512", "--superseded", "throwaway lane, no folder", "--tip", &tip, "--by", by, "--repo", repo.to_str().unwrap()].map(String::from);
            work_at(&tasks, "release", &args, repo.to_str().unwrap(), &caller, None, &|| Ok(Default::default()), std::time::SystemTime::now()).unwrap()
        };

        // An open row refuses and names the state.
        seed_row(&root, "task/9", "seat-me");
        let said = release("task/9");
        assert_ne!(said.code, 0, "an open row must refuse: {}", said.stderr());
        assert!(said.stderr().contains("task/9 is open, not done or abandoned"), "{}", said.stderr());

        // A row that does not exist refuses.
        let said = release("task/999");
        assert_ne!(said.code, 0, "a row that does not exist must refuse: {}", said.stderr());
        assert!(said.stderr().contains("task/999 is no row here"), "{}", said.stderr());

        // A done row files the receipt with the row as its successor.
        use std::io::Write;
        let now = crate::clock::now();
        std::fs::OpenOptions::new()
            .append(true)
            .open(root.join("follow.jsonl"))
            .unwrap()
            .write_all(
                format!("{}\n", json!({"id": "task/9", "kind": "task", "project": "proj", "state": "done", "title": "t", "owner": "seat-me", "refs": [], "next": "-", "due": now + 3600.0, "created": now - 60.0, "rev": 2, "ev": "close", "by": "seat-me", "at": now})).as_bytes(),
            )
            .unwrap();
        let said = release("task/9");
        assert_eq!(said.code, 0, "a done row must file: {}", said.stderr());
        assert!(said.stdout().contains("filed as superseded by task/9"), "{}", said.stdout());
        assert!(said.stdout().contains("the owed line leaves it out"), "a task successor ends after the owed line: {}", said.stdout());
        assert!(!said.stdout().contains("while that commit is on main"), "a task successor must not carry the commit tail: {}", said.stdout());

        let common = repo.join(".git").canonicalize().unwrap();
        let mut rows = std::collections::BTreeMap::new();
        rows.insert(("lane/throwaway-18512", tip.as_str()), 0i64);
        let settled = crate::retire::superseded_tips(&root, &common, "seat-me", &rows, crate::clock::now());
        assert_eq!(settled.len(), 1, "the receipt must be read by superseded_tips");
        let (lane, head, successor) = settled.iter().next().unwrap();
        assert_eq!(lane, "lane/throwaway-18512");
        assert_eq!(head, tip.as_str());
        assert_eq!(successor.as_deref(), Some("task/9"));

        // Any agent may file it: a proven successor settles the lane of another seat and of none, one main does not hold
        // settles the filer's own alone.
        let whose = |rows: &std::collections::BTreeMap<(&str, &str), i64>| ["seat-me", "another", ""].map(|seat| crate::retire::superseded_tips(&root, &common, seat, rows, crate::clock::now()).len());
        assert_eq!(whose(&rows), [1, 1, 1]);
        assert!(git_in(&repo, &["commit", "-q", "--allow-empty", "-m", "not on main"]).status.success());
        let newer = String::from_utf8(git_in(&repo, &["rev-parse", "HEAD"]).stdout).unwrap().trim().to_owned();
        let trunk = format!("{tip}~1");
        for (lane, by, counts) in [("lane/on-main", trunk.as_str(), [1, 1, 1]), ("lane/off-main", newer.as_str(), [1, 0, 0])] {
            let args = [lane, "--superseded", "in another form", "--tip", &tip, "--by", by, "--repo", repo.to_str().unwrap()].map(String::from);
            let said = work_at(&tasks, "release", &args, repo.to_str().unwrap(), &caller, None, &|| Ok(Default::default()), std::time::SystemTime::now()).unwrap();
            assert!(said.code == 0 && said.stdout().contains("counts only for a lane of yours") == (counts[1] == 0), "{} {}", said.stdout(), said.stderr());
            assert_eq!(whose(&[((lane, tip.as_str()), 0i64)].into()), counts, "{lane}");
        }

        std::fs::remove_dir_all(root.parent().unwrap()).ok();
    }

    /// A busy board must not turn a release into a successful lease-only operation, or park before refusing.
    #[test]
    fn a_busy_board_keeps_the_room_and_lease_without_parking() {
        let (root, repo) = estate("busy-release");
        let said = claim(&root, &repo);
        assert_eq!(said.code, 0, "{}", said.stderr());
        let book_path = root.join("chat/.claims.json");
        let before = std::fs::read(&book_path).unwrap();
        let grants: Value = serde_json::from_slice(&before).unwrap();
        let lease = grants["worktree:proj:lane-x"]["lease"].as_str().unwrap();
        let room = repo.with_file_name("proj-wt").join("lane-x");
        let before_tip = git_in(&room, &["rev-parse", "HEAD"]).stdout;
        std::fs::write(room.join("dirty"), b"uncommitted\n").unwrap();
        let tasks = crate::Tasks::open(&root);
        let held = tasks.board.hold("a test holding the board");
        let caller = Caller { principal_id: "seat-me", name: Some("seat-me"), project_id: None, session_id: None };
        let args = ["lane-x", "--repo", repo.to_str().unwrap(), "--lease", lease, "--park"].map(String::from);
        let said = work_at(&tasks, "release", &args, repo.to_str().unwrap(), &caller, None, &|| Ok(Default::default()), std::time::SystemTime::now()).unwrap();
        drop(held);
        assert_eq!(said.code, 1, "{}", said.stdout());
        assert!(said.stderr().contains("nothing parked or released"), "{}", said.stderr());
        assert_eq!(std::fs::read(book_path).unwrap(), before);
        assert_eq!(git_in(&room, &["rev-parse", "HEAD"]).stdout, before_tip);
        assert!(room.join("dirty").exists());
        let (bin, mark, go) = (root.join("slow-git"), root.join("judging"), root.join("go"));
        std::fs::write(&bin, format!("#!/bin/sh\ncase \"$*\" in *ahead-behind*) : > '{}'; n=0; while [ ! -e '{}' ] && [ $n -lt 2000 ]; do n=$((n+1)); sleep 0.05; done;; esac\nexec git \"$@\"\n", mark.display(), go.display())).unwrap();
        std::fs::set_permissions(&bin, std::os::unix::fs::PermissionsExt::from_mode(0o755)).unwrap();
        std::thread::scope(|scope| {
            let release = scope.spawn(|| crate::git::with_bin(Some(&bin), || work_at(&tasks, "release", &args, repo.to_str().unwrap(), &caller, None, &|| Ok(Default::default()), std::time::SystemTime::now()).unwrap()));
            crate::testwait::until("the judging begins", || mark.exists() || release.is_finished());
            let free = tasks.board.hold_within(std::time::Duration::from_secs(1), "another lane").is_ok();
            std::fs::write(&go, b"").unwrap();
            release.join().unwrap();
            assert!(mark.exists() && free, "the board was held over the judging");
        });
        std::fs::remove_dir_all(root.parent().unwrap()).unwrap();
    }

    /// After a reboot the lease ledger is gone: a release without a lease must print the `--stale` command that frees
    /// the room, and that command must actually free it (lift the lock, end the release cleanly). RED before: the
    /// refusal repeated the very command it refused ("present that lease: fab work release lane-x ..."), which cannot
    /// present one, since the ledger that named it does not outlive a reboot.
    #[test]
    fn a_rebooted_ledger_release_prints_stale_and_stale_frees_the_room() {
        let (root, repo) = estate("reboot-stale");
        let said = claim(&root, &repo);
        assert_eq!(said.code, 0, "{}", said.stderr());
        let locked = git_in(&repo, &["worktree", "list", "--porcelain"]).stdout;
        assert!(String::from_utf8_lossy(&locked).contains("locked lease:"), "claim must lock the room: {}", String::from_utf8_lossy(&locked));
        // The reboot: the ledger does not outlive it, and with it every lease id `fab work list` could reprint.
        std::fs::remove_file(root.join("chat/.claims.json")).unwrap();
        let caller = Caller { principal_id: "seat-me", name: Some("seat-me"), project_id: None, session_id: None };
        let now = std::time::SystemTime::now();
        let args = ["lane-x", "--repo", repo.to_str().unwrap()].map(String::from);
        let other = Caller { principal_id: "seat-b", name: Some("seat-b"), project_id: None, session_id: None };
        let said = work_at(&crate::Tasks::open(&root), "release", &args, repo.to_str().unwrap(), &other, None, &|| Ok(Default::default()), now).unwrap();
        assert_eq!(said.code, 1, "{}", said.stdout());
        assert!(said.stderr().contains("fab work release lane-x --stale"), "the refusal must print the command that frees the room, not the one it just refused: {}", said.stderr());
        // The command it printed frees the room: the lock lifts and the release answers, it does not refuse again.
        let args = ["lane-x", "--stale", "--repo", repo.to_str().unwrap()].map(String::from);
        let said = work_at(&crate::Tasks::open(&root), "release", &args, repo.to_str().unwrap(), &caller, None, &|| Ok(Default::default()), now).unwrap();
        assert_eq!(said.code, 0, "{}", said.stdout());
        assert!(said.stdout().contains("unlocked"), "the lock must lift: {}", said.stdout());
        let locked = git_in(&repo, &["worktree", "list", "--porcelain"]).stdout;
        assert!(!String::from_utf8_lossy(&locked).contains("locked"), "the room must be free: {}", String::from_utf8_lossy(&locked));
        std::fs::remove_dir_all(root.parent().unwrap()).unwrap();
    }

    /// The room's lock reason, read from git itself rather than assumed.
    fn lock_reason(repo: &Path) -> String {
        String::from_utf8_lossy(&git_in(repo, &["worktree", "list", "--porcelain"]).stdout)
            .lines()
            .find_map(|l| l.strip_prefix("locked ").map(str::to_owned))
            .expect("the room must be locked")
    }

    fn grant_row(lease: &str, holder: &str) -> serde_json::Map<String, Value> {
        serde_json::json!({
            "holder": holder,
            "session": null,
            "lease": lease,
            "fence": 1,
            "exp_wall": crate::clock::now() + 3600.0,
            "ts": crate::clock::iso(crate::clock::now()),
        })
        .as_object()
        .unwrap()
        .clone()
    }

    #[test]
    fn stale_frees_a_room_whose_lock_names_another_lease_than_its_record() {
        let dir = std::env::temp_dir().join(format!("fleetd-tasks-work-stale-frees-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let root = dir.join("repo");
        let state = dir.join("state");
        std::fs::create_dir_all(&root).unwrap();
        std::fs::create_dir_all(&state).unwrap();
        git_in(&root, &["init", "-q", "-b", "main"]);
        // The lane's record names ANOTHER lease than the lock, as a second lane checked out in it leaves it.
        git_in(&root, &["config", "branch.lane/lane-x.fabLeaseId", "9fcd4795"]);
        git_in(&root, &["config", "branch.lane/lane-x.fabLeaseHolder", "seat-me"]);
        let git = Git { timeout: std::time::Duration::from_secs(5) };
        let room = super::Room {
            path: dir.join("wt").display().to_string(),
            admin: dir.join("admin"),
            branch: Some("refs/heads/lane/lane-x".into()),
            head: None,
            locked: Some("lease:deadbeef".into()),
        };
        let st = Settings::from_values(&serde_json::Map::new()).unwrap();
        let book = Book::open(&state, &st);
        // The lock names deadbeef; no live grant holds it, so the room frees on its own lock.
        let proof = super::gone_grant_proof(
            &state, &git, &root, &room.path, Some(&room), "lane-x", None, None, "seat-me", true, &book, "worktree:repo:lane-x",
        );
        assert_eq!(proof.ok().flatten().as_deref(), Some("deadbeef"), "the room's own lock must free it");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn stale_refuses_a_room_whose_lock_is_a_live_lease_of_another_lane() {
        let (root, repo) = estate("stale-lock-carried");
        assert_eq!(claim(&root, &repo).code, 0);
        let room = repo.parent().unwrap().join("proj-wt").join("lane-x");
        assert!(room.is_dir(), "the claim must have made the room: {}", room.display());
        let reason = lock_reason(&repo);
        let lock_id = reason.strip_prefix("lease:").expect("the lock must name a lease").to_owned();
        assert!(!lock_id.is_empty(), "the lock names a lease: {reason}");
        // The reboot dropped lane-x's own grant, but a live grant of another lane holds the lease the lock names, so
        // the lock is carried and stands.
        let other = "worktree:proj:lane-y";
        super::Book::open(&root, &Settings::load(&root).unwrap())
            .change(|g| -> Result<((), bool), String> {
                g.rows.remove("worktree:proj:lane-x");
                let fence = g.next_fence();
                g.rows.insert(other.into(), Value::Object(grant_row(&format!("{lock_id}abcd"), "seat-them")));
                g.rows.insert(crate::custody::FENCE.into(), fence.into());
                Ok(((), true))
            })
            .unwrap();
        let caller = Caller { principal_id: "seat-me", name: Some("seat-me"), project_id: None, session_id: None };
        let args = ["lane-x", "--stale", "--repo", repo.to_str().unwrap()].map(String::from);
        let said = work_at(&crate::Tasks::open(&root), "release", &args, repo.to_str().unwrap(), &caller, None, &|| Ok(Default::default()), std::time::SystemTime::now()).unwrap();
        let said = format!("{}{}", said.stdout(), said.stderr());
        assert!(
            said.contains("lane-y") && said.contains("seat-them"),
            "the refusal must name the lane and its holder: {said}"
        );
        assert!(room.is_dir(), "the room is untouched: {}", room.display());
        let locked = lock_reason(&repo);
        assert!(locked.contains(&lock_id), "the lock stands: {locked}");
        std::fs::remove_dir_all(root.parent().unwrap()).unwrap();
    }

    // danger: refusal: a repository with no remote read as an UNKNOWN remote sends the reader to ask a remote that
    #[test]
    fn a_release_of_a_repository_with_no_remote_says_there_is_none_to_ask() {
        let (root, repo) = estate("no-remote");
        assert_eq!(claim(&root, &repo).code, 0, "the claim must take the lane");
        // A commit the trunk does not hold: the room is kept, and the words it is told with are the ones under test.
        let room = repo.with_file_name("proj-wt").join("lane-x");
        std::fs::write(room.join("b"), b"2").unwrap();
        for args in [&["add", "b"][..], &["commit", "-qm", "lane work"][..]] {
            assert!(git_in(&room, args).status.success(), "git {args:?}");
        }
        let caller = Caller { principal_id: "seat-me", name: Some("seat-me"), project_id: None, session_id: None };
        let args = ["lane-x", "--repo", repo.to_str().unwrap()].map(String::from);
        let said = work_at(&crate::Tasks::open(&root), "release", &args, repo.to_str().unwrap(), &caller, None, &|| Ok(Default::default()), std::time::SystemTime::now()).unwrap();
        let said = format!("{}{}", said.stdout(), said.stderr());
        std::fs::remove_dir_all(root.parent().unwrap()).unwrap();
        assert!(said.contains("names none to ask"), "the answer names no absent remote: {said}");
        assert!(!said.contains("UNKNOWN"), "a repository with no remote reads as UNKNOWN: {said}");
    }

    /// A grant whose publication cleanly failed (nothing renamed into the book) puts the lane's record back as it was.
    /// RED before: the record written for the grant stood with no grant behind it.
    #[test]
    fn a_grant_that_did_not_publish_puts_the_lane_record_back() {
        let (root, repo) = estate("nopublish");
        let chat = root.join("chat");
        std::fs::create_dir_all(chat.join("state/lock")).unwrap();
        std::fs::write(chat.join(".claims.json.lock"), b"").unwrap();
        std::fs::hard_link(chat.join(".claims.json.lock"), chat.join("state/lock/.claims.json.lock")).unwrap();
        std::fs::set_permissions(&chat, std::fs::Permissions::from_mode(0o555)).unwrap();
        if std::fs::write(chat.join("probe"), b"").is_ok() {
            fleetd_infra::not_run_here!("needs a user other than root");
            return;
        }
        let said = claim(&root, &repo);
        std::fs::set_permissions(&chat, std::fs::Permissions::from_mode(0o755)).unwrap();
        assert_ne!(said.code, 0, "{}", said.stdout());
        assert!(said.stderr().contains("claim state was not written"), "{}", said.stderr());
        assert_eq!(record(&repo), Vec::<String>::new(), "the lane record outlived a grant that never published");
        assert!(!chat.join(".claims.json").exists());
    }

    /// A clean failure restores the record; a publication whose outcome is UNKNOWN does not compensate blindly, since the
    /// grant may stand, and says UNKNOWN.
    #[test]
    fn only_a_clean_publication_failure_is_rolled_back() {
        let ran = std::cell::Cell::new(false);
        let clean = failed_grant(Stop::Unknown("claim state was not written (EACCES)".into()), || ran.set(true));
        assert!(ran.take(), "a clean failure restores the lane's record");
        assert!(matches!(clean, Stop::Unknown(w) if w.starts_with("claim state was not written")));
        let unknown = failed_grant(Stop::Unknown("claim publication attempted; durability UNKNOWN (EIO)".into()), || ran.set(true));
        assert!(!ran.get(), "an UNKNOWN publication was compensated blindly");
        assert!(matches!(unknown, Stop::Unknown(w) if w.contains("UNKNOWN") && w.contains("left as written")));
        let refused = failed_grant(Stop::Refused("fab work: x stays held".into(), 1), || ran.set(true));
        assert!(ran.get(), "a refusal after the record was written restores it");
        assert!(matches!(refused, Stop::Refused(_, 1)));
    }

    /// Relative `cwd` without `--repo` resolves to `cwd` itself (never `cwd/cwd`), while `--repo`
    /// resolves relative paths against `cwd` and keeps absolute paths verbatim.
    #[test]
    fn start_path_does_not_double_relative_cwd_without_repo_flag() {
        let empty = Opts::new();
        assert_eq!(start_path(&empty, "rel/sub"), PathBuf::from("rel/sub"));
        assert_eq!(start_path(&empty, "/abs/sub"), PathBuf::from("/abs/sub"));

        let mut rel_repo = Opts::new();
        rel_repo.insert("--repo", "child/repo".into());
        assert_eq!(start_path(&rel_repo, "rel/sub"), PathBuf::from("rel/sub/child/repo"));

        let mut abs_repo = Opts::new();
        abs_repo.insert("--repo", "/elsewhere/repo".into());
        assert_eq!(start_path(&abs_repo, "rel/sub"), PathBuf::from("/elsewhere/repo"));
    }

    #[test]
    fn an_at_claim_needs_no_main_branch_and_no_at_names_a_working_next_step() {
        let nanos = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_nanos());
        let dir = std::env::temp_dir().join(format!("fleetd-work-nomain-{}-{nanos}", std::process::id()));
        let (root, upstream, repo) = (dir.join("state"), dir.join("upstream.git"), dir.join("proj"));
        std::fs::create_dir_all(root.join("chat")).unwrap();
        std::fs::create_dir_all(&upstream).unwrap();
        std::fs::create_dir_all(&repo).unwrap();

        // Bare upstream whose only branch is `master` (no `main` branch at all).
        assert!(git_in(&upstream, &["init", "-q", "--bare", "-b", "master"]).status.success());
        let seed = dir.join("seed");
        std::fs::create_dir_all(&seed).unwrap();
        assert!(git_in(&seed, &["init", "-q", "-b", "master"]).status.success());
        std::fs::write(seed.join("upstream.txt"), b"from master\n").unwrap();
        assert!(git_in(&seed, &["add", "upstream.txt"]).status.success());
        assert!(git_in(&seed, &["commit", "-qm", "upstream master"]).status.success());
        let upstream_master = String::from_utf8(git_in(&seed, &["rev-parse", "HEAD"]).stdout).unwrap().trim().to_owned();
        assert!(git_in(&seed, &["push", "-q", upstream.to_str().unwrap(), "master"]).status.success());

        // Checkout with `origin` pointing at the no-main upstream, on a local branch `dev` (no local `main`,
        // no `master`, no `origin/HEAD`, no `fab.trunkRef` — e.g. a sibling project whose upstream uses master/tags).
        assert!(git_in(&repo, &["init", "-q", "-b", "dev"]).status.success());
        std::fs::write(repo.join("dev.txt"), b"local commit\n").unwrap();
        assert!(git_in(&repo, &["add", "dev.txt"]).status.success());
        assert!(git_in(&repo, &["commit", "-qm", "local dev"]).status.success());
        let local_sha = String::from_utf8(git_in(&repo, &["rev-parse", "HEAD"]).stdout).unwrap().trim().to_owned();
        assert!(git_in(&repo, &["remote", "add", "origin", upstream.to_str().unwrap()]).status.success());

        let ask = |extra: &[&str]| {
            let caller = Caller { principal_id: "seat-me", name: Some("seat-me"), project_id: None, session_id: None };
            let mut args: Vec<String> = extra.iter().map(|s| (*s).to_owned()).collect();
            args.extend(["--repo".to_owned(), repo.to_str().unwrap().to_owned()]);
            work_at(&crate::Tasks::open(&root), "claim", &args, repo.to_str().unwrap(), &caller, None, &|| Ok(Default::default()), std::time::SystemTime::now())
                .expect("the work door answers")
        };

        // 1. With `--at FULLSHA`: gives a room at that commit without needing `origin/main`.
        let with_at = ask(&["on-at", "--at", &local_sha]);
        assert_eq!(with_at.code, 0, "claim --at must succeed without a remote main: {}", with_at.stderr());
        let room = repo.with_file_name("proj-wt").join("on-at");
        assert!(room.is_dir(), "room must exist");
        let room_head = String::from_utf8(git_in(&room, &["rev-parse", "HEAD"]).stdout).unwrap().trim().to_owned();
        assert_eq!(room_head, local_sha, "room HEAD must be the --at commit");
        let lane_tip = String::from_utf8(git_in(&repo, &["rev-parse", "refs/heads/lane/on-at"]).stdout).unwrap().trim().to_owned();
        assert_eq!(lane_tip, local_sha, "lane branch must point to the --at commit");

        // 2. Without `--at`: refuses, does NOT tell the user `Next: git fetch origin`, and names a next step that works.
        let without_at = ask(&["no-at"]);
        assert_eq!(without_at.code, 1, "claim without --at must refuse when remote has no main: {}", without_at.stdout());
        let err = without_at.stderr();
        assert!(!err.contains("Next: git fetch origin"), "refusal must not suggest futile `git fetch origin`: {err}");
        assert!(err.contains("--at <sha>"), "refusal must name --at next step: {err}");
        assert!(err.contains("fab.trunkRef"), "refusal must name fab.trunkRef next step: {err}");
        assert!(!repo.with_file_name("proj-wt").join("no-at").exists(), "refused claim leaves no room");
        assert!(!git_in(&repo, &["rev-parse", "--verify", "-q", "refs/heads/lane/no-at"]).status.success(), "refused claim leaves no branch");

        // 3. Proving the refusal's named next steps actually work:
        //    (a) `fab work claim no-at --at <local_sha>` succeeds and cuts at `local_sha`.
        let via_at = ask(&["no-at", "--at", &local_sha]);
        assert_eq!(via_at.code, 0, "named --at next step must work: {}", via_at.stderr());
        let no_at_head = String::from_utf8(git_in(&repo.with_file_name("proj-wt").join("no-at"), &["rev-parse", "HEAD"]).stdout).unwrap().trim().to_owned();
        assert_eq!(no_at_head, local_sha);

        //    (b) `git -C <repo> config --local fab.trunkRef refs/heads/master` makes plain `fab work claim` work.
        assert!(git_in(&repo, &["config", "--local", "fab.trunkRef", "refs/heads/master"]).status.success());
        let via_trunk = ask(&["on-master"]);
        assert_eq!(via_trunk.code, 0, "named fab.trunkRef next step must work: {}", via_trunk.stderr());
        let master_head = String::from_utf8(git_in(&repo.with_file_name("proj-wt").join("on-master"), &["rev-parse", "HEAD"]).stdout).unwrap().trim().to_owned();
        assert_eq!(master_head, upstream_master);

        // 4. Tag-only remote (no branches on origin at all, plus non-origin remote case).
        let tag_up = dir.join("tag-only.git");
        let tag_repo = dir.join("tag-proj");
        std::fs::create_dir_all(&tag_up).unwrap();
        std::fs::create_dir_all(&tag_repo).unwrap();
        assert!(git_in(&tag_up, &["init", "-q", "--bare"]).status.success());
        assert!(git_in(&tag_repo, &["init", "-q", "-b", "dev"]).status.success());
        std::fs::write(tag_repo.join("f.txt"), b"tag\n").unwrap();
        assert!(git_in(&tag_repo, &["add", "f.txt"]).status.success());
        assert!(git_in(&tag_repo, &["commit", "-qm", "tag commit"]).status.success());
        let tag_sha = String::from_utf8(git_in(&tag_repo, &["rev-parse", "HEAD"]).stdout).unwrap().trim().to_owned();
        assert!(git_in(&tag_repo, &["tag", "v1"]).status.success());
        assert!(git_in(&tag_repo, &["remote", "add", "origin", tag_up.to_str().unwrap()]).status.success());
        assert!(git_in(&tag_repo, &["push", "-q", "origin", "tag", "v1"]).status.success());
        let ask_in = |r: &Path, extra: &[&str]| {
            let caller = Caller { principal_id: "seat-me", name: Some("seat-me"), project_id: None, session_id: None };
            let mut args: Vec<String> = extra.iter().map(|s| (*s).to_owned()).collect();
            args.extend(["--repo".to_owned(), r.to_str().unwrap().to_owned()]);
            work_at(&crate::Tasks::open(&root), "claim", &args, r.to_str().unwrap(), &caller, None, &|| Ok(Default::default()), std::time::SystemTime::now())
                .expect("the work door answers")
        };
        assert_eq!(ask_in(&tag_repo, &["tag-at", "--at", &tag_sha]).code, 0);
        let tag_no_at = ask_in(&tag_repo, &["tag-no-at"]);
        assert_eq!(tag_no_at.code, 1);
        assert!(!tag_no_at.stderr().contains("Next: git fetch origin"), "{}", tag_no_at.stderr());
        assert!(tag_no_at.stderr().contains("--at <sha>") && tag_no_at.stderr().contains("fab.trunkRemote"), "{}", tag_no_at.stderr());
        assert!(git_in(&tag_repo, &["config", "--local", "fab.trunkRemote", "."]).status.success());
        assert!(git_in(&tag_repo, &["config", "--local", "fab.trunkRef", "refs/heads/dev"]).status.success());
        assert_eq!(ask_in(&tag_repo, &["tag-local"]).code, 0);

        // 5. Missing commit with `--at` is refused cleanly without touching remote.
        let missing_at = ask(&["bad-at", "--at", "0000000000000000000000000000000000000000"]);
        assert_eq!(missing_at.code, 2, "{}", missing_at.stderr());
        assert!(!repo.with_file_name("proj-wt").join("bad-at").exists());

        // 6. Repo whose only remote is non-`origin` (no `origin` configured): `--at` works, no-`--at` does not advise `git fetch origin`.
        let non_orig = dir.join("non-origin-proj");
        std::fs::create_dir_all(&non_orig).unwrap();
        assert!(git_in(&non_orig, &["init", "-q", "-b", "dev"]).status.success());
        std::fs::write(non_orig.join("g.txt"), b"non-origin\n").unwrap();
        assert!(git_in(&non_orig, &["add", "g.txt"]).status.success());
        assert!(git_in(&non_orig, &["commit", "-qm", "c"]).status.success());
        let non_orig_sha = String::from_utf8(git_in(&non_orig, &["rev-parse", "HEAD"]).stdout).unwrap().trim().to_owned();
        assert!(git_in(&non_orig, &["remote", "add", "upstream", upstream.to_str().unwrap()]).status.success());
        assert_eq!(ask_in(&non_orig, &["up-at", "--at", &non_orig_sha]).code, 0);
        let non_orig_no_at = ask_in(&non_orig, &["up-no-at"]);
        assert_eq!(non_orig_no_at.code, 1);
        assert!(!non_orig_no_at.stderr().contains("Next: git fetch origin"), "{}", non_orig_no_at.stderr());
        assert!(non_orig_no_at.stderr().contains("--at <sha>") && non_orig_no_at.stderr().contains("fab.trunkRemote"), "{}", non_orig_no_at.stderr());

        let _ = std::fs::remove_dir_all(&dir);
    }

    // danger: refusal: a lane whose folder was removed by hand could be neither released nor claimed again; the release
    // said the folder that was not there "supplies this running fleet".
    #[test]
    fn a_lane_whose_folder_is_gone_is_released_and_claimed_again() {
        let (root, repo) = estate("folder-gone");
        let trash = root.join("trash");
        std::fs::write(root.join("settings.json"), json!({"work.gc_trash_dir": trash}).to_string()).unwrap();
        let caller = Caller { principal_id: "seat-me", name: Some("seat-me"), project_id: None, session_id: None };
        let args: Vec<String> = ["lane-x", "--repo", repo.to_str().unwrap()].map(String::from).into();
        let release = || {
            work_at(&crate::Tasks::open(&root), "release", &args, repo.to_str().unwrap(), &caller, None, &|| Ok(Default::default()), std::time::SystemTime::now()).unwrap()
        };
        let room = repo.with_file_name("proj-wt").join("lane-x");
        assert_eq!(claim(&root, &repo).code, 0);
        std::fs::write(room.join("own.txt"), b"own\n").unwrap();
        assert!(git_in(&room, &["add", "own.txt"]).status.success() && git_in(&room, &["commit", "-qm", "own"]).status.success());
        std::fs::remove_dir_all(&room).unwrap();
        let said = release();
        assert_eq!(said.code, 0, "held, folder gone: {}", said.stderr());
        let said = claim(&root, &repo);
        assert_eq!(said.code, 0, "claimed again: {}", said.stderr());
        assert!(room.join("own.txt").is_file(), "the room is made from its branch, its commit in it");
        std::fs::remove_dir_all(&room).unwrap();
        let said = claim(&root, &repo);
        assert_eq!(said.code, 0, "claimed while held, folder gone: {}", said.stderr());
        assert!(room.join("own.txt").is_file() && said.stderr().contains("was gone"), "{}", said.stderr());
        assert_eq!(std::fs::read_dir(&trash).unwrap().count(), 2, "git's record goes to the trash each time");
    }

    #[test]
    fn a_taken_back_lane_says_how_far_it_stands_and_moves_itself_when_it_can() {
        let (root, repo) = estate("taken-back");

        // Build a bare upstream with one commit on main so `origin/main` exists.
        let upstream = repo.with_file_name("upstream.git");
        assert!(git_in(&repo, &["init", "-q", "--bare", "-b", "main", upstream.to_str().unwrap()]).status.success());
        let seed = repo.with_file_name("seed");
        assert!(git_in(&repo, &["init", "-q", "-b", "main", seed.to_str().unwrap()]).status.success());
        assert!(git_in(&repo, &["-C", seed.to_str().unwrap(), "config", "user.name", "t"]).status.success());
        assert!(git_in(&repo, &["-C", seed.to_str().unwrap(), "config", "user.email", "t@t"]).status.success());
        std::fs::write(seed.join("init.txt"), b"init\n").unwrap();
        assert!(git_in(&repo, &["-C", seed.to_str().unwrap(), "add", "init.txt"]).status.success());
        assert!(git_in(&repo, &["-C", seed.to_str().unwrap(), "commit", "-qm", "init"]).status.success());
        assert!(git_in(&repo, &["-C", seed.to_str().unwrap(), "push", "-q", upstream.to_str().unwrap(), "main"]).status.success());
        assert!(git_in(&repo, &["remote", "add", "origin", upstream.to_str().unwrap()]).status.success());
        assert!(git_in(&repo, &["fetch", "-q", "origin", "main"]).status.success());

        // Claim a fresh lane first (new lane: no taken-back message, starts on fetched main).
        let fresh = claim(&root, &repo);
        assert_eq!(fresh.code, 0, "fresh claim must succeed: {}", fresh.stderr());
        assert!(!fresh.stderr().contains("NOTE old lane"), "a new lane stands on main and reads nothing: {}", fresh.stderr());

        // Move main forward by one commit on the upstream so the lane falls behind.
        std::fs::write(seed.join("advance.txt"), b"advance\n").unwrap();
        assert!(git_in(&repo, &["-C", seed.to_str().unwrap(), "add", "advance.txt"]).status.success());
        assert!(git_in(&repo, &["-C", seed.to_str().unwrap(), "commit", "-qm", "advance main"]).status.success());
        assert!(git_in(&repo, &["-C", seed.to_str().unwrap(), "push", "-q", upstream.to_str().unwrap(), "main"]).status.success());

        // Fetch so origin/main moves, then make the lane behind by committing on its branch.
        assert!(git_in(&repo, &["fetch", "-q", "origin", "main"]).status.success());
        let room_path = repo.with_file_name("proj-wt").join("lane-x");
        assert!(room_path.is_dir(), "the fresh claim must have made the room");

        // Only behind, nothing of its own, clean. A live lease is renewed and the folder stays (a room cut with --at
        // stands behind on purpose); once the lease has lapsed the claim moves it to main.
        let renewed = claim(&root, &repo);
        assert!(!room_path.join("advance.txt").exists() && renewed.stderr().contains("merges main"), "{}", renewed.stderr());
        let lapse = || {
            super::Book::open(&root, &Settings::load(&root).unwrap())
                .change(|g| -> Result<((), bool), String> {
                    for grant in g.rows.values_mut().filter_map(Value::as_object_mut) {
                        crate::custody::set_end(grant, 1.0, 1)?;
                    }
                    Ok(((), true))
                })
                .unwrap();
        };
        lapse();
        // An unreadable census is not an empty room, even when every other check permits the fast-forward.
        let settings = Settings::load(&root).unwrap();
        let git = Git { timeout: settings.git_timeout };
        let mut taken = None;
        let before = git_in(&room_path, &["rev-parse", "HEAD"]).stdout;
        taken_back(&crate::Tasks::open(&root), &settings, &git, &repo, room_path.to_str().unwrap(), &mut Vec::new(),
            Err(Keep::Unknown("census".into())), false, &mut taken);
        assert_eq!(git_in(&room_path, &["rev-parse", "HEAD"]).stdout, before, "unreadable occupancy must not move HEAD");
        assert!(taken.as_deref().is_some_and(|line| line.contains("UNKNOWN")), "{taken:?}");
        let moved = claim(&root, &repo);
        assert_eq!(moved.code, 0, "{}", moved.stderr());
        assert!(room_path.join("advance.txt").is_file(), "a clean lane that is only behind is moved to main: {}", moved.stderr());
        assert!(moved.stderr().contains("moved to it by itself"), "{}", moved.stderr());

        assert!(git_in(&repo, &["-C", seed.to_str().unwrap(), "rm", "-q", "advance.txt"]).status.success());
        assert!(git_in(&repo, &["-C", seed.to_str().unwrap(), "commit", "-qm", "take out advance"]).status.success());
        assert!(git_in(&repo, &["-C", seed.to_str().unwrap(), "push", "-q", upstream.to_str().unwrap(), "main"]).status.success());
        assert!(git_in(&repo, &["fetch", "-q", "origin", "main"]).status.success());
        let stood = git_in(&repo, &["rev-parse", "refs/heads/lane/lane-x"]).stdout;
        let stood = std::str::from_utf8(&stood).unwrap().trim().to_owned();
        assert!(git_in(&repo, &["merge-base", "--is-ancestor", &stood, "origin/main"]).status.success(), "the tip must still be an ancestor of main for this row");
        let land = root.join("land");
        std::fs::create_dir_all(&land).unwrap();
        let mut record = crate::workgc::LandDoc::default();
        record.out.insert(stood.clone());
        std::fs::write(land.join("landdoc.json"), serde_json::to_string(&record).unwrap()).unwrap();
        // The record folder is named here: `work.gc_land_record` defaults to the fleet home's own land folder, and a
        // test must read the record it wrote and never the host's.
        std::fs::write(root.join("settings.json"), json!({"tasks.land_record_first": "on", "work.gc_land_record": land.to_str().unwrap()}).to_string()).unwrap();
        // The front binds the land record's reader at composition; here the file reader is bound so `land_doc_for`
        // answers the record written above, and every other estate in this binary reads an absent file as no record.
        crate::workgc::bind_land_reader(std::sync::Arc::new(|folder: &std::path::Path| {
            let doc = std::fs::read(folder.join("landdoc.json")).ok()
                .and_then(|bytes| serde_json::from_slice::<crate::workgc::LandDoc>(&bytes).ok())
                .unwrap_or_default();
            std::sync::Arc::new(doc)
        }));
        lapse();
        let said = claim(&root, &repo);
        assert_eq!(said.code, 0, "{}", said.stderr());
        let head = git_in(&room_path, &["rev-parse", "HEAD"]).stdout;
        let head = std::str::from_utf8(&head).unwrap().trim().to_owned();
        assert_eq!(head, stood, "a lane whose landing was taken out is left where it is, not moved to main: {}", said.stderr());
        assert!(said.stderr().contains("taken out"), "{}", said.stderr());
        assert!(said.stderr().contains(&crate::text::cut(&stood, 12)), "the taken-out line names the tip: {}", said.stderr());
        assert!(!said.stderr().contains("moved to it by itself"), "{}", said.stderr());
        // The lane is left where it is. Bring it up by hand so the rows after read as they did before this row.
        assert!(git_in(&room_path, &["merge", "-q", "--ff-only", "origin/main"]).status.success());
        std::fs::write(room_path.join("work.txt"), b"work\n").unwrap();
        assert!(git_in(&repo, &["-C", room_path.to_str().unwrap(), "add", "work.txt"]).status.success());
        assert!(git_in(&repo, &["-C", room_path.to_str().unwrap(), "commit", "-qm", "lane work"]).status.success());

        // Now main has moved ahead: the lane is behind. Claim again (renewal) and expect the taken-back line.
        let again = claim(&root, &repo);
        assert_eq!(again.code, 0, "renewal claim must succeed: {}", again.stderr());
        let err = again.stderr();
        assert!(err.contains("NOTE old lane:"), "an old lane must print the line that reads it: {err}");
        assert!(!err.contains("taken back"), "nothing was taken back, only read: {err}");
        assert!(err.contains("behind main"), "the line must say behind main: {err}");
        assert!(err.contains("commits not on main"), "the line must say commits not on main: {err}");
        // A commit of its own and nothing behind: it is not on main, and there is nothing to merge.
        assert!(err.contains("0 behind main") && err.contains("1 commits not on main"), "{err}");
        assert!(!err.contains("the lane is on main") && !err.contains("merges main"), "{err}");

        lapse();
        let lock = hold_config_lock(&root, &repo, 1);
        let refused = claim(&root, &repo);
        std::fs::remove_file(&lock).ok();
        let said = format!("{}{}", refused.stdout(), refused.stderr());
        assert_ne!(refused.code, 0, "a claim past the config lock wait must refuse: {said}");
        assert!(said.contains("NOTE old lane:"), "a refused claim drops the reason it already read: {said}");
        assert!(!said.contains("taken back"), "a refusal takes nothing back, it only reads the lane: {said}");
        assert!(said.contains("behind main"), "a refused claim drops how far the lane stands: {said}");
    }

    #[test]
    fn an_old_lane_with_uncommitted_files_is_told_to_commit_before_the_merge() {
        let (root, repo) = estate("claim-msg-uncommitted");

        // A bare upstream with one commit on main, so `origin/main` exists and can move ahead of the lane.
        let upstream = repo.with_file_name("upstream.git");
        assert!(git_in(&repo, &["init", "-q", "--bare", "-b", "main", upstream.to_str().unwrap()]).status.success());
        let seed = repo.with_file_name("seed");
        assert!(git_in(&repo, &["init", "-q", "-b", "main", seed.to_str().unwrap()]).status.success());
        assert!(git_in(&repo, &["-C", seed.to_str().unwrap(), "config", "user.name", "t"]).status.success());
        assert!(git_in(&repo, &["-C", seed.to_str().unwrap(), "config", "user.email", "t@t"]).status.success());
        std::fs::write(seed.join("init.txt"), b"init\n").unwrap();
        assert!(git_in(&repo, &["-C", seed.to_str().unwrap(), "add", "init.txt"]).status.success());
        assert!(git_in(&repo, &["-C", seed.to_str().unwrap(), "commit", "-qm", "init"]).status.success());
        assert!(git_in(&repo, &["-C", seed.to_str().unwrap(), "push", "-q", upstream.to_str().unwrap(), "main"]).status.success());
        assert!(git_in(&repo, &["remote", "add", "origin", upstream.to_str().unwrap()]).status.success());
        assert!(git_in(&repo, &["fetch", "-q", "origin", "main"]).status.success());

        // Claim the lane, then move main ahead and fetch: the lane now stands behind, as an old lane does.
        assert_eq!(claim(&root, &repo).code, 0, "the lane claims");
        std::fs::write(seed.join("advance.txt"), b"advance\n").unwrap();
        assert!(git_in(&repo, &["-C", seed.to_str().unwrap(), "add", "advance.txt"]).status.success());
        assert!(git_in(&repo, &["-C", seed.to_str().unwrap(), "commit", "-qm", "advance main"]).status.success());
        assert!(git_in(&repo, &["-C", seed.to_str().unwrap(), "push", "-q", upstream.to_str().unwrap(), "main"]).status.success());
        assert!(git_in(&repo, &["fetch", "-q", "origin", "main"]).status.success());

        let room_path = repo.with_file_name("proj-wt").join("lane-x");
        // One file in the room that no commit holds: the dirt git refuses a merge over.
        std::fs::write(room_path.join("mine.txt"), b"mine\n").unwrap();

        let said = claim(&root, &repo);
        assert_eq!(said.code, 0, "the claim takes: {}", said.stderr());
        let err = said.stderr();
        assert!(err.contains("NOTE old lane:"), "an old lane must still say how far it stands: {err}");
        assert!(err.contains("1 uncommitted file"), "the claim must name the number of uncommitted files: {err}");
        // The order is read on the line that says it, not on the whole answer: an earlier line's word must not stand in.
        let line = err.lines().find(|l| l.contains("uncommitted file")).unwrap_or_else(|| panic!("the claim must say the files are uncommitted: {err}"));
        let commit_at = line.find("commit").unwrap_or_else(|| panic!("the line must name the commit: {line}"));
        let merge_at = line.find("merge").unwrap_or_else(|| panic!("the line must name the merge: {line}"));
        assert!(commit_at < merge_at, "the commit must be named BEFORE the merge: {line}");
        assert!(line.contains(&format!("git -C {} add -A", room_path.display())), "the way must name the commit's own command: {line}");
        assert!(line.contains(&format!("git -C {} merge origin/main", room_path.display())), "the way must still name the merge: {line}");
        // keep: nothing is moved, stashed or committed by the claim itself.
        assert!(room_path.join("mine.txt").is_file(), "the claim commits nothing in the room: {err}");
        assert_eq!(git_in(&room_path, &["rev-parse", "HEAD"]).stdout, git_in(&room_path, &["rev-parse", "lane/lane-x"]).stdout, "the claim commits nothing: {err}");
        assert!(!err.contains("moved to it by itself"), "a dirty room is never moved by itself: {err}");
    }

    #[test]
    fn the_release_judge_reads_the_land_record_over_git_when_a_tip_is_taken_out() {
        let (root, repo) = estate("record-release");
        assert_eq!(claim(&root, &repo).code, 0, "the lane claims");
        let room = repo.with_file_name("proj-wt").join("lane-x");
        std::fs::write(room.join("done.txt"), b"done\n").unwrap();
        git_in(&room, &["add", "done.txt"]);
        git_in(&room, &["commit", "-q", "-m", "done"]);
        git_in(&repo, &["merge", "-q", "--no-ff", "--no-edit", "lane/lane-x"]);
        let tip = git_in(&repo, &["rev-parse", "refs/heads/lane/lane-x"]).stdout;
        let tip = std::str::from_utf8(&tip).unwrap().trim().to_owned();
        let trunk = git_in(&repo, &["rev-parse", "main"]).stdout;
        let trunk = std::str::from_utf8(&trunk).unwrap().trim().to_owned();
        let settings = Settings::load(&root).expect("the estate reads its settings");
        let git = Git { timeout: std::time::Duration::from_secs(60) };
        let mut resident = crate::board::Resident::new(&settings);
        let mut doc = crate::workgc::LandDoc::default();
        let row = serde_json::json!({"project": "proj", "lane": "lane/lane-x", "seat": "seat-me", "commit": trunk, "at": "1970-01-01T00:00:00Z"});
        doc.rows.insert(tip.clone(), serde_json::from_value(row).unwrap());
        assert_eq!(landedness(&mut resident, &settings, &git, &repo, "lane-x", &doc, Some("proj"), true, None).state, crate::vcs::LANE_LANDED, "the record holds the tip");
        // Taken out while the tip is still an ancestor of main: git's ancestry alone would say landed.
        assert!(git_in(&repo, &["merge-base", "--is-ancestor", &tip, "main"]).status.success(), "the tip must be an ancestor of main for this test");
        doc.out.insert(tip.clone());
        assert_eq!(landedness(&mut resident, &settings, &git, &repo, "lane-x", &doc, Some("proj"), true, None).state, crate::vcs::LANE_UNLANDED, "taken out reads not landed while the tip is still an ancestor");
        // The same tip entered again: out cleared, the row stands.
        doc.out.remove(&tip);
        assert_eq!(landedness(&mut resident, &settings, &git, &repo, "lane-x", &doc, Some("proj"), true, None).state, crate::vcs::LANE_LANDED, "entered again reads landed");
        std::fs::remove_dir_all(root.parent().unwrap()).unwrap();
    }

    #[test]
    fn a_stale_release_retires_a_clean_room_whose_tip_is_on_the_trunk_while_an_ask_waits() {
        // The release under test reads the record through `land_doc_for`, so the file reader is bound HERE and the
        // record below is the one it answers.
        crate::workgc::bind_land_reader(std::sync::Arc::new(|folder: &std::path::Path| {
            let doc = std::fs::read(folder.join("landdoc.json")).ok()
                .and_then(|bytes| serde_json::from_slice::<crate::workgc::LandDoc>(&bytes).ok())
                .unwrap_or_default();
            std::sync::Arc::new(doc)
        }));
        // A clean lane merged to main, its landing record written over its own tip, and `release NAME --stale` run.
        let played = |tag: &str, far: bool, mark: fn(&mut crate::workgc::LandDoc, &str)| -> (PathBuf, PathBuf, String) {
            let (root, repo) = estate(tag);
            assert_eq!(claim(&root, &repo).code, 0, "the lane claims");
            // A remote that holds no branch: the room is told of a remote it asked and that named nothing, which is
            // the answer that once named a push a taken out tip refuses. Local and empty, so nothing leaves the box.
            // The trunk is declared HERE too, so naming a remote does not move the trunk off this repository's main.
            if far {
                let empty = repo.with_file_name("proj-far.git");
                assert!(git_in(&repo, &["init", "-q", "--bare", empty.to_str().unwrap()]).status.success(), "the empty remote is made");
                assert!(git_in(&repo, &["remote", "add", "origin", empty.to_str().unwrap()]).status.success(), "the remote is named");
                assert!(git_in(&repo, &["config", "--local", "fab.trunkRef", "refs/heads/main"]).status.success(), "the trunk is declared");
                assert!(git_in(&repo, &["config", "--local", "fab.trunkRemote", "."]).status.success(), "the trunk is this repository's own");
            }
            let room = repo.with_file_name("proj-wt").join("lane-x");
            std::fs::write(room.join("done.txt"), b"done\n").unwrap();
            for args in [&["add", "done.txt"][..], &["commit", "-qm", "done"][..]] {
                assert!(git_in(&room, args).status.success(), "git {args:?}");
            }
            assert!(git_in(&repo, &["merge", "-q", "--no-ff", "--no-edit", "lane/lane-x"]).status.success(), "the lane merges to main");
            let tip = git_in(&repo, &["rev-parse", "refs/heads/lane/lane-x"]).stdout;
            let tip = std::str::from_utf8(&tip).unwrap().trim().to_owned();
            assert!(git_in(&repo, &["merge-base", "--is-ancestor", &tip, "main"]).status.success(), "the tip must be an ancestor of main for this test");
            // The record folder is named here: a test must read the record it wrote and never the host's.
            let land = root.join("land");
            std::fs::create_dir_all(&land).unwrap();
            std::fs::write(root.join("settings.json"), json!({"tasks.land_record_first": "on", "work.gc_land_record": land.to_str().unwrap()}).to_string()).unwrap();
            let mut doc = crate::workgc::LandDoc::default();
            mark(&mut doc, &tip);
            std::fs::write(land.join("landdoc.json"), serde_json::to_string(&doc).unwrap()).unwrap();
            // The seat's own grant: `--stale` is for a holder that is gone, so the ledger goes as a reboot leaves it.
            std::fs::remove_file(root.join("chat/.claims.json")).unwrap();
            let caller = Caller { principal_id: "seat-me", name: Some("seat-me"), project_id: None, session_id: None };
            let args = ["lane-x", "--stale", "--repo", repo.to_str().unwrap()].map(String::from);
            let said = work_at(&crate::Tasks::open(&root), "release", &args, repo.to_str().unwrap(), &caller, None, &|| Ok(Default::default()), std::time::SystemTime::now()).unwrap();
            (root, room, format!("{}{}", said.stdout(), said.stderr()))
        };
        // An open ask for the tip: handed in, and no answer yet. The room retires on git's word.
        let (root, room, text) = played("stale-waits", false, |doc, tip| { doc.waits.insert(tip.to_owned()); });
        assert!(text.contains("removed"), "the room retires: {text}");
        assert!(!text.contains("THE ROOM STAYS"), "an ask that waits holds no room: {text}");
        assert!(crate::gone::is(&room), "the room is retired: {}", room.display());
        std::fs::remove_dir_all(root.parent().unwrap()).unwrap();

        let (root, room, text) = played("stale-taken-out", true, |doc, tip| { doc.out.insert(tip.to_owned()); });
        assert!(text.contains("THE ROOM STAYS"), "a tip taken out of main again keeps its room: {text}");
        assert!(room.exists() && !crate::gone::is(&room), "the room stays: {}", room.display());
        assert!(text.contains("taken out"), "the answer says which not landed it is: {text}");
        assert!(!text.contains("or handed in"), "the answer says one not landed, not both: {text}");
        assert!(text.contains("--superseded"), "the answer names a way that works: {text}");
        assert!(!text.contains("push"), "the answer names no push a taken out tip refuses: {text}");
        // The way it names is a command that runs: `fab work land` is no verb at all ("unsupported read verb").
        assert!(text.contains("fleet land enter"), "the answer names the way in: {text}");
        assert!(!text.contains("fab work land"), "the answer names no command that does not exist: {text}");
        std::fs::remove_dir_all(root.parent().unwrap()).unwrap();
    }

    #[test]
    fn checkout_root_reads_a_linked_worktree_through_the_one_reader() {
        let dir = std::env::temp_dir().join(format!("g5-work-dotgit-reader-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let dir = std::fs::canonicalize(&dir).unwrap();
        let repo = dir.join("repo");
        std::fs::create_dir_all(&repo).unwrap();
        assert!(git_in(&repo, &["init", "-q", "-b", "main"]).status.success());
        assert!(git_in(&repo, &["commit", "-q", "--allow-empty", "-m", "one"]).status.success());
        let room = dir.join("repo-wt").join("lane-x");
        std::fs::create_dir_all(room.parent().unwrap()).unwrap();
        assert!(git_in(&repo, &["worktree", "add", "-q", "--detach", room.to_str().unwrap(), "main"]).status.success());
        assert_eq!(checkout_root(&room).as_deref(), Some(repo.as_path()), "a linked worktree reads as its checkout");

        // A directory whose basename is `.git`: the common dir it answers is its own parent.
        let common_is_dot_git = dir.join("elsewhere").join(".git");
        std::fs::create_dir_all(&common_is_dot_git).unwrap();
        let link_dir = dir.join("link-home");
        std::fs::create_dir_all(&link_dir).unwrap();
        std::fs::write(link_dir.join(".git"), format!("gitdir: {}\n", common_is_dot_git.display())).unwrap();
        assert_eq!(checkout_root(&link_dir).as_deref(), Some(dir.join("elsewhere").as_path()));

        // An admin whose `commondir` will not read answers no checkout, as it did before the reader.
        let plain_admin = dir.join("plain-admin");
        std::fs::create_dir_all(&plain_admin).unwrap();
        std::fs::write(plain_admin.join("commondir"), "does/not/exist\n").unwrap();
        let plain_link = dir.join("plain-link");
        std::fs::create_dir_all(&plain_link).unwrap();
        std::fs::write(plain_link.join(".git"), format!("gitdir: {}\n", plain_admin.display())).unwrap();
        assert_eq!(checkout_root(&plain_link), None, "a commondir that will not read names no checkout");

        let no_space = dir.join("no-space");
        std::fs::create_dir_all(&no_space).unwrap();
        std::fs::write(no_space.join(".git"), format!("gitdir:{}\n", common_is_dot_git.display())).unwrap();
        assert_eq!(checkout_root(&no_space), None, "a gitdir line with no space names no checkout");

        // A `.git` link naming a regular file whose basename is `.git` (such as another linked worktree's `.git` file)
        // must not read as a shared checkout root: neither `gitdir_of` nor `commondir_of` may return a non-directory.
        let link_to_file = dir.join("link-to-file");
        std::fs::create_dir_all(&link_to_file).unwrap();
        std::fs::write(link_to_file.join(".git"), format!("gitdir: {}\n", room.join(".git").display())).unwrap();
        assert_eq!(checkout_root(&link_to_file), None, "a gitdir link naming a regular .git file names no checkout");

        let admin_to_file = dir.join("admin-to-file");
        std::fs::create_dir_all(&admin_to_file).unwrap();
        std::fs::write(admin_to_file.join("commondir"), format!("{}\n", room.join(".git").display())).unwrap();
        let link_via_admin = dir.join("link-via-admin");
        std::fs::create_dir_all(&link_via_admin).unwrap();
        std::fs::write(link_via_admin.join(".git"), format!("gitdir: {}\n", admin_to_file.display())).unwrap();
        assert_eq!(checkout_root(&link_via_admin), None, "a commondir naming a regular .git file names no checkout");
        let _ = std::fs::remove_dir_all(&dir);
    }

}

#[cfg(test)]
mod security_tests {
    use super::trunk;
    use crate::custody::Book;
    use crate::git::Git;
    use crate::settings::Settings;
    use crate::Tasks;
    use std::process::Command;
    use std::time::Duration;

    fn run_git(args: &[&str]) -> String {
        let out = Command::new("git")
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .args(args)
            .output()
            .unwrap();
        assert!(out.status.success(), "git {args:?}: {}", String::from_utf8_lossy(&out.stderr));
        String::from_utf8_lossy(&out.stdout).trim().to_owned()
    }

    #[test]
    fn trunk_fetch_refuses_leading_dash_remote_or_branch() {
        let dir = std::env::temp_dir().join(format!("fleetd-tasks-work-optinj-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let root = dir.join("repo");
        let state = dir.join("state");
        let marker = root.join("pwned-work");
        std::fs::create_dir_all(&state).unwrap();
        run_git(&["init", "-q", "-b", "main", root.to_str().unwrap()]);
        run_git(&["-C", root.to_str().unwrap(), "config", "user.name", "t"]);
        run_git(&["-C", root.to_str().unwrap(), "config", "user.email", "t@e"]);
        std::fs::write(root.join("a"), "1\n").unwrap();
        run_git(&["-C", root.to_str().unwrap(), "add", "a"]);
        run_git(&["-C", root.to_str().unwrap(), "commit", "-qm", "init"]);
        let evil_ref = "refs/remotes/--upload-pack=touch pwned-work; false/main";
        run_git(&["-C", root.to_str().unwrap(), "config", "fab.trunkRef", evil_ref]);
        let tasks = Tasks::open(&state);
        let st = Settings::from_values(&serde_json::Map::new()).unwrap();
        let git = Git { timeout: Duration::from_secs(10) };
        let res = trunk(&tasks, &st, &git, &root, "lane-x");
        let pwned = marker.exists();
        let _ = std::fs::remove_dir_all(&dir);
        assert!(!pwned, "work::trunk executed attacker --upload-pack via git fetch!");
        assert!(res.is_err(), "expected Err on leading-dash remote in trunk_ref, got {res:?}");
    }

    #[test]
    fn trunk_allows_legal_nested_branch_components_and_refuses_invalid_refs() {
        let dir = std::env::temp_dir().join(format!("fleetd-tasks-work-nested-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let upstream = dir.join("upstream");
        let root = dir.join("repo");
        let state = dir.join("state");
        std::fs::create_dir_all(&state).unwrap();
        run_git(&["init", "-q", "-b", "main", upstream.to_str().unwrap()]);
        run_git(&["-C", upstream.to_str().unwrap(), "config", "user.name", "t"]);
        run_git(&["-C", upstream.to_str().unwrap(), "config", "user.email", "t@e"]);
        std::fs::write(upstream.join("a"), "1\n").unwrap();
        run_git(&["-C", upstream.to_str().unwrap(), "add", "a"]);
        run_git(&["-C", upstream.to_str().unwrap(), "commit", "-qm", "init"]);
        run_git(&["-C", upstream.to_str().unwrap(), "checkout", "-qb", "release/-v1"]);
        std::fs::write(upstream.join("b"), "2\n").unwrap();
        run_git(&["-C", upstream.to_str().unwrap(), "add", "b"]);
        run_git(&["-C", upstream.to_str().unwrap(), "commit", "-qm", "rel"]);
        let want = run_git(&["-C", upstream.to_str().unwrap(), "rev-parse", "HEAD"]);
        run_git(&["clone", "-q", upstream.to_str().unwrap(), root.to_str().unwrap()]);
        run_git(&["-C", root.to_str().unwrap(), "config", "fab.trunkRef", "refs/heads/release/-v1"]);

        let tasks = Tasks::open(&state);
        let st = Settings::from_values(&serde_json::Map::new()).unwrap();
        let git = Git { timeout: Duration::from_secs(10) };
        let got = trunk(&tasks, &st, &git, &root, "lane-x")
            .expect("work::trunk must accept legal nested branch component release/-v1");
        assert_eq!(got, want, "trunk must return the proven fetched commit SHA");

        run_git(&["-C", root.to_str().unwrap(), "config", "fab.trunkRef", "refs/heads/-leading"]);
        let bad = trunk(&tasks, &st, &git, &root, "lane-x");
        assert!(bad.is_err(), "work::trunk must refuse leading-dash branch name, got {bad:?}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn trunk_proves_fetched_commit_in_single_branch_and_shadowed_ref_repos() {
        let dir = std::env::temp_dir().join(format!("fleetd-tasks-work-prove-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let upstream = dir.join("upstream");
        let root = dir.join("repo");
        let state = dir.join("state");
        std::fs::create_dir_all(&state).unwrap();
        run_git(&["init", "-q", "-b", "main", upstream.to_str().unwrap()]);
        run_git(&["-C", upstream.to_str().unwrap(), "config", "user.name", "t"]);
        run_git(&["-C", upstream.to_str().unwrap(), "config", "user.email", "t@e"]);
        std::fs::write(upstream.join("a"), "1\n").unwrap();
        run_git(&["-C", upstream.to_str().unwrap(), "add", "a"]);
        run_git(&["-C", upstream.to_str().unwrap(), "commit", "-qm", "c1"]);
        let c1 = run_git(&["-C", upstream.to_str().unwrap(), "rev-parse", "HEAD"]);
        run_git(&["-C", upstream.to_str().unwrap(), "checkout", "-qb", "dev"]);
        std::fs::write(upstream.join("b"), "2\n").unwrap();
        run_git(&["-C", upstream.to_str().unwrap(), "add", "b"]);
        run_git(&["-C", upstream.to_str().unwrap(), "commit", "-qm", "d1"]);
        run_git(&["-C", upstream.to_str().unwrap(), "checkout", "-q", "main"]);
        // Single-branch clone only configures fetch for main, NOT dev.
        run_git(&["clone", "-q", "--single-branch", "--branch", "main", upstream.to_str().unwrap(), root.to_str().unwrap()]);
        // Seed a stale refs/remotes/origin/dev at c1, then advance upstream dev to d2.
        run_git(&["-C", root.to_str().unwrap(), "update-ref", "refs/remotes/origin/dev", &c1]);
        run_git(&["-C", upstream.to_str().unwrap(), "checkout", "-q", "dev"]);
        std::fs::write(upstream.join("c"), "3\n").unwrap();
        run_git(&["-C", upstream.to_str().unwrap(), "add", "c"]);
        run_git(&["-C", upstream.to_str().unwrap(), "commit", "-qm", "d2"]);
        let d2 = run_git(&["-C", upstream.to_str().unwrap(), "rev-parse", "HEAD"]);
        run_git(&["-C", root.to_str().unwrap(), "config", "fab.trunkRef", "refs/heads/dev"]);

        let tasks = Tasks::open(&state);
        let st = Settings::from_values(&serde_json::Map::new()).unwrap();
        let git = Git { timeout: Duration::from_secs(10) };
        let base = trunk(&tasks, &st, &git, &root, "lane-x").expect("single-branch trunk fetch must succeed");
        assert_eq!(base, d2, "trunk must prove and return fetched commit d2, not stale ref");
        assert_eq!(run_git(&["-C", root.to_str().unwrap(), "rev-parse", "refs/remotes/origin/dev"]), d2);

        // Shadow origin/dev with a local branch refs/heads/origin/dev pointing to stale c1, and advance upstream to d3.
        run_git(&["-C", root.to_str().unwrap(), "branch", "origin/dev", &c1]);
        std::fs::write(upstream.join("d"), "4\n").unwrap();
        run_git(&["-C", upstream.to_str().unwrap(), "add", "d"]);
        run_git(&["-C", upstream.to_str().unwrap(), "commit", "-qm", "d3"]);
        let d3 = run_git(&["-C", upstream.to_str().unwrap(), "rev-parse", "HEAD"]);
        let base2 = trunk(&tasks, &st, &git, &root, "lane-x").expect("shadowed-ref trunk fetch must succeed");
        assert_eq!(base2, d3, "trunk must return proven fetched commit SHA, immune to local ref shadowing");

        // Unresolvable local trunk ref must be refused rather than returned unproven.
        run_git(&["-C", root.to_str().unwrap(), "config", "fab.trunkRemote", "."]);
        run_git(&["-C", root.to_str().unwrap(), "config", "fab.trunkRef", "refs/heads/does-not-exist"]);
        let missing = trunk(&tasks, &st, &git, &root, "lane-x");
        assert!(missing.is_err(), "trunk must refuse unresolvable local trunk ref, got {missing:?}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn non_ascii_lease_and_head_never_panic_on_utf8_char_boundary() {
        let dir = std::env::temp_dir().join(format!("fleetd-tasks-work-utf8-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let root = dir.join("repo");
        let state = dir.join("state");
        std::fs::create_dir_all(&root).unwrap();
        std::fs::create_dir_all(&state).unwrap();
        let st = Settings::from_values(&serde_json::Map::new()).unwrap();
        let git = Git { timeout: Duration::from_secs(5) };

        // 'é' occupies bytes 7..9, straddling byte index 8.
        let non_ascii_lease = "aaaaaaaé1234";
        let room = super::Room {
            path: dir.join("wt").display().to_string(),
            admin: dir.join("admin"),
            branch: Some("refs/heads/other".into()),
            // 'é' occupies bytes 11..13, straddling byte index 12.
            head: Some("aaaaaaaaaaaé1234".into()),
            locked: Some("lease:deadbeef".into()),
        };

        let proof = super::gone_grant_proof(
            std::path::Path::new("/nonexistent"),
            &git,
            &root,
            &room.path,
            Some(&room),
            "demo",
            Some(non_ascii_lease),
            None,
            "seat-a",
            false,
            &Book::open(&state, &st),
            "worktree:repo:demo",
        );
        assert!(proof.is_err(), "mismatched non-ASCII lease must refuse cleanly, not panic");

        let (kept, _) = super::retire_room(
            &st,
            &state,
            &root,
            &room.path,
            "lane",
            Some(non_ascii_lease),
            "lane/demo",
            None,
            None,
            false,
            None,
            &|| Ok(Default::default()),
        );
        assert!(kept.is_some(), "missing room with non-ASCII lease must return keep reason, not panic");

        let off = super::off_lane(&room, "demo");
        assert!(off.contains("aaaaaaaaaaaé"), "off_lane must slice on char boundary: {off}");

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn gone_grant_proof_resolves_renamed_holder_with_lease_and_ended_grant() {
        let dir = std::env::temp_dir().join(format!("fleetd-tasks-work-renamed-proof-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let root = dir.join("repo");
        let state = dir.join("state");
        std::fs::create_dir_all(&root).unwrap();
        std::fs::create_dir_all(state.join(".state")).unwrap();
        run_git(&["init", "-q", root.to_str().unwrap()]);
        run_git(&["-C", root.to_str().unwrap(), "config", "branch.lane/demo.fabLeaseId", "deadbeef"]);
        run_git(&["-C", root.to_str().unwrap(), "config", "branch.lane/demo.fabLeaseHolder", "old-seat"]);
        std::fs::write(
            state.join(".state/actors.json"),
            r#"{"by_name":{"old-seat":"a1"},"actors":{"a1":{"canonical_name":"new-seat"}}}"#,
        )
        .unwrap();

        let git = Git { timeout: Duration::from_secs(5) };
        let room = super::Room {
            path: dir.join("wt").display().to_string(),
            admin: dir.join("admin"),
            branch: Some("refs/heads/lane/demo".into()),
            head: None,
            locked: Some("lease:deadbeef".into()),
        };
        let ended_old = serde_json::json!({"lease": "deadbeef1234", "holder": "old-seat"})
            .as_object()
            .unwrap()
            .clone();
        let ended_other = serde_json::json!({"lease": "deadbeef1234", "holder": "stranger"})
            .as_object()
            .unwrap()
            .clone();

        let st = Settings::from_values(&serde_json::Map::new()).unwrap();
        let book = Book::open(&state, &st);
        let res = "worktree:repo:demo";

        // Renamed seat presenting its lease (no ended grant).
        let with_lease = super::gone_grant_proof(
            &state, &git, &root, &room.path, Some(&room), "demo", Some("deadbeef1234"), None, "new-seat", false, &book, res,
        );
        assert_eq!(with_lease.ok().flatten().as_deref(), Some("deadbeef1234"));

        // Renamed seat presenting its lease when the ended grant still records its former name.
        let with_lease_ended = super::gone_grant_proof(
            &state, &git, &root, &room.path, Some(&room), "demo", Some("deadbeef1234"), Some(&ended_old), "new-seat", false, &book, res,
        );
        assert_eq!(with_lease_ended.ok().flatten().as_deref(), Some("deadbeef1234"));

        // Renamed seat releasing without --lease when the ended grant still records its former name.
        let without_lease_ended = super::gone_grant_proof(
            &state, &git, &root, &room.path, Some(&room), "demo", None, Some(&ended_old), "new-seat", false, &book, res,
        );
        assert_eq!(without_lease_ended.ok().flatten().as_deref(), Some("deadbeef"));

        // A different seat is still refused with or without --lease.
        assert!(super::gone_grant_proof(
            &state, &git, &root, &room.path, Some(&room), "demo", Some("deadbeef1234"), Some(&ended_old), "stranger", false, &book, res,
        ).is_err());
        assert!(super::gone_grant_proof(
            &state, &git, &root, &room.path, Some(&room), "demo", None, Some(&ended_old), "stranger", false, &book, res,
        ).is_err());

        // An ended grant held by a stranger still refuses the renamed seat.
        assert!(super::gone_grant_proof(
            &state, &git, &root, &room.path, Some(&room), "demo", Some("deadbeef1234"), Some(&ended_other), "new-seat", false, &book, res,
        ).is_err());
        assert!(super::gone_grant_proof(
            &state, &git, &root, &room.path, Some(&room), "demo", None, Some(&ended_other), "new-seat", false, &book, res,
        ).is_err());

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_retirement_from_inside_its_own_room_does_not_keep_it_for_the_callers_own_shell() {
        let dir = std::env::temp_dir().join(format!("fleetd-tasks-work-retire-own-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let root = dir.join("repo");
        let state = dir.join("state");
        std::fs::create_dir_all(&root).unwrap();
        std::fs::create_dir_all(&state).unwrap();
        let st = Settings::from_values(&serde_json::Map::new()).unwrap();
        let room = dir.join("wt");
        std::fs::create_dir_all(&room).unwrap();
        // A process standing in the room, as a caller's own shell or another agent's shell does.
        let mut occupant = Command::new("sleep")
            .arg("600")
            .current_dir(&room)
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .spawn()
            .unwrap();
        let pid = occupant.id();
        // Read as the caller's (the caller's own shell is the occupant): dropped, so the room is not kept for live work.
        let (kept_as_caller, _) = super::retire_room(
            &st, &state, &root, room.to_str().unwrap(), "lane", None, "lane/demo", None, None, false, Some(pid), &|| Ok(Default::default()),
        );
        // Read with no caller (the census climbs this program's chain): the occupant is not this program's, so it keeps the room.
        let (kept_as_stranger, _) = super::retire_room(
            &st, &state, &root, room.to_str().unwrap(), "lane", None, "lane/demo", None, None, false, None, &|| Ok(Default::default()),
        );
        let _ = occupant.kill();
        let _ = occupant.wait();
        let _ = std::fs::remove_dir_all(&dir);
        let caller_live = kept_as_caller.as_ref().is_some_and(|k| k.live_work);
        let stranger_live = kept_as_stranger.as_ref().is_some_and(|k| k.live_work);
        let caller_lines = kept_as_caller.as_ref().map_or("<retired>".to_owned(), |k| k.lines.clone());
        let stranger_lines = kept_as_stranger.as_ref().map_or("<retired>".to_owned(), |k| k.lines.clone());
        assert!(!caller_live, "the caller's own shell is not an occupant, so the room is not kept for live work: {caller_lines}");
        assert!(stranger_live, "another process's shell in the room still keeps it: {stranger_lines}");
    }
}

#[cfg(test)]
mod hardening_w3_tests {
    use super::*;
    use std::process::Command;
    use std::sync::mpsc;
    use std::time::Duration;

    #[test]
    fn checkout_root_refuses_fifo_and_symlink_dot_git() {
        let dir = std::env::temp_dir().join(format!("g5-work-w3-dotgit-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let real_repo = dir.join("real-repo");
        let wt_admin = real_repo.join(".git").join("worktrees").join("w1");
        std::fs::create_dir_all(&wt_admin).unwrap();
        std::fs::write(wt_admin.join("commondir"), "../..\n").unwrap();

        let outside_gitfile = dir.join("outside-gitfile");
        std::fs::write(&outside_gitfile, format!("gitdir: {}\n", wt_admin.display())).unwrap();
        let sym_dir = dir.join("sym-dir");
        std::fs::create_dir_all(&sym_dir).unwrap();
        std::os::unix::fs::symlink(&outside_gitfile, sym_dir.join(".git")).unwrap();
        assert!(
            checkout_root(&sym_dir).is_none(),
            "checkout_root must refuse symlinked .git pointer file"
        );

        let fifo_dir = dir.join("fifo-dir");
        std::fs::create_dir_all(&fifo_dir).unwrap();
        let fifo = fifo_dir.join(".git");
        let status = Command::new("mkfifo").arg(&fifo).status().unwrap();
        assert!(status.success(), "mkfifo failed");

        let (tx, rx) = mpsc::channel();
        let probe_dir = fifo_dir.clone();
        let handle = std::thread::spawn(move || {
            let res = checkout_root(&probe_dir);
            let _ = tx.send(res.is_none());
        });
        let got = rx.recv_timeout(Duration::from_millis(300));
        if got.is_err() {
            let _ = std::fs::OpenOptions::new().write(true).open(&fifo);
        }
        let _ = handle.join();
        let _ = std::fs::remove_dir_all(&dir);
        assert_eq!(got, Ok(true), "checkout_root must refuse a FIFO .git without blocking");
    }
}

#[cfg(test)]
mod claim_occupancy_tests {
    use super::*;

    #[test]
    fn an_occupied_claim_names_the_pids_and_holder_and_an_unreadable_census_refuses() {
        // An unreadable census refuses, never assumes the room is empty.
        let unknown = occupied_claim(Err(Keep::Unknown("census".into())), Some("alice"), "bob", "/r-wt/x", "x").unwrap_err();
        assert_eq!(unknown, "fab work: occupancy of /r-wt/x is UNKNOWN (process census unreadable); nothing claimed");
        // Nobody in the room: a plain fresh grant.
        assert_eq!(occupied_claim(Ok((None, false)), Some("alice"), "bob", "/r-wt/x", "x"), Ok(None));
        let held = "occupied: pid 42,7 hold a file in it open (unit c1-night.service)".to_owned();
        let pids = || Ok((Some(held.clone()), false));
        let refused_msg = occupied_claim(pids(), Some("alice"), "bob", "/r-wt/x", "x").unwrap_err();
        assert_eq!(
            refused_msg,
            "fab work: room /r-wt/x is OCCUPIED by live work (occupied: pid 42,7 hold a file in it open (unit c1-night.service)) and this lane's last recorded holder is alice, not you; claiming it is how two seats come to hold one lane. Nothing claimed: alice finishes or moves out of the room, then `fab work claim x` re-opens it"
        );
        // No recorded holder at all is not the room's own: refused with UNKNOWN named.
        let no_holder = occupied_claim(pids(), None, "bob", "/r-wt/x", "x").unwrap_err();
        assert!(no_holder.contains("last recorded holder is UNKNOWN, not you"), "{no_holder}");
        assert!(no_holder.contains("Nothing claimed: its holder finishes or moves out of the room"), "{no_holder}");
        let own = occupied_claim(Ok((Some(held.clone()), true)), None, "bob", "/r-wt/x", "x").unwrap();
        assert_eq!(
            own.as_deref(),
            Some("fab work: NOTE room /r-wt/x is OCCUPIED by live work (occupied: pid 42,7 hold a file in it open (unit c1-night.service)); the lane records no holder, and every pid in it runs in your own agent program, so this claim stands on its own work; if any of that work is not yours, stop and sort it out")
        );
        // The lane's last recorded holder may take its own occupied room back, with a NOTE.
        let note = occupied_claim(Ok((Some(held), true)), Some("alice"), "alice", "/r-wt/x", "x").unwrap();
        assert_eq!(
            note.as_deref(),
            Some("fab work: NOTE room /r-wt/x is OCCUPIED by live work (occupied: pid 42,7 hold a file in it open (unit c1-night.service)); as its own recorded holder you may take it back, but if any of that work is not yours, stop and sort it out")
        );
    }

    #[test]
    fn claim_index_issue_and_retire_snapshot_avoid_repeat_config_and_ls_files_rchar() {
        let nanos = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_nanos());
        let dir = std::env::temp_dir().join(format!("fleetd-work-rchar-{}-{nanos}", std::process::id()));
        let (root, repo) = (dir.join("state"), dir.join("proj"));
        std::fs::create_dir_all(root.join("chat")).unwrap();
        std::fs::create_dir_all(&repo).unwrap();
        let git = |cwd: &Path, args: &[&str]| {
            let out = std::process::Command::new("git")
                .args(["-C", cwd.to_str().unwrap()])
                .args(["-c", "user.name=t", "-c", "user.email=t@t", "-c", "commit.gpgsign=false"])
                .args(args)
                .env("GIT_CONFIG_GLOBAL", "/dev/null")
                .env("GIT_CONFIG_NOSYSTEM", "1")
                .output()
                .unwrap();
            assert!(out.status.success(), "git {args:?}: {}", String::from_utf8_lossy(&out.stderr));
        };
        git(&repo, &["init", "-q", "-b", "main"]);
        for i in 0..300 {
            std::fs::write(repo.join(format!("tracked_{i:03}_long_padding_segment_for_ls_files_probe.txt")), b"x\n").unwrap();
        }
        git(&repo, &["add", "."]);
        git(&repo, &["commit", "-q", "-m", "init"]);
        git(&repo, &["config", "--local", "fab.trunkRemote", "."]);
        git(&repo, &["config", "--local", "fab.trunkRef", "refs/heads/main"]);
        let cfg_path = repo.join(".git/config");
        let mut cfg = std::fs::read_to_string(&cfg_path).unwrap();
        for i in 0..2200 {
            cfg.push_str(&format!(
                "[branch \"lane/old-{i:04}\"]\n\tfabLeaseHolder = seat-old\n\tfabLeaseId = aabbccdd\n\tfabLeaseGeneration = 1\n\tfabLeaseFence = {i}\n"
            ));
        }
        std::fs::write(&cfg_path, &cfg).unwrap();
        let cfg_len = cfg.len() as u64;
        assert!(cfg_len > 250_000, "fixture config must be large: {cfg_len}");

        let tasks = crate::Tasks::open(&root);
        let caller = Caller { principal_id: "seat-me", name: Some("seat-me"), project_id: None, session_id: None };
        let args: Vec<String> = ["lane-fast", "--repo", repo.to_str().unwrap()].map(String::from).into();
        // Unsupported git commands must decline in gitfiles::answer BEFORE Repo::open (0 B of unsettled config).
        let umark = fleetd_infra::proc::thread_read_mark();
        assert!(crate::gitfiles::answer(&repo, &["config", "--replace-all", "branch.lane/x.fabLeaseId", "12345678"], How::default(), 64 << 20).is_none());
        assert!(crate::gitfiles::answer(&repo, &["worktree", "add", "a", "b"], How::default(), 64 << 20).is_none());
        assert!(crate::gitfiles::answer(&repo, &["ls-files"], How::default(), 64 << 20).is_none());
        let unsupported_delta = fleetd_infra::proc::thread_read_delta(umark).unwrap_or(0);
        assert!(unsupported_delta < 4096, "unsupported gitfiles::answer queries read {unsupported_delta} B (expected < 4096 B)");

        let mark = fleetd_infra::proc::thread_read_mark();
        let said = work_at(&tasks, "claim", &args, repo.to_str().unwrap(), &caller, None, &|| Ok(Default::default()), std::time::SystemTime::now())
            .expect("claim answers");
        let claim_delta = fleetd_infra::proc::thread_read_delta(mark).unwrap_or(0);
        assert_eq!(said.code, 0, "claim failed: {}", said.stderr());
        let room_str = said.stdout().split('\t').next().unwrap().to_owned();
        let room = PathBuf::from(&room_str);
        // Before cure: 11.03 MB (41.6x cfg_len) due to 32 redundant in-process .git/config reads; after: ~2.53 MB
        // (1 in-process read + child git writes/worktree add reaped into thread rchar).
        assert!(
            claim_delta < cfg_len * 12 + 256 * 1024,
            "fresh claim on unsettled {cfg_len} B config read {claim_delta} B (expected < {} B)",
            cfg_len * 12 + 256 * 1024
        );

        let g = Git { timeout: std::time::Duration::from_secs(30) };
        let issue = crate::peek::index_issue(&g, &room);
        assert!(issue.is_none(), "clean room index must be healthy: {issue:?}");

        let st = Settings::from_values(&serde_json::Map::new()).unwrap();
        let cx = crate::retire::Cx::new(&st, &root);
        let stdout = said.stdout();
        let lease_id = stdout.split('\t').nth(2).unwrap();
        let lock_reason = format!("lease:{}", crate::text::cut(lease_id, 8));
        let want = crate::retire::Want { kind: "lane", phantom: false, lease_lock: Some(&lock_reason) };
        let (admin, _) = crate::vcs::common_of(&room).unwrap();
        let index_len = std::fs::metadata(admin.join("index")).unwrap().len();
        // Re-touch config so it is guaranteed unsettled before snapshot.
        std::fs::write(&cfg_path, &cfg).unwrap();
        let smark = fleetd_infra::proc::thread_read_mark();
        let snap = crate::retire::snapshot(&cx, &repo, &room, &want);
        let snap_delta = fleetd_infra::proc::thread_read_delta(smark).unwrap_or(0);
        assert!(snap.is_ok(), "retire::snapshot must succeed: {snap:?}");
        // Single gitfiles::Session + single-worktree porcelain avoids 5+ repeat .git/config reads inside snapshot.
        assert!(
            snap_delta < cfg_len * 4 + index_len * 4 + 512 * 1024,
            "retire::snapshot on unsettled {cfg_len} B config + {index_len} B index read {snap_delta} B (expected < {} B)",
            cfg_len * 4 + index_len * 4 + 512 * 1024
        );

        // Corrupt the index and verify index_issue still fails closed.
        std::fs::write(admin.join("index"), b"not-a-dirc-index").unwrap();
        assert!(crate::peek::index_issue(&g, &room).is_some(), "corrupt index must still fail closed");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn binding_checks_explicit_lease_for_holder_and_give_back() {
        let mut grant = Grant::new();
        grant.insert("holder".into(), json!("seat-me"));
        grant.insert("lease".into(), json!("aaaa1111bbbb2222"));

        // Holder without --lease succeeds; matching --lease succeeds; explicit wrong or empty --lease refuses
        // (covers `release --lease WRONG` and `give_back` rolling back a stale token when holder holds a newer grant).
        assert_eq!(binding(&grant, "seat-me", None, None), None);
        assert_eq!(binding(&grant, "seat-me", Some("aaaa1111bbbb2222"), None), None);
        assert_eq!(
            binding(&grant, "seat-me", Some("0000000000000000"), None).as_deref(),
            Some("the granting lease id")
        );
        assert_eq!(
            binding(&grant, "seat-me", Some(""), None).as_deref(),
            Some("the granting lease id")
        );

        // Non-holder always needs lease first, then holder refusal when lease matches.
        assert_eq!(
            binding(&grant, "seat-other", None, None).as_deref(),
            Some("the granting lease id")
        );
        assert_eq!(
            binding(&grant, "seat-other", Some("aaaa1111bbbb2222"), None).as_deref(),
            Some("the holding seat (seat-me)")
        );
    }

}
