//! "Today's" is the seal and the program, not the release's recency: a hook naming an older release the gc keeps
//! still runs rungs that release knows, and the follower's converge moves it at the next flip — the same bar
//! `converge_hooks` keeps. Exit 0 when nothing regressed and every source answered, 1 when any repository is
//! listed — a refused read does not hide a listing — and 2 on usage or when a source refused and nothing is
//! listed: "0 regressed" over repositories the census never read is a claim it cannot make. The findings print
//! one repository a line, then the census's own count.

use std::collections::BTreeSet;
use std::io::Write;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};

use super::git::Repo;
use super::{hooks, install};
use fleetd_infra::guardhooks;

const USAGE: &str = "usage: fleetd commit-guard regressions [--repo DIR]... [--repos-from FILE] [--registered]";

const HOOK_NAMES: [&str; 7] = ["pre-commit", "pre-merge-commit", "commit-msg", "pre-push", "post-commit",
    "reference-transaction", "post-checkout"];

/// The verb.
pub fn main(args: &[String], estate: &Path, global: &Path, out: &mut dyn Write, err: &mut dyn Write) -> i32 {
    let (mut named, mut from, mut registered_flag) = (Vec::new(), None, false);
    let mut it = args.iter();
    while let Some(w) = it.next() {
        match w.as_str() {
            "--repo" => match it.next() {
                Some(r) => named.push(PathBuf::from(r)),
                None => { let _ = writeln!(err, "{USAGE}"); return 2; }
            },
            "--repos-from" => from = it.next().cloned(),
            "--registered" | "--all-registered" => registered_flag = true,
            "-h" | "--help" => { let _ = writeln!(out, "{USAGE}"); return 0; }
            other => { let _ = writeln!(err, "fleetd commit-guard regressions: {other} is not a word of this verb ({USAGE})"); return 2; }
        }
    }
    if let Some(key) = install::selector(&process_env) {
        let _ = writeln!(err, "fleetd commit-guard regressions: ambient Git selector {key} makes every venue UNKNOWN; unset it for this command");
        return 2;
    }
    let fab_home = fleetd_infra::fabhome::for_global(global);
    let mut candidates: BTreeSet<PathBuf> = BTreeSet::new();
    let mut notes: Vec<String> = Vec::new();
    let mut read = |what: &str, found: Result<Vec<PathBuf>, String>| match found {
        Ok(rows) => candidates.extend(rows),
        Err(e) => notes.push(format!("{what}: {e}")),
    };
    if registered_flag || !(named.is_empty() && from.is_none()) {
        // A narrowed sweep: --registered asks for the registered projects; --repo/--repos-from alone ask for
        // nothing beyond the named paths.
        if registered_flag {
            read("the registered projects", guardhooks::registered(global, &fab_home));
        }
    } else {
        read("the guard record", guardhooks::recorded(estate).map_err(|e| e.to_string()));
        read("the registered projects", guardhooks::registered(global, &fab_home));
        read("the lease book", fleetd_infra::claimsbook::repositories(global));
    }
    if let Some(file) = from {
        match install::repos_from(Path::new(&file)) {
            Ok(rows) => named.extend(rows),
            Err(e) => { let _ = writeln!(err, "fleetd commit-guard regressions: --repos-from {file}: {e}"); return 2; }
        }
    }
    for note in &notes {
        let _ = writeln!(err, "fleetd commit-guard regressions: {note}");
    }
    // The guard record, canonicalized the way its links' targets compare: a recorded repository is expected to be
    // guarded even after its hooks are gone, which no file scan can see.
    let recorded: BTreeSet<PathBuf> = guardhooks::recorded(estate)
        .map(|rows| rows.iter().map(|r| install::canon(r)).collect())
        .unwrap_or_default();
    let unconditional: BTreeSet<PathBuf> = named.iter().map(|p| install::canon(p)).collect();
    let mut todo: BTreeSet<PathBuf> = unconditional.clone();
    let (mut quiet, mut gone) = (0usize, 0usize);
    for path in &candidates {
        if unconditional.contains(&install::canon(path)) {
            continue;
        }
        if no_repository(path) {
            gone += 1;
        } else if expected(path, &recorded) {
            todo.insert(install::canon(path));
        } else {
            quiet += 1;
        }
    }
    let (mut audited, mut regressed) = (0usize, 0usize);
    for path in &todo {
        audited += 1;
        let findings = audit(path, estate);
        if findings.is_empty() {
            continue;
        }
        regressed += 1;
        let _ = writeln!(out, "{}: {}", path.display(), findings.join("; "));
    }
    let _ = writeln!(out, "{} repositories audited, {} regressed; {} candidates carry no guard and no record; {} are no repository any more", audited, regressed, quiet, gone);
    if regressed > 0 {
        // A listing is real evidence; a refused source beside it does not hide it (its note already went to stderr).
        1
    } else if !notes.is_empty() {
        // A source refused and nothing is listed: "0 regressed" would be a claim over repositories never read.
        2
    } else {
        0
    }
}

