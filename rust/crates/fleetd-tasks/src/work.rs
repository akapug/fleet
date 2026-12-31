
use crate::boardgate::LaneChange;
use crate::custody::{Book, Grant, Grants};
use crate::retire::{Keep, Panes};
use crate::git::{Git, How};
use crate::settings::Settings;
use crate::gitread::oid;
use crate::verbs::Say;
use crate::Caller;
use fleetd_infra::refcheck::valid_full_ref;
use serde_json::{json, Map, Value};
use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

pub mod old;
pub mod unhanded;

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
const REPAIR_FLAGS: [(&str, bool); 2] = [("--repo", true), ("--dry-run", false)];
const REPAIR_USAGE: &str =
    "usage: fab work repair-remote [--repo PATH] [--dry-run] (puts back the remote origin address a shared checkout had before a wrong one was set there; reads it from the records that hold it, never from the caller)";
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
const RELEASE_USAGE: &str = "usage: fab work release [<lane>] [--lease ID] (a lane its own seat holds releases on its name alone; --lease is for another seat's lane) [--park] [--superseded REASON] [--generation N|none] [--repo PATH] | fab work release <lane> --stale [--repo PATH] | fab work release <branch> --superseded REASON --tip SHA --by SHA [--repo PATH] (files the receipt alone: no lease, no room) | fab work release --path <relpath> [--lease ID] [--repo PATH] | fab work release --old [LANE...] (your own lanes that landed or are pushed and that nothing touched for 2 h)";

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

const CONFIG_LOCK_POLL: std::time::Duration = std::time::Duration::from_millis(100);

const INDEX_READ_POLL: std::time::Duration = std::time::Duration::from_millis(100);

/// One git config write of a claim, waited out past another git's hold on the checkout's `.git/config.lock`.
enum ReadOnlyArchive {
    /// A separate living repository the same claim would work in.
    Living(PathBuf),
    /// This folder IS the read only repository: there is no other one to name.
    Standalone,
    /// git said something else; the claim says what git said.
    NotAnArchive,
}

fn read_only_archive(root: &Path, err: &str) -> ReadOnlyArchive {
    if !err.contains("Permission denied") && !err.contains("Read-only file system") {
        return ReadOnlyArchive::NotAnArchive;
    }
    // git named no git directory for this folder: nothing more can be said, so the claim says what git said.
    let Some((_, common)) = crate::vcs::common_of(root) else {
        return ReadOnlyArchive::NotAnArchive;
    };
    let living = common.parent().map(Path::to_path_buf).unwrap_or_else(|| common.clone());
    let same = match (std::fs::canonicalize(&living), std::fs::canonicalize(root)) {
        (Ok(a), Ok(b)) => a == b,
        _ => living == root,
    };
    if same {
        return ReadOnlyArchive::Standalone;
    }
    ReadOnlyArchive::Living(living)
}

fn config_write(git: &Git, root: &Path, wait: std::time::Duration, args: &[&str]) -> crate::git::Ran {
    let mut ran = git.run(root, args);
    let Some(lock) = config_lock_of(root) else { return ran };
    let started = std::time::Instant::now();
    while !ran.ok() && ran.err.contains("could not lock config file") && started.elapsed() < wait {
        std::thread::sleep(CONFIG_LOCK_POLL.min(wait - started.elapsed()));
        ran = git.run(root, args);
    }
    if ran.ok() || !ran.err.contains("could not lock config file") {
        return ran;
    }
    ran.err = format!(
        "{}; {} ({}), waited {}s of work.config_lock_wait_s {}s",
        ran.err.trim(),
        lock.display(),
        lock_age(&lock).unwrap_or_else(|| "its age UNKNOWN: it does not read".to_owned()),
        started.elapsed().as_secs(),
        wait.as_secs(),
    );
    ran
}

/// The checkout's `config.lock` as it stands, when git refused to take it. None: no lock, or the git directory does
/// not read, so nothing may be named.
fn config_lock_of(root: &Path) -> Option<PathBuf> {
    let (gitdir, common) = crate::vcs::common_of(root)?;
    [gitdir, common]
        .iter()
        .map(|dir| dir.join("config.lock"))
        .find(|lock| lock.is_file())
}

fn lock_age(lock: &Path) -> Option<String> {
    let at = std::fs::metadata(lock).and_then(|m| m.modified()).ok()?;
    let held = std::time::SystemTime::now().duration_since(at).unwrap_or_default().as_secs_f64();
    Some(format!("stood {}", crate::clock::ago(held)))
}

