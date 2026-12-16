//! `fab work claim|release|peek`, as gen3 answers them (fabd/workverb.py LeaseVerbs over fabd/workclaims.py, and its
//! peek front): the lease verbs over the custody book (`custody`). Each answers stdout, stderr and an exit code; a refusal
//! names what it could not take and changes nothing.
//!
//! Built: the path lease (`--path RELPATH`), a seat's hold on part of a shared checkout; the lane lease (`claim <lane>`),
//! which takes `lane/<lane>`, cuts its room `<repo>-wt/<lane>` from the trunk, writes the lane's git lease record and
//! locks the room `lease:<id8>`; its release, which refuses an occupied or dirty room (`--park` WIP-commits), judges the
//! lane by the board's landedness judge (`vcs`) and retires a landed, unstarted or `--superseded` room through
//! `retire` before the lease goes back, every branch kept; and `peek` (`peek`). A release whose grant the book no
//! longer carries retires on the room's lock and the lane's lease record when both name the presented lease. A checkout
//! is any directory holding `.git` at or above the cwd or --repo; gen3 also wanted it registered with the land ledger,
//! which gen5 has no registry for yet. `release --stale` reads holder liveness from duty 2's bound seat-domain reader
//! (never a `/proc` argv walk) and defers where none is bound. A room a pane is bound to is kept, and so is one whose panes
//! did not read (`retire::Panes`). The front hands no peer pid, so a caller working inside the room counts as its occupant.

use crate::custody::{Book, Grant, Grants};
use crate::retire::{Keep, Panes};
use crate::git::{Git, How};
use crate::settings::Settings;
use crate::verbs::Say;
use crate::Caller;
use serde_json::{json, Value};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

pub mod prior_art;

/// Each verb's flags and whether each takes a value (gen3 FLAGS).
const CLAIM_FLAGS: [(&str, bool); 9] = [
    ("--ttl", true),
    ("--lease", true),
    ("--task", true),
    ("--crates", true),
    ("--whole", false),
    ("--part", false),
    ("--path", true),
    ("--repo", true),
    ("--seat", true),
];
const RELEASE_FLAGS: [(&str, bool); 8] = [
    ("--lease", true),
    ("--superseded", true),
    ("--stale", false),
    ("--park", false),
    ("--generation", true),
    ("--path", true),
    ("--repo", true),
    ("--seat", true),
];
const GC_FLAGS: [(&str, bool); 3] = [("--apply", false), ("--repo", true), ("--seat", true)];
const GC_USAGE: &str =
    "usage: fab work gc [--apply] [--repo PATH] | fab work reap [--apply] [--repo PATH]";
/// Old claim flags gen3 0.1 already refused by name (gen3 DROPPED).
const CLAIM_DROPPED: [(&str, &str); 4] = [
    (
        "--adopt",
        "adopting an exact local branch commit needs the BUILD-row join, not in fleet 0.1",
    ),
    (
        "--assignment",
        "assignment ids need the dispatch fence, not in fleet 0.1",
    ),
    (
        "--because",
        "the lever-inversion gate is not in fleet 0.1, so it has no reason to record",
    ),
    (
        "--start-anyway",
        "the lever-inversion gate is not in fleet 0.1, so there is nothing to start past",
    ),
];
const CLAIM_USAGE: &str = "usage: fab work claim <lane> [--ttl N|90m|4h|1d] [--lease ID] [--task task/N [--whole|--part]] [--crates NAME[,NAME...]] [--repo PATH] | fab work claim --path <relpath> [--ttl N|90m|4h|1d] [--repo PATH]";
const RELEASE_USAGE: &str = "usage: fab work release [<lane>] --lease ID [--park] [--superseded REASON] [--generation N|none] [--repo PATH] | fab work release <lane> --stale [--repo PATH] | fab work release --path <relpath> [--lease ID] [--repo PATH]";

/// Why a verb stopped: a refusal line with its exit code, or a reading that failed (gen3's OSError/ValueError arm).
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
    panes: Panes,
) -> Result<Say, String> {
    work_at(tasks, verb, args, cwd, caller, panes, std::time::SystemTime::now())
}

/// `work` at the instant `now`: the wall clock is read once, by `work`, and every pass of the call reads this one
/// instant, so a test hands a fixed one and its answer never rides a second boundary on a loaded node.
pub fn work_at(
    tasks: &crate::Tasks,
    verb: &str,
    args: &[String],
    cwd: &str,
    caller: &Caller,
    panes: Panes,
    now: std::time::SystemTime,
) -> Result<Say, String> {
    let root = tasks.root();
    let settings = Settings::load(root)?;
    let book = Book::open(root, &settings);
    let mut notes = Vec::new();
    if verb == "stash" {
        // gen3 fleetd/workreadops.py routes work.stash to LeaseVerbs.stash (the lane-private stash, `stash`).
        return crate::stash::stash(tasks, args, cwd, caller);
    }
    let ran = match verb {
        "claim" => claim(tasks, &book, &settings, args, cwd, caller, now, &mut notes),
        "release" => release(tasks, &book, &settings, args, cwd, caller, panes),
        // `gc` and `reap` are ONE call in gen3 (fleetd/workreadops.py:81-83 runs `workgc.command` for both).
        "gc" | "reap" => gc_or_reap(tasks, &settings, verb, args, cwd, panes, now),
        _ => Err(Stop::Refused(
            format!("fab work {verb}: not a lease verb fleet 0.1 serves; nothing changed"),
            2,
        )),
    };
    let mut say = Say::default();
    match ran {
        Ok(lines) => {
            say.out(&lines.join("\n"));
            if !notes.is_empty() {
                say.err(&notes.join("\n"));
            }
        }
        Err(Stop::Refused(line, 0)) => say.out(&line),
        Err(Stop::Refused(line, code)) => say = say.fail(code, &line),
        Err(Stop::Unknown(why)) => {
            say = say.fail(
                1,
                &format!("fab work {verb}: UNKNOWN: {why}; nothing past that point is proven"),
            )
        }
    }
    Ok(say)
}