fn process_env(key: &str) -> Option<String> {
    std::env::var(key).ok()
}

/// Whether `path` holds no repository: neither a HEAD nor an object store in its `.git` (or in itself, for a bare one).
/// The guard record keeps a link for every clone ever armed, scratch ones too, and nobody can commit or push in a folder
/// that is gone or whose `.git` was emptied. A worktree's `.git` file is another read error than "not found".
fn no_repository(path: &Path) -> bool {
    [".git/HEAD", ".git/objects", "HEAD"].iter()
        .all(|name| matches!(std::fs::metadata(path.join(name)), Err(e) if e.kind() == std::io::ErrorKind::NotFound))
}

/// Whether the repository at `path` is one the guard is expected in: on the installer's record (by canonical top),
/// or carrying guard-generation files under the venues a guard can sit in. File reads only — this runs over every
/// registered project before any git call is spent.
fn expected(path: &Path, recorded: &BTreeSet<PathBuf>) -> bool {
    recorded.contains(&install::canon(path)) || guard_artifacts(path)
}

fn guard_generation(text: &str) -> bool {
    if hooks::sealed(text) || hooks::managed(text) {
        return true;
    }
    text.lines().take(8).any(|l| l.contains("guard") && (l.contains("native") || l.contains("managed")))
}

/// Whether any venue under `top`'s git dir holds a guard-generation door, a scanner shelf, or the git config
/// declares a guard profile with no hook left to run it.
fn guard_artifacts(top: &Path) -> bool {
    let Ok(venues) = guardhooks::venues(top) else { return false };
    for venue in &venues {
        if venue.join(".fab-scanners").is_dir() {
            return true;
        }
        if let Some(common) = venue.parent() {
            if declares_guard(common) {
                return true;
            }
        }
        for name in HOOK_NAMES {
            let Ok(raw) = install::read_following(&venue.join(name)) else { continue };
            if guard_generation(&String::from_utf8_lossy(&raw)) {
                return true;
            }
        }
    }
    false
}

/// `<common>/config` naming a guard profile (`[fab "guard"] profile = leak`, the spelling `git config --local
/// fab.guard.profile` writes): a declaration whose hooks are gone is still a repository the guard was meant in.
fn declares_guard(common: &Path) -> bool {
    // fail-open-allow: a config that does not read is no evidence either way; the audit's own git reads judge the venue.
    let Ok(raw) = std::fs::read(common.join("config")) else { return false };
    let text = String::from_utf8_lossy(&raw);
    text.contains("\"guard\"") && text.lines().any(|l| {
        l.trim().strip_prefix("profile").is_some_and(|v| {
            v.trim_start().strip_prefix('=').is_some_and(|val| matches!(val.trim(), "leak" | "rail"))
        })
    })
}