/// What a git run said when it did not read: git's own line, or its exit code when it said nothing.
pub(super) fn unread_why(ran: &crate::git::Ran) -> String {
    ran.err
        .lines()
        .next()
        .map(str::trim)
        .filter(|l| !l.is_empty())
        .map_or_else(|| format!("rc {}", ran.code), str::to_owned)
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
        "repair-remote" => repair_remote(tasks, settings, args, cwd),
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
        "repair-remote" => (&REPAIR_FLAGS, REPAIR_USAGE),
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
        let (dot_bytes, _) = fleetd_infra::fs::read_no_follow(&dot, 65_536, false).ok()?;
        let named = String::from_utf8(dot_bytes).ok()?;
        let gitdir = dir.join(named.trim().strip_prefix("gitdir:")?.trim());
        let (common_bytes, _) =
            fleetd_infra::fs::read_no_follow(&gitdir.join("commondir"), 65_536, false).ok()?;
        let common = String::from_utf8(common_bytes).ok()?;
        let common = std::fs::canonicalize(gitdir.join(common.trim())).ok()?;
        return match (common.file_name(), common.parent()) {
            (Some(n), Some(parent)) if n == ".git" => Some(parent.to_path_buf()),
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

#[allow(clippy::too_many_arguments)]
fn claim(
    tasks: &crate::Tasks,
    book: &Book,
    settings: &Settings,
    args: &[String],
    cwd: &str,
    caller: &Caller,
    caller_pid: Option<u32>,
    notes: &mut Vec<String>,
) -> Result<Vec<String>, Stop> {
    let (opts, pos) = parse("claim", args)?;
    let Some(path) = opts.get("--path") else {
        return claim_lane(tasks, book, settings, &opts, &pos, cwd, caller, caller_pid, notes);
    };
    if !pos.is_empty()
        || ["--task", "--whole", "--part", "--lease"]
            .iter()
            .any(|f| opts.contains_key(f))
    {
        return refused(
            "fab work claim: --path claims a shared-checkout path lease and takes no lane, --task, --whole, --part, or --lease; nothing claimed",
            2,
        );
    }
    if opts.contains_key("--because") {
        return refused(
            "fab work claim: --path claims a shared-checkout path lease and takes no --because; nothing claimed",
            2,
        );
    }
    let ttl = match opts.get("--ttl") {
        Some(text) => ttl_capped(text, settings.claim_ttl_max_s, notes)?,
        None => settings.lease_ttl_s,
    };
    let root = root_of(&opts, cwd)?;
    if let Some(stop) = engine_clone_refusal(tasks.root(), &root) {
        return Err(stop);
    }
    let seat = actor("claim", &opts, caller)?;
    let (res, token, norm) = path_resource(&root, path)?;
    book.change(|g: &mut Grants| {
        g.sweep();
        let mut foreign: Vec<(&str, &str, String)> = g
            .all_live()
            .filter(|(_, grant)| grant.get("holder").and_then(Value::as_str) != Some(seat))
            .filter_map(|(r, grant)| {
                let (tok, held) = r.strip_prefix("path:")?.split_once(':')?;
                (tok == token && overlaps(held, &norm)).then(|| (r, held, g.holder(grant)))
            })
            .collect();
        foreign.sort();
        if let Some((fres, fpath, who)) = foreign.first() {
            return refused(format!("fab work: {res} overlaps {fpath} ({fres}) held by {who}; wait for release or expiry"), 1);
        }
        let mut grant = g.live(&res).cloned().unwrap_or_default();
        if grant.is_empty() {
            let lease = fleetd_infra::crypto::random_bytes::<8>().map_err(|e| format!("urandom: {e}"))?;
            grant.insert("lease".into(), fleetd_infra::crypto::hex_encode(&lease).into());
            grant.insert("fence".into(), g.next_fence().into());
        }
        crate::custody::set_end(&mut grant, g.now, ttl)?;
        for (k, v) in [
            ("holder", json!(seat)),
            ("session", json!(caller.session_id)),
            ("ts", json!(crate::clock::iso(g.now))),
            ("repo", json!(root.join(".git").to_string_lossy())),
        ] {
            grant.insert(k.into(), v);
        }
        let lease = grant["lease"].as_str().unwrap_or_default().to_owned();
        g.rows.insert(res.clone(), Value::Object(grant));
        Ok((vec![format!("{res}\t{lease}\t{ttl}")], true))
    })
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

/// The guard (rules/shared_checkout.ts `remoteAddress`) refuses EVERY change of a shared remote address, including
/// the way back. This verb is the way back: it reads the address the project had from the records that hold it —
/// the landing engine's own clone (`<global>/land/<NAME>/.git/config`'s `remote.origin.url`) and the row of
/// `land.next.projects` whose `url` serves this checkout — and writes that one value back. It takes NO address from
/// the caller, so it can never point a checkout somewhere new: the caller names no address, only the checkout
/// (`--repo PATH`, else the cwd).
///
/// The records are read, then compared:
///   - No record holds the address, or the records hold two different ones: stop and say so, writing nothing. The
///     refusal names fleet-demohd-expert (the row's "when to ask").
///   - One address equal to the current: already right, write nothing.
///   - One address different: write it back (`git config remote.origin.url`), saying both.
///
/// The address is read raw from the records and compared raw, so two addresses that differ only in spelling (https
/// vs ssh) read as different and the record's own spelling is what goes back.
fn repair_remote(tasks: &crate::Tasks, settings: &Settings, args: &[String], cwd: &str) -> Result<Vec<String>, Stop> {
    let (opts, pos) = parse("repair-remote", args)?;
    if !pos.is_empty() {
        return refused(format!("fab work repair-remote: takes no positional words; nothing changed"), 2);
    }
    let start = start_path(&opts, cwd);
    let Some(root) = checkout_root(&start) else {
        return refused("fab work repair-remote: not inside a registered git repo (--repo PATH names one)", 2);
    };
    let git = Git { timeout: settings.git_timeout };
    // The checkout's current address, read raw: `answer_config_get` does not cache this form, so a write this verb
    // makes is read back fresh on the next call.
    let current = match git.run(&root, &["config", "--get", "remote.origin.url"]) {
        ran if ran.ok() => Some(ran.out.trim().to_owned()),
        ran => {
            if ran.err.contains("No such config") || ran.code == 1 {
                None
            } else {
                return refused(format!("fab work repair-remote: the checkout's remote.origin.url did not read ({}); nothing changed", unread_why(&ran)), 1);
            }
        }
    };
    let global = tasks.root();
    // The records that hold the address the project had.
    let records = record_addresses(global, &root);
    let (recorded, no_record_why) = match records {
        Ok(None) => (None, Some("no record of ours holds the address the project had".to_owned())),
        Ok(Some(addrs)) if addrs.is_empty() => (None, Some("no record of ours holds the address the project had".to_owned())),
        Ok(Some(mut addrs)) => {
            addrs.sort();
            addrs.dedup();
            match addrs.as_slice() {
                [one] => (Some(one.clone()), None),
                _ => (None, Some(format!(
                    "the records hold {} different addresses ({}); they disagree, so none is written back",
                    addrs.len(),
                    addrs.iter().map(|a| format!("{a:?}")).collect::<Vec<_>>().join(", ")
                ))),
            }
        }
        Err(why) => (None, Some(why)),
    };
    let Some(recorded) = recorded else {
        return refused(
            format!(
                "fab work repair-remote: {}; nothing changed. The address the project had is not in any record, so \
                 this verb cannot put it back. Ask fleet-demohd-expert: fleet dm fleet-demohd-expert -- <what happened>",
                no_record_why.unwrap_or_default()
            ),
            2,
        );
    };
    if let Some(current) = &current {
        if current == &recorded {
            return Ok(vec![format!("fab work repair-remote: already right; the checkout's remote.origin.url is {recorded:?}, nothing written")]);
        }
    }
    let dry = opts.contains_key("--dry-run");
    if dry {
        return Ok(vec![format!(
            "fab work repair-remote: --dry-run says it would write the recorded address {recorded:?} back \
             (the checkout's is {}), nothing changed",
            current.map(|c| format!("{c:?}")).unwrap_or_else(|| "none".to_owned())
        )]);
    }
    let ran = config_write(&git, &root, settings.config_lock_wait, &["config", "remote.origin.url", &recorded]);
    if !ran.ok() {
        return refused(format!("fab work repair-remote: the recorded address was not written back ({}); nothing changed", unread_why(&ran)), 1);
    }
    let was = current.map(|c| c).unwrap_or_else(|| "none".to_owned());
    Ok(vec![format!(
        "fab work repair-remote: wrote the recorded address {recorded:?} back; the checkout's was {was:?}. Both said: recorded {recorded:?}, was {was:?}"
    )])
}

/// The addresses the records hold for the checkout at `root`, or Err(why) when they read as nothing to compare.
/// Two records hold it: the landing engine's own clone (`<global>/land/<NAME>/.git/config`'s `remote.origin.url`,
/// written from the project row by fleetd-land's `stand_ready`), and the project's own row of `land.next.projects`.
/// Both are read raw; a record that does not read is not an address the verb acts on.
fn record_addresses(global: &Path, root: &Path) -> Result<Option<Vec<String>>, String> {
    let mut addrs = Vec::new();
    // The project name this checkout is, by the registry's path (the same map the landing door reads: fleetd-land's
    // `right.rs claims_in` matches a registry record's `path` to the checkout's common gitdir).
    let project = project_key_of(global, root);
    if let Some(name) = project {
        // The engine's own clone of the project, by its config file read directly (no git: fleetd-land does not read it).
        let clone_config = global.join("land").join(&name).join(".git").join("config");
        if let Some(addr) = config_get_of(&clone_config) {
            addrs.push(addr);
        }
        // This project's own row of land.next.projects, by its name only: the checkout's origin may be the turned one,
        // and a row found by it is the project it was turned to.
        let rows = land_rows(global);
        for row in rows.iter().filter_map(Value::as_str) {
            let Some((row_name, raw)) = row.split_once('=') else { continue };
            let Ok(doc) = serde_json::from_str::<Value>(raw.trim()) else { continue };
            let Some(url) = doc.get("url").and_then(Value::as_str).filter(|u| !u.is_empty()) else { continue };
            if row_name.trim() == name {
                addrs.push(url.to_owned());
            }
        }
    }
    Ok(Some(addrs))
}

/// The refusal names the project's registered folder when the registry gives one (`registry.json`'s `projects` row
/// whose KEY is the clone's directory name); when the registry gives no folder, it names no folder and says the
/// registry names none, so it never hands back the very path it just refused. `None` when the checkout is not the
/// engine's clone, so the claim goes on as today.
fn engine_clone_refusal(global: &Path, root: &Path) -> Option<Stop> {
    // The checkout's parent is `<global>/land` exactly when the checkout is `<global>/land/<PROJECT>`. Both sides are
    // canonicalized: `root` is already canonical (checkout_root), but `global` (the state root) is read as given, so a
    // state root reached through a symlink would otherwise mismatch and the guard would not fire.
    let parent = root.parent()?;
    let land = std::fs::canonicalize(global.join("land")).unwrap_or_else(|_| global.join("land"));
    let parent = std::fs::canonicalize(parent).unwrap_or_else(|_| parent.to_path_buf());
    if parent != land {
        return None;
    }
    let project = root.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
    let root_text = root.to_string_lossy().into_owned();
    match registry_path_of(global, &root) {
        Some(folder) => {
            let named = folder.display().to_string();
            Some(Stop::Refused(
                format!(
                    "fab work claim: {root_text} is the landing engine's own clone of {project}, not a checkout a lane is \
                     worked in; a room cut here would stand beside the engine's copy and read as no registered project's \
                     checkout. Claim the lane in the project's registered folder instead: `fab work claim <lane> --repo {named}`"
                ),
                2,
            ))
        }
        None => Some(Stop::Refused(
            format!(
                "fab work claim: the landing engine's own clone of {project} ({root_text}) is not a checkout a lane is \
                 worked in; a room cut here would stand beside the engine's copy and read as no registered project's \
                 checkout. The registry names no registered folder for {project}, so none is named here; claim the lane \
                 in the project's own checkout (`fab projects list` shows it), or register it first: \
                 `fleet projects add CHECKOUT --apply`"
            ),
            2,
        )),
    }
}

/// The registered folder of the project whose engine clone stands at `root` (`<global>/land/<PROJECT>`): the `path`
/// of the registry's `projects` row whose KEY is the project name (the clone's own directory name), read the same way
/// `project_key_of` reads (one registry record per checkout). None when the registry does not read or names no such
/// project.
fn registry_path_of(global: &Path, root: &Path) -> Option<PathBuf> {
    let registry = global.join("registry.json");
    let doc: Value = fleetd_infra::fs::shared_target(&registry)
        .and_then(|p| fleetd_infra::fs::read_regular(&p))
        .ok()
        .and_then(|b| fleetd_infra::json::decode(&b).ok())?;
    let project = root.file_name()?.to_string_lossy().into_owned();
    doc.get("projects")
        .and_then(Value::as_object)
        .and_then(|p| p.get(&project))
        .and_then(|r| r.get("path").and_then(Value::as_str))
        .map(PathBuf::from)
}

/// The project name the registry gives the checkout at `root` (its record's `path`), or None when the registry does
/// not read or names no such path. The same map the landing door reads (fleetd-land `right.rs`).
fn project_key_of(global: &Path, root: &Path) -> Option<String> {
    let registry = global.join("registry.json");
    let doc: Value = fleetd_infra::fs::shared_target(&registry)
        .and_then(|p| fleetd_infra::fs::read_regular(&p))
        .ok()
        .and_then(|b| fleetd_infra::json::decode(&b).ok())?;
    let root_text = root.to_str()?;
    doc.get("projects")
        .and_then(Value::as_object)
        .and_then(|p| p.iter().find(|(_, r)| r.get("path").and_then(Value::as_str) == Some(root_text)).map(|(k, _)| k.clone()))
}

/// The `url` of the `[remote "origin"]` section of a config file read directly, or None when the file does not read
/// or holds no origin url. Read raw, with no git process: the engine's clone config is read here by file, the way
/// fleetd-tasks reads every land record, so a write this verb makes is read back fresh on the next call.
fn config_get_of(path: &Path) -> Option<String> {
    let bytes = fleetd_infra::fs::read_regular(path).ok()?;
    let text = String::from_utf8_lossy(&bytes).into_owned();
    let mut in_remote = false;
    for line in text.lines() {
        let t = line.trim();
        if t.starts_with('[') {
            in_remote = t == "[remote \"origin\"]";
            continue;
        }
        if in_remote {
            // Inside [remote "origin"], the key is "url", not "remote.origin.url".
            if let Some((k, v)) = t.split_once('=') {
                if k.trim() == "url" {
                    let v = v.trim();
                    if !v.is_empty() {
                        return Some(v.to_owned());
                    }
                }
            }
        }
    }
    None
}

/// The rows of `land.next.projects`, this estate's own first, else the shipped one — the same read the landing door's
/// `catalog_trunk` makes (resident/lanefill/git.rs).
fn land_rows(global: &Path) -> Vec<Value> {
    let vals = crate::resident::values_arc(global);
    let own = vals.get("land.next.projects").and_then(Value::as_array);
    if let Some(arr) = own {
        return arr.clone();
    }
    fleetd_store::settings::catalog::Catalog::shipped_merged_arcs()
        .0
        .default_of("land.next.projects")
        .map(fleetd_store::settings::val::to_serde)
        .and_then(|v| v.as_array().cloned())
        .unwrap_or_default()
}

#[allow(clippy::too_many_arguments)] // the call's request and the readings it acts on
fn release(
    tasks: &crate::Tasks,
    book: &Book,
    settings: &Settings,
    args: &[String],
    cwd: &str,
    caller: &Caller,
    caller_pid: Option<u32>,
    panes: Panes,
) -> Result<Vec<String>, Stop> {
    let (opts, pos) = parse("release", args)?;
    if opts.contains_key("--old") {
        return old::release(tasks, settings, &opts, &pos, cwd, caller, panes);
    }
    if opts.contains_key("--tip") || opts.contains_key("--by") {
        return file_superseded(tasks, settings, &opts, &pos, cwd, caller);
    }
    let Some(path) = opts.get("--path") else {
        return release_lane(tasks, book, settings, &opts, &pos, cwd, caller, caller_pid, panes, false);
    };
    if !pos.is_empty()
        || ["--stale", "--park", "--superseded", "--generation"]
            .iter()
            .any(|f| opts.contains_key(f))
    {
        return refused(
            "fab work release: --path releases a shared-checkout path lease and takes no lane, --stale, --park, --superseded, or --generation; nothing released",
            2,
        );
    }
    let root = root_of(&opts, cwd)?;
    let seat = actor("release", &opts, caller)?;
    let (res, _, _) = path_resource(&root, path)?;
    book.change(|g: &mut Grants| {
        g.sweep();
        let Some(grant) = g.live(&res) else {
            return refused(format!("fab work: {res} is not claimed"), 1);
        };
        let holder = grant
            .get("holder")
            .and_then(Value::as_str)
            .unwrap_or("unknown");
        if holder != seat {
            return refused(
                format!("fab work: {res} stays held by {holder}; only its holder may release it"),
                1,
            );
        }
        if opts
            .get("--lease")
            .is_some_and(|l| grant.get("lease").and_then(Value::as_str) != Some(l))
        {
            return refused(
                format!("fab work: {res} stays held; release needs the granting lease id"),
                1,
            );
        }
        g.rows.remove(&res);
        Ok((vec![format!("fab work: {res} released")], true))
    })
}

const LANE_SHAPE: &str = "[A-Za-z0-9._-]{1,64}\\Z";
const LEASE_KEYS: [&str; 7] = [
    "fabLeaseGeneration",
    "fabLeaseHolder",
    "fabLeaseId",
    "fabLeaseFence",
    "fabLeaseEnds",
    "fabLeaseMove",
    "fabLeaseLeft",
];

fn lane_ok(word: &str) -> bool {
    (1..=64).contains(&word.len())
        && word
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"._-".contains(&b))
}

fn shape_refusal(pos: &[String], opts: &Opts) -> String {
    let trap = if opts.contains_key("--part") || opts.contains_key("--whole") {
        "`--part`/`--whole` are booleans and take no value, so `--part 1` reads as the lane `--part` and `1` as a second word; "
    } else {
        ""
    };
    match pos {
        [] => format!("fab work claim: names no lane; nothing claimed. It takes exactly ONE bare lane matching {LANE_SHAPE} (no `lane/` prefix); {trap}run `fab work claim <lane>`"),
        [word] => {
            let expect = match word.strip_prefix("lane/").filter(|w| lane_ok(w)) {
                Some(bare) => format!("the bare lane {} - `lane/{bare}` is the BRANCH the claim derives for it, not the word it takes", repr(bare)),
                None => format!("one bare lane matching {LANE_SHAPE}, no `lane/` prefix"),
            };
            format!("fab work claim: {} is not a lane name; nothing claimed. It takes {expect}", repr(word))
        }
        many => format!(
            "fab work claim: takes one lane, got {} ({}); nothing claimed. The first is the lane and the rest are stray words; {trap}one bare lane matching {LANE_SHAPE}, no `lane/` prefix",
            many.len(),
            many.iter().map(|w| repr(w)).collect::<Vec<_>>().join(", ")
        ),
    }
}

fn repr(word: &str) -> String {
    crate::text::repr(word)
}

fn binding(
    grant: &Grant,
    seat: &str,
    lease: Option<&str>,
    session: Option<&str>,
) -> Option<String> {
    let word = |k: &str| grant.get(k).and_then(Value::as_str);
    let lease_ok = !lease.is_none_or(str::is_empty) && word("lease") == lease;
    // The holder is asked FIRST, because it is the answer that decides whether a missing lease is allowed:
    // `fab work release LANE` works on the name alone when the seat releases its OWN lane, and never for
    // another seat. A seat that does NOT hold the grant still needs the lease first so the refusal does not
    // name the holder without checking what the caller presented. When a lease id IS presented (e.g.
    // `release --lease WRONG` or `give_back` rolling back a specific token), it must still match.
    if word("holder") != Some(seat) {
        if !lease_ok {
            return Some("the granting lease id".into());
        }
        return Some(format!(
            "the holding seat ({})",
            word("holder").unwrap_or("None")
        ));
    }
    if lease.is_some() && !lease_ok {
        return Some("the granting lease id".into());
    }
    match (word("session"), session) {
        (Some(held), Some(now)) if !held.is_empty() && held != now => {
            Some("the granting session".into())
        }
        _ => None,
    }
}

/// One registered worktree: its path, branch and lock reason.
struct Room {
    path: String,
    admin: PathBuf,
    branch: Option<String>,
    head: Option<String>,
    locked: Option<String>,
}

/// Whether the lane's folder is gone while git still has it on record (removed by hand). Its parent must stand: a disk
/// that is not mounted is not a folder somebody removed.
fn folder_gone(room: &Room, branch: &str) -> bool {
    let path = Path::new(&room.path);
    room.branch.as_deref() == Some(&format!("refs/heads/{branch}"))
        && crate::retire::absent(path)
        && path.parent().is_some_and(Path::is_dir)
}

/// Read a small regular worktree metadata file without following symlinks.
fn read_wt_meta(path: &Path) -> Result<Option<String>, Stop> {
    match fleetd_infra::fs::read_no_follow(path, 4096, false) {
        Ok((bytes, false)) => String::from_utf8(bytes)
            .map(Some)
            .map_err(|e| Stop::Refused(format!("fab work: the worktree registry is UNKNOWN ({e}); nothing changed"), 1)),
        Ok((_, true)) => refused(
            format!("fab work: the worktree registry is UNKNOWN ({} exceeds 4096 bytes); nothing changed", path.display()),
            1,
        ),
        Err(e) if matches!(e.kind(), std::io::ErrorKind::NotFound | std::io::ErrorKind::NotADirectory) => Ok(None),
        Err(e) => refused(
            format!("fab work: the worktree registry is UNKNOWN ({}); nothing changed", crate::text::strerror(&e)),
            1,
        ),
    }
}

/// Read ONLY one worktree's admin dir (`<common>/worktrees/<id>`) without scanning any other worktree.
fn read_room_admin(git: &Git, root: &Path, admin: &Path, path_str: &str) -> Result<Room, Stop> {
    let head_body = read_wt_meta(&admin.join("HEAD"))?
        .ok_or_else(|| Stop::Refused(format!("fab work: the worktree registry is UNKNOWN ({}/HEAD missing); nothing changed", admin.display()), 1))?;
    let head_line = head_body.trim();
    let (branch, head) = if let Some(rest) = head_line.strip_prefix("ref:") {
        let target = rest.trim().to_owned();
        let sha = fleetd_infra::revlist_cache::resolve_ref_sha_no_spawn(root, &target)
            .or_else(|| {
                let ran = git.run(root, &["rev-parse", "--verify", "-q", "--end-of-options", &target]);
                ran.ok().then_some(ran.out).filter(|s| !s.is_empty())
            });
        (Some(target), sha)
    } else if !head_line.is_empty() {
        (None, Some(head_line.to_owned()))
    } else {
        (None, None)
    };
    let locked = read_wt_meta(&admin.join("locked"))?.map(|body| {
        let trimmed = body.trim();
        if trimmed.is_empty() {
            "locked".to_owned()
        } else {
            trimmed.to_owned()
        }
    });
    Ok(Room {
        path: path_str.to_owned(),
        admin: admin.to_path_buf(),
        branch,
        head,
        locked,
    })
}

/// Verify `<admin>/gitdir` points back to `<cand>/.git`.
fn admin_matches_dot_git(admin: &Path, dot_git: &Path) -> Result<bool, Stop> {
    let Some(back) = read_wt_meta(&admin.join("gitdir"))? else {
        return Ok(false);
    };
    let back_path = Path::new(back.trim());
    if back_path == dot_git {
        return Ok(true);
    }
    match (
        back_path.parent().and_then(|p| std::fs::canonicalize(p).ok()),
        dot_git.parent().and_then(|p| std::fs::canonicalize(p).ok()),
    ) {
        (Some(a), Some(b)) => Ok(a == b && back_path.file_name() == dot_git.file_name()),
        _ => Ok(false),
    }
}

/// Direct O(1) lookup of a single lane worktree at `path_str` — reads ONLY that lane's `.git` link and admin dir
/// under `<common>/worktrees/`, never spawning `git worktree list` or scanning unrelated worktrees.
fn room_at_path(git: &Git, root: &Path, common: &Path, lane: &str, path_str: &str) -> Result<Option<Room>, Stop> {
    let cand = Path::new(path_str);
    let dot_git = cand.join(".git");
    let worktrees_dir = common.join("worktrees");

    // Fast path: live worktree directory with a regular `.git` link file.
    if std::fs::symlink_metadata(&dot_git).is_ok_and(|m| m.is_file()) {
        if let Some(body) = read_wt_meta(&dot_git)? {
            if let Some(raw) = body.trim().strip_prefix("gitdir:").map(str::trim) {
                let resolved = if Path::new(raw).is_absolute() {
                    PathBuf::from(raw)
                } else {
                    cand.join(raw)
                };
                if let (Ok(admin_real), Ok(wt_dir_real)) =
                    (std::fs::canonicalize(&resolved), std::fs::canonicalize(&worktrees_dir))
                {
                    if admin_real.parent() == Some(wt_dir_real.as_path())
                        && std::fs::symlink_metadata(&admin_real).is_ok_and(|m| m.is_dir())
                        && admin_matches_dot_git(&admin_real, &dot_git)?
                    {
                        return Ok(Some(read_room_admin(git, root, &admin_real, path_str)?));
                    }
                }
            }
        }
        return Ok(None);
    }

    // Prunable / removed-directory fallback: check ONLY this lane's own admin dir names (O(1), never read_dir).
    for suffix in 0u8..=9 {
        let id = if suffix == 0 {
            lane.to_owned()
        } else {
            format!("{lane}{suffix}")
        };
        let admin = worktrees_dir.join(&id);
        if std::fs::symlink_metadata(&admin).is_ok_and(|m| m.is_dir()) && admin_matches_dot_git(&admin, &dot_git)? {
            return Ok(Some(read_room_admin(git, root, &admin, path_str)?));
        }
    }
    Ok(None)
}

/// The words every wrong-branch refusal carries: the lane-fill pass reads them to skip that row and name the folder.
pub(crate) const OFF_LANE: &str = ", not the lease branch lane/";

fn back_on_lane(settings: &Settings, git: &Git, book: &Book, root: &Path, lane: &str, seat: &str, notes: &mut Vec<String>) -> Result<(), Stop> {
    let (path, Some(room)) = room_of(git, root, lane, true)? else { return Ok(()) };
    let want = format!("lane/{lane}");
    let Some(other) = room.branch.as_deref().and_then(|b| b.strip_prefix("refs/heads/")).filter(|b| *b != want) else { return Ok(()) };
    let token = root.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
    let grants = book.read()?;
    let anothers = [lane, other.strip_prefix("lane/").unwrap_or(other)].iter().any(|name| {
        grants.live(&format!("worktree:{token}:{name}")).is_some_and(|g| g.get("holder").and_then(Value::as_str) != Some(seat))
    });
    if anothers || !matches!(crate::retire::occupants(Path::new(&path)), Ok(None)) || dirty_of(git, &path).kept() {
        return Ok(());
    }
    let Ok((trunk_ref, _)) = trunk_here(settings, git, root) else { return Ok(()) };
    if !git.run(Path::new(&path), &["merge-base", "--is-ancestor", "HEAD", &trunk_ref]).ok() {
        return Ok(());
    }
    let claim = How { env: &[("FAB_WORK_CLAIM", "1")], ..How::default() };
    let moved = git.call(Path::new(&path), &["checkout", "--no-guess", "--no-overwrite-ignore", &want, "--"], claim);
    if moved.ok() {
        notes.push(format!("fab work: NOTE room {path} stood on {other}, clean, its HEAD on main and nobody in it: switched back to {want} by itself; {other} is kept"));
    }
    Ok(())
}

fn off_lane(room: &Room, lane: &str) -> String {
    format!(
        "holds {}{OFF_LANE}{lane}{}",
        room.branch.as_deref().unwrap_or("a detached HEAD"),
        room.head
            .as_deref()
            .map(|h| format!(" (HEAD at {})", crate::text::cut(h, 12)))
            .unwrap_or_default()
    )
}

fn switch_back(path: &str, lane: &str) -> String {
    format!("git -C {path} switch lane/{lane}")
}

/// The registered room that has `lane/<lane>` checked out, wherever its folder is: git lets one room at a time hold a
/// branch. Reads each registry record's HEAD and no room.
fn room_by_branch(git: &Git, root: &Path, common: &Path, lane: &str) -> Result<Option<Room>, Stop> {
    let want = format!("ref: refs/heads/lane/{lane}");
    let entries = match std::fs::read_dir(common.join("worktrees")) {
        Ok(entries) => entries,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return refused(format!("fab work: the worktree registry is UNKNOWN ({}); nothing changed", crate::text::strerror(&e)), 1),
    };
    for entry in entries {
        let admin = entry.map_err(|e| Stop::Refused(format!("fab work: the worktree registry is UNKNOWN ({}); nothing changed", crate::text::strerror(&e)), 1))?.path();
        if read_wt_meta(&admin.join("HEAD"))?.is_none_or(|head| head.trim() != want) {
            continue;
        }
        let back = read_wt_meta(&admin.join("gitdir"))?.unwrap_or_default();
        let Some(path) = Path::new(back.trim()).parent().filter(|p| p.is_absolute() && p.is_dir()) else { continue };
        let path = path.to_string_lossy().into_owned();
        return room_at_path(git, root, common, lane, &path);
    }
    Ok(None)
}

fn room_of(git: &Git, root: &Path, lane: &str, held: bool) -> Result<(String, Option<Room>), Stop> {
    let Some((_, common)) = crate::vcs::common_of(root) else {
        return refused(
            "fab work: the worktree registry is UNKNOWN (checkout git directory unreadable); nothing changed",
            1,
        );
    };
    let base = format!("{}-wt", root.display());
    for cand in [format!("{base}/{lane}"), format!("{base}/seats/{lane}")] {
        let Some(room) = room_at_path(git, root, &common, lane, &cand)? else {
            continue;
        };
        let path = room.path.clone();
        if room.branch.as_deref() != Some(&format!("refs/heads/lane/{lane}")) && !held {
            return refused(
                format!(
                    "fab work: room {path} {}; nothing claimed. If it is this lane's room, put it back on its lane (commit its work first): {}, then claim again",
                    off_lane(&room, lane),
                    switch_back(&path, lane)
                ),
                1,
            );
        }
        return Ok((path, Some(room)));
    }
    if let Some(room) = room_by_branch(git, root, &common, lane)? {
        return Ok((room.path.clone(), Some(room)));
    }
    Ok((format!("{base}/{lane}"), None))
}

/// What a refusal says while another read is at the repository: nothing was decided, the next ask may go through.
const BUSY: &str = "holds the kept git answers";

fn board_busy(held_by: &str) -> String {
    format!("{held_by} {BUSY} past {}ms; ask again", crate::settings::BOARD_WARM_WAIT.as_millis())
}

/// `f` over the repository as the board reads it, through the resident's kept answers (one per duty).
fn with_repo<T>(resident: &mut crate::board::Resident, st: &Settings, git: &Git, root: &Path, f: impl FnOnce(&mut crate::vcs::Repo) -> T) -> Result<T, String> {
    let (_, common) = crate::vcs::common_of(root).ok_or("the checkout's git directory does not read")?;
    let b = &st.board;
    let caps = crate::vcs::CAPS;
    let walk = Git { timeout: b.walk_timeout };
    let mut repo = crate::vcs::Repo::new(resident.kept(st), git, &walk, root.to_path_buf(), common, caps, b.watch_max);
    Ok(f(&mut repo))
}

/// O(log N) loose-or-packed ref resolution via `revlist_cache` without opening `.git/config`, falling back to
/// `git rev-parse` when loose/packed state is uncertain or when a test overrides the git binary.
fn resolve_ref_fast(git: &Git, root: &Path, full_ref: &str) -> Option<String> {
    if !crate::git::has_git_bin_override() {
        if let Some(sha) = fleetd_infra::revlist_cache::resolve_ref_sha_no_spawn(root, full_ref) {
            return Some(sha);
        }
        if let Some((_, common)) = crate::vcs::common_of(root) {
            let loose_missing = matches!(
                std::fs::symlink_metadata(common.join(full_ref)),
                Err(e) if e.kind() == std::io::ErrorKind::NotFound
            );
            if loose_missing {
                use fleetd_infra::revlist_cache::{lookup_packed_ref_status, PackedRefStatus};
                if matches!(
                    lookup_packed_ref_status(&common, full_ref),
                    PackedRefStatus::Absent | PackedRefStatus::Missing
                ) {
                    return None;
                }
            }
        }
    }
    let ran = git.run(root, &["rev-parse", "--verify", "-q", "--end-of-options", full_ref]);
    ran.ok().then_some(ran.out).filter(|s| !s.is_empty())
}

/// The trunk a new room is cut from: reads ONLY this repository's trunk declaration/refs directly via `Kept::direct` (in-process `gitfiles` with live git fallback), never acquiring `tasks.board`'s shared resident lock or waiting on a `work.list` refill.
#[cfg(test)]
fn trunk(_tasks: &crate::Tasks, st: &Settings, git: &Git, root: &Path, lane: &str) -> Result<String, String> {
    trunk_with_ref(_tasks, st, git, root, lane, None)
}

fn trunk_with_ref(
    _tasks: &crate::Tasks,
    st: &Settings,
    git: &Git,
    root: &Path,
    lane: &str,
    pre_ref: Option<Result<String, String>>,
) -> Result<String, String> {
    let reference = match pre_ref {
        Some(res) => res?,
        None => {
            let (_, common) = crate::vcs::common_of(root)
                .ok_or("the checkout's git directory does not read, so a fresh room has no base")?;
            let mut kept = crate::kept::Kept::direct(st.board.git_file_bytes);
            let b = &st.board;
            let caps = crate::vcs::CAPS;
            let walk = Git { timeout: b.walk_timeout };
            let mut repo = crate::vcs::Repo::new(&mut kept, git, &walk, root.to_path_buf(), common, caps, 0);
            repo.trunk_read(false)?.0
        }
    };
    if reference.is_empty() {
        return Err("the trunk does not resolve here, so a fresh room has no base".into());
    }
    let full = crate::vcs::trunk_ref_full(&reference)
        .filter(|r| valid_full_ref(r))
        .ok_or_else(|| format!("fab work claim: the trunk {reference} names an unsafe remote or branch; nothing claimed."))?;
    let at = crate::vcs::shlex_quote(&root.display().to_string());
    let qlane = crate::vcs::shlex_quote(lane);
    if let Some(rest) = full.strip_prefix("refs/remotes/") {
        let (remote, branch) = rest.split_once('/').ok_or_else(|| {
            format!("fab work claim: the trunk {reference} names an unsafe remote or branch; nothing claimed.")
        })?;
        let spec = format!("+refs/heads/{branch}:{full}");
        let held = || fleetd_infra::revlist_cache::resolve_ref_sha_no_spawn(root, &full);
        let before = held();
        let fetch = || {
            let ran = git.run_remote(root, &["fetch", "--quiet", "--end-of-options", remote, &spec]);
            if ran.ok() { Ok(()) } else if ran.err.trim().is_empty() { Err(format!("rc {}", ran.code)) } else { Err(ran.err) }
        };
        if let Err(said) = fleetd_infra::trunk::past_other_fetches(fetch, || held() != before, None) {
            let first = said.lines().next().map(str::trim).unwrap_or_default();
            if said.contains("couldn't find remote ref") {
                return Err(format!(
                    "fab work claim: remote {remote} has no branch {branch} ({first}), so the trunk {reference} cannot be fetched; nothing claimed. Next: cut from a commit here (`fab work claim {qlane} --at <sha> --repo {at}`), or set this repository's trunk (`git -C {at} config --local fab.trunkRef refs/heads/<branch>`, and `fab.trunkRemote <remote>|.` if not on {remote})"
                ));
            }
            if !git.run(root, &["config", "--get", &format!("remote.{remote}.url")]).ok() {
                return Err(format!(
                    "fab work claim: remote {remote} is not configured here ({first}), so the trunk {reference} cannot be fetched; nothing claimed. Next: cut from a commit here (`fab work claim {qlane} --at <sha> --repo {at}`), or set this repository's trunk (`git -C {at} config --local fab.trunkRemote <remote>` and `fab.trunkRef refs/heads/<branch>`)"
                ));
            }
            return Err(format!("fab work claim: the trunk {reference} could not be fetched ({first}), and a room cut from this checkout's last fetch may be behind the trunk; nothing claimed. Next: git fetch {remote}"));
        }
    }
    // Fetched above: resolve the exact trunk ref directly via loose/packed-refs without re-reading unsettled `.git/config`.
    if !crate::git::has_git_bin_override() {
        if let Some(sha) = fleetd_infra::revlist_cache::resolve_ref_sha_no_spawn(root, &full).filter(|s| oid(s)) {
            return Ok(sha);
        }
    }
    if let Some(start) = fleetd_infra::trunk::start_from(root, None)?.filter(|t| t.name == full && oid(&t.sha)) {
        return Ok(start.sha);
    }
    let proved = git.run(root, &["rev-parse", "--verify", "-q", "--end-of-options", &format!("{full}^{{commit}}")]);
    if !proved.ok() || !oid(&proved.out) {
        return Err(format!(
            "fab work claim: the trunk {reference} ({full}) did not resolve to a commit; nothing claimed. Next: cut from a commit here (`fab work claim {qlane} --at <sha> --repo {at}`), or set this repository's trunk (`git -C {at} config --local fab.trunkRef refs/heads/<branch>`)"
        ));
    }
    Ok(proved.out)
}

fn occupied_claim(
    occupied: Result<(Option<String>, bool), Keep>,
    holder: Option<&str>,
    seat: &str,
    path: &str,
    lane: &str,
) -> Result<Option<String>, String> {
    let (held, own_only) = occupied.map_err(|_| format!("fab work: occupancy of {path} is UNKNOWN (process census unreadable); nothing claimed"))?;
    let Some(held) = held else { return Ok(None) };
    if holder == Some(seat) {
        return Ok(Some(format!(
            "fab work: NOTE room {path} is OCCUPIED by live work ({held}); as its own recorded holder you may take it back, but if any of that work is not yours, stop and sort it out"
        )));
    }
    if holder.is_none() && own_only {
        return Ok(Some(format!(
            "fab work: NOTE room {path} is OCCUPIED by live work ({held}); the lane records no holder, and every pid in it runs in your own agent program, so this claim stands on its own work; if any of that work is not yours, stop and sort it out"
        )));
    }
    if holder != Some(seat) {
        return Err(format!(
            "fab work: room {path} is OCCUPIED by live work ({held}) and this lane's last recorded holder is {}, not you; claiming it is how two seats come to hold one lane. Nothing claimed: {} finishes or moves out of the room, then `fab work claim {lane}` re-opens it",
            holder.unwrap_or("UNKNOWN"),
            holder.unwrap_or("its holder"),
        ));
    }
    unreachable!("holder is Some(seat) above, or holder is None and own_only above")
}

/// Why a lease of `seat` leaves shut the files a write grant keeps for `id` (rules/file_write.ts `claimedTask`), or
/// None: they open for who may move the task (`handoff::may_move`), so a claim that only names another seat's task
/// opens nothing.
fn task_shut(tasks: &crate::Tasks, settings: &Settings, id: &str, seat: &str) -> Option<String> {
    let row = match tasks.row(id) {
        Ok(Some(row)) => row,
        Ok(None) => return Some(format!("No task {id} is recorded, so this lane's claim opens no file a grant keeps for it. Claim the lane for a task you own: `fab work claim LANE --task task/N`.")),
        Err(why) => return Some(format!("{id} did not read when this lane was claimed ({why}), so the claim opens no file a grant keeps for it. Claim the lane again: `fab work claim LANE --task {id}`.")),
    };
    if crate::handoff::may_move(tasks.root(), settings, &row, seat) {
        return None;
    }
    let owner = Some(crate::record::owner_of(&row)).filter(|o| !o.is_empty()).unwrap_or("nobody");
    Some(format!("{id} was owned by {owner} when {seat} claimed this lane, so the claim opens no file a grant keeps for it. Its owner, its project's lead or the integrator may open them: one of them runs `fab task handoff {id} {seat}`, and {seat} claims the lane again."))
}

/// The first remote (name, address) whose address is this repository: its folder, its `.git`, a linked room of it,
/// or a path that resolves to the same common git directory. A fetch from it copies our own branches under a second
/// name that then stands still. One git call reads every address; the paths are compared from the filesystem.
fn own_remote(git: &Git, root: &Path, session: Option<&crate::gitfiles::Session>) -> Option<(String, String)> {
    let (_, common) = crate::vcs::common_of(root)?;
    let read = session
        .and_then(|s| s.answer_config_get(&["config", "-z", "--get-regexp", r"^remote\..*\.url$"], How::default()))
        .unwrap_or_else(|| git.run(root, &["config", "-z", "--get-regexp", r"^remote\..*\.url$"]));
    read.out.split('\0').find_map(|entry| {
        let (key, url) = entry.split_once('\n')?;
        let at = root.join(url.strip_prefix("file://").unwrap_or(url));
        let theirs = crate::vcs::common_of(&at).map(|(_, common)| common).or_else(|| std::fs::canonicalize(&at).ok())?;
        let name = key.strip_prefix("remote.")?.strip_suffix(".url")?;
        (theirs == common).then(|| (name.to_owned(), url.to_owned()))
    })
}

/// Resolve the repository's trunk reference from an already-open `gitfiles::Session` before `claim_lane` writes
/// `.git/config` (avoiding post-write unsettled re-reads of a large `.git/config`).
fn pre_read_trunk_ref(session: &crate::gitfiles::Session, root: &Path) -> Option<Result<String, String>> {
    let listed = session.answer(&["config", "--local", "-z", "--list"], How { raw: true, unset: &crate::vcs::SELECTION_ENV, ..How::default() })?;
    if !listed.ok() {
        return None;
    }
    let mut vals: std::collections::HashMap<String, Vec<String>> = std::collections::HashMap::new();
    for rec in listed.out.split('\0').filter(|r| !r.is_empty()) {
        let (k, v) = rec.split_once('\n').unwrap_or((rec, ""));
        vals.entry(k.to_ascii_lowercase()).or_default().push(v.to_owned());
    }
    let pick = |k: &str| -> Result<Option<String>, String> {
        match vals.get(k) {
            None => Ok(None),
            Some(v) if v.len() == 1 => Ok(Some(v[0].trim().to_owned())),
            Some(v) => Err(format!("the trunk declaration could not be read ({k} is ambiguous: it holds {} values)", v.len())),
        }
    };
    let (ref_k, rem_k) = if vals.contains_key("fab.trunkref") || vals.contains_key("fab.trunkremote") {
        ("fab.trunkref", "fab.trunkremote")
    } else if vals.contains_key("fleet.trunkref") || vals.contains_key("fleet.trunkremote") {
        ("fleet.trunkref", "fleet.trunkremote")
    } else {
        return None;
    };
    let reference = match pick(ref_k) { Ok(v) => v, Err(e) => return Some(Err(e)) };
    let remote = match pick(rem_k) { Ok(v) => v, Err(e) => return Some(Err(e)) };
    if reference.as_deref().is_none_or(str::is_empty) && remote.is_none() {
        return None;
    }
    let (mut branch, mut named) = (None, None);
    if let Some(r) = reference.as_deref().filter(|r| !r.is_empty()) {
        if let Some(b) = r.strip_prefix("refs/heads/") {
            branch = Some(b.to_owned());
        } else if let Some(rest) = r.strip_prefix("refs/remotes/") {
            let (n, b) = rest.split_once('/').unwrap_or((rest, ""));
            named = Some(n.to_owned());
            branch = Some(b.to_owned());
        } else if !r.contains('/') && !r.starts_with("refs") {
            branch = Some(r.to_owned());
        }
        let ok = branch.as_deref().is_some_and(|b| !b.is_empty() && crate::gitfiles::refname_ok(format!("refs/heads/{b}").as_bytes()));
        if !ok {
            return Some(Err(format!("fab.trunkRef {} names no branch (want refs/heads/BRANCH)", repr(r))));
        }
    }
    let remote = remote.map(|r| if r.is_empty() || r == "." { ".".to_owned() } else { r }).or(named).unwrap_or_else(|| "origin".into());
    let branch = match branch {
        Some(b) => b,
        None => {
            if fleetd_infra::revlist_cache::resolve_ref_sha_no_spawn(root, "refs/heads/main").is_some() {
                "main".into()
            } else {
                return None;
            }
        }
    };
    if remote == "." {
        return Some(Ok(format!("refs/heads/{branch}")));
    }
    let tracking = format!("refs/remotes/{remote}/{branch}");
    let rest = format!("{remote}/{branch}");
    let out = if crate::vcs::trunk_ref_full(&rest).as_deref() == Some(tracking.as_str()) {
        rest
    } else {
        format!("remotes/{rest}")
    };
    Some(Ok(out))
}

#[allow(clippy::too_many_arguments)] // the verb's request (opts, words, cwd, caller, notes) beside the duty it reads
fn claim_lane(
    tasks: &crate::Tasks,
    book: &Book,
    settings: &Settings,
    opts: &Opts,
    pos: &[String],
    cwd: &str,
    caller: &Caller,
    caller_pid: Option<u32>,
    notes: &mut Vec<String>,
) -> Result<Vec<String>, Stop> {
    if pos.len() != 1 || pos[0].starts_with('-') {
        return refused(shape_refusal(pos, opts), 2);
    }
    // `lane/NAME` is the branch the claim derives for NAME; everywhere else fleet prints lanes with that
    // prefix, so a caller who copies it is met here by taking the name without it, not refused.
    let lane = match pos[0].strip_prefix("lane/") {
        Some(bare) if lane_ok(bare) => bare,
        _ if lane_ok(&pos[0]) => pos[0].as_str(),
        _ => return refused(shape_refusal(pos, opts), 2),
    };
    let (whole, part) = (opts.contains_key("--whole"), opts.contains_key("--part"));
    if lane.bytes().all(|b| b.is_ascii_digit()) && (whole || part) {
        return refused(format!("fab work claim: {} reads as the LANE, not a value for --part/--whole (both are booleans that take none); nothing claimed. Name the lane first: fab work claim <lane> --task task/N --part. A lane literally named {} is claimed with --task alone, no --part/--whole", repr(lane), repr(lane)), 2);
    }
    let ttl = match opts.get("--ttl") {
        Some(text) => ttl_capped(text, settings.claim_ttl_max_s, notes)?,
        None => settings.lease_ttl_s,
    };
    if (whole || part) && opts.get("--task").is_none() || whole && part {
        return refused("fab work claim: --whole or --part (one of them) goes with --task ID; nothing claimed", 2);
    }
    let task: Option<String> = match opts.get("--task") {
        None => None,
        Some(token) => Some(resolve_task(tasks, cwd, caller, token)?),
    };
    let because = match opts.get("--because") {
        None => None,
        Some(reason) => {
            if !reason.chars().any(char::is_alphanumeric) {
                return refused("fab work claim: --because needs a reason in words; nothing claimed", 2);
            }
            Some(reason.split_whitespace().collect::<Vec<_>>().join(" "))
        }
    };
    let root = root_of(opts, cwd)?;
    if let Some(stop) = engine_clone_refusal(tasks.root(), &root) {
        return Err(stop);
    }
    if let Some(task) = task.as_deref().filter(|_| !opts.contains_key("--repo") && !opts.contains_key("--lease")) {
        notes.extend(task_elsewhere(tasks, settings, &root, &start_path(opts, cwd), lane, task));
    }
    let seat = actor("claim", opts, caller)?;
    if !opts.contains_key("--lease") {
        notes.extend(sibling_live_lanes(tasks, book, settings, &root, lane, task.as_deref(), seat));
        notes.extend(being_built(settings, &root, lane, task.as_deref(), seat));
    }
    // `--at SHA` cuts the room from a commit that is not the trunk's tip, so a seat standing on another tip needs no
    // `git reset --hard`. Read before any room, lane record or grant is touched.
    let at = match opts.get("--at") {
        None => None,
        Some(sha) => {
            let git = Git { timeout: settings.git_timeout };
            let kind = git.run(&root, &["cat-file", "-t", "--end-of-options", sha]);
            let typed = kind.out.trim().to_owned();
            if typed != "commit" {
                let why = if kind.ok() {
                    format!("is a {typed}, not a commit")
                } else {
                    let first = kind.err.lines().next().map(str::trim).filter(|l| !l.is_empty()).map_or_else(
                        || format!("rc {}", kind.code),
                        str::to_owned,
                    );
                    format!("is not a commit ({first})")
                };
                return refused(
                    format!("fab work claim: --at {sha} {why}; nothing claimed. A room is cut from a commit, so name one this repository holds (`git rev-parse <ref>` proves it)"),
                    2,
                );
            }
            let branch = format!("lane/{lane}");
            let room_path = format!("{}-wt/{lane}", root.display());
            // The lane's own branch or room, as every other arm of the claim reads it: an arm that asks a narrower
            // question lets `--at` cut a second room onto the lane the claim's own later arm refuses.
            if room_of(&git, &root, lane, false).is_ok_and(|(_, room)| room.is_some())
                || git.run(&root, &["rev-parse", "--verify", "-q", "--end-of-options", &format!("refs/heads/{branch}")]).ok()
                || !crate::gone::went(Path::new(&room_path))
            {
                return refused(
                    format!("fab work claim: --at {sha} cuts a NEW room, and {branch} (or its room {room_path}) already exists: nothing claimed. `--at` never moves a lane that stands: put the commit on a branch of your own (`git switch -c NEW {sha}` in a room you hold), or claim the lane you already hold with `fab work claim {lane}`"),
                    2,
                );
            }
            let resolved = git.run(&root, &["rev-parse", "--verify", "-q", "--end-of-options", &format!("{sha}^{{commit}}")]);
            if !resolved.ok() || !oid(resolved.out.trim()) {
                return refused(
                    format!("fab work claim: --at {sha} did not resolve to a commit; nothing claimed. A room is cut from a commit, so name one this repository holds (`git rev-parse <ref>` proves it)"),
                    2,
                );
            }
            Some(resolved.out.trim().to_owned())
        }
    };
    let token_of = root
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_default();
    let res = format!("worktree:{token_of}:{lane}");
    let branch = format!("lane/{lane}");
    let git = Git {
        timeout: settings.git_timeout,
    };
    let presented = opts.get("--lease").map(String::as_str);
    let mut renewal = false;
    if let Some(lease) = presented {
        // The renewal arm extends the grant it names and nothing else; read before any room or grant is touched.
        let g = book.read()?;
        match g.live(&res) {
            Some(mine) if mine.get("lease").and_then(Value::as_str) == Some(lease) => {
                renewal = true;
                let holder = mine.get("holder").and_then(Value::as_str).unwrap_or("None");
                if holder != seat {
                    return refused(format!("fab work claim: --lease {lease} is {holder}'s live lease on {res}, not yours; nothing claimed. Only its holder renews it (`fab work list` reprints your own lease ids); claim a lane of your own with `fab work claim <lane>`"), 1);
                }
            }
            Some(mine) => {
                let holder = mine.get("holder").and_then(Value::as_str).unwrap_or("None");
                let whose = if holder == seat {
                    " (yours)".to_owned()
                } else {
                    format!(" (held by {holder})")
                };
                return refused(format!("fab work claim: {res} already holds a live lease {}{whose}, not --lease {lease}; nothing claimed. `fab work list` reprints the id that renews it", mine.get("lease").and_then(Value::as_str).unwrap_or("None")), 2);
            }
            None if !g
                .all_live()
                .any(|(_, v)| v.get("lease").and_then(Value::as_str) == Some(lease)) =>
            {
                return refused(format!("fab work claim: --lease {lease} names no live lease; nothing claimed. A lease id renews the grant it names and never mints a new one, so a mistyped id or one whose TTL passed is not a claim. Claim fresh with `fab work claim {lane}` (no --lease), or see your own live leases with `fab work list`"), 2);
            }
            None => {}
        }
    }
    let pre_session = crate::gitfiles::open_session(&root, settings.board.git_file_bytes);
    let pre_cfg_path = crate::vcs::common_of(&root).map(|(_, c)| c.join("config"));
    let pre_cfg_stamp = pre_cfg_path.as_deref().and_then(fleetd_infra::filecache::FileStamp::of_file);
    if !renewal {
        if let Some((name, url)) = own_remote(&git, &root, pre_session.as_ref()) {
            let at = root.display().to_string();
            return refused(format!("fab work claim: the remote {name} of {at} is this repository itself ({url}), so {name}/main reads as main and stands still between fetches; nothing claimed. Take it out: {}", crate::vcs::shlex_join(&["git", "-C", &at, "remote", "remove", &name])), 1);
        }
    }
    if !renewal {
        back_on_lane(settings, &git, book, &root, lane, seat, notes)?;
    }
    let (path, room) = room_of(&git, &root, lane, renewal)?;
    let mut taken = None;
    if room.as_ref().is_some_and(|r| r.branch.as_deref() == Some(&format!("refs/heads/{branch}"))) {
        let occupied = crate::retire::occupants_by(caller_pid, Path::new(&path));
        let held = book.read()?.live(&res).is_some();
        taken_back(tasks, settings, &git, &root, &path, notes, occupied, held, &mut taken);
    }
    if let Some(room) = room
        .as_ref()
        .filter(|r| r.branch.as_deref() != Some(&format!("refs/heads/{branch}")))
    {
        notes.push(format!("fab work: NOTE room {path} {}; the lease is renewed and the room left as it is. Back on its lane: {}", off_lane(room, lane), switch_back(&path, lane)));
    }
    let record = |key: &str| format!("branch.{branch}.{key}");
    let config_all = |key: &str| -> Result<Option<String>, String> {
        let ran = git.run(&root, &["config", "--get-all", &record(key)]);
        match ran.code {
            0 => Ok(Some(ran.out)),
            1 => Ok(None),
            _ => Err(format!(
                "fab work claim: the lane record ({}) could not read ({}); nothing claimed. A record that did not read is never an absent record",
                record(key),
                unread_why(&ran)
            )),
        }
    };
    let mut before: Vec<(&str, Option<String>)> = Vec::new();
    let pre_batched = pre_session
        .as_ref()
        .and_then(|s| s.read_branch_keys(&branch, &LEASE_KEYS, How::default()));
    if let Some(vals) = pre_batched {
        for (k, v) in LEASE_KEYS.iter().copied().zip(vals) {
            before.push((k, v));
        }
    } else {
        for k in LEASE_KEYS {
            match config_all(k) {
                Ok(v) => before.push((k, v)),
                Err(why) => return Err(Stop::Refused(why, 1)),
            }
        }
    }
    let pre_trunk_ref = (room.is_none() && at.is_none())
        .then(|| pre_session.as_ref().and_then(|s| pre_read_trunk_ref(s, &root)))
        .flatten();
    drop(pre_session);
    // The lane's record as it was before this claim, put back when the claim does not stand.
    let restore = || {
        for (key, value) in &before {
            git.run(&root, &["config", "--unset-all", &record(key)]);
            for line in value.iter().flat_map(|v| v.lines()) {
                git.run(&root, &["config", "--add", &record(key), line]);
            }
        }
    };
    // A renewal asks again for the task its row holds: the task may have a new owner since.
    let held = match task {
        Some(_) => None,
        None => book.read()?.live(&res).and_then(|row| row.get("task")).and_then(Value::as_str).map(str::to_owned),
    };
    let shut = task.as_deref().or(held.as_deref()).and_then(|id| task_shut(tasks, settings, id, seat));
    let wrote = std::cell::Cell::new(false);
    let claimed = book.change(|g: &mut Grants| -> Result<(String, bool), Stop> {
        // Read before any custody write: a clock that does not read leaves no lane record and no grant.
        let mono = crate::custody::monotonic()?;
        let ended = g.rows.get(&res).and_then(Value::as_object).filter(|_| g.live(&res).is_none()).cloned();
        g.sweep();
        let session = caller.session_id;
        let (token, fence, generation, mut grant) = match g.live(&res) {
            Some(row) => {
                if let Some(why) = binding(row, seat, presented, session) {
                    let holder = row.get("holder").and_then(Value::as_str).unwrap_or("None");
                    return refused(format!("fab work: {res} stays held; renewal needs {why} (held by {holder}; its holder releases it with `fab work release {lane} --lease ID`, or it lapses at its TTL)"), 1);
                }
                let word = |k: &str| row.get(k).cloned().unwrap_or(Value::Null);
                (word("lease").as_str().unwrap_or_default().to_owned(), word("fence"), word("generation"), row.clone())
            }
            None => {
                if let Some(lease) = presented {
                    if let Some((other, _)) = g.all_live().find(|(_, v)| v.get("lease").and_then(Value::as_str) == Some(lease)) {
                        return refused(format!("fab work: lease renews {other} instead; nothing claimed"), 1);
                    }
                }
                if g.rows.contains_key(&format!("landing:{res}")) {
                    return refused(format!("fab work: {res} is being landed; nothing claimed"), 1);
                }
                let want_tasks = crate::custody::grant_task_ids(lane, task.as_deref());
                if !want_tasks.is_empty() {
                    let mut candidates: Vec<(String, String)> = Vec::new();
                    for (r, existing) in g.all_live() {
                        if r == res {
                            continue;
                        }
                        if !existing.get("holder").and_then(Value::as_str).is_some_and(|h| h.eq_ignore_ascii_case(seat)) {
                            continue;
                        }
                        let Some(other_lane) = crate::custody::worktree_lane(r) else { continue };
                        let other_tasks = crate::custody::grant_task_ids(other_lane, existing.get("task").and_then(Value::as_str));
                        for tid in &want_tasks {
                            if other_tasks.iter().any(|t| t == tid) {
                                let pair = (tid.clone(), other_lane.to_owned());
                                if !candidates.contains(&pair) {
                                    candidates.push(pair);
                                }
                            }
                        }
                    }
                    let mut conflicts: Vec<(String, String)> = Vec::new();
                    if !candidates.is_empty() {
                        let mut cache = crate::resident::lanefill::StandingLaneCache::default();
                        let mut blocking_by_tid: std::collections::HashMap<String, Vec<String>> = std::collections::HashMap::new();
                        for (tid, other_lane) in candidates {
                            let still_blocking = blocking_by_tid.entry(tid.clone()).or_insert_with(|| {
                                fleetd_infra::roomstatus::fresh(|| crate::resident::lanefill::blocking_lanes_for_row(&tasks.root, &g.rows, g.now, &tid, Some(seat), &mut cache))
                                    .into_iter()
                                    .map(|(l, _)| l)
                                    .collect()
                            });
                            if still_blocking.iter().any(|l| l == &other_lane) {
                                conflicts.push((tid, other_lane));
                            }
                        }
                    }
                    conflicts.sort();
                    if !conflicts.is_empty() {
                        let named: Vec<String> = conflicts.iter().map(|(tid, l)| format!("{tid} on lane {l}")).collect();
                        match &because {
                            None => {
                                return refused(
                                    format!(
                                        "fab work claim: {seat} already holds a live lane for {} ({}); nothing claimed. For a separate slice run `fab work claim {lane} --because 'REASON'`; else work in that standing lane, or let it go with `fab work release {}` in its repository (--repo DIR)",
                                        conflicts[0].0,
                                        named.join(", "),
                                        conflicts[0].1
                                    ),
                                    1,
                                );
                            }
                            Some(reason) => {
                                notes.push(format!(
                                    "fab work: NOTE {seat} already holds a live lane ({}); claiming {lane} with reason: {reason}",
                                    named.join(", ")
                                ));
                            }
                        }
                    }
                }
                if let Some(why) = room.as_ref().and_then(|r| r.locked.as_deref()).filter(|w| !w.starts_with("lease:")) {
                    return refused(format!("fab work: room {path} is locked ({why}), not by a lease; nothing claimed"), 1);
                }
                let cfg_same = !crate::git::has_git_bin_override()
                    && pre_cfg_stamp.is_some()
                    && pre_cfg_path.as_deref().and_then(fleetd_infra::filecache::FileStamp::of_file) == pre_cfg_stamp;
                let before_val = |k: &str| -> Option<String> {
                    before.iter().find(|(key, _)| *key == k).and_then(|(_, v)| v.clone())
                };
                if room.is_some() {
                    let holder_raw = if cfg_same { Ok(before_val("fabLeaseHolder")) } else { config_all("fabLeaseHolder") };
                    let holder = match holder_raw {
                        Ok(v) => v.as_deref().and_then(|v| v.lines().last()).map(str::to_owned),
                        Err(why) => return refused(why, 1),
                    };
                    match occupied_claim(crate::retire::occupants_claim(caller_pid, Path::new(&path)), holder.as_deref(), seat, &path, lane) {
                        Ok(Some(note)) => notes.push(note),
                        Ok(None) => {}
                        Err(why) => return refused(why, 1),
                    }
                }
                let fresh = fleetd_infra::crypto::random_bytes::<8>().map_err(|e| format!("urandom: {e}"))?;
                let token = fleetd_infra::crypto::hex_encode(&fresh);
                let fence = g.next_fence();
                let last_raw = if cfg_same { Ok(before_val("fabLeaseGeneration")) } else { config_all("fabLeaseGeneration") };
                let last = match last_raw {
                    Ok(v) => v.and_then(|v| v.lines().last().and_then(|l| l.trim().parse::<u64>().ok())).unwrap_or(0),
                    Err(why) => return refused(why, 1),
                };
                let was_raw = if cfg_same { Ok(before_val("fabLeaseHolder")) } else { config_all("fabLeaseHolder") };
                let was = match was_raw {
                    Ok(v) => v.and_then(|v| v.lines().last().map(|l| l.trim().to_owned())).filter(|s| !s.is_empty()),
                    Err(why) => return refused(why, 1),
                };
                let generation = if last > 0 && was.as_deref() == Some(seat) { last } else { last + 1 };
                let mut grant = Grant::new();
                if let Some(lease) = ended.as_ref().and_then(|e| e.get("lease")).filter(|l| l.is_string()) {
                    grant.insert("prior_lease".into(), lease.clone());
                }
                wrote.set(true);
                for (key, value) in [("fabLeaseGeneration", generation.to_string()), ("fabLeaseHolder", seat.to_owned()), ("fabLeaseId", crate::text::cut(&token, 8)), ("fabLeaseFence", fence.to_string())] {
                    let ran = config_write(&git, &root, settings.config_lock_wait, &["config", "--replace-all", &record(key), &value]);
                    if !ran.ok() {
                        return refused(match read_only_archive(&root, &ran.err) {
                            ReadOnlyArchive::Living(living) => format!("fab work: lane {lane}'s grant was not written: {} is a read only archive of the repository at {} and takes no grant. Nothing claimed: claim in the living one with `fab work claim {lane} --repo {}`", root.display(), living.display(), living.display()),
                            // The git error stays in the line: it is what the reader needs to see that the folder
                            // could not be written, and dropping it hid the permission error from a read-only claim.
                            ReadOnlyArchive::Standalone => format!("fab work: lane {lane}'s grant was not written: {} is a read only repository and takes no grant ({}). Nothing claimed, and there is no separate living repository of this folder to claim in: claim the lane in a living checkout with `fab work claim {lane} --repo PATH`", root.display(), ran.err),
                            ReadOnlyArchive::NotAnArchive => format!("fab work: lane {lane}'s record did not take this grant ({}), so the grant is refused", ran.err),
                        }, 1);
                    }
                }
                if let Some(from) = was.filter(|w| w != seat) {
                    let moved = json!({"from": from, "to": seat, "generation": generation, "was": last, "at": crate::clock::iso(g.now), "reason": "reassign"});
                    let moved = String::from_utf8(fleetd_infra::json::encode(&moved).map_err(|e| e.to_string())?).unwrap_or_default();
                    for (key, value) in [("fabLeaseMove", moved), ("fabLeaseLeft", format!("{from} {generation}"))] {
                        let ran = git.run(&root, &["config", "--add", &record(key), &value]);
                        if !ran.ok() {
                            return refused(format!("fab work: lane {lane}'s record did not take this grant ({}), so the grant is refused", ran.err), 1);
                        }
                    }
                }
                (token, json!(fence), json!(generation), grant)
            }
        };
        crate::custody::set_end_with(&mut grant, g.now, ttl, Some(mono))?;
        // The lane's record keeps the end after the book drops the grant, so a later refusal can say when it was.
        wrote.set(true);
        let ends = crate::clock::iso(g.now + ttl as f64);
        let ran = git.run(&root, &["config", "--replace-all", &record("fabLeaseEnds"), &ends]);
        if !ran.ok() {
            notes.push(format!("fab work: NOTE the lane's record did not take the lease's end ({}); the lease stands", ran.err));
        }
        for (k, v) in [
            ("holder", json!(seat)),
            ("session", json!(session)),
            ("lease", json!(token)),
            ("fence", fence),
            ("repo", json!(root.join(".git").to_string_lossy())),
            ("ts", json!(crate::clock::iso(g.now))),
        ] {
            grant.insert(k.into(), v);
        }
        if !generation.is_null() {
            grant.insert("generation".into(), generation);
        }
        // What a write grant trusts (rules/file_write.ts claimedTask): the branch's fabTask is any `git config`'s to write.
        if let Some(task) = task.as_ref() {
            grant.insert("task".into(), json!(task));
        }
        if let Some(reason) = &because {
            grant.insert("because".into(), json!(reason));
        }
        match &shut {
            Some(why) => grant.insert("task_shut".into(), json!(why)),
            None => grant.remove("task_shut"),
        };
        g.rows.insert(res.clone(), Value::Object(grant));
        Ok((token, true))
    });
    let token = match claimed {
        Ok(token) => token,
        Err(stop) => return Err(failed_grant(stop, || if wrote.get() { restore() })),
    };
    if let Some(why) = &shut {
        notes.push(format!("fab work: NOTE the lane is yours to work in. {why}"));
    }
    // From here a failure gives the grant back and restores the lane's record, so no half-claim stands. A give-back
    // whose publication failed or is UNKNOWN leaves the record with the grant that may still stand, and says so.
    let give_back = |why: String| -> Stop {
        let returned = book.change(|g: &mut Grants| -> Result<((), bool), String> {
            let ours = g
                .live(&res)
                .is_some_and(|r| binding(r, seat, Some(token.as_str()), None).is_none());
            if ours {
                g.rows.remove(&res);
            }
            Ok(((), ours))
        });
        match returned {
            Ok(()) => {
                restore();
                Stop::Refused(format!("fab work: {why} (lease returned)"), 1)
            }
            Err(e) if crate::custody::publication_unknown(&e) => Stop::Unknown(format!(
                "{why}; returning the lease is UNKNOWN ({e}), so the lane's record is left with it"
            )),
            Err(e) => Stop::Unknown(format!(
                "{why}; the lease was not returned ({e}) and stands until its TTL, the lane's record with it"
            )),
        }
    };
    let room = match room {
        Some(gone) if folder_gone(&gone, &branch) => {
            let to = crate::workgc::record_aside(&gone.admin, &gone.path, &root, settings).map_err(&give_back)?;
            notes.push(format!("fab work: NOTE the folder {path} was gone, so the room is made again from {branch}; git's record of the old one is in {}", to.display()));
            None
        }
        kept => kept,
    };
    if room.is_none() {
        let has = resolve_ref_fast(&git, &root, &format!("refs/heads/{branch}")).is_some();
        let claim = How { env: &[("FAB_WORK_CLAIM", "1")], ..How::default() };
        let out = left_out(&settings.claim_leave_out, &token_of);
        // `--at` names the start itself: the room stands on the commit asked for and needs no trunk or remote fetch.
        let base = if has {
            None
        } else if let Some(commit) = at {
            Some(commit)
        } else {
            Some(trunk_with_ref(tasks, settings, &git, &root, lane, pre_trunk_ref).map_err(&give_back)?)
        };
        let spare = if settings.retire.spare_rooms > 0 { crate::vcs::common_of(&root).and_then(|(_, common)| crate::spare::take(&git, &common, notes)) } else { None };
        let mut add = vec!["worktree", "add"];
        add.extend(if out.is_empty() && spare.is_none() { None } else { Some("--no-checkout") });
        add.extend(match &base {
            None => vec![path.as_str(), branch.as_str()],
            Some(base) => vec!["-b", branch.as_str(), path.as_str(), base.as_str()],
        });
        let placeholder = crate::gone::take(Path::new(&path));
        let added = git.call(&root, &add, claim);
        if !added.ok() {
            if placeholder && crate::retire::absent(Path::new(&path)) {
                crate::gone::leave(&root, Path::new(&path), settings.retire.gone_room_h);
            }
            if let Some(slot) = &spare {
                crate::spare::ready(slot);
            }
            return Err(give_back(format!("worktree add failed: {}", added.err)));
        }
        if let Some(slot) = &spare {
            let sparse = if out.is_empty() { Vec::new() } else { sparse_set(&out) };
            crate::spare::fill(&git, Path::new(&path), slot, &sparse).map_err(|why| give_back(format!("the new room did not fill: {why}")))?;
        }
        if !out.is_empty() {
            notes.push(fill_without(&git, Path::new(&path), &out));
        }
    }
    let mut issue = crate::peek::index_issue(&git, Path::new(&path));
    let started = std::time::Instant::now();
    while issue.is_some() && started.elapsed() < settings.index_read_wait {
        std::thread::sleep(INDEX_READ_POLL.min(settings.index_read_wait - started.elapsed()));
        issue = crate::peek::index_issue(&git, Path::new(&path));
    }
    if let Some(issue) = issue {
        return Err(give_back(format!(
            "worktree add returned success but {issue}; the room was read again for {}s of work.index_read_wait_s and still reads so; nothing claimed",
            settings.index_read_wait.as_secs()
        )));
    }
    let reason = format!("lease:{}", crate::text::cut(&token, 8));
    let Some((_, common)) = crate::vcs::common_of(&root) else {
        return refused(
            "fab work: the worktree registry is UNKNOWN (checkout git directory unreadable); nothing changed",
            1,
        );
    };
    let now_locked = room_at_path(&git, &root, &common, lane, &path)?.and_then(|r| r.locked);
    if now_locked.as_deref() != Some(&reason) {
        if now_locked.is_some() {
            git.run(&root, &["worktree", "unlock", &path]);
        }
        let locked = git.run(&root, &["worktree", "lock", "--reason", &reason, &path]);
        if !locked.ok() {
            notes.push(format!(
                "fab work: NOTE the room lock did not take ({}); the lease stands",
                locked.err
            ));
        }
    }
    if let Some(task) = task.as_deref() {
        for (key, value) in [
            ("fabTask", task),
            ("fabTaskWhole", if whole { "true" } else { "false" }),
        ] {
            let ran = config_write(&git, &root, settings.config_lock_wait, &["config", "--replace-all", &record(key), value]);
            if !ran.ok() {
                return Err(give_back(format!(
                    "the room was created but its task binding did not take ({}); nothing claimed",
                    ran.err
                )));
            }
        }
    }
    if let Some(Err(why)) = task.as_deref().map(|id| tasks.begun_after(id, crate::clock::now())) {
        notes.push(format!("fab work: NOTE the task's start stamp did not write ({why}); the lease stands"));
    }
    let root_text = root.display().to_string();
    tasks.board.record_lane(
        tasks.root(),
        LaneChange::Claim {
            root: root_text,
            lane: lane.to_owned(),
            branch: branch.clone(),
            path: path.clone(),
            holder: seat.to_owned(),
            ttl_s: ttl,
            moved: apart(settings, &git, &root, &path).map_or_else(|| ("?".to_owned(), "?".to_owned()), |a| (a.ahead.to_string(), a.behind.to_string())),
        },
    );
    // The third field is the lease token, not a commit: a lead who read it as a tip handed another
    // seat a hash `git cat-file -t` answers "Not a valid object name".
    //
    // The line keeps its ORIGINAL four fields. Two cuts here added a fifth and a sixth, and both
    // broke tests: lanes.rs compares a three-field tuple (path, branch, ttl), so an extra field
    // after the token reads as the ttl. The token prints BARE — the retire ledger already spells a
    // lease as `lease:<token>`, so a label here made a reader that fed the field back produce
    // `lease:lease_to`. What was missing was never a field: it was that nothing said the third field
    // is a LEASE and not a tip. That goes in the help, where a reader looks, not in the data.
    let mut line = vec![format!("{path}\t{branch}\t{token}\t{ttl}")];
    // The occupied room's how-far-behind goes on the answer's own line, after the four fields that keep their shape.
    if let Some(said) = taken {
        line.push(said);
    }
    notes.push(format!(
        "fab work: lane={branch} lease={token} seconds={ttl} head={} (the lease gives the lane back: fab work release {lane} --lease {token}; head is the commit you start from) folder={path}",
        room_of_tip(&git, &path).unwrap_or_else(|| "unknown".to_owned())
    ));
    Ok(line)
}

/// The folders `work.claim_leave_out` keeps out of a new room of the checkout `name`, as sparse patterns. A row that is no
/// plain folder below the checkout's top names nothing.
fn left_out(rows: &[String], name: &str) -> Vec<String> {
    rows.iter().filter_map(|row| row.split_once('='))
        .filter(|(of, folder)| *of == name && !folder.contains(['*', '?', '[', '\\', '!', '\n']))
        .map(|(_, folder)| folder.trim_matches('/'))
        .filter(|f| !f.is_empty() && f.split('/').all(|part| !part.is_empty() && part != "." && part != ".."))
        .map(|f| format!("!/{f}/"))
        .collect()
}

/// The git words that leave `out` out of a room.
fn sparse_set(out: &[String]) -> Vec<&str> {
    let mut set = vec!["sparse-checkout", "set", "--no-cone", "/*"];
    set.extend(out.iter().map(String::as_str));
    set
}

/// Fill a room made with `--no-checkout` with everything but `out`; where git will not, with everything. The note says
/// which, and how to get the rest.
fn fill_without(git: &Git, room: &Path, out: &[String]) -> String {
    let sparse = git.run(room, &sparse_set(out));
    let filled = if sparse.ok() { git.run(room, &["read-tree", "-mu", "HEAD"]) } else { sparse };
    if filled.ok() {
        let folders = out.iter().map(|p| p.trim_matches(['!', '/'])).collect::<Vec<_>>().join(", ");
        let first = out[0].trim_matches(['!', '/']);
        let room = room.display();
        return format!("fab work: NOTE this room starts without {folders} (work.claim_leave_out); fab test has them, nothing to do. To read or add files under one here: git -C {room} sparse-checkout add {first}/FOLDER. Every file, only for a whole build by hand: git -C {room} sparse-checkout disable");
    }
    git.run(room, &["sparse-checkout", "disable"]);
    git.run(room, &["read-tree", "-mu", "HEAD"]);
    format!("fab work: NOTE work.claim_leave_out did not take in this room ({}), so it holds every file", filled.err)
}

/// A grant that did not stand, and the lane's record already written for it: a clean failure (a refusal, or a publish
/// that renamed nothing into the book) puts the record back as it was; a publication whose rename or sync is UNKNOWN may
/// have left the grant standing, so the record is left as written and the answer is UNKNOWN, never a blind rollback.
fn failed_grant(stop: Stop, restore: impl FnOnce()) -> Stop {
    match stop {
        Stop::Unknown(why) if crate::custody::publication_unknown(&why) => {
            Stop::Unknown(format!("{why}; the lane's record is left as written, since the grant may stand"))
        }
        stop => {
            restore();
            stop
        }
    }
}

fn resolve_task(tasks: &crate::Tasks, cwd: &str, caller: &Caller, token: &str) -> Result<String, Stop> {
    let state = tasks.state_root();
    let asker = crate::verbs::Asker { root: tasks.root(), state: &state, seat: caller.name, cwd: Some(cwd) };
    let read = |why: String| Stop::Refused(format!("fab work claim: --task {token} did not read ({why}); nothing claimed"), 1);
    let got = tasks
        .with_record(|record| {
            record.refresh()?;
            Ok(crate::verbs::resolve_task_id(token, record, &asker))
        })
        .map_err(read)?;
    let id = got.map_err(|why| Stop::Refused(format!("fab work claim: {why}; nothing claimed"), 2))?;
    let foreign = id.split_once('/').is_some_and(|(prefix, _)| prefix != "task") && !crate::verbs::goal_id(&id);
    if foreign {
        match tasks.row(&id) {
            Ok(Some(_)) => {}
            Ok(None) => {
                return Err(Stop::Refused(format!(
                    "fab work claim: {id} is no row any project holds; nothing claimed. Name a row your own project holds: --task task/N"
                ), 2));
            }
            Err(why) => return Err(read(why)),
        }
    }
    Ok(id)
}


fn task_elsewhere(tasks: &crate::Tasks, settings: &Settings, root: &Path, asked: &Path, lane: &str, task: &str) -> Option<String> {
    let row = tasks.row(task).ok()??;
    let project = row.get("project").and_then(Value::as_str)?;
    let real = |p: &Path| std::fs::canonicalize(p).unwrap_or_else(|_| p.to_path_buf());
    let folder = crate::commitproof::project_folder(tasks.root(), project)?;
    let theirs = real(&folder);
    if real(root).starts_with(&theirs) || real(asked).starts_with(&theirs) {
        return None;
    }
    let common = crate::vcs::common_of(&folder).map(|(_, common)| common);
    if !common.is_some_and(|common| !std::fs::metadata(&common).is_ok_and(|m| m.permissions().readonly())) {
        return None;
    }
    let git = Git { timeout: settings.git_timeout };
    if git.run(root, &["rev-parse", "--verify", "-q", &format!("refs/heads/lane/{lane}")]).ok() {
        return None;
    }
    Some(format!(
        "fab work: NOTE {task} is of project {project}, which works in {}; this lane is in {}. If the change belongs there: fab work release {lane}, then fab work claim {lane} --task {task} --repo DIR",
        folder.display(),
        root.display()
    ))
}

/// Resolve the worktree room folder for a custody grant (`worktree`/`room`/`path`/`dir`, else `<repo>-wt/<lane>`).
fn grant_room_path(grant: &Map<String, Value>, lane: &str, fallback_root: &Path) -> PathBuf {
    for key in ["worktree", "room", "path", "dir"] {
        if let Some(path) = grant.get(key).and_then(Value::as_str).map(str::trim).filter(|s| !s.is_empty()) {
            return PathBuf::from(path);
        }
    }
    let repo_root = grant
        .get("repo")
        .and_then(Value::as_str)
        .map(str::trim)
        .and_then(|r| r.trim_end_matches('/').strip_suffix("/.git"))
        .filter(|s| !s.is_empty());
    match repo_root {
        Some(base) => PathBuf::from(format!("{base}-wt/{lane}")),
        None => PathBuf::from(format!("{}-wt/{lane}", fallback_root.display())),
    }
}

/// Concise sorted list of files changed in a sibling lane's room (committed off trunk plus uncommitted/untracked),
/// or `None` when the room is missing or unreadable. Runs bounded, fail-open git reads outside any writer lock.
fn lane_changed_files(git: &Git, room: &Path) -> Option<Vec<String>> {
    if !room.is_dir() {
        return None;
    }
    let mut files: BTreeSet<String> = BTreeSet::new();
    let mut any_ok = false;
    for args in [
        &["diff", "--name-only", "HEAD"][..],
        &["ls-files", "--others", "--exclude-standard"][..],
    ] {
        let ran = git.run(room, args);
        if ran.ok() {
            any_ok = true;
            for line in ran.out.lines().map(str::trim).filter(|s| !s.is_empty()) {
                files.insert(line.to_owned());
            }
        }
    }
    let refs = git.run(
        room,
        &[
            "for-each-ref",
            "--format=%(refname)",
            "refs/remotes/origin/main",
            "refs/heads/main",
            "refs/remotes/origin/master",
            "refs/heads/master",
        ],
    );
    let base = refs.ok().then(|| {
        let have: BTreeSet<&str> = refs.out.lines().map(str::trim).filter(|s| !s.is_empty()).collect();
        [
            "refs/remotes/origin/main",
            "refs/heads/main",
            "refs/remotes/origin/master",
            "refs/heads/master",
        ]
        .into_iter()
        .find(|cand| have.contains(cand))
    }).flatten();
    if let Some(base_ref) = base {
        let diff = git.run(room, &["diff", "--name-only", &format!("{base_ref}...HEAD")]);
        if diff.ok() {
            any_ok = true;
            for line in diff.out.lines().map(str::trim).filter(|s| !s.is_empty()) {
                files.insert(line.to_owned());
            }
        }
    }
    any_ok.then(|| files.into_iter().collect())
}

fn sibling_live_lanes(
    tasks: &crate::Tasks,
    book: &Book,
    settings: &Settings,
    root: &Path,
    lane: &str,
    task: Option<&str>,
    seat: &str,
) -> Vec<String> {
    let want_tasks = crate::custody::grant_task_ids(lane, task);
    if want_tasks.is_empty() {
        return Vec::new();
    }
    let Ok(g) = book.read() else {
        return Vec::new();
    };
    let aliases = fleetd_seats::record::current_names(&tasks.root);
    let mut candidates: Vec<(String, String, String, PathBuf)> = Vec::new();
    for (resource, existing) in g.all_live() {
        let Some(other_lane) = crate::custody::worktree_lane(resource) else { continue };
        if other_lane == lane {
            continue;
        }
        let holder = existing.get("holder").and_then(Value::as_str).unwrap_or("").trim();
        if holder.is_empty() || fleetd_bones::seat_passes::lifecycle::same_seat(holder, seat, &aliases) {
            continue;
        }
        let other_tasks = crate::custody::grant_task_ids(other_lane, existing.get("task").and_then(Value::as_str));
        for tid in &want_tasks {
            if other_tasks.iter().any(|t| t == tid) {
                let room = grant_room_path(existing, other_lane, root);
                if !candidates.iter().any(|(t, l, h, _)| t == tid && l == other_lane && h.eq_ignore_ascii_case(holder)) {
                    candidates.push((tid.clone(), other_lane.to_owned(), holder.to_owned(), room));
                }
            }
        }
    }
    if candidates.is_empty() {
        return Vec::new();
    }
    let mut cache = crate::resident::lanefill::StandingLaneCache::default();
    let mut blocking_by_tid: std::collections::HashMap<String, Vec<(String, String)>> = std::collections::HashMap::new();
    let mut live: Vec<(String, String, String, PathBuf)> = Vec::new();
    for (tid, other_lane, holder, room) in candidates {
        let blocking = blocking_by_tid.entry(tid.clone()).or_insert_with(|| {
            fleetd_infra::roomstatus::fresh(|| {
                crate::resident::lanefill::blocking_lanes_for_row(&tasks.root, &g.rows, g.now, &tid, None, &mut cache)
            })
        });
        if blocking.iter().any(|(l, h)| l == &other_lane && h.eq_ignore_ascii_case(&holder)) {
            live.push((tid, other_lane, holder, room));
        }
    }
    live.sort_by(|a, b| a.0.cmp(&b.0).then_with(|| a.1.cmp(&b.1)).then_with(|| a.2.cmp(&b.2)));
    const MAX_FILES: usize = 8;
    let git = Git { timeout: settings.git_timeout };
    live.into_iter()
        .map(|(tid, other_lane, holder, room)| {
            let summary = match lane_changed_files(&git, &room) {
                None => "room unreadable".to_owned(),
                Some(files) if files.is_empty() => "no changed files yet".to_owned(),
                Some(files) if files.len() <= MAX_FILES => format!("changed: {}", files.join(", ")),
                Some(files) => format!("changed: {}, +{} more", files[..MAX_FILES].join(", "), files.len() - MAX_FILES),
            };
            format!("fab work: NOTE {tid} has another live lane: {holder} on lane {other_lane} ({summary})")
        })
        .collect()
}

fn being_built(settings: &Settings, root: &Path, lane: &str, task: Option<&str>, seat: &str) -> Vec<String> {
    let mut ids = fleetd_infra::taskid::lane_task_ids(lane);
    if let Some(task) = task.filter(|t| !ids.iter().any(|id| id == t)) {
        ids.push(task.to_owned());
    }
    if ids.is_empty() {
        return Vec::new();
    }
    let git = Git { timeout: settings.git_timeout };
    let greps: Vec<String> = ids.iter().map(|id| format!("--grep=({id})")).collect();
    let mut args = vec![
        "log", "--ignore-missing", "--fixed-strings", "--since=1.day.ago", "--source",
        "--format=%x1e%S%x1f%ct%x1f%(trailers:key=Fleet-Seat,valueonly,separator=%x2C)%x1f%B",
    ];
    args.extend(greps.iter().map(String::as_str));
    args.extend(["--glob=refs/heads/lane/", "--not", "refs/heads/main", "refs/remotes/origin/main", "--"]);
    let ran = git.run(root, &args);
    if !ran.ok() {
        return Vec::new();
    }
    let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_secs() as i64);
    let mut told = std::collections::BTreeSet::new();
    let mut lines = Vec::new();
    for entry in ran.out.split('\u{1e}') {
        let mut field = entry.splitn(4, '\u{1f}');
        let (Some(source), Some(at), Some(trailer), Some(message)) = (field.next(), field.next(), field.next(), field.next()) else { continue };
        let Some(theirs) = source.strip_prefix("refs/heads/lane/").filter(|l| *l != lane) else { continue };
        let holder = || git.run(root, &["config", "--get", &format!("branch.lane/{theirs}.fabLeaseHolder")]).out.trim().to_owned();
        let who = Some(trailer.trim().to_owned()).filter(|w| !w.is_empty()).unwrap_or_else(holder);
        if who == seat {
            continue;
        }
        for id in ids.iter().filter(|id| message.contains(&format!("({id})"))) {
            if !told.insert((id.clone(), theirs.to_owned())) {
                continue;
            }
            let tip = git.run(root, &["rev-parse", "--short=11", source]).out.trim().to_owned();
            let ago = at.parse::<i64>().map_or(0, |at| (now - at).max(0) / 60);
            let who = if who.is_empty() { "an unnamed agent" } else { &who };
            lines.push(format!("fab work: NOTE {id} is being built: {who}, lane {theirs}, tip {tip}, {ago} min ago"));
        }
    }
    lines
}

#[allow(clippy::too_many_arguments)] // the call's request and the readings it acts on
fn release_lane(
    tasks: &crate::Tasks,
    book: &Book,
    settings: &Settings,
    opts: &Opts,
    pos: &[String],
    cwd: &str,
    caller: &Caller,
    caller_pid: Option<u32>,
    panes: Panes,
    stale_ridden: bool,
) -> Result<Vec<String>, Stop> {
    let root = root_of(opts, cwd)?;
    let git = Git {
        timeout: settings.git_timeout,
    };
    let here = || -> Result<Option<String>, Stop> {
        let top = git.run(Path::new(cwd), &["rev-parse", "--show-toplevel"]);
        let base = format!("{}-wt", root.display());
        if !top.ok() || top.out.is_empty() {
            return Err(Stop::Unknown(format!(
                "the toplevel of {cwd} did not read ({}), so whether this is a lane room is UNKNOWN; the lane is not released",
                top.err.trim()
            )));
        }
        Ok((Path::new(&top.out).parent() == Some(Path::new(&base)))
            .then(|| Path::new(&top.out).file_name().map(|n| n.to_string_lossy().into_owned()))
            .flatten())
    };
    let lane = match pos.first() {
        Some(word) => Some(word.strip_prefix("lane/").unwrap_or(word).to_owned()),
        None => here()?,
    };
    let Some(lane) = lane.filter(|l| lane_ok(l) && pos.len() <= 2) else {
        let room = here().ok().flatten();
        let wrong = if pos.len() > 2 {
            format!("too many words: release takes one lane and got {}", pos.len())
        } else if let Some(l) = pos.first() {
            format!("{l:?} is not a lane name (letters, digits and . _ -, at most 64)")
        } else {
            "no lane named, and this folder is not a lane room".to_owned()
        };
        let works = room.map_or_else(|| "Name the lane: fab work release <lane> [--lease ID].".to_owned(), |h| format!("For this room: fab work release {h} [--lease ID]."));
        return refused(format!("fab work release: {wrong}. {works}\n{RELEASE_USAGE} (the lane infers only from inside its room; `fab work list` reprints your own lease id)"), 2);
    };
    let (stale, gone, want, park) = (
        opts.contains_key("--stale"),
        opts.get("--superseded"),
        opts.get("--generation"),
        opts.contains_key("--park"),
    );
    if stale && (gone.is_some() || want.is_some() || park || opts.contains_key("--lease")) {
        return refused("fab work: --stale releases a gone holder's grant alone and takes no --lease, --park, --superseded or --generation; nothing was released", 2);
    }
    if want.is_some_and(|w| w != "none" && !w.parse::<u64>().is_ok_and(|n| n > 0)) {
        return refused(
            "fab work: --generation wants a positive N or none; nothing was released",
            2,
        );
    }
    if want.is_some() && (park || gone.is_some()) {
        return refused("fab work: --generation binds a release to one live grant and cannot park or supersede; nothing released", 2);
    }
    if gone.is_some_and(|g| g.trim().is_empty() || g.contains('\n') || g.chars().count() > settings.retire.reason_max) {
        return refused(format!("fab work: --superseded takes one printable line of at most {} characters; nothing released", settings.retire.reason_max), 2);
    }
    let seat = actor("release", opts, caller)?;
    let token_of = root
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_default();
    let res = format!("worktree:{token_of}:{lane}");
    if stale {
        let (mut lines, stands) = release_stale(tasks, book, &git, &root, &lane, &res, seat, caller_pid)?;
        // The room goes by the release's own judgement, now that no lease holds it; where it stays, the answer says why.
        if stands {
            let own: Opts = [("--repo", root.display().to_string())].into_iter().collect();
            match release_lane(tasks, book, settings, &own, std::slice::from_ref(&lane), cwd, caller, caller_pid, panes, true) {
                Ok(more) => lines.extend(more),
                Err(Stop::Refused(why, _)) => lines.push(format!("fab work: THE ROOM STAYS: {}", why.trim_start_matches("fab work: "))),
                Err(Stop::Unknown(why)) => lines.push(format!("fab work: THE ROOM STAYS: UNKNOWN: {why}; when that reads again: fab work release {lane} --stale --repo {}", root.display())),
            }
        }
        return Ok(lines);
    }
    let lease = opts.get("--lease").or(pos.get(1)).map(String::as_str);
    let branch = format!("lane/{lane}");
    let (path, mut room) = room_of(&git, &root, &lane, true)?;
    let off = room
        .as_ref()
        .is_some_and(|r| r.branch.as_deref() != Some(&format!("refs/heads/{branch}")));
    if off && park {
        let room = room.as_ref().expect("off lane is a room");
        return refused(format!("fab work: room {path} {}, so --park has no lane branch to WIP-commit onto; nothing released. Release without --park (the room is left as it is), or put it back on its lane first: {}", off_lane(room, &lane), switch_back(&path, &lane)), 1);
    }
    let book_now = book.read()?;
    let grant = book_now.live(&res).cloned();
    let ended = book_now.rows.get(&res).and_then(Value::as_object).cloned();
    // The hint names only what the caller must still present. A lane its own seat holds needs no lease at all, so
    // printing one there would send the seat back with a word it does not need and cannot read.
    let again = format!(
        "fab work release {lane}{} --repo {}",
        if lease.is_some() {
            format!(" --lease {}", lease.unwrap_or("ID"))
        } else {
            String::new()
        },
        root.display()
    );
    if let Some(grant) = &grant {
        if let Some(why) = binding(grant, seat, lease, None) {
            let holder = grant
                .get("holder")
                .and_then(Value::as_str)
                .unwrap_or("None");
            return refused(format!("fab work: {res} stays held by {holder}; release needs {why} (`fab work list` reprints your own lease id); nothing released"), 1);
        }
        let held = grant.get("generation").and_then(Value::as_u64);
        if let Some(want) = want {
            let want = want.parse::<u64>().ok();
            if held != want {
                let show = |n: Option<u64>| n.map_or("None".to_owned(), |n| n.to_string());
                return refused(format!("fab work: {res} stays held; its grant generation is {}, not {}; nothing released", show(held), show(want)), 1);
            }
        }
    } else if want.is_some() {
        return refused(format!("fab work: {res} is no longer claimed, so the grant this release names is gone; nothing released and room {path} untouched"), 1);
    }
    let mut lines = Vec::new();
    let mut dirty = false;
    if let Some(gone) = room.as_ref().filter(|r| folder_gone(r, &branch)) {
        let to = crate::workgc::record_aside(&gone.admin, &gone.path, &root, settings).map_err(|why| Stop::Refused(format!("fab work: the folder {path} is gone and {why}; nothing released"), 1))?;
        lines.push(format!("fab work: the folder {path} was gone already; git's record of it is in {}", to.display()));
        if grant.is_none() {
            lines.push(format!("fab work: {res} was not claimed; branch {branch} kept (`fab work claim {lane}` makes its room again)"));
            return Ok(lines);
        }
        room = None;
    }
    if room.is_some() && !off {
        if crate::retire::runs_from(Path::new(&path)) {
            return refused(format!("fab work: {path} supplies this running fleet; room and lease kept"), 1);
        }
        // Live work in the room is the FOLDER's business, not the claim's: it keeps the room (the removal's own custody
        // decision — retire_room's custody, retire::still, the gc's recheck) and still ends the claim over it, so the board
        // counts a seat that has shipped everything as having shipped it. A room the release retires answers for itself
        // below; this read is only for the rooms it leaves, where a census that does not read says so and keeps the room.
        if let Some(held) = crate::retire::occupants(Path::new(&path)).ok().flatten() {
            // The pids only: whose it is comes from the bound reader, which reads a pid, not an answer string.
            let each: Vec<String> = crate::board::occupants(&[path.as_str()])
                .pids(&path)
                .iter()
                .map(|p| format!("  pid {p}, {}; its owner must move out of the room", tasks.live_work(seat, p, &path)))
                .collect();
            lines.push(format!("fab work: {path} is OCCUPIED ({held}), and the room stays: {} The claim ends all the same — the gc or `fab work release --old` takes this room once they are gone.", each.join("\n")));
        }
        let dirt = dirty_of(&git, &path);
        dirty = dirt.kept();
        if dirty && !park {
            return refused(format!("fab work: {path} is DIRTY of {}: two exits, no third: commit in the room and re-run, or --park, the way for a room older than its base (`{again} --park` saves them under refs/lanes/{lane}/stash, so no commit check runs; nothing is ever discarded)", dirt_words(&dirt)), 1);
        }
        if dirty {
            if grant.is_none()
                && gone_grant_proof(&tasks.root, &git, &root, &path, room.as_ref(), &lane, lease, ended.as_ref(), seat, stale || stale_ridden, book, &res)?.is_none()
            {
                return refused(format!("fab work: {path} is DIRTY of {}: {res} is not claimed and nothing proves the room is yours, so nothing is parked (nothing is ever discarded); commit in the room, then retry: {again}", dirt_words(&dirt)), 1);
            }
            let who = match crate::retire::occupants_by(caller_pid, Path::new(&path)) {
                Ok(None) => panes().map_or(true, |p| !p.at(Path::new(&path)).is_empty()).then(|| "a pane may be in it".to_owned()),
                Ok(held) => held,
                Err(_) => Some("who is in it did not read".to_owned()),
            };
            if let Some(who) = who {
                return refused(format!("fab work: {path} is DIRTY of {} and in use ({who}), so nothing is parked (nothing is ever discarded). A pipe behind this command (`| tail`) counts as in use too: run it alone. Else wait for it to finish or commit in the room, then retry: {again} --park", dirt_words(&dirt)), 1);
            }
        }
    }
    {
        let _held = match tasks.board.hold_within(crate::settings::BOARD_WARM_WAIT, &format!("work.release of {lane}")) {
            Ok(held) => held,
            Err(held_by) => return refused(format!("fab work: {}; nothing parked or released: {again}", board_busy(&held_by)), 1),
        };
        if dirty {
            lines.push(park_room(&git, &path, &lane)?);
        }
    }
    let verdict = {
        let mut resident = crate::board::Resident::new(settings);
        let doc = crate::workgc::land_doc_for(tasks.root());
        let project = project_of_root(tasks.root(), &root);
        let first = settings.land_record_first == "on";
        let shadow = (!first).then(|| tasks.root().join(".state/land-record-shadow.jsonl"));
        landedness(&mut resident, settings, &git, &root, &lane, &doc, project.as_deref(), first, shadow.as_deref())
    };
    let landed = [crate::vcs::LANE_LANDED, crate::vcs::LANE_UNSTARTED].contains(&verdict.state);
    let tip = resolve_ref_fast(&git, &root, &format!("refs/heads/{branch}"));
    // A lane's own room is the retirement's to remove wherever it was cut; a seat's home keeps.
    let kind = crate::workgc::release_kind(&root, tasks.root(), Path::new(&path), settings);
    // One remote named for this release, asked once and shared: the gate below reads it, and the words a kept room is
    // told with read the same answer.
    let (remote, no_remote_why) = if room.is_some() && !off { remote_of(&git, &root) } else { (None, None) };
    // A pushed tip is as safe as a landed one: the branch stays here and on the remote, so its clean room holds nothing
    // alone. `refs/remotes/` is this checkout's memory of a remote, not the remote, so the tip is judged against the
    // remote itself ([`on_remote`]: asks once, writes no ref, and an unread remote is UNKNOWN, never an absence).
    // UNKNOWN keeps the room, as every answer that did not read does.
    let asked = remote.as_deref().and_then(|far| tip.as_deref().map(|_| (far, on_remote(&git, &root, far, &[branch.as_str()]).remove(&branch).unwrap_or(Asked {
        state: OnRemote::Unknown,
        why: "the remote did not answer for it".to_owned(),
        oid: None,
    }))));
    let pushed = tip.as_deref().is_some_and(|_t| match asked.as_ref() {
        // The remote named the branch, so the tip is on it however it got there; a tracking ref of this checkout says
        // nothing either way. `ls-remote` is read-only, so no ref is written to make this say so twice.
        Some((_, Asked { state: OnRemote::Yes, .. })) => true,
        Some((_, Asked { state: OnRemote::No | OnRemote::Unknown, .. })) | None => false,
    });
    let retire = room.is_some() && !off && (landed || pushed || gone.is_some()) && kind.is_some();
    let proven = match (&grant, retire) {
        (None, true) => gone_grant_proof(&tasks.root, &git, &root, &path, room.as_ref(), &lane, lease, ended.as_ref(), seat, stale || stale_ridden, book, &res)?,
        _ => None,
    };
    let held_lease = grant.as_ref().and_then(|g| g.get("lease")).and_then(Value::as_str).map(str::to_owned).or(proven.clone());
    let proof = verdict.proof.clone();
    // Whether the room stayed because a live process is still in it: the folder stays, the claim went, so the answer
    // says the room stays rather than that it was removed.
    let mut room_stayed = false;
    let mut shelved = None;
    let released = book.change(|g: &mut Grants| -> Result<(bool, bool), Stop> {
        g.sweep();
        let now = g.live(&res).cloned();
        let fail_with = |msg: String| {
            let mut all = lines.clone();
            all.push(msg);
            refused(all.join("\n"), 1)
        };
        if now.is_some() != grant.is_some() || now.as_ref().and_then(|n| n.get("lease")) != grant.as_ref().and_then(|n| n.get("lease")) {
            return fail_with(format!("fab work: {res} changed under this release; nothing released, retry: {again}"));
        }
        if now.is_none() && room.is_none() {
            return fail_with(format!("fab work: {res} is not claimed, and no room is registered at {path}; nothing to release or retire. A held lane releases with its token: fab work list names it"));
        }
        // The room is retired BEFORE the lease goes back, and a room that stays keeps the claim with it: a release finishes
        // whole or releases nothing, so no lease-free room is left for nobody to finish. The one exception is a room a live
        // process is still in: a claim and a folder are two things, so the claim ends at once (the board counts truly) and
        // the folder stays for that process to finish in, until the gc or `release --old` takes it.
        if retire {
            let superseded_by = (gone.is_some() && !park && !landed).then_some(seat);
            let (kept, moved) = retire_room(settings, tasks.root(), &root, &path, kind.unwrap_or("lane"), held_lease.as_deref(), &branch, tip.as_deref(), superseded_by, landed, caller_pid, panes);
            shelved = moved.map(|said| format!("fab work: {path}{said}"));
            if let Some(kept) = kept {
                let stays = if now.is_some() { format!(" ({res} stays held)") } else { String::new() };
                let mut all = lines.clone();
                all.extend(shelved.clone());
                all.push(match kept.live_work {
                    true => format!("fab work: room {path} kept: live work is still in it; the gc or `fab work release --old` takes it once that process is gone"),
                    false => format!("fab work: room {path} kept: {}; nothing released{stays}. Cure that, then retry: {again}", kept.lines),
                });
                if kept.live_work {
                    room_stayed = true;
                    let had = g.rows.remove(&res).is_some() && now.is_some();
                    return Ok((had, had));
                }
                return refused(all.join("\n"), 1);
            }
        }
        let had = g.rows.remove(&res).is_some() && now.is_some();
        Ok((had, had))
    })?;
    lines.extend(shelved);
    lines.push(if released {
        format!("fab work: {res} released")
    } else if proven.is_some() {
        format!("fab work: {res} has no grant in the lease ledger (the ledger does not outlive a reboot, and an ended TTL sweeps it); the room's lock lease:{} and lane/{lane}'s lease record match the presented lease and {seat}, so the room retires on that proof", proven.as_deref().map_or_else(String::new, |p| crate::text::cut(p, 8)))
    } else {
        format!("fab work: {res} is not claimed (its lease is already released); judging its room on a fresh proof, no lease touched")
    });
    if retire && room_stayed {
        lines.push(format!("fab work: room {path} stays: live work is still in it, and the claim ended all the same"));
    } else if retire {
        let why = match gone.filter(|_| !landed) {
            Some(reason) => format!("superseded: {reason}"),
            None if !landed => format!("{branch} is pushed; {proof}"),
            None => proof.clone(),
        };
        lines.push(format!("fab work: room {path} removed ({why})"));
    } else if off {
        let room = room.as_ref().expect("off lane is a room");
        lines.push(format!(
            "fab work: room {path} left as it is: it {}. Back on its lane: {}",
            off_lane(room, &lane),
            switch_back(&path, &lane)
        ));
        if !released {
            lines.push(format!("fab work: nothing released: {res} holds no lease"));
            return refused(lines.join("\n"), 1);
        }
    } else if room.is_some() {
        if kind.is_none() {
            lines.push(format!("fab work: room {path} kept: it is a seat's home or a room another part of fleet removes, not a lane's own room"));
        } else {
            lines.push(format!("fab work: room {path} kept: {proof}"));
            // The words a kept room is told with read the one answer the gate above already took, so a release asks
            // the remote once however it ends. A room with no proof of its own (already retired) is never told.
            let words = asked.map(|(far, asked)| (far.to_owned(), asked)).or_else(|| remote.as_deref().and_then(|far| tip.as_deref().map(|_| (far.to_owned(), on_remote(&git, &root, far, &[branch.as_str()]).remove(&branch).unwrap_or(Asked {
                state: OnRemote::Unknown,
                why: "the remote did not answer for it".to_owned(),
                oid: None,
            })))));
            if let Some((far, asked)) = words.as_ref() {
                let tip = tip.map(|t| crate::text::cut(&t, 12)).unwrap_or_default();
                match &asked.state {
                    // The remote holds the branch, so its commits are not alone here: the room is kept for the proof
                    // alone, and the reader is not sent to push what is already there.
                    OnRemote::Yes => lines.push(format!("fab work: the room stays because {proof}; {branch} is already on {far} ({tip}), so nothing to push. Retire it by landing the lane, or --superseded=REASON if it will never land")),
                    OnRemote::No => lines.push(format!("fab work: the room stays because {branch} is on no remote (asked {far}: git ls-remote --heads {far} names no {branch}). This ends it, and the branch stays: git -C {0} push {far} {branch} && fab work release {lane} --stale --repo {0}", root.display())),
                    OnRemote::Unknown => lines.push(format!("fab work: the room stays because whether {branch} is on {far} is UNKNOWN: git ls-remote --heads {far} did not read ({}). Nothing pushed and nothing released; read it yourself: git -C {1} ls-remote {far}", crate::text::sentence(&asked.why, 120), root.display())),
                };
            } else if remote.is_none() {
                // A repository with no remote at all: there is nothing to ask, so the answer says that, and never the
                // UNKNOWN of a remote that could not be reached.
                let why = no_remote_why.as_deref().map(|why| format!(" (git remote did not read: {})", crate::text::sentence(why, 120))).unwrap_or_default();
                lines.push(format!("fab work: the room stays because {branch} is on no remote: this repository names none to ask{why}. Nothing pushed and nothing released; the branch stays. To end it: land {branch} onto the trunk, or --superseded=REASON if it will never land"));
            } else if grant.is_none() && gone.is_none() {
                lines.push(format!("fab work: next: land {branch} onto the trunk, then retry: fab work release {lane} (or, if it will never land: --superseded=REASON retires the room only and keeps the branch)"));
            }
        }
        if grant.is_none() && gone.is_none() {
            return refused(lines.join("\n"), 1);
        }
    }
    lines.push(format!(
        "fab work: branch {branch} kept{}",
        if landed {
            format!(" ({proof})")
        } else if off {
            "; its commits stay reachable there".to_owned()
        } else {
            format!("; its commits stay reachable there (`fab work claim {lane}` re-opens the room)")
        }
    ));
    let root_text = root.display().to_string();
    tasks.board.record_lane(tasks.root(), LaneChange::Release { root: root_text, lane: lane.clone(), path: path.clone(), retired: retire });
    Ok(lines)
}

/// `--superseded REASON --tip SHA --by SHA`: the receipt of [`release_lane`]'s supersession for a tip whose room is gone or
/// has moved on. It takes no lease and touches no room or branch. Whether the successor carries the debt is the reader's
/// to judge, each time it reads (fleetd-hooks facts/owed_by.rs).
fn file_superseded(tasks: &crate::Tasks, settings: &Settings, opts: &Opts, pos: &[String], cwd: &str, caller: &Caller) -> Result<Vec<String>, Stop> {
    let (Some(reason), Some(tip), Some(by), [branch]) = (opts.get("--superseded"), opts.get("--tip"), opts.get("--by"), pos) else {
        return refused("fab work: a receipt without a room takes all of <branch> --superseded REASON --tip SHA --by SHA; nothing filed", 2);
    };
    if let Some(other) = opts.keys().find(|k| !["--superseded", "--tip", "--by", "--repo", "--seat"].contains(k)) {
        return refused(format!("fab work: --tip and --by file a receipt alone and take no {other}; nothing filed"), 2);
    }
    if reason.trim().is_empty() || reason.contains('\n') || reason.chars().count() > settings.retire.reason_max {
        return refused(format!("fab work: --superseded takes one printable line of at most {} characters; nothing filed", settings.retire.reason_max), 2);
    }
    let branch = if branch.contains('/') { branch.clone() } else { format!("lane/{branch}") };
    if !branch.split('/').all(lane_ok) {
        return refused(format!("fab work: {branch} is not a branch a land row can name; nothing filed"), 2);
    }
    let seat = actor("release", opts, caller)?;
    let root = root_of(opts, cwd)?;
    let git = Git { timeout: settings.git_timeout };
    let commit = |word: &str| -> Result<String, Stop> {
        let ran = git.run(&root, &["rev-parse", "--verify", "-q", "--end-of-options", &format!("{word}^{{commit}}")]);
        if ran.ok() { Ok(ran.out) } else { refused(format!("fab work: {word} is no commit here; nothing filed"), 1) }
    };
    let (tip, by) = (commit(tip)?, commit(by)?);
    if tip == by {
        return refused("fab work: a tip does not supersede itself; nothing filed", 2);
    }
    crate::retire::file_superseded(settings, tasks.root(), &root, seat, &branch, &tip, &by, reason)
        .map_err(|keep| Stop::Unknown(format!("the receipt was not filed: {}", keep.why())))?;
    Ok(vec![format!("fab work: {branch} at {} filed as superseded by {}; the owed line leaves it out while that commit is on main or inside a newer tip of {seat} that is still owed or queued", crate::text::cut(&tip, 12), crate::text::cut(&by, 12))])
}

/// `occupied` is the census's own answer read before this ran. A claim NEVER moves a folder that somebody works in, clean
/// or not: where there is an occupant the room is left exactly as it is and nothing is pushed to the notes (the occupancy
/// arm says what has to happen first); `out` takes the one line that says how far the lane stands from the trunk, so the
/// caller can say it on the answer's own line beside the claim's four fields.
///
/// `held`: a live lease stands on the lane, so this claim renews it and takes nothing back. The folder is not moved: a
/// room cut with `--at` stands behind main on purpose.
#[allow(clippy::too_many_arguments)]
fn taken_back(tasks: &crate::Tasks, settings: &Settings, git: &Git, root: &Path, path: &str, notes: &mut Vec<String>, occupied: Result<Option<String>, Keep>, held: bool, out: &mut Option<String>) {
    let Ok(occupied) = occupied else {
        *out = Some(format!("fab work: occupancy of {path} is UNKNOWN (process census unreadable); the folder is left as it is and main is not merged into it"));
        return;
    };
    let Some(Apart { trunk_ref, trunk_sha, tip, behind, ahead: not_on_main }) = apart(settings, git, root, path) else { return };
    let room = Path::new(path);
    let short = crate::vcs::trunk_ref_full(&trunk_ref).map(|r| r.trim_start_matches("refs/remotes/").to_owned()).unwrap_or_else(|| trunk_ref.clone());
    let main_word = short.rsplit('/').next().unwrap_or(&short);
    if let Some(held) = occupied {
        // The folder stays where it is: nobody merges into a room a live process stands in.
        *out = Some(format!(
            "fab work: old lane: {behind} behind main ({short}), {not_on_main} commits not on main; the room is OCCUPIED ({held}), so the folder is left as it is and main is not merged into it: finish or move that work out, then `git -C {path} merge {short}`"
        ));
        return;
    }
    // What was READ of the old lane, not what was done with it: this claim may still refuse below, so nothing has been
    // taken back here. A lane standing exactly on main stands nowhere from it: there is nothing read and no line.
    if behind != 0 || not_on_main != 0 {
        notes.push(format!("fab work: NOTE old lane: {behind} behind main ({short}), {not_on_main} commits not on main"));
    }
    if behind == 0 {
        return;
    }
    let mut why = String::new();
    if not_on_main == 0 && !held && !dirty_of(git, path).kept() {
        match record_stands(tasks, settings, root, &tip) {
            Standing::TakenOut => {
                notes.push(format!("fab work: NOTE the lane is taken out of {main_word} by SHA: {}: the landing record names this tip as taken out, so the branch is left where it is ({} -> {}), and main is not merged into it", crate::text::cut(&tip, 12), crate::text::cut(&tip, 12), crate::text::cut(&trunk_sha, 12)));
                return;
            }
            Standing::Unread => {
                notes.push(format!("fab work: NOTE the landing record could not be read, so the lane is left where it is ({}): nothing is moved on a record that did not answer", crate::text::cut(&tip, 12)));
                return;
            }
            Standing::Moves => {}
        }
        let moved = git.run(room, &["merge", "--ff-only", &trunk_sha]);
        if moved.ok() {
            notes.push(format!("fab work: NOTE the lane is on {main_word} and the folder was clean: moved to it by itself ({} -> {})", crate::text::cut(&tip, 12), crate::text::cut(&trunk_sha, 12)));
            return;
        }
        why = format!(" ({})", moved.err.trim());
    }
    notes.push(format!("fab work: NOTE the one command that merges main: git -C {path} merge {short}{why}"));
}

enum Standing {
    /// The record holds the tip, or says nothing of it: the room moves as it did.
    Moves,
    /// The record names the tip as not landed: taken out of main again, or handed in and not answered yet.
    TakenOut,
    /// The record did not read, or its row is of another project: nothing moves on it.
    Unread,
}

fn record_stands(tasks: &crate::Tasks, settings: &Settings, root: &Path, tip: &str) -> Standing {
    if settings.land_record_first != "on" {
        return Standing::Moves;
    }
    let doc = crate::workgc::land_doc_for(tasks.root());
    match crate::vcs::record_word(&doc, tip, project_of_root(tasks.root(), root).as_deref()) {
        crate::vcs::RecordWord::Unlanded => Standing::TakenOut,
        crate::vcs::RecordWord::Unknown => Standing::Unread,
        crate::vcs::RecordWord::Landed | crate::vcs::RecordWord::Unmentioned => Standing::Moves,
    }
}

/// How far a room stands from the trunk.
struct Apart {
    trunk_ref: String,
    trunk_sha: String,
    tip: String,
    behind: u64,
    ahead: u64,
}

/// None when a read did not answer: a count nobody read is never a 0.
fn apart(settings: &Settings, git: &Git, root: &Path, path: &str) -> Option<Apart> {
    let (trunk_ref, common) = trunk_here(settings, git, root).ok()?;
    let tip = room_of_tip(git, path)?;
    let trunk_sha = fleetd_infra::revlist_cache::resolve_ref_sha_no_spawn(root, &trunk_ref)?;
    let count = |from: &str, to: &str| {
        if from == to {
            return Some(0);
        }
        fleetd_infra::revlist_cache::count_one_way(&common, from, to, || {
            let ran = git.run(Path::new(path), &["rev-list", "--count", "--end-of-options", &format!("{from}..{to}")]);
            ran.ok().then(|| ran.out.trim().parse::<u64>().ok()).flatten().ok_or_else(|| "git rev-list did not answer".to_owned())
        })
        .ok()
    };
    let (behind, ahead) = (count(&tip, &trunk_sha)?, count(&trunk_sha, &tip)?);
    Some(Apart { trunk_ref, trunk_sha, tip, behind, ahead })
}

/// The tip a room stands on, read from its own HEAD; None when it does not read.
fn room_of_tip(git: &Git, path: &str) -> Option<String> {
    let ran = git.run(Path::new(path), &["rev-parse", "--verify", "-q", "--end-of-options", "HEAD"]);
    ran.ok().then_some(ran.out.trim().to_owned()).filter(|s| !s.is_empty())
}

/// The trunk as this checkout last saw it, with the checkout's git directory.
fn trunk_here(settings: &Settings, git: &Git, root: &Path) -> Result<(String, PathBuf), String> {
    let (_, common) = crate::vcs::common_of(root).ok_or("the checkout's git directory does not read")?;
    let caps = crate::vcs::CAPS;
    let walk = Git { timeout: settings.board.walk_timeout };
    let mut kept = crate::kept::Kept::direct(settings.board.git_file_bytes);
    let main = crate::vcs::Repo::new(&mut kept, git, &walk, root.to_path_buf(), common.clone(), caps, 0).trunk_read(false)?.0;
    Ok((main, common))
}

#[allow(clippy::too_many_arguments)]
fn release_stale(tasks: &crate::Tasks, book: &Book, git: &Git, root: &Path, lane: &str, res: &str, seat: &str, caller_pid: Option<u32>) -> Result<(Vec<String>, bool), Stop> {
    let (path, room) = room_of(git, root, lane, true)?;
    let book_now = book.read()?;
    let (grant, ended) = (book_now.live(res).cloned(), book_now.rows.get(res).and_then(Value::as_object).cloned());
    if let Some(g) = &grant {
        let holder = g.get("holder").and_then(Value::as_str).unwrap_or("");
        if holder == seat {
            return refused(format!("fab work: {res} is your own live grant; release it with its token: fab work release {lane} --lease ID (`fab work list` reprints it)"), 1);
        }
        let Some(measured) = tasks.holder_liveness(holder, g.get("session").and_then(Value::as_str)) else {
            return Err(Stop::Unknown("release holder liveness deferred (no seat-domain reader bound); nothing released".into()));
        };
        let measured = if matches!(measured, "live" | "stale" | "unknown") { measured } else { "unknown" };
        if measured != "stale" {
            return refused(format!("fab work: {res} is held by {holder}, whose liveness reads {measured}, not stale; --stale frees only an ended lease or a holder measured gone. Nothing released; ask {holder}, or wait for its TTL"), 1);
        }
        if room.is_some() {
            let found = crate::retire::occupants_by(caller_pid, Path::new(&path))
                .map_err(|_| Stop::Refused(format!("fab work: occupancy of {path} is UNKNOWN (process census unreadable); room and lease kept"), 1))?;
            if let Some(held) = found {
                return refused(format!("fab work: {path} is OCCUPIED ({held}), so {holder}'s work may be live there; nothing released"), 1);
            }
        }
    }
    let expected = grant.as_ref().or(ended.as_ref()).cloned().map(Value::Object);
    let mut lines = book.change(|g: &mut Grants| -> Result<(Vec<String>, bool), Stop> {
        if g.rows.get(res).cloned() != expected {
            return refused(format!("fab work: {res} changed since it was measured; nothing released"), 1);
        }
        if g.rows.remove(res).is_some() {
            let why = match &grant {
                Some(row) => format!("holder {} measured gone", row.get("holder").and_then(Value::as_str).unwrap_or("")),
                None => "its lease had ended".to_owned(),
            };
            Ok((vec![format!("fab work: {res} released stale ({why}, by {seat})")], true))
        } else if room.is_none() {
            // Said with rc 0, a mistyped lane read as released.
            refused(format!("fab work: {res} has no grant on record and lane {lane} has no room; nothing released"), 1)
        } else {
            Ok((vec![format!("fab work: {res} has no grant on record")], false))
        }
    })?;
    if let Some(reason) = room.as_ref().and_then(|r| r.locked.as_deref()).filter(|r| r.starts_with("lease:")) {
        let tag = &reason[6..];
        let carried = book_now.all_live().any(|(k, row)| k != res && row.get("lease").and_then(Value::as_str).is_some_and(|l| l.chars().take(8).collect::<String>() == tag));
        if !carried {
            let unlocked = git.run(root, &["worktree", "unlock", &path]);
            lines.push(if unlocked.ok() { format!("fab work: room {path} unlocked ({reason})") } else { format!("fab work: room {path} lock {reason} did not unlock ({})", unlocked.err) });
        }
    }
    let root_text = root.display().to_string();
    tasks.board.record_lane(tasks.root(), LaneChange::Release { root: root_text, lane: lane.to_owned(), path: path.clone(), retired: false });
    Ok((lines, room.is_some()))
}

/// Whether the room holds what no commit holds, so that a release of its lane is refused; one that does not read counts.
fn holds_files(git: &Git, path: &str) -> bool {
    dirty_of(git, path).kept()
}

/// Whether a branch is on a remote, asked rather than inferred.
#[derive(Clone)]
pub(crate) enum OnRemote {
    /// The remote named the branch: its commits are on it.
    Yes,
    /// The remote answered and named no such branch.
    No,
    /// The remote did not answer. NOT "no remote": an unreachable remote is an unknown, never an absence.
    Unknown,
}

/// One answer of [`on_remote`], with what git said when it did not read, and the oid the remote's own ref names when it
/// did. `workgc` reads it to prove a room's HEAD sits on the remote at the very commit it holds: a remote branch that has
/// moved since is no proof of the older commits, and answering that would need a fetch, which the reaper never does.
#[derive(Clone)]
pub(crate) struct Asked {
    pub(crate) state: OnRemote,
    pub(crate) why: String,
    pub(crate) oid: Option<String>,
}

/// Ask a remote whether it holds `branches`. A remote-tracking ref (`refs/remotes/...`) is this checkout's stale memory
/// of a remote, not the remote: a branch pushed and then pruned, or pushed from another clone, has no tracking ref
/// and sits on the remote all the same. So this reads the remote itself.
///
/// ONE PROCESS for the whole set: every asked branch is a refspec of the same `ls-remote`, so a caller judging many
/// rooms pays one remote read, not one per room. An empty set asks nothing and answers nothing.
///
/// It only ever READS: no fetch, no push, no ref written. [`Git::run_remote`] is used because the sandbox's
/// `GIT_CONFIG_GLOBAL=/dev/null` hides the stored credential helper and an https remote would answer "could not read
/// Username"; that is the documented exception for a remote op. A remote that cannot be reached is `Unknown`, so no
/// caller may take it for "on no remote" and release on an unread remote.
pub(crate) fn on_remote(git: &Git, root: &Path, remote: &str, branches: &[&str]) -> BTreeMap<String, Asked> {
    let mut out = BTreeMap::new();
    if branches.is_empty() {
        return out;
    }
    let wanted: Vec<String> = branches.iter().map(|b| format!("refs/heads/{b}")).collect();
    let mut args = vec!["ls-remote", "--heads", remote];
    args.extend(wanted.iter().map(String::as_str));
    let ran = git.run_remote(root, &args);
    if !ran.ok() {
        let why = ran.err.trim().to_owned();
        for b in branches {
            out.insert((*b).to_owned(), Asked { state: OnRemote::Unknown, why: why.clone(), oid: None });
        }
        return out;
    }
    // `<oid>\t<ref>` per line. A ref the remote did not name is `No`; one it named at another commit is `Yes` with that
    // oid, which the caller compares against its own tip before taking it as proof.
    let named: BTreeMap<&str, &str> = ran.out.lines().filter_map(|line| {
        let (oid, r) = line.split_once('\t')?;
        Some((r.trim(), oid.trim()))
    }).collect();
    for b in branches {
        let want = format!("refs/heads/{b}");
        match named.get(want.as_str()) {
            Some(oid) => out.insert((*b).to_owned(), Asked {
                state: OnRemote::Yes,
                why: String::new(),
                // The oid the remote's own ref names: a caller compares it with the tip it holds before taking it
                // as proof, so a branch that has moved since is not proof of the older commits.
                oid: (!oid.is_empty()).then(|| (*oid).to_owned()),
            }),
            None => out.insert((*b).to_owned(), Asked { state: OnRemote::No, why: String::new(), oid: None }),
        };
    }
    out
}

/// The one remote a release judges a room against: `origin` when it is there, else the first.
fn remote_of(git: &Git, root: &Path) -> (Option<String>, Option<String>) {
    let ran = git.run(root, &["remote"]);
    if !ran.ok() {
        return (None, Some(ran.err.trim().to_owned()));
    }
    match ran.out.lines().find(|line| *line == "origin").or_else(|| ran.out.lines().next()) {
        Some(line) => (Some(line.to_owned()), None),
        None => (None, None),
    }
}

/// What a room's dirt is: the files it holds, or that git could not read them and the room is dirty UNKNOWN. `kept` is
/// the yes/no a release asks ("does this room hold work?"), true either way: an unread status keeps the room.
struct Dirty {
    /// The paths `git status --porcelain` named, empty when the status did not read.
    files: Vec<String>,
    read: bool,
    /// The room's git directory holds no `index`. Git then compares against an empty index and names EVERY tracked path
    /// as deleted, which reads as a room holding twelve thousand files of work. It holds none: the deletions are the
    /// missing index itself. A commit made there records the deletion of the whole tree against the trunk, so this is
    /// the one dirt that is never committed, parked or named as uncommitted work.
    no_index: bool,
}
impl Dirty {
    fn kept(&self) -> bool { !self.read || !self.files.is_empty() }
}

/// A missing index's repair, in the words every refusal says: what is wrong, what to run, and that nothing was lost.
fn no_index_why() -> String {
    "its index is missing, so git reads every file as deleted; run `git reset` (no --hard) in the folder to write it anew, and nothing is lost".to_owned()
}

/// Whether a room's git directory holds no `index`, read with no git process of its own: the room's `.git` file alone.
fn no_index_of(path: &Path) -> bool {
    crate::vcs::gitdir_of(path).is_some_and(|dir| !dir.join("index").exists())
}

/// Read a room's dirt by naming its files. A bare "DIRTY" sends the reader back with nothing to act on, so every
/// refusal that says a room is dirty names what it is dirty of.
fn dirty_of(git: &Git, path: &str) -> Dirty {
    dirty_with(git, path, How::default())
}

/// Same status and verdict for the notice, with optional writes and lazy fetching disabled there.
fn dirty_with(git: &Git, path: &str, how: How) -> Dirty {
    let status = git.call(Path::new(path), &["status", "--porcelain", "--untracked-files=all"], how);
    let no_index = no_index_of(Path::new(path));
    if !status.ok() {
        return Dirty { files: Vec::new(), read: false, no_index };
    }
    let files: Vec<String> = status.out.lines().map(str::to_owned).collect();
    Dirty { files, read: true, no_index }
}

/// The dirt for a refusal to speak: what is wrong with the room, the named files, or the one word that says the status
/// did not read. A room with no index says so first, never as a list of files: those names are the missing index, not
/// work, and naming them sends the reader to commit the deletion of every file in the tree.
fn dirt_words(dirty: &Dirty) -> String {
    if dirty.no_index {
        return no_index_why();
    }
    if dirty.files.is_empty() {
        "the room's status did not read (dirty UNKNOWN)".to_owned()
    } else {
        dirty.files.join(", ")
    }
}

fn park_room(git: &Git, path: &str, lane: &str) -> Result<String, Stop> {
    let here = Path::new(path);
    // A room with no index reads every tracked path as deleted, so this `add -A` would stage the deletion of the whole
    // tree and the commit would record it. The park writes an index; it never commits the one that is missing.
    if no_index_of(here) {
        return refused(format!("fab work: {path} has no index: {} — the park is refused, since `git add -A` here would commit the deletion of every file (lease kept, nothing touched)", no_index_why()), 1);
    }
    let message = format!("parked {lane} {}", crate::clock::iso(crate::clock::now()));
    let said = crate::stash::lane_push(git, here, lane, &message)?;
    if !said.first().is_some_and(|l| l.starts_with("stashed ")) {
        return refused(format!("fab work: park failed: {} (room untouched, lease kept)", said.join("; ")), 1);
    }
    Ok(format!("fab work: {}. Bring them back: fab work claim {lane}, then in its room: fab work stash apply \"{message}\" --lane", said.join("; ")))
}

pub(crate) fn project_of_root(state_root: &Path, root: &Path) -> Option<String> {
    let root_text = root.to_str()?;
    let doc: Value = fleetd_infra::fs::shared_target(&state_root.join("registry.json"))
        .and_then(|p| fleetd_infra::fs::read_regular(&p))
        .ok()
        .and_then(|b| fleetd_infra::json::decode(&b).ok())?;
    doc.get("projects")
        .and_then(Value::as_object)
        .and_then(|p| p.iter().find(|(_, r)| r.get("path").and_then(Value::as_str) == Some(root_text)).map(|(k, _)| k.clone()))
}

#[allow(clippy::too_many_arguments)]
fn landedness(
    resident: &mut crate::board::Resident,
    st: &Settings,
    git: &Git,
    root: &Path,
    lane: &str,
    doc: &crate::workgc::LandDoc,
    project: Option<&str>,
    first: bool,
    shadow: Option<&Path>,
) -> crate::vcs::Verdict {
    let asked = std::collections::BTreeSet::from([lane.to_owned()]);
    let verdict = with_repo(resident, st, git, root, |repo| repo.lanes_landed(&asked, doc, project, first, shadow).remove(lane))
        .ok()
        .flatten()
        .unwrap_or(crate::vcs::Verdict { state: crate::vcs::LANE_UNKNOWN, proof: "landedness UNKNOWN".into() });
    let record_unlanded = first
        && resolve_ref_fast(git, root, &format!("refs/heads/lane/{lane}"))
            .is_some_and(|tip| crate::vcs::record_word(doc, &tip, project) == crate::vcs::RecordWord::Unlanded);
    if verdict.state == crate::vcs::LANE_UNLANDED && !record_unlanded {
        let fetched = with_repo(resident, st, git, root, |repo| repo.fetch_trunk_once());
        if matches!(fetched, Ok(Ok(()))) {
            let asked = std::collections::BTreeSet::from([lane.to_owned()]);
            if let Some(second) = with_repo(resident, st, git, root, |repo| repo.lanes_landed(&asked, doc, project, first, shadow).remove(lane)).ok().flatten() {
                if second.state != crate::vcs::LANE_UNLANDED {
                    return second;
                }
            }
        }
    }
    verdict
}

#[allow(clippy::too_many_arguments)] // the release's request and the readings it already holds
fn gone_grant_proof(
    state: &Path,
    git: &Git,
    root: &Path,
    path: &str,
    room: Option<&Room>,
    lane: &str,
    lease: Option<&str>,
    ended: Option<&serde_json::Map<String, Value>>,
    seat: &str,
    stale: bool,
    book: &Book,
    res: &str,
) -> Result<Option<String>, Stop> {
    let Some(reason) = room.and_then(|r| r.locked.clone()).filter(|r| r.starts_with("lease:")) else {
        return Ok(None);
    };
    let lock_id = reason.strip_prefix("lease:").unwrap_or_default();
    let id8 = crate::text::cut(lock_id, 8);
    if stale && lease.is_none() && !id8.is_empty() {
        let book_now = book.read().map_err(|why| Stop::Refused(format!("fab work: the lease book did not read ({why}); the room and its lock are kept, nothing released"), 1))?;
        let live: Vec<(&str, &Grant)> = book_now.all_live().filter(|(k, _)| *k != res).collect();
        if let Some((other, grant)) = live.iter().find(|(_, g)| g.get("lease").and_then(Value::as_str).is_some_and(|l| crate::text::cut(l, 8) == id8)) {
            let holder = grant.get("holder").and_then(Value::as_str).unwrap_or("None");
            let theirs = crate::custody::worktree_lane(other).unwrap_or_default();
            return refused(format!("fab work: room {path} is locked {reason}, and a live grant of lane {theirs} ({holder}) holds that lease; that room is somebody's, so it stays and nothing is released; ask {holder}, or wait for its TTL"), 1);
        }
        return Ok(Some(lock_id.to_owned()));
    }
    let front = state.join("fleetd-front");
    let same = |who: &str| fleetd_seats::record::same_seat_name(state, &front, who, seat);
    let own = || {
        let word = |key: &str| {
            let ran = git.run(root, &["config", "--get-all", &format!("branch.lane/{lane}.{key}")]);
            (ran.code == 0).then(|| ran.out.lines().last().unwrap_or("").trim().to_owned())
        };
        let id = word("fabLeaseId").filter(|id| !id.is_empty() && reason == format!("lease:{id}"))?;
        word("fabLeaseHolder").filter(|holder| same(holder))?;
        let of = |k: &str| ended.and_then(|g| g.get(k)).and_then(Value::as_str).unwrap_or("");
        (ended.is_none() || (same(of("holder")) && of("lease").starts_with(&id))).then_some(id)
    };
    if let Some(id) = lease.is_none().then(own).flatten() {
        return Ok(Some(id));
    }
    let Some(lease) = lease else {
        // With no grant on record there is no lease id to present — `fab work list` reprints nothing — so sending the
        // caller back with the command it just ran would loop. --stale is the way out: it reads the room's own lock.
        return refused(format!("fab work: room {path} is locked {reason} and the lease ledger carries no grant for it (a reboot or an ended TTL dropped it); there is no lease to present, so free the room with: fab work release {lane} --stale --repo {}", root.display()), 1);
    };
    let record = |key: &str| -> Result<Option<String>, Stop> {
        let name = format!("branch.lane/{lane}.{key}");
        let ran = git.run(root, &["config", "--get-all", &name]);
        match ran.code {
            0 => Ok(ran.out.lines().last().map(|l| l.trim().to_owned())),
            1 => Ok(None),
            _ => Err(Stop::Refused(
                format!("fab work: lane {lane}'s lease record ({name}) could not read ({}); the room and its lock are kept, nothing released", unread_why(&ran)),
                1,
            )),
        }
    };
    let (id, holder) = match (record("fabLeaseId"), record("fabLeaseHolder")) {
        (Ok(id), Ok(holder)) => (id, holder),
        (Err(stop), _) | (_, Err(stop)) => return Err(stop),
    };
    let word = |k: &str| ended.and_then(|g| g.get(k)).and_then(Value::as_str);
    let id8 = crate::text::cut(lease, 8);
    let why = if reason != format!("lease:{id8}") {
        Some(format!("the room is locked {reason}, not by the presented lease"))
    } else if id.as_deref() != Some(id8.as_str()) {
        Some(format!("lane/{lane}'s lease record names lease {}, not the presented one", id.as_deref().unwrap_or("<none>")))
    } else if !holder.as_deref().is_some_and(&same) {
        Some(format!("lane/{lane}'s lease record names holder {}", holder.as_deref().unwrap_or("<none>")))
    } else if ended.is_some() && (word("lease") != Some(lease) || !word("holder").is_some_and(&same)) {
        Some(format!("the ended grant on record is {}'s under another lease", word("holder").unwrap_or("None")))
    } else {
        None
    };
    match why {
        Some(why) => refused(format!("fab work: {why}; no grant in the ledger to prove otherwise, so room {path} and its lock are kept; nothing released"), 1),
        None => Ok(Some(lease.to_owned())),
    }
}

/// Retirement re-reads both witnesses at each check; the notice supplies one pass for all rooms.
fn room_custody(held: Option<String>, panes: impl FnOnce() -> Result<Vec<String>, String>) -> Result<(), Keep> {
    if let Some(held) = held {
        return Err(Keep::Refused("live-work", format!("OCCUPIED ({held})")));
    }
    match panes().map_err(|why| Keep::Unknown(format!("cannot prove the room is pane-free: {why}")))? {
        bound if bound.is_empty() => Ok(()),
        // A bound pane keeps the claim too, unlike live work.
        bound => Err(Keep::Refused("pane-bound", format!("pane(s) bound to the room: {}", bound.join(",")))),
    }
}

#[allow(clippy::too_many_arguments)] // the room, the proofs the release already holds and the pane reading
fn retire_room(st: &Settings, state: &Path, root: &Path, path: &str, kind: &'static str, lease: Option<&str>, branch: &str, tip: Option<&str>, superseded_by: Option<&str>, landed: bool, caller_pid: Option<u32>, panes: Panes) -> (Option<crate::retire::Kept>, Option<String>) {
    let mut shelved = None;
    let cx = crate::retire::Cx::new(st, state);
    let reason = lease.map(|l| format!("lease:{}", crate::text::cut(l, 8)));
    let room = Path::new(path);
    let custody = || room_custody(crate::retire::occupants_by(caller_pid, room)?, || panes().map(|p| p.at(room)));
    let want = crate::retire::Want { kind, phantom: false, lease_lock: reason.as_deref() };
    let mut observe = || -> Result<crate::retire::Snap, Keep> {
        custody()?;
        let mut got = crate::retire::snapshot(&cx, root, room, &want);
        if matches!(got, Err(Keep::Refused("ignored-keepsake", _))) {
            if let Some(said) = crate::retire::shelve_outputs(&cx, root, room, tip.unwrap_or(""))? {
                shelved = Some(said);
                got = crate::retire::snapshot(&cx, root, room, &want);
            }
        }
        let mut snap = got?;
        if snap.branch.as_deref() != Some(&format!("refs/heads/{branch}")) || tip.is_some_and(|t| t != snap.head) {
            return Err(Keep::Unknown("the room's tip or branch changed after release qualified it".into()));
        }
        if tip.is_some() {
            snap.superseded_by = superseded_by.map(str::to_owned);
        }
        Ok(snap)
    };
    let mut last = |snap: &crate::retire::Snap| -> Result<(), Keep> {
        custody()?;
        if crate::retire::lease_lock(&snap.admin, reason.as_deref(), st.retire.output_bytes)? != snap.lease_lock {
            return Err(Keep::Refused("release-lock", "worktree lock changed after preservation; no lock lifted".into()));
        }
        Ok(())
    };
    let mut remove = |snap: &crate::retire::Snap| crate::retire::remove_room(&cx, root, snap, reason.as_deref(), landed);
    let done = crate::retire::retire(&cx, root, room, &mut observe, &mut last, &mut remove);
    // What stayed says whether it stayed because a process is still working here: that keeps the FOLDER alone, and every
    // other reason keeps the claim too, a release finishing whole.
    (done.kept(), shelved)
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
            &["commit", "-q", "--allow-empty", "-m", "test(release): every late intent", "-m", "Fleet-Seat: fleet-demovc-qwen-2"],
            &["commit", "-q", "--allow-empty", "-m", "merge origin/main into the lane", "-m", "Fleet-Seat: fleet-demovc-qwen-2"],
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
        let want = format!("task/26264 is being built: fleet-demovc-qwen-2, lane newer-intent-16264, tip {}, 0 min ago", &tip[..11]);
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
        assert_eq!(ask("fleet-demonc", "claim", &["neon-14583-helper-count-agy-devin-1224"]).code, 0);

        let second = ask("fleet-demonc", "claim", &["helper-fleet-demonc-task-14583"]);
        assert_ne!(second.code, 0, "second lane without --because must be refused");
        assert!(second.stderr().contains("neon-14583-helper-count-agy-devin-1224"), "{}", second.stderr());
        assert!(second.stderr().contains("task/24583"), "{}", second.stderr());
        assert!(second.stderr().contains("--because"), "{}", second.stderr());
        assert!(second.stderr().contains("fab work release neon-14583-helper-count-agy-devin-1224"), "{}", second.stderr());
        assert!(!repo.with_file_name("proj-wt").join("helper-fleet-demonc-task-14583").exists());

        assert_eq!(ask("fleet-demonc", "claim", &["helper-fleet-demonc-task-14583", "--because", "   "]).code, 2);

        let sliced = ask("fleet-demonc", "claim", &["helper-fleet-demonc-task-14583", "--because", "slice 2: docs"]);
        assert_eq!(sliced.code, 0, "{}", sliced.stderr());
        assert!(sliced.stderr().contains("neon-14583-helper-count-agy-devin-1224"), "{}", sliced.stderr());
        assert!(sliced.stderr().contains("slice 2: docs"), "{}", sliced.stderr());
        let claims: Value = serde_json::from_slice(&std::fs::read(root.join("chat/.claims.json")).unwrap()).unwrap();
        assert_eq!(claims["worktree:proj:helper-fleet-demonc-task-14583"]["because"], "slice 2: docs");

        assert_eq!(ask("fleet-demovc-qwen-2", "claim", &["qwen2-14583-review"]).code, 0, "other seat allowed");

        assert_eq!(ask("fleet-demonc", "claim", &["custom-slice", "--task", "task/24582"]).code, 0);
        let dup_task = ask("fleet-demonc", "claim", &["helper-fleet-demonc-task-14582"]);
        assert_ne!(dup_task.code, 0);
        assert!(dup_task.stderr().contains("custom-slice"), "{}", dup_task.stderr());

        assert_eq!(ask("fleet-demovc-qwen-2", "claim", &["helper-fleet-demovc-qwen-2-task-14564"]).code, 0);
        assert_eq!(ask("fleet-demovc-qwen-2", "claim", &["helper-fleet-demovc-qwen-2-task-14565"]).code, 0);
        assert_eq!(ask("fleet-demonc", "claim", &["neon-alpha-1224"]).code, 0);
        assert_eq!(ask("fleet-demonc", "claim", &["neon-beta-1224"]).code, 0);

        assert_eq!(ask("fleet-demonc", "release", &["custom-slice"]).code, 0);
        assert_eq!(ask("fleet-demonc", "claim", &["helper-fleet-demonc-task-14582"]).code, 0);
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
        let first_args = fleetd_seats::duty::helper_claim_args("fleet-demonc", "task/24333", false).unwrap();
        let first = ask("fleet-demonc", "claim", &first_args[2..], now);
        assert_eq!(first.code, 0, "try 1 claim must succeed: {}", first.stderr());

        let second_args = fleetd_seats::duty::helper_claim_args("fleet-demonc", "task/24333-b", true).unwrap();
        let second = ask("fleet-demonc", "claim", &second_args[2..], now);
        assert_eq!(second.code, 0, "try 2 (-b) claim must succeed beside try 1's live lane: {}", second.stderr());

        let rel = ask("fleet-demonc", "release", &["helper-fleet-demonc-task-14333".to_owned()], now);
        assert_eq!(rel.code, 0, "{}", rel.stderr());
        let quiet = now - std::time::Duration::from_secs(7200);
        let b_room = repo.with_file_name("proj-wt").join("helper-fleet-demonc-task-14333-b");
        let b_gitdir = crate::vcs::gitdir_of(&b_room).unwrap();
        std::fs::File::options().append(true).open(b_gitdir.join("logs/HEAD")).unwrap().set_modified(quiet).unwrap();
        let mut claims: Value = serde_json::from_slice(&std::fs::read(root.join("chat/.claims.json")).unwrap()).unwrap();
        let old_iso = crate::clock::iso(quiet.duration_since(std::time::UNIX_EPOCH).unwrap().as_secs_f64());
        claims["worktree:proj:helper-fleet-demonc-task-14333-b"]["ts"] = json!(old_iso);
        std::fs::write(root.join("chat/.claims.json"), claims.to_string()).unwrap();

        let followup = ask("fleet-demonc", "claim", &first_args[2..], now);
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

        assert_eq!(ask("fleet-demonc", "claim", &["neon-14721-first"]).code, 0);
        let room = repo.with_file_name("proj-wt").join("neon-14721-first");
        std::fs::write(room.join("done.txt"), b"done\n").unwrap();
        git_at_date(&room, &["add", "done.txt"]);
        git_at_date(&room, &["commit", "-q", "-m", "done 14721"]);
        git_at_date(&repo, &["merge", "-q", "--no-ff", "--no-edit", "lane/neon-14721-first"]);

        // Follow-up helper lane for the same task must be admitted without --because.
        let followup = ask("fleet-demonc", "claim", &["helper-fleet-demonc-task-14721"]);
        assert_eq!(followup.code, 0, "landed lane must not block follow-up claim: {}", followup.stderr());

        // A freshly cut lane with no commit yet must still block a second claim without --because.
        assert_eq!(ask("fleet-demonc", "claim", &["neon-14722-fresh"]).code, 0);
        let blocked_fresh = ask("fleet-demonc", "claim", &["helper-fleet-demonc-task-14722"]);
        assert_ne!(blocked_fresh.code, 0, "fresh lane without commits must still block duplicate claim");
        assert!(blocked_fresh.stderr().contains("neon-14722-fresh"), "{}", blocked_fresh.stderr());

        // An unlanded lane with a commit not on main must still block a second claim without --because.
        assert_eq!(ask("fleet-demonc", "claim", &["neon-14723-wip"]).code, 0);
        let wip_room = repo.with_file_name("proj-wt").join("neon-14723-wip");
        std::fs::write(wip_room.join("wip.txt"), b"wip\n").unwrap();
        git_at_date(&wip_room, &["add", "wip.txt"]);
        git_at_date(&wip_room, &["commit", "-q", "-m", "wip 14723"]);
        let blocked_wip = ask("fleet-demonc", "claim", &["helper-fleet-demonc-task-14723"]);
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

    /// danger: refusal: without this teeth a turned address stays turned — the guard (rules/shared_checkout.ts)
    /// refuses every change of a shared remote address, the way back too, and this is the way back.
    #[test]
    fn a_turned_address_is_put_back_by_one_command_taking_no_address() {
        let (root, repo) = estate("repair-put-back");
        // The checkout was turned away: its origin points somewhere new.
        let away = "git@example.invalid:someone/else.git";
        let turn = git_in(&repo, &["remote", "add", "origin", away]);
        assert!(turn.status.success(), "the turn stands: {}", String::from_utf8_lossy(&turn.stderr));
        // The records hold the address the project had.
        let had = "git@example.invalid:akapug/proj.git";
        let name = "proj";
        let clone = root.join("land").join(name).join(".git");
        std::fs::create_dir_all(&clone).unwrap();
        std::fs::write(clone.join("config"), format!("[remote \"origin\"]\n\turl = {had}\n")).unwrap();
        // The checkout's registry record, by its path.
        std::fs::write(root.join("registry.json"), json!({"projects": {name: {"path": repo.to_str().unwrap(), "kind": "git"}}}).to_string()).unwrap();
        let row = format!("{name}={}", fleetd_infra::json::encode_compact_sorted(&json!({"url": had, "trunk": "main"})).unwrap());
        std::fs::write(root.join("settings.json"), json!({"land.next.projects": [row]}).to_string()).unwrap();
        // ONE command, taking no address: it reads the record and writes it back.
        let args: Vec<String> = ["--repo", repo.to_str().unwrap()].map(String::from).into();
        let said = work_at(
            &crate::Tasks::open(&root),
            "repair-remote",
            &args,
            repo.to_str().unwrap(),
            &Caller { principal_id: "seat-me", name: Some("seat-me"), project_id: None, session_id: None },
            None,
            &|| Ok(Default::default()),
            std::time::SystemTime::now(),
        )
        .expect("the work door answers");
        assert_eq!(said.code, 0, "the repair is taken: {}", said.stderr());
        let now = git_in(&repo, &["config", "--get", "remote.origin.url"]);
        assert_eq!(String::from_utf8_lossy(&now.stdout).trim(), had, "the address is put back");
        // Both addresses said.
        let out = said.stdout();
        assert!(out.contains(had) && out.contains(away), "both addresses said: {out}");
        std::fs::remove_dir_all(root.parent().unwrap()).unwrap();
    }

    /// danger: lost-data: a repair that rewrites an already-right address is a write where there is nothing to
    /// fix, and the write is the only thing standing between the checkout and its own config's history.
    #[test]
    fn an_already_right_address_writes_nothing() {
        let (root, repo) = estate("repair-already");
        let had = "git@example.invalid:akapug/proj.git";
        let turn = git_in(&repo, &["remote", "add", "origin", had]);
        assert!(turn.status.success());
        let name = "proj";
        let clone = root.join("land").join(name).join(".git");
        std::fs::create_dir_all(&clone).unwrap();
        std::fs::write(clone.join("config"), format!("[remote \"origin\"]\n\turl = {had}\n")).unwrap();
        std::fs::write(root.join("registry.json"), json!({"projects": {name: {"path": repo.to_str().unwrap(), "kind": "git"}}}).to_string()).unwrap();
        let row = format!("{name}={}", fleetd_infra::json::encode_compact_sorted(&json!({"url": had, "trunk": "main"})).unwrap());
        std::fs::write(root.join("settings.json"), json!({"land.next.projects": [row]}).to_string()).unwrap();
        let before = std::fs::read(repo.join(".git/config")).unwrap();
        let args: Vec<String> = ["--repo", repo.to_str().unwrap()].map(String::from).into();
        let said = work_at(
            &crate::Tasks::open(&root),
            "repair-remote",
            &args,
            repo.to_str().unwrap(),
            &Caller { principal_id: "seat-me", name: Some("seat-me"), project_id: None, session_id: None },
            None,
            &|| Ok(Default::default()),
            std::time::SystemTime::now(),
        )
        .expect("the work door answers");
        assert_eq!(said.code, 0, "the repair answers already right: {}", said.stderr());
        let after = std::fs::read(repo.join(".git/config")).unwrap();
        assert_eq!(before, after, "an already-right address writes nothing");
        std::fs::remove_dir_all(root.parent().unwrap()).unwrap();
    }

    /// danger: refusal: a repair that guessed an address, or wrote one when no record held it, would point a
    /// checkout somewhere new — exactly what this verb must never do.
    #[test]
    fn no_record_says_so_and_writes_nothing() {
        let (root, repo) = estate("repair-no-record");
        let away = "git@example.invalid:someone/else.git";
        let turn = git_in(&repo, &["remote", "add", "origin", away]);
        assert!(turn.status.success());
        // The registry names the project, but the engine has NO clone of it and no land row holds the address.
        let name = "proj";
        std::fs::write(root.join("registry.json"), json!({"projects": {name: {"path": repo.to_str().unwrap(), "kind": "git"}}}).to_string()).unwrap();
        std::fs::write(root.join("settings.json"), json!({"land.next.projects": []}).to_string()).unwrap();
        let before = std::fs::read(repo.join(".git/config")).unwrap();
        let args: Vec<String> = ["--repo", repo.to_str().unwrap()].map(String::from).into();
        let said = work_at(
            &crate::Tasks::open(&root),
            "repair-remote",
            &args,
            repo.to_str().unwrap(),
            &Caller { principal_id: "seat-me", name: Some("seat-me"), project_id: None, session_id: None },
            None,
            &|| Ok(Default::default()),
            std::time::SystemTime::now(),
        )
        .expect("the work door answers");
        assert_ne!(said.code, 0, "no record says so and refuses");
        let after = std::fs::read(repo.join(".git/config")).unwrap();
        assert_eq!(before, after, "no record writes nothing");
        let err = said.stderr();
        assert!(err.contains("fleet-demohd-expert"), "the refusal names fleet-demohd-expert: {err}");
        std::fs::remove_dir_all(root.parent().unwrap()).unwrap();
    }

    /// danger: reached-people: a turned checkout called already right keeps its pushes going to the other repository.
    #[test]
    fn the_row_of_the_project_it_was_turned_to_is_no_record_of_this_one() {
        let (root, repo) = estate("repair-other-project");
        let (had, away) = ("git@example.invalid:akapug/proj.git", "git@example.invalid:akapug/other.git");
        assert!(git_in(&repo, &["remote", "add", "origin", away]).status.success());
        std::fs::write(root.join("registry.json"), json!({"projects": {"proj": {"path": repo.to_str().unwrap(), "kind": "git"}}}).to_string()).unwrap();
        let row = |name: &str, url: &str| format!("{name}={}", fleetd_infra::json::encode_compact_sorted(&json!({"url": url, "trunk": "main"})).unwrap());
        let repair = |rows: Vec<String>| {
            std::fs::write(root.join("settings.json"), json!({"land.next.projects": rows}).to_string()).unwrap();
            let args: Vec<String> = ["--repo", repo.to_str().unwrap()].map(String::from).into();
            let caller = Caller { principal_id: "seat-me", name: Some("seat-me"), project_id: None, session_id: None };
            let said = work_at(&crate::Tasks::open(&root), "repair-remote", &args, repo.to_str().unwrap(), &caller, None, &|| Ok(Default::default()), std::time::SystemTime::now())
                .expect("the work door answers");
            let now = String::from_utf8_lossy(&git_in(&repo, &["config", "--get", "remote.origin.url"]).stdout).trim().to_owned();
            (said.code, format!("{}{}", said.stdout(), said.stderr()), now)
        };
        let unheld = repair(vec![row("other", away)]);
        let held = repair(vec![row("other", away), row("proj", had)]);
        let seen = format!("no record of its own: {unheld:?}\nits own row stands: {held:?}");
        assert!(unheld.0 != 0 && unheld.2 == away && held.0 == 0 && held.2 == had, "{seen}");
        std::fs::remove_dir_all(root.parent().unwrap()).unwrap();
    }

    /// danger: refusal: a repair that picked one of two disagreeing records would point a checkout somewhere the
    /// records do not agree on.
    #[test]
    fn two_records_that_disagree_say_so_and_write_nothing() {
        let (root, repo) = estate("repair-disagree");
        let away = "git@example.invalid:someone/else.git";
        let turn = git_in(&repo, &["remote", "add", "origin", away]);
        assert!(turn.status.success());
        let name = "proj";
        let clone = root.join("land").join(name).join(".git");
        std::fs::create_dir_all(&clone).unwrap();
        // The engine's clone holds one address, the land row another.
        std::fs::write(clone.join("config"), "[remote \"origin\"]\n\turl = git@example.invalid:akapug/one.git\n").unwrap();
        std::fs::write(root.join("registry.json"), json!({"projects": {name: {"path": repo.to_str().unwrap(), "kind": "git"}}}).to_string()).unwrap();
        let row = format!("{name}={}", fleetd_infra::json::encode_compact_sorted(&json!({"url": "git@example.invalid:akapug/two.git", "trunk": "main"})).unwrap());
        std::fs::write(root.join("settings.json"), json!({"land.next.projects": [row]}).to_string()).unwrap();
        let before = std::fs::read(repo.join(".git/config")).unwrap();
        let args: Vec<String> = ["--repo", repo.to_str().unwrap()].map(String::from).into();
        let said = work_at(
            &crate::Tasks::open(&root),
            "repair-remote",
            &args,
            repo.to_str().unwrap(),
            &Caller { principal_id: "seat-me", name: Some("seat-me"), project_id: None, session_id: None },
            None,
            &|| Ok(Default::default()),
            std::time::SystemTime::now(),
        )
        .expect("the work door answers");
        assert_ne!(said.code, 0, "disagreeing records say so and refuse");
        let after = std::fs::read(repo.join(".git/config")).unwrap();
        assert_eq!(before, after, "disagreeing records write nothing");
        let err = said.stderr();
        assert!(err.contains("fleet-demohd-expert"), "the refusal names fleet-demohd-expert: {err}");
        std::fs::remove_dir_all(root.parent().unwrap()).unwrap();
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