/// gen3 parse_lease_args: flags by exact token, each once, a valued one with its value; a dropped flag, an unknown one
/// and a help ask each stop here.
fn parse(verb: &str, args: &[String]) -> Result<(Opts, Vec<String>), Stop> {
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

/// gen3 ttl_of: positive seconds, bare or with one unit.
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

/// The shared checkout the cwd or --repo is in: the nearest directory at or above it holding `.git`, and for a linked
/// worktree the checkout its common dir belongs to (gen3 find_root, without git: a `.git` file names its gitdir, whose
/// `commondir` names the shared one).
fn root_of(opts: &Opts, cwd: &str) -> Result<PathBuf, Stop> {
    let start = start_path(opts, cwd);
    checkout_root(&start).ok_or_else(|| {
        Stop::Refused(
            "fab work: not inside a registered git repo (--repo PATH names one)".into(),
            2,
        )
    })
}

/// The shared checkout `start` sits in (gen3 find_root: the common dir is a `.git`, and the checkout's parent), read
/// from the filesystem with no git process; None when there is none.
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

/// The acting seat: the name the front proved the key under (gen3 need_actor), and --seat only ever as an assertion of it.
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

/// gen3 normalize_relpath: a repo-relative path, `.` parts and empty parts dropped, `..` refused.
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

/// `path:<repo>:<relpath>`: the checkout's own name, then the path (gen3 path_resource).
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

#[allow(clippy::too_many_arguments)] // the same request context as claim_lane, with the call's clock
fn claim(
    tasks: &crate::Tasks,
    book: &Book,
    settings: &Settings,
    args: &[String],
    cwd: &str,
    caller: &Caller,
    now: std::time::SystemTime,
    notes: &mut Vec<String>,
) -> Result<Vec<String>, Stop> {
    let (opts, pos) = parse("claim", args)?;
    let Some(path) = opts.get("--path") else {
        let lines = claim_lane(tasks, book, settings, &opts, &pos, cwd, caller, notes)?;
        if let Some(crates) = opts.get("--crates") {
            // Custody is already bound to the front's state root; Tasks::root() is its global store.
            // Waited for, never try_lock: a busy custody domain is not an unknown one (neon e0f2effb P1).
            let root = tasks.custody_domain.lock().unwrap_or_else(|p| p.into_inner()).as_ref().map(|d| d.state_root.clone());
            let epoch = now.duration_since(std::time::UNIX_EPOCH).map_or(0, |age| age.as_secs());
            let advice = prior_art::note(root.as_deref(), epoch, settings.stalled_prior_art, crates, pos.first().map(String::as_str));
            notes.push(format!("fab work: NOTE stalled-lane prior art: {advice}"));
        }
        return Ok(lines);
    };
    if opts.contains_key("--crates") {
        return refused("fab work claim: --crates is a prior-art hint for a lane claim, not a path lease; nothing claimed", 2);
    }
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
    let ttl = match opts.get("--ttl") {
        Some(text) => ttl_of(text)?,
        None => settings.lease_ttl_s,
    };
    let root = root_of(&opts, cwd)?;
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

/// `fab work gc` and `fab work reap`: one pass, gen3's (`fabd/workgc.py`).
fn gc_or_reap(tasks: &crate::Tasks, settings: &Settings, verb: &str, args: &[String], cwd: &str, panes: Panes, now: std::time::SystemTime) -> Result<Vec<String>, Stop> {
    let (opts, pos) = parse(verb, args)?;
    if !pos.is_empty() { return refused(format!("fab work {verb}: takes no positional words; nothing changed"), 2); }
    let apply = opts.contains_key("--apply");
    let start = start_path(&opts, cwd);
    // gen3 refuses, rc 2, a path outside any git repository (`fabd/workgc.py` `command`: "not inside a registered
    // git repo"); a valid git repository with no `<repo>-wt` directory yet plans its shared checkout as kept (rc 0).
    let Some(repo) = checkout_root(&start) else {
        return refused(
            format!("fab work {verb}: not inside a registered git repo (--repo PATH names one)"),
            2,
        );
    };
    // `reap` is gen1's spelling of `gc`: gen3's work.reap runs the same `workgc.command` (fleetd/workreadops.py:81-83).
    let got = crate::workgc::pass_in_step(tasks.root(), &repo, settings, apply, epoch_s(now), panes, None).map_err(Stop::Unknown)?;
    Ok(got.get("lines").and_then(Value::as_array).map(|ls| ls.iter().filter_map(Value::as_str).map(str::to_owned).collect()).unwrap_or_default())
}

/// The pass's `now`, in SECONDS: `workgc` compares a room's idle span against `work.gc_landed_idle_s`, also seconds, so
/// a millisecond stamp would inflate every span 1000x and plan a just-moved, clean, landed room for the trash.
fn epoch_s(now: std::time::SystemTime) -> i64 {
    now.duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

fn release(
    tasks: &crate::Tasks,
    book: &Book,
    settings: &Settings,
    args: &[String],
    cwd: &str,
    caller: &Caller,
    panes: Panes,
) -> Result<Vec<String>, Stop> {
    let (opts, pos) = parse("release", args)?;
    let Some(path) = opts.get("--path") else {
        return release_lane(tasks, book, settings, &opts, &pos, cwd, caller, panes);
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

/// The lane word gen3 takes (fleetd/seats/patterns.py SEAT_NAME, as LANE_RE spells it).
const LANE_SHAPE: &str = "[A-Za-z0-9._-]{1,64}\\Z";
/// The lane's git lease record keys (gen3 LEASE_KEYS): what a claim writes and a failed claim restores.
const LEASE_KEYS: [&str; 6] = [
    "fabLeaseGeneration",
    "fabLeaseHolder",
    "fabLeaseId",
    "fabLeaseFence",
    "fabLeaseMove",
    "fabLeaseLeft",
];

fn lane_ok(word: &str) -> bool {
    (1..=64).contains(&word.len())
        && word
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"._-".contains(&b))
}

/// gen3 claim_shape_refusal: the word the claim could not take, and the shape it expects.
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

/// gen3 workclaims.binding: what a caller must present to act on a live grant, or None.
fn binding(
    grant: &Grant,
    seat: &str,
    lease: Option<&str>,
    session: Option<&str>,
) -> Option<String> {
    let word = |k: &str| grant.get(k).and_then(Value::as_str);
    if lease.is_none_or(str::is_empty) || word("lease") != lease {
        return Some("the granting lease id".into());
    }
    if word("holder") != Some(seat) {
        return Some(format!(
            "the holding seat ({})",
            word("holder").unwrap_or("None")
        ));
    }
    match (word("session"), session) {
        (Some(held), Some(now)) if !held.is_empty() && held != now => {
            Some("the granting session".into())
        }
        _ => None,
    }
}

/// One registered worktree: its path, branch and lock reason (`git worktree list --porcelain`).
struct Room {
    path: String,
    branch: Option<String>,
    head: Option<String>,
    locked: Option<String>,
}

fn rooms(git: &Git, root: &Path) -> Result<Vec<Room>, Stop> {
    let ran = git.run(root, &["worktree", "list", "--porcelain"]);
    if !ran.ok() {
        return refused(
            format!(
                "fab work: the worktree registry is UNKNOWN ({}); nothing changed",
                ran.err
            ),
            1,
        );
    }
    let mut out: Vec<Room> = Vec::new();
    for line in ran.out.lines() {
        if let Some(path) = line.strip_prefix("worktree ") {
            out.push(Room {
                path: path.to_owned(),
                branch: None,
                head: None,
                locked: None,
            });
        } else if let Some(room) = out.last_mut() {
            if let Some(b) = line.strip_prefix("branch ") {
                room.branch = Some(b.to_owned());
            } else if let Some(h) = line.strip_prefix("HEAD ") {
                room.head = Some(h.to_owned());
            } else if let Some(why) = line.strip_prefix("locked") {
                room.locked = Some(
                    Some(why.trim())
                        .filter(|w| !w.is_empty())
                        .unwrap_or("locked")
                        .to_owned(),
                );
            }
        }
    }
    Ok(out)
}

fn off_lane(room: &Room, lane: &str) -> String {
    format!(
        "holds {}, not the lease branch lane/{lane}{}",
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

/// gen3 LeaseVerbs.room: the lane's registered room (`<root>-wt/<lane>`, or a seat's `<root>-wt/seats/<lane>`), or the
/// path a new room takes. A room on another branch is adopted only by a holder acting on its live lease.
fn room_of(git: &Git, root: &Path, lane: &str, held: bool) -> Result<(String, Option<Room>), Stop> {
    let base = format!("{}-wt", root.display());
    let mut all = rooms(git, root)?;
    for path in [format!("{base}/{lane}"), format!("{base}/seats/{lane}")] {
        let Some(at) = all.iter().position(|r| r.path == path) else {
            continue;
        };
        let room = all.swap_remove(at);
        if room.branch.as_deref() != Some(&format!("refs/heads/lane/{lane}")) && !held {
            return refused(format!("fab work: room {path} {}; nothing claimed. If it is this lane's room, put it back on its lane (commit its work first): {}, then claim again", off_lane(&room, lane), switch_back(&path, lane)), 1);
        }
        return Ok((path, Some(room)));
    }
    Ok((format!("{base}/{lane}"), None))
}

fn board_busy(st: &Settings) -> String {
    format!("another board read holds the kept git answers past tasks.fold_warm_wait_ms ({}ms); ask again", st.board.warm_wait.as_millis())
}

/// `f` over the repository as the board reads it, through the resident's kept answers (one per duty).
fn with_repo<T>(resident: &mut crate::board::Resident, st: &Settings, git: &Git, root: &Path, f: impl FnOnce(&mut crate::vcs::Repo) -> T) -> Result<T, String> {
    let (_, common) = crate::vcs::common_of(root).ok_or("the checkout's git directory does not read")?;
    let b = &st.board;
    let caps = crate::vcs::Caps { sequence: b.sequence_cap, twin_window: b.twin_window, cherry: b.cherry_cap };
    let walk = Git { timeout: b.walk_timeout };
    let mut repo = crate::vcs::Repo::new(resident.kept(st), git, &walk, root.to_path_buf(), common, caps, b.watch_max);
    Ok(f(&mut repo))
}

/// Validate a full git ref (`refs/...`) per `git-check-ref-format(1)` without rejecting legal nested branch
/// components (e.g. `refs/remotes/origin/release/-v1`, `refs/remotes/origin/foo./bar`).
fn valid_full_ref(reference: &str) -> bool {
    if !reference.starts_with("refs/")
        || reference.ends_with('/')
        || reference.ends_with('.')
        || reference.contains("..")
        || reference.contains("@{")
        || reference.bytes().any(|b| b <= 0x20 || b == 0x7f || b"~^:?*[\\".contains(&b))
    {
        return false;
    }
    let parts: Vec<&str> = reference.split('/').collect();
    if parts.len() < 3 || parts[1].starts_with('-') || parts.iter().any(|p| p.is_empty() || p.starts_with('.') || p.ends_with(".lock")) {
        return false;
    }
    match parts[1] {
        "remotes" => parts.len() >= 4 && !parts[2].starts_with('-') && !parts[3].starts_with('-'),
        "heads" => !parts[2].starts_with('-'),
        _ => true,
    }
}

fn full_sha(s: &str) -> bool {
    (s.len() == 40 || s.len() == 64) && s.bytes().all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

/// The trunk a new room is cut from: the one trunk reading the lane board asks (gen3 `native.trunk`, which is
/// NativeLanded._trunk_read with no check, here `vcs::Repo::trunk_read` through the board's kept answers), then gen3
/// fresh_trunk: a remote-tracking trunk is fetched explicitly to its tracking ref and resolved to its proven commit OID,
/// so the room is never cut from a stale, shadowed, or unverified ref. A local trunk (no remote, or `.`) is not fetched.
fn trunk(tasks: &crate::Tasks, st: &Settings, git: &Git, root: &Path) -> Result<String, String> {
    let reference = {
        let mut held = tasks.board_within(st.board.warm_wait).ok_or_else(|| board_busy(st))?;
        let resident = held.get_or_insert_with(|| crate::board::Resident::new(st));
        with_repo(resident, st, git, root, |repo| repo.trunk_read(false)).map_err(|e| format!("{e}, so a fresh room has no base"))??.0
    };
    if reference.is_empty() {
        return Err("the trunk does not resolve here, so a fresh room has no base".into());
    }
    let full = crate::vcs::trunk_ref_full(&reference)
        .filter(|r| valid_full_ref(r))
        .ok_or_else(|| format!("fab work claim: the trunk {reference} names an unsafe remote or branch; nothing claimed."))?;
    if let Some(rest) = full.strip_prefix("refs/remotes/") {
        let (remote, branch) = rest.split_once('/').ok_or_else(|| {
            format!("fab work claim: the trunk {reference} names an unsafe remote or branch; nothing claimed.")
        })?;
        let spec = format!("+refs/heads/{branch}:{full}");
        let fetched = git.run_remote(root, &["fetch", "--quiet", "--end-of-options", remote, &spec]);
        if !fetched.ok() {
            let first = fetched.err.lines().next().map(str::trim).filter(|l| !l.is_empty()).map_or_else(|| format!("rc {}", fetched.code), str::to_owned);
            return Err(format!("fab work claim: the trunk {reference} could not be fetched ({first}), and a room cut from this checkout's last fetch may be behind the trunk; nothing claimed. Next: git fetch {remote}"));
        }
    }
    let proved = git.run(root, &["rev-parse", "--verify", "-q", "--end-of-options", &format!("{full}^{{commit}}")]);
    if !proved.ok() || !full_sha(&proved.out) {
        return Err(format!("fab work claim: the trunk {reference} ({full}) did not resolve to a commit; nothing claimed."));
    }
    Ok(proved.out)
}

/// gen3 workverb.py fresh_check's occupancy arm (claim-occupancy-check-1117, 0208170d3cf0): a fresh claim asks the room
/// the same occupancy question release_own, retire_room and release_stale ask. An ended lease's `lease:<id8>` lock
/// still passes the non-lease lock check, so the lock alone cannot say whether anyone is still working in the room.
/// A live process in the room refuses the claim naming its pid(s) and the lane's last recorded holder
/// (`branch.<lane>.fabLeaseHolder`); only that recorded holder may take its own occupied room back, with a NOTE on
/// stderr (its reclaim is the same holder, not a second one). An unreadable census refuses rather than assume empty.
fn occupied_claim(
    occupied: Result<Vec<String>, Keep>,
    holder: Option<&str>,
    seat: &str,
    path: &str,
    lane: &str,
) -> Result<Option<String>, String> {
    let pids = occupied.map_err(|_| format!("fab work: occupancy of {path} is UNKNOWN (process census unreadable); nothing claimed"))?;
    if pids.is_empty() {
        return Ok(None);
    }
    let pids = pids.join(",");
    if holder != Some(seat) {
        return Err(format!(
            "fab work: room {path} is OCCUPIED by live work (pid(s) {pids}) and this lane's last recorded holder is {}, not you; claiming it is how two seats come to hold one lane. Nothing claimed: {} finishes or moves out of the room, then `fab work claim {lane}` re-opens it",
            holder.unwrap_or("UNKNOWN"),
            holder.unwrap_or("its holder"),
        ));
    }
    Ok(Some(format!(
        "fab work: NOTE room {path} is OCCUPIED by live work (pid(s) {pids}); as its own recorded holder you may take it back, but if any of that work is not yours, stop and sort it out"
    )))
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
    notes: &mut Vec<String>,
) -> Result<Vec<String>, Stop> {
    if pos.len() != 1 || !lane_ok(&pos[0]) || pos[0].starts_with('-') {
        return refused(shape_refusal(pos, opts), 2);
    }
    let lane = pos[0].as_str();
    let (whole, part) = (opts.contains_key("--whole"), opts.contains_key("--part"));
    if lane.bytes().all(|b| b.is_ascii_digit()) && (whole || part) {
        return refused(format!("fab work claim: {} reads as the LANE, not a value for --part/--whole (both are booleans that take none); nothing claimed. Name the lane first: fab work claim <lane> --task task/N --part. A lane literally named {} is claimed with --task alone, no --part/--whole", repr(lane), repr(lane)), 2);
    }
    let ttl = match opts.get("--ttl") {
        Some(text) => ttl_of(text)?,
        None => settings.lease_ttl_s,
    };
    let task = opts.get("--task");
    if (whole || part) && task.is_none() || whole && part {
        return refused("fab work claim: --whole or --part (one of them) goes with --task task/N; nothing claimed", 2);
    }
    if task.is_some_and(|t| !task_id(t)) {
        return refused(
            "fab work claim: --task takes a task id, task/N; nothing claimed",
            2,
        );
    }
    let root = root_of(opts, cwd)?;
    let seat = actor("claim", opts, caller)?;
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
    let (path, room) = room_of(&git, &root, lane, renewal)?;
    if let Some(room) = room
        .as_ref()
        .filter(|r| r.branch.as_deref() != Some(&format!("refs/heads/{branch}")))
    {
        notes.push(format!("fab work: NOTE room {path} {}; the lease is renewed and the room left as it is. Back on its lane: {}", off_lane(room, lane), switch_back(&path, lane)));
    }
    let record = |key: &str| format!("branch.{branch}.{key}");
    let config_all = |key: &str| {
        Some(git.run(&root, &["config", "--get-all", &record(key)]))
            .filter(|r| r.ok())
            .map(|r| r.out)
    };
    let before: Vec<(&str, Option<String>)> =
        LEASE_KEYS.iter().map(|k| (*k, config_all(k))).collect();
    // The lane's record as it was before this claim, put back when the claim does not stand.
    let restore = || {
        for (key, value) in &before {
            git.run(&root, &["config", "--unset-all", &record(key)]);
            for line in value.iter().flat_map(|v| v.lines()) {
                git.run(&root, &["config", "--add", &record(key), line]);
            }
        }
    };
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
                if let Some(why) = room.as_ref().and_then(|r| r.locked.as_deref()).filter(|w| !w.starts_with("lease:")) {
                    return refused(format!("fab work: room {path} is locked ({why}), not by a lease; nothing claimed"), 1);
                }
                if room.is_some() {
                    // gen3 fresh_check's occupancy arm (claim-occupancy-check-1117, 0208170d3cf0): an ended lease's
                    // `lease:<id8>` lock passes the check above, so ask the room itself whether live work is still in it.
                    let holder = config_all("fabLeaseHolder");
                    let holder = holder.as_deref().and_then(|v| v.lines().last());
                    match occupied_claim(crate::retire::occupants(Path::new(&path)), holder, seat, &path, lane) {
                        Ok(Some(note)) => notes.push(note),
                        Ok(None) => {}
                        Err(why) => return refused(why, 1),
                    }
                }
                let fresh = fleetd_infra::crypto::random_bytes::<8>().map_err(|e| format!("urandom: {e}"))?;
                let token = fleetd_infra::crypto::hex_encode(&fresh);
                let fence = g.next_fence();
                // gen3 next_generation: the same holder keeps its generation, a new one takes the next.
                let last = config_all("fabLeaseGeneration").and_then(|v| v.parse::<u64>().ok()).unwrap_or(0);
                let was = config_all("fabLeaseHolder");
                let generation = if last > 0 && was.as_deref() == Some(seat) { last } else { last + 1 };
                let mut grant = Grant::new();
                if let Some(lease) = ended.as_ref().and_then(|e| e.get("lease")).filter(|l| l.is_string()) {
                    grant.insert("prior_lease".into(), lease.clone());
                }
                // Publish the lane's record before the grant is written (gen3 publish: the push fence reads it).
                wrote.set(true);
                for (key, value) in [("fabLeaseGeneration", generation.to_string()), ("fabLeaseHolder", seat.to_owned()), ("fabLeaseId", crate::text::cut(&token, 8)), ("fabLeaseFence", fence.to_string())] {
                    let ran = git.run(&root, &["config", &record(key), &value]);
                    if !ran.ok() {
                        return refused(format!("fab work: lane {lane}'s record did not take this grant ({}), so the grant is refused", ran.err), 1);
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
        g.rows.insert(res.clone(), Value::Object(grant));
        Ok((token, true))
    });
    let token = match claimed {
        Ok(token) => token,
        Err(stop) => return Err(failed_grant(stop, || if wrote.get() { restore() })),
    };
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
    if room.is_none() {
        let has = git.run(&root, &["rev-parse", "--verify", "-q", &format!("refs/heads/{branch}")]).ok();
        // The lease above is the authority; fab work's managed reference-transaction guard reads FAB_WORK_CLAIM=1 as
        // the claim's own room creation, the one lane branch (and room HEAD) it admits from the shared checkout (gen3
        // fabd/workverb.py LeaseVerbs.git claim=True, both arms). Without it a guarded checkout refuses every claim
        // with "may not be created in the shared checkout" and the seat is told to run the claim that just failed.
        let claim = How { env: &[("FAB_WORK_CLAIM", "1")], ..How::default() };
        let added = if has {
            git.call(&root, &["worktree", "add", &path, &branch], claim)
        } else {
            let base = trunk(tasks, settings, &git, &root).map_err(&give_back)?;
            git.call(&root, &["worktree", "add", "-b", &branch, &path, &base], claim)
        };
        if !added.ok() {
            return Err(give_back(format!("worktree add failed: {}", added.err)));
        }
    }
    // gen3 sources.index_issue: a room with no index would read every path as deleted.
    if let Some(issue) = crate::peek::index_issue(&git, Path::new(&path)) {
        return Err(give_back(format!("worktree add returned success but {issue}; nothing claimed")));
    }
    let reason = format!("lease:{}", crate::text::cut(&token, 8));
    let now_locked = rooms(&git, &root)?
        .into_iter()
        .find(|r| r.path == path)
        .and_then(|r| r.locked);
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
    if let Some(task) = task {
        for (key, value) in [
            ("fabTask", task.as_str()),
            ("fabTaskWhole", if whole { "true" } else { "false" }),
        ] {
            let ran = git.run(&root, &["config", &record(key), value]);
            if !ran.ok() {
                return Err(give_back(format!(
                    "the room was created but its task binding did not take ({}); nothing claimed",
                    ran.err
                )));
            }
        }
    }
    Ok(vec![format!("{path}\t{branch}\t{token}\t{ttl}")])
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

/// gen3's task id shape for --task: `(?:[A-Za-z0-9._-]+/)?task/\d+`.
fn task_id(word: &str) -> bool {
    let (prefix, rest) = match word.split_once("/task/") {
        Some((p, n)) => (Some(p), n),
        None => (None, word.strip_prefix("task/").unwrap_or("")),
    };
    prefix.is_none_or(|p| {
        !p.is_empty()
            && p.bytes()
                .all(|b| b.is_ascii_alphanumeric() || b"._-".contains(&b))
    }) && !rest.is_empty()
        && rest.bytes().all(|b| b.is_ascii_digit())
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
    panes: Panes,
) -> Result<Vec<String>, Stop> {
    let root = root_of(opts, cwd)?;
    let git = Git {
        timeout: settings.git_timeout,
    };
    let here = || {
        let top = git.run(Path::new(cwd), &["rev-parse", "--show-toplevel"]);
        let base = format!("{}-wt", root.display());
        (top.ok() && Path::new(&top.out).parent() == Some(Path::new(&base)))
            .then(|| {
                Path::new(&top.out)
                    .file_name()
                    .map(|n| n.to_string_lossy().into_owned())
            })
            .flatten()
    };
    let lane = pos.first().cloned().or_else(here);
    let Some(lane) = lane.filter(|l| lane_ok(l) && pos.len() <= 2) else {
        return refused(format!("{RELEASE_USAGE} (the lane infers only from inside its room; `fab work list` reprints your own lease id)"), 2);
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
        return release_stale(tasks, book, &git, &root, &lane, &res, seat);
    }
    let lease = opts.get("--lease").or(pos.get(1)).map(String::as_str);
    let branch = format!("lane/{lane}");
    let (path, room) = room_of(&git, &root, &lane, true)?;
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
    let again = format!(
        "fab work release {lane}{} --repo {}",
        if grant.is_some() || lease.is_some() {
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
    if room.is_some() && !off {
        if crate::retire::runs_from(Path::new(&path)) {
            return refused(format!("fab work: {path} supplies this running fleet; room and lease kept"), 1);
        }
        let occupied = crate::retire::occupants(Path::new(&path))
            .map_err(|_| Stop::Refused(format!("fab work: occupancy of {path} is UNKNOWN (process census unreadable); room and lease kept"), 1))?;
        if !occupied.is_empty() {
            let each: Vec<String> = occupied.iter().map(|p| format!("  pid {p}, live work; its owner must move out of the room")).collect();
            return refused(format!("fab work: {path} is OCCUPIED, room{} kept. Each process below is live work; release again once the room is empty ({again}):\n{}", if grant.is_some() { " and lease" } else { "" }, each.join("\n")), 1);
        }
        let status = git.run(
            Path::new(&path),
            &["status", "--porcelain", "--untracked-files=all"],
        );
        dirty = !status.ok() || !status.out.is_empty();
        if dirty && grant.is_none() {
            return refused(format!("fab work: {path} is DIRTY and {res} is not claimed: commit in the room (nothing is ever discarded), then retry: {again}"), 1);
        }
        if dirty && !park {
            return refused(format!("fab work: {path} is DIRTY, two exits, no third: commit in the room and re-run, or --park (WIP-commits onto the room's branch; nothing is ever discarded)"), 1);
        }
    }
    // Contention is a retryable refusal, not a landedness observation. Acquire before any park commit or lease write;
    // judge the post-park tip, and let the board go before taking the lease book's write lock.
    let verdict = {
        let Some(mut held) = tasks.board_within(settings.board.warm_wait) else {
            return refused(format!("fab work: {}; nothing parked or released: {again}", board_busy(settings)), 1);
        };
        if dirty {
            lines.push(park_room(&git, &path, &lane)?);
        }
        let resident = held.get_or_insert_with(|| crate::board::Resident::new(settings));
        landedness(resident, settings, &git, &root, &lane)
    };
    let landed = [crate::vcs::LANE_LANDED, crate::vcs::LANE_UNSTARTED].contains(&verdict.state);
    let tip = Some(git.run(&root, &["rev-parse", "--verify", "-q", &format!("refs/heads/{branch}")])).filter(|r| r.ok()).map(|r| r.out);
    // Only a room at <root>-wt/<lane> is the retirement's to remove; a seat's room (<root>-wt/seats/<lane>) keeps.
    let retire = room.is_some() && !off && (landed || gone.is_some()) && crate::retire::kind(&root, Path::new(&path)) == Some("lane");
    let proven = match (&grant, retire) {
        (None, true) => gone_grant_proof(&git, &root, &path, room.as_ref(), &lane, lease, ended.as_ref(), seat, &again)?,
        _ => None,
    };
    let held_lease = grant.as_ref().and_then(|g| g.get("lease")).and_then(Value::as_str).map(str::to_owned).or(proven.clone());
    let proof = verdict.proof.clone();
    let released = book.change(|g: &mut Grants| -> Result<(bool, bool), Stop> {
        g.sweep();
        let now = g.live(&res).cloned();
        if now.is_some() != grant.is_some() || now.as_ref().and_then(|n| n.get("lease")) != grant.as_ref().and_then(|n| n.get("lease")) {
            return refused(format!("fab work: {res} changed under this release; nothing released, retry: {again}"), 1);
        }
        if now.is_none() && room.is_none() {
            return refused(format!("fab work: {res} is not claimed, and no room is registered at {path}; nothing to release or retire. A held lane releases with its token: fab work list names it"), 1);
        }
        // The room is retired BEFORE the lease goes back: a release finishes whole or releases nothing, so no lease-free
        // room is left for nobody to finish.
        if retire {
            let qualified = if landed { tip.as_deref() } else { None };
            if let Some(kept) = retire_room(settings, tasks.root(), &root, &path, held_lease.as_deref(), &branch, qualified, panes) {
                let stays = if now.is_some() { format!(" ({res} stays held)") } else { String::new() };
                let mut all = lines.clone();
                all.push(format!("fab work: room {path} kept: {kept}; nothing released{stays}. Cure that, then retry: {again}"));
                return refused(all.join("\n"), 1);
            }
        }
        let had = g.rows.remove(&res).is_some() && now.is_some();
        Ok((had, had))
    })?;
    lines.push(if released {
        format!("fab work: {res} released")
    } else if proven.is_some() {
        format!("fab work: {res} has no grant in the lease ledger (the ledger does not outlive a reboot, and an ended TTL sweeps it); the room's lock lease:{} and lane/{lane}'s lease record match the presented lease and {seat}, so the room retires on that proof", proven.as_deref().map_or_else(String::new, |p| crate::text::cut(p, 8)))
    } else {
        format!("fab work: {res} is not claimed (its lease is already released); judging its room on a fresh proof, no lease touched")
    });
    if retire {
        let why = match gone.filter(|_| !landed) {
            Some(reason) => format!("superseded: {reason}"),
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
        lines.push(format!("fab work: room {path} kept: {proof}"));
        if grant.is_none() && gone.is_none() {
            lines.push(format!("fab work: next: land {branch} onto the trunk, then retry: fab work release {lane} (or, if it will never land: --superseded=REASON retires the room only and keeps the branch)"));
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
    Ok(lines)
}

/// gen3 `LeaseVerbs.release_stale` (2bf11eb9244c): holder liveness from duty 2's bound seat-domain reader.
fn release_stale(tasks: &crate::Tasks, book: &Book, git: &Git, root: &Path, lane: &str, res: &str, seat: &str) -> Result<Vec<String>, Stop> {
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
            let found = crate::retire::occupants(Path::new(&path))
                .map_err(|_| Stop::Refused(format!("fab work: occupancy of {path} is UNKNOWN (process census unreadable); room and lease kept"), 1))?;
            if !found.is_empty() {
                return refused(format!("fab work: {path} is OCCUPIED, so {holder}'s work may be live there; nothing released"), 1);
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
    Ok(lines)
}

/// --park: the room's dirt WIP-committed onto its own branch, never discarded.
fn park_room(git: &Git, path: &str, lane: &str) -> Result<String, Stop> {
    let here = Path::new(path);
    let mut ran = git.run(here, &["add", "-A"]);
    if ran.ok() {
        let message = format!("wip: parked {lane} {}", crate::clock::iso(crate::clock::now()));
        ran = git.run(here, &["commit", "-q", "-m", &message]);
    }
    if !ran.ok() {
        return refused(format!("fab work: park commit failed: {} (room untouched, lease kept)", ran.err), 1);
    }
    let onto = Some(git.run(here, &["symbolic-ref", "-q", "HEAD"])).filter(|r| r.ok() && !r.out.is_empty()).map(|r| r.out);
    Ok(format!("fab work: parked WIP onto {}", onto.as_deref().unwrap_or("its HEAD")))
}

/// One lane's landedness, the board's judge over its kept answers (`vcs`); a checkout whose git directory does not read is
/// UNKNOWN.
fn landedness(resident: &mut crate::board::Resident, st: &Settings, git: &Git, root: &Path, lane: &str) -> crate::vcs::Verdict {
    let asked = std::collections::BTreeSet::from([lane.to_owned()]);
    with_repo(resident, st, git, root, |repo| repo.lanes_landed(&asked, &crate::vcs::NoLandRows).remove(lane))
        .ok()
        .flatten()
        .unwrap_or(crate::vcs::Verdict { state: crate::vcs::LANE_UNKNOWN, proof: "landedness UNKNOWN".into() })
}

/// The authority a release has when the lease book carries no grant for the lane (gen3 gone_grant_proof): the room's
/// `lease:<id8>` lock and the lane's git lease record both naming the presented lease, and the record naming the caller
/// (its seat, never its pid or session). None when the room carries no lease lock to lift.
#[allow(clippy::too_many_arguments)] // the release's request and the readings it already holds
fn gone_grant_proof(
    git: &Git,
    root: &Path,
    path: &str,
    room: Option<&Room>,
    lane: &str,
    lease: Option<&str>,
    ended: Option<&serde_json::Map<String, Value>>,
    seat: &str,
    again: &str,
) -> Result<Option<String>, Stop> {
    let Some(reason) = room.and_then(|r| r.locked.clone()).filter(|r| r.starts_with("lease:")) else {
        return Ok(None);
    };
    let Some(lease) = lease else {
        return refused(format!("fab work: room {path} is locked {reason} and the lease ledger carries no grant for it (a reboot or an ended TTL dropped it); present that lease: {again}. Nothing released"), 1);
    };
    let record = |key: &str| Some(git.run(root, &["config", "--get", &format!("branch.lane/{lane}.{key}")])).filter(|r| r.ok()).map(|r| r.out.trim().to_owned());
    let (id, holder) = (record("fabLeaseId"), record("fabLeaseHolder"));
    let word = |k: &str| ended.and_then(|g| g.get(k)).and_then(Value::as_str);
    let id8 = crate::text::cut(lease, 8);
    let why = if reason != format!("lease:{id8}") {
        Some(format!("the room is locked {reason}, not by the presented lease"))
    } else if id.as_deref() != Some(id8.as_str()) {
        Some(format!("lane/{lane}'s lease record names lease {}, not the presented one", id.as_deref().unwrap_or("<none>")))
    } else if holder.as_deref() != Some(seat) {
        Some(format!("lane/{lane}'s lease record names holder {}", holder.as_deref().unwrap_or("<none>")))
    } else if ended.is_some() && (word("lease") != Some(lease) || word("holder") != Some(seat)) {
        Some(format!("the ended grant on record is {}'s under another lease", word("holder").unwrap_or("None")))
    } else {
        None
    };
    match why {
        Some(why) => refused(format!("fab work: {why}; no grant in the ledger to prove otherwise, so room {path} and its lock are kept; nothing released"), 1),
        None => Ok(Some(lease.to_owned())),
    }
}

/// Retire a lane room the caller holds (gen3 retire_room): its lease lock is verified through both readings and lifted
/// only for git's unforced removal. None when the room went; else why it stays.
#[allow(clippy::too_many_arguments)] // the room, the proofs the release already holds and the pane reading
fn retire_room(st: &Settings, state: &Path, root: &Path, path: &str, lease: Option<&str>, branch: &str, tip: Option<&str>, panes: Panes) -> Option<String> {
    let cx = crate::retire::Cx::new(st, state);
    let reason = lease.map(|l| format!("lease:{}", crate::text::cut(l, 8)));
    let room = Path::new(path);
    let custody = || -> Result<(), Keep> {
        let pids = crate::retire::occupants(room)?;
        if !pids.is_empty() {
            return Err(Keep::Refused("live-work", format!("OCCUPIED by cwd pid(s) {}", pids.join(","))));
        }
        match panes().map_err(|why| Keep::Unknown(format!("cannot prove the room is pane-free: {why}")))?.at(room) {
            bound if bound.is_empty() => Ok(()),
            bound => Err(Keep::Refused("live-work", format!("pane(s) bound to the room: {}", bound.join(",")))),
        }
    };
    let want = crate::retire::Want { kind: "lane", phantom: false, lease_lock: reason.as_deref() };
    let mut observe = || -> Result<crate::retire::Snap, Keep> {
        custody()?;
        let snap = crate::retire::snapshot(&cx, root, room, &want)?;
        if snap.branch.as_deref() != Some(&format!("refs/heads/{branch}")) || tip.is_some_and(|t| t != snap.head) {
            return Err(Keep::Unknown("the room's tip or branch changed after release qualified it".into()));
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
    let mut remove = |snap: &crate::retire::Snap| crate::retire::remove_room(&cx, root, snap, reason.as_deref());
    let done = crate::retire::retire(&cx, root, room, &mut observe, &mut last, &mut remove);
    (!done.retired).then(|| done.lines.join("; "))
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
        let dir = std::env::temp_dir().join(format!("gen5-work-{tag}-{}-{nanos}", std::process::id()));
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
        work_at(&crate::Tasks::open(root), "claim", &args, repo.to_str().unwrap(), &caller, &|| Ok(Default::default()), std::time::SystemTime::now())
            .expect("the work door answers")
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
        let held = tasks.board.lock().unwrap();
        let caller = Caller { principal_id: "seat-me", name: Some("seat-me"), project_id: None, session_id: None };
        let args = ["lane-x", "--repo", repo.to_str().unwrap(), "--lease", lease, "--park"].map(String::from);
        let said = work_at(&tasks, "release", &args, repo.to_str().unwrap(), &caller, &|| Ok(Default::default()), std::time::SystemTime::now()).unwrap();
        drop(held);
        assert_eq!(said.code, 1, "{}", said.stdout());
        assert!(said.stderr().contains("nothing parked or released"), "{}", said.stderr());
        assert_eq!(std::fs::read(book_path).unwrap(), before);
        assert_eq!(git_in(&room, &["rev-parse", "HEAD"]).stdout, before_tip);
        assert!(room.join("dirty").exists());
        std::fs::remove_dir_all(root.parent().unwrap()).unwrap();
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
            eprintln!("this user writes through a read-only folder (root?): the clean-failure arm is not reachable here");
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
}

#[cfg(test)]
mod security_tests {
    use super::trunk;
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
        let res = trunk(&tasks, &st, &git, &root);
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
        let got = trunk(&tasks, &st, &git, &root)
            .expect("work::trunk must accept legal nested branch component release/-v1");
        assert_eq!(got, want, "trunk must return the proven fetched commit SHA");

        run_git(&["-C", root.to_str().unwrap(), "config", "fab.trunkRef", "refs/heads/-leading"]);
        let bad = trunk(&tasks, &st, &git, &root);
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
        let base = trunk(&tasks, &st, &git, &root).expect("single-branch trunk fetch must succeed");
        assert_eq!(base, d2, "trunk must prove and return fetched commit d2, not stale ref");
        assert_eq!(run_git(&["-C", root.to_str().unwrap(), "rev-parse", "refs/remotes/origin/dev"]), d2);

        // Shadow origin/dev with a local branch refs/heads/origin/dev pointing to stale c1, and advance upstream to d3.
        run_git(&["-C", root.to_str().unwrap(), "branch", "origin/dev", &c1]);
        std::fs::write(upstream.join("d"), "4\n").unwrap();
        run_git(&["-C", upstream.to_str().unwrap(), "add", "d"]);
        run_git(&["-C", upstream.to_str().unwrap(), "commit", "-qm", "d3"]);
        let d3 = run_git(&["-C", upstream.to_str().unwrap(), "rev-parse", "HEAD"]);
        let base2 = trunk(&tasks, &st, &git, &root).expect("shadowed-ref trunk fetch must succeed");
        assert_eq!(base2, d3, "trunk must return proven fetched commit SHA, immune to local ref shadowing");

        // Unresolvable local trunk ref must be refused rather than returned unproven.
        run_git(&["-C", root.to_str().unwrap(), "config", "fab.trunkRemote", "."]);
        run_git(&["-C", root.to_str().unwrap(), "config", "fab.trunkRef", "refs/heads/does-not-exist"]);
        let missing = trunk(&tasks, &st, &git, &root);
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
            branch: Some("refs/heads/other".into()),
            // 'é' occupies bytes 11..13, straddling byte index 12.
            head: Some("aaaaaaaaaaaé1234".into()),
            locked: Some("lease:deadbeef".into()),
        };

        let proof = super::gone_grant_proof(
            &git,
            &root,
            &room.path,
            Some(&room),
            "demo",
            Some(non_ascii_lease),
            None,
            "seat-a",
            "fab work release demo --lease ...",
        );
        assert!(proof.is_err(), "mismatched non-ASCII lease must refuse cleanly, not panic");

        let kept = super::retire_room(
            &st,
            &state,
            &root,
            &room.path,
            Some(non_ascii_lease),
            "lane/demo",
            None,
            &|| Ok(Default::default()),
        );
        assert!(kept.is_some(), "missing room with non-ASCII lease must return keep reason, not panic");

        let off = super::off_lane(&room, "demo");
        assert!(off.contains("aaaaaaaaaaaé"), "off_lane must slice on char boundary: {off}");

        let _ = std::fs::remove_dir_all(&dir);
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
        assert_eq!(occupied_claim(Ok(Vec::new()), Some("alice"), "bob", "/r-wt/x", "x"), Ok(None));
        // Live work in the room and a second seat: refused naming pid(s) and the last recorded holder.
        let pids = || Ok(vec!["42".to_owned(), "7".to_owned()]);
        let refused_msg = occupied_claim(pids(), Some("alice"), "bob", "/r-wt/x", "x").unwrap_err();
        assert_eq!(
            refused_msg,
            "fab work: room /r-wt/x is OCCUPIED by live work (pid(s) 42,7) and this lane's last recorded holder is alice, not you; claiming it is how two seats come to hold one lane. Nothing claimed: alice finishes or moves out of the room, then `fab work claim x` re-opens it"
        );
        // No recorded holder at all is not the room's own: refused with UNKNOWN named.
        let no_holder = occupied_claim(pids(), None, "bob", "/r-wt/x", "x").unwrap_err();
        assert!(no_holder.contains("last recorded holder is UNKNOWN, not you"), "{no_holder}");
        assert!(no_holder.contains("Nothing claimed: its holder finishes or moves out of the room"), "{no_holder}");
        // The lane's last recorded holder may take its own occupied room back, with a NOTE.
        let note = occupied_claim(pids(), Some("alice"), "alice", "/r-wt/x", "x").unwrap();
        assert_eq!(
            note.as_deref(),
            Some("fab work: NOTE room /r-wt/x is OCCUPIED by live work (pid(s) 42,7); as its own recorded holder you may take it back, but if any of that work is not yours, stop and sort it out")
        );
    }
}