/// One audited repository's findings; empty when the chain git runs still ends in the sealed native guard.
/// `path` is the checkout's top (or what names it); the census canonicalizes before calling.
pub fn audit(path: &Path, estate: &Path) -> Vec<String> {
    let mut findings = Vec::new();
    let repo = Repo::at(path);
    let Some(top) = repo.toplevel() else {
        return vec![format!("{}: not inside a git work tree", path.display())];
    };
    let repo = Repo::at(&top);
    let venue = match install::venue(&repo) {
        Ok(v) => v,
        Err(why) => return vec![format!("{}: the guard venue is refused: {why}", top.display())],
    };
    let common = venue.hooks.parent().map(Path::to_path_buf).unwrap_or_else(|| venue.hooks.clone());
    let own = common.join("hooks");
    let chained = venue.hooks.file_name() == Some(std::ffi::OsStr::new(install::CHAINED_VENUE));
    audit_doors(&venue.hooks, estate, &mut findings);
    if chained {
        audit_chain(&venue, &mut findings);
    }
    if let Some(mirror) = &venue.mirror {
        audit_mirror(mirror, estate, &mut findings);
    }
    let mut scan_dirs: BTreeSet<PathBuf> = [venue.hooks.clone(), own, common.join(install::CHAINED_VENUE)].into_iter().collect();
    if let Some(m) = &venue.mirror {
        scan_dirs.insert(m.clone());
    }
    for dir in scan_dirs {
        for name in HOOK_NAMES {
            let hook = dir.join(name);
            let Ok(raw) = install::read_following(&hook) else { continue };
            let text = String::from_utf8_lossy(&raw);
            if guard_generation(&text) {
                let dead = dead_paths(&text);
                if !dead.is_empty() {
                    let shown: Vec<String> = dead.iter().take(4).map(|p| p.display().to_string()).collect();
                    let more = if dead.len() > 4 { format!(", +{} more", dead.len() - 4) } else { String::new() };
                    findings.push(format!("{} names {} that {} not exist: {}{}", hook.display(),
                        if dead.len() == 1 { "a path" } else { "paths" },
                        if dead.len() == 1 { "does" } else { "do" },
                        shown.join(", "), more));
                }
            }
        }
    }
    findings
}

/// The venue's five doors: each present file must be the sealed native guard whose program exists; a missing door is
/// named only when the venue holds any hook at all (an empty venue gets the one aggregate finding instead).
fn audit_doors(dir: &Path, estate: &Path, findings: &mut Vec<String>) {
    let mut present = 0usize;
    let mut missing = Vec::new();
    for door in hooks::DOORS {
        let path = dir.join(door);
        match install::read_following(&path) {
            Ok(raw) => {
                present += 1;
                let text = String::from_utf8_lossy(&raw);
                if let Some(why) = door_finding(&path, &text, estate) {
                    findings.push(why);
                }
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => missing.push(door),
            Err(e) => findings.push(format!("{}: unreadable ({e})", path.display())),
        }
    }
    if present == 0 {
        findings.push(format!("{}: no guard hooks", dir.display()));
    } else {
        for door in missing {
            findings.push(format!("{}: no {} hook", dir.join(door).display(), door));
        }
    }
}

fn audit_mirror(dir: &Path, estate: &Path, findings: &mut Vec<String>) {
    for door in install::MIRROR_DOORS {
        let path = dir.join(door);
        let Ok(raw) = install::read_following(&path) else { continue };
        let text = String::from_utf8_lossy(&raw);
        if let Some(why) = door_finding(&path, &text, estate) {
            findings.push(format!("{why} (the tracked chain reads the legacy venue first)"));
        }
    }
}

/// The chained venue's other half: the project's own tracked doors. The two that must chain for the guard to run at
/// all (install.rs CHAINED_DOORS) are named missing as well as unchained; a door that exists and does not chain the
/// guard leaves the guard's door for it never run.
fn audit_chain(venue: &install::Venue, findings: &mut Vec<String>) {
    for door in hooks::DOORS {
        let tracked = venue.runs.join(door);
        match install::read_tracked(&tracked) {
            Ok(Some(text)) => {
                if !install::chains(&text, door) {
                    findings.push(format!("{} does not chain the guard at {}", tracked.display(), venue.hooks.join(door).display()));
                }
            }
            Ok(None) => {
                if install::CHAINED_DOORS.contains(&door) {
                    findings.push(format!("{} is missing; the guard at {} never runs", tracked.display(), venue.hooks.join(door).display()));
                }
            }
            Err(e) => findings.push(format!("{}: unreadable ({e})", tracked.display())),
        }
    }
}

/// One hook file's verdict: None when it is the sealed native guard whose program exists, else why it is not armed.
fn door_finding(path: &Path, text: &str, estate: &Path) -> Option<String> {
    if hooks::sealed(text) {
        return fleetd_finding(text, path, estate);
    }
    let head: Vec<&str> = text.lines().take(8).collect();
    let what = if hooks::managed(text) {
        "a managed hook of an earlier generation"
    } else if head.contains(&hooks::MARK) || head.contains(&hooks::RAIL_MARK) {
        "a native-marked hook whose seal does not read"
    } else {
        "a hand-written hook"
    };
    Some(format!("{}: {} sits where the guard belongs", path.display(), what))
}

/// A sealed guard's `native_fleetd` must name an executable file of a release in the estate — the same bar
/// `guard_release` sets for what a hook may name.
fn fleetd_finding(text: &str, path: &Path, estate: &Path) -> Option<String> {
    let Some(named) = install::baked_value(text, "native_fleetd") else {
        return Some(format!("{}: the sealed guard names no native_fleetd", path.display()));
    };
    let fleetd = PathBuf::from(named);
    match std::fs::metadata(&fleetd) {
        Ok(m) if m.is_file() && m.permissions().mode() & 0o111 != 0 => {}
        _ => return Some(format!("{}: the guard names a gone program {}", path.display(), fleetd.display())),
    }
    if install::release_of(&fleetd, estate).is_none() {
        return Some(format!("{}: the guard names {}, which is no release of {}", path.display(), fleetd.display(), estate.display()));
    }
    None
}

/// Baked names whose path is OPTIONAL by the hook's own contract — every use sits behind `[ -x "$name" ]`, so a
/// missing one is no dead path (the user's own hook slot and the friction recorder's `fleet`), or, for the
/// reference-transaction v6 hook's `landlock_claims`, a missing file reads as "nobody holds the lock" and the hook's
/// other checks (shared checkout, occupied branches) go on. `native_fleetd` is
/// required and is judged by `door_finding` where the file sits in a venue.
const OPTIONAL_PATHS: [&str; 3] = ["user_hook", "native_fleet", "landlock_claims"];

/// The absolute paths a hook text names that do not exist. `NAME=/abs` assignments are collected first (the shell's
/// last-wins) so `$NAME/rest` uses resolve; `~` is the home. A token still holding `$` after expansion, a `$(`, a
/// backtick or a glob is UNKNOWN and skipped — the census never guesses.
fn dead_paths(text: &str) -> Vec<PathBuf> {
    let mut env = std::collections::BTreeMap::new();
    for line in text.lines() {
        for tok in words(line) {
            if let Some((name, value)) = tok.split_once('=') {
                if valid_name(name) && !OPTIONAL_PATHS.contains(&name) {
                    let value = value.trim_matches(|c| c == '\'' || c == '"');
                    if let Some(expanded) = expand(value, &env) {
                        if pathy(&expanded) {
                            env.insert(name.to_owned(), expanded);
                        }
                    }
                }
            }
        }
    }
    let mut dead: Vec<PathBuf> = Vec::new();
    for line in text.lines() {
        for tok in words(line) {
            // A paren means the token is a fragment of a `$(...)` the whitespace split cut — UNKNOWN, like `$(`.
            if tok.contains(['(', ')'])
                || tok.split_once('=').is_some_and(|(name, _)| OPTIONAL_PATHS.contains(&name)) {
                continue;
            }
            for candidate in candidates(&tok, &env) {
                for segment in candidate.split(':') {
                    let segment = segment.trim_end_matches(|c: char| ",;)]}'\"".contains(c));
                    // `//x` is no path a hook names: it is a sed `//p` fragment or a URL's authority.
                    if segment.is_empty() || segment.starts_with("//")
                        || segment.contains(['*', '?', '[']) || segment.matches('/').count() < 2 {
                        continue;
                    }
                    let resolved = match segment.strip_prefix("~/") {
                        Some(rest) => std::env::var_os("HOME").map(|h| PathBuf::from(h).join(rest)),
                        None if segment == "~" => std::env::var_os("HOME").map(PathBuf::from),
                        None => Some(PathBuf::from(segment)),
                    };
                    if let Some(p) = resolved {
                        if !p.exists() && !dead.contains(&p) {
                            dead.push(p);
                        }
                    }
                }
            }
        }
    }
    dead
}

/// A token's path candidates: the whole token when it expands to an absolute path, and the value of its first `=`
/// when that does (`native_fleetd=/abs/fleetd`, `--state-root=/x`).
fn candidates(tok: &str, env: &std::collections::BTreeMap<String, String>) -> Vec<String> {
    let mut out = Vec::new();
    for piece in [Some(tok), tok.split_once('=').map(|(_, v)| v)] {
        let Some(piece) = piece else { continue };
        let piece = piece.trim_matches(|c| c == '\'' || c == '"');
        if piece.is_empty() {
            continue;
        }
        if let Some(expanded) = expand(piece, env) {
            if pathy(&expanded) {
                out.push(expanded);
            }
        }
    }
    out
}

/// `text` with `$NAME`/`${NAME}` replaced from `env`; None when a `$` cannot be resolved (`$(`, an unknown name,
/// `$?`, `$@`), so the caller skips the token rather than guess.
fn expand(text: &str, env: &std::collections::BTreeMap<String, String>) -> Option<String> {
    let (mut out, mut rest) = (String::with_capacity(text.len()), text);
    while let Some(at) = rest.find('$') {
        out.push_str(&rest[..at]);
        let after = &rest[at + 1..];
        let (name, len) = if let Some(braced) = after.strip_prefix('{') {
            let end = braced.find('}')?;
            (&braced[..end], end + 2)
        } else {
            let end = after.find(|c: char| !(c.is_ascii_alphanumeric() || c == '_')).unwrap_or(after.len());
            let name = &after[..end];
            if name.is_empty() || !name.starts_with(|c: char| c.is_ascii_alphabetic() || c == '_') {
                return None;
            }
            (name, end)
        };
        out.push_str(env.get(name)?);
        rest = &after[len..];
    }
    out.push_str(rest);
    Some(out)
}

/// Whitespace words with quoting stripped at the edges — enough for the `NAME=value` and path tokens hooks carry.
fn words(line: &str) -> Vec<String> {
    line.split_whitespace()
        .map(|t| t.trim_matches(|c| c == '\'' || c == '"' || c == '`'))
        .filter(|t| !t.is_empty())
        .map(str::to_owned)
        .collect()
}

fn valid_name(name: &str) -> bool {
    !name.is_empty() && name.starts_with(|c: char| c.is_ascii_alphabetic() || c == '_')
        && name.chars().all(|c| c.is_ascii_alphanumeric() || c == '_')
}

/// Whether an expanded token names an absolute path (`/`, `~/` or `~`).
fn pathy(text: &str) -> bool {
    text.starts_with('/') || text == "~" || text.starts_with("~/")
}
