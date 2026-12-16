//! THE SHARED-HISTORY PUSH RUNG (gen3 land/pushhook/scanners/hostpath_guard.py `--shared-history`, `judge_push`): a push that
//! would publish history its destination does not share is refused. The destination is read live (`git ls-remote --symref`
//! through a one-call alias pinned to the exact URL git named), and only once the push is PROVEN to go where the query went:
//! the git push above this hook (read from /proc) carries no receive-pack or URL override, and the repository's remote config
//! carries no pushurl, pushInsteadOf or insteadOf that could move it. Then:
//! - a destination with no branch yet passes only when it is PRIVATE, or not a GitHub remote at all;
//! - a push bearing Fleet-* commit-message lines may go only to a proven local or live-private destination (gen3 `publictrailers.py`);
//! - every pushed commit must share history with the destination's default branch and carry no new root commit, unless a merge
//!   joins a new root to it, the root is declared in `fab.sharedHistory.acceptRoots`, and the destination is PRIVATE;
//! - a default-branch tip this repository does not hold is fetched (objects only, bounded by `--catch-up-timeout`, baked from
//!   `shared_history.catch_up_timeout_s`) before judging; a destination that cannot be read passes only a push it already holds.
//!
//! There is no skip word (gen3 had none). Exit 0, 1 refused, 2 UNKNOWN (unreadable input, a git read that failed or timed out).

use std::io::{Read, Write};
use std::path::Path;
use std::process::Command;
use std::time::Duration;

use super::git::Repo;
use super::hostpath;

pub const TAG: &str = "[fab shared-history]";
const RELEASE_MARKER: &str = "FAB_RELEASE_PUBLISH";
const CATCH_UP_TIMEOUT_S: u64 = 60;
const CATCH_UP_FLAG: &str = "--catch-up-timeout=";
pub const ACCEPT_ROOTS_KEY: &str = "fab.sharedHistory.acceptRoots";
const OWNER_DOOR: &str = "a history the destination does not share is published only through the owner's door, the release publish: python3 scripts/release/release.py <version> --publish";
const NO_URL: &str = "git did not pass this push's URL (a hand-run, or a wrapper older than v2)";
const ARGV_UNREADABLE: &str = "push argv unreadable";
const CONFIG_UNREADABLE: &str = "remote config unreadable";
const SPECULATE_ENV: &str = "FAB_PUSH_SPECULATIVE";
const PROBE_UNREADABLE: &str = "the land train's proof step (git hook run) passed no readable destination";
const NOT_PROVEN_HEAD: &str = "push destination not proven to be the queried one (";
const QUERY_ALIAS: &str = "fleet-hostpath-query/";
const SEAT_NO_PUSH_PREFIX: &str = "this seat does not push:";
const LS_REMOTE_TIMEOUT: Duration = Duration::from_secs(30);
const LS_REMOTE_ATTEMPTS: usize = 2;
const ARGV_DEPTH: usize = 16;
const UNREACHABLE_MARKERS: [&str; 13] = ["could not resolve", "connection refused", "connection timed out", "network is unreachable",
    "failed to connect", "unable to access", "could not read from remote repository", "not found",
    "does not appear to be a git repository", "authentication failed", "permission denied", "could not read username",
    "could not read password"];

fn not_proven(cause: &str) -> String {
    format!("{NOT_PROVEN_HEAD}{cause})")
}

/// gen3 `_BLIND`: why the destination is unread, for the causes that leave this hook blind.
fn blind(why: &str) -> Option<&'static str> {
    if why == NO_URL {
        Some("git did not pass this push's URL")
    } else if why == not_proven(ARGV_UNREADABLE) {
        Some("the argv of the git push this hook runs under cannot be read")
    } else if why == not_proven(PROBE_UNREADABLE) {
        Some("the land train's proof step runs this hook with no git push above it, and the destination it was given cannot be read")
    } else if why == not_proven(CONFIG_UNREADABLE) {
        Some("the remote config cannot be read here")
    } else {
        None
    }
}

fn is_sha(s: &str) -> bool {
    matches!(s.len(), 40 | 64) && s.bytes().all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

fn short(s: &str) -> &str {
    &s[..s.len().min(12)]
}

/// One git call: Err on a missed deadline (gen3's TimeoutExpired reads as "git <verb> timed out").
fn git(repo: &Repo, args: &[&str], feed: Option<&str>, timeout: Duration, env: &[(String, String)], drop: &[&str]) -> Result<(i32, String, String), String> {
    let mut cmd = Command::new("git");
    cmd.args(args).current_dir(&repo.root);
    for (k, v) in repo.env.iter().chain(env) {
        cmd.env(k, v);
    }
    for k in drop {
        cmd.env_remove(k);
    }
    match fleetd_infra::child::bounded(&mut cmd, feed.map(str::as_bytes), timeout) {
        Ok(b) if b.finished() => Ok((b.code().unwrap_or(-1), String::from_utf8_lossy(&b.out).into_owned(), String::from_utf8_lossy(&b.err).into_owned())),
        Ok(_) => Err(format!("git {} timed out", args.first().copied().unwrap_or(""))),
        Err(e) => Err(format!("cannot run git ({})", e.kind())),
    }
}

fn g(repo: &Repo, args: &[&str], feed: Option<&str>) -> Result<(i32, String, String), String> {
    git(repo, args, feed, Duration::from_secs(60), &[], &[])
}

type Config = Vec<(String, String)>;

/// gen3 `_remote_config`: every `remote.*` and `url.*` key, or None when it did not read.
fn remote_config(repo: &Repo) -> Option<Config> {
    let (rc, out, _) = git(repo, &["config", "-z", "--get-regexp", r"^(remote|url)\."], None, Duration::from_secs(60), &[], &["GIT_CONFIG"]).ok()?;
    if rc != 0 && rc != 1 {
        return None;
    }
    Some(out.split('\0').filter(|e| !e.is_empty()).map(|e| {
        let (k, v) = e.split_once('\n').unwrap_or((e, ""));
        (k.to_owned(), v.to_owned())
    }).collect())
}

fn named(config: Option<&Config>, name: &str) -> bool {
    let key = format!("remote.{name}.url");
    config.is_some_and(|c| !name.is_empty() && !name.contains([':', '@']) && c.iter().any(|(k, _)| *k == key))
}

/// gen3 `_remote_label`.
fn remote_label(config: Option<&Config>, name: &str) -> String {
    if named(config, name) { format!("'{name}'") } else { "a URL remote".into() }
}

fn read_proc(path: &str) -> Option<Vec<u8>> {
    fleetd_infra::fs::read_no_follow(Path::new(path), 1 << 20, false).ok().map(|r| r.0)
}

/// gen3 `_push_argv`: the argv of the git push (or `git hook run pre-push`) this hook runs under, walking up from the
/// parent process at most 16 steps; None when it cannot be read.
pub fn push_argv() -> Option<Vec<String>> {
    let mut pid = std::os::unix::process::parent_id();
    for _ in 0..ARGV_DEPTH {
        let raw = read_proc(&format!("/proc/{pid}/cmdline"))?;
        let status = String::from_utf8_lossy(&read_proc(&format!("/proc/{pid}/status"))?).into_owned();
        let ppid: u32 = status.lines().find_map(|l| l.strip_prefix("PPid:")).and_then(|v| v.trim().parse().ok())?;
        let mut argv: Vec<String> = raw.split(|b| *b == 0).map(|a| String::from_utf8_lossy(a).into_owned()).collect();
        if argv.last().is_some_and(String::is_empty) {
            argv.pop();
        }
        let prog = argv.first().map(|a| a.rsplit('/').next().unwrap_or("").to_owned()).unwrap_or_default();
        if prog == "git-push" || (prog == "git" && argv[1..].iter().any(|a| a == "push")) || hook_run(&argv) {
            return Some(argv);
        }
        if ppid <= 1 {
            return None;
        }
        pid = ppid;
    }
    None
}

fn subcommand(argv: &[String]) -> Option<usize> {
    let mut i = 1;
    while i < argv.len() {
        let w = argv[i].as_str();
        if w == "-C" || w == "-c" {
            i += 2;
        } else if w.starts_with('-') {
            i += 1;
        } else {
            return Some(i);
        }
    }
    None
}

/// gen3 `_hook_run`: `git [opts] hook run ... pre-push ...`.
fn hook_run(argv: &[String]) -> bool {
    if argv.first().map(|a| a.rsplit('/').next().unwrap_or("")) != Some("git") {
        return false;
    }
    let Some(i) = subcommand(argv) else { return false };
    argv[i] == "hook" && argv.get(i + 1).is_some_and(|w| w == "run") && argv.get(i + 2..).is_some_and(|r| r.iter().any(|w| w == "pre-push"))
}

/// gen3 `_OVERRIDE_RE`.
fn overrides(key: &str) -> bool {
    let k = key.to_ascii_lowercase();
    let ends = |prefix: &str, vars: &[&str]| k.strip_prefix(prefix).is_some_and(|rest| vars.iter().any(|v| rest.strip_suffix(v).is_some_and(|mid| mid.len() > 1 && mid.ends_with('.'))));
    ends("remote.", &["receivepack", "pushurl", "url", "vcs"]) || ends("url.", &["pushinsteadof", "insteadof"])
}

/// gen3 `_argv_moves_the_push`.
fn argv_moves_the_push(argv: &[String]) -> Option<&'static str> {
    for (i, arg) in argv.iter().enumerate() {
        let name = arg.split('=').next().unwrap_or("");
        if name.starts_with("--") && name.len() > 2 && (("--receive-pack".starts_with(name) && name.len() >= 5) || "--exec".starts_with(name)) {
            return Some("a receive-pack in the push argv");
        }
        let key = if arg == "-c" && i + 1 < argv.len() {
            argv[i + 1].split('=').next().unwrap_or("").to_owned()
        } else if let Some(rest) = arg.strip_prefix("--config-env=") {
            rest.split('=').next().unwrap_or("").to_owned()
        } else {
            continue;
        };
        if overrides(&key) {
            return Some("a config override in the push argv");
        }
    }
    None
}

/// gen3 `_pin`: the insteadOf rows that only alias this push's own URL to its remote name.
fn pin(config: &Config, name: &str, url: &str) -> Vec<(String, String)> {
    let own = format!("remote.{name}.");
    if name.is_empty() || name == url || config.iter().any(|(k, _)| k.starts_with(&own)) {
        return Vec::new();
    }
    let keys = [format!("url.{url}.insteadof"), format!("url.{url}.pushinsteadof")];
    config.iter().filter(|(k, v)| keys.contains(k) && v == name).cloned().collect()
}

/// gen3 `_seat_boundary`: a `DISABLED-<marker>:` URL is a seat that does not push.
fn seat_boundary(url: &str) -> Option<String> {
    let b = url.as_bytes();
    if b.len() < 10 || !b[..9].eq_ignore_ascii_case(b"disabled-") || !b[9].is_ascii_alphanumeric() {
        return None;
    }
    let run = b[10..].iter().take_while(|c| c.is_ascii_alphanumeric() || matches!(c, b'.' | b'_' | b'-')).count();
    let end = 10 + run;
    (run <= 79 && b.get(end) == Some(&b':') && !url[end + 1..].starts_with("//")).then(|| format!("{SEAT_NO_PUSH_PREFIX} {}", &url[..end]))
}

/// gen3 `_unproven`.
fn unproven(config: &Config, name: &str, url: &str, argv: Option<&[String]>) -> Option<String> {
    if let Some(moved) = argv.and_then(argv_moves_the_push) {
        return Some(moved.into());
    }
    if url.contains("::") {
        return Some("a remote helper".into());
    }
    let get = |var: &str| -> Vec<String> {
        let key = format!("remote.{name}.{var}");
        config.iter().filter(|(k, _)| *k == key).map(|(_, v)| v.clone()).collect()
    };
    let (urls, pushurls) = (get("url"), get("pushurl"));
    if !get("receivepack").is_empty() {
        return Some("a custom receive-pack".into());
    }
    if !get("vcs").is_empty() {
        return Some("a remote helper".into());
    }
    if pushurls.iter().any(|p| urls.first() != Some(p)) {
        return Some("a pushurl that differs from url".into());
    }
    let under_url = format!("remote.{url}.");
    if config.iter().any(|(k, _)| k.starts_with(&under_url)) {
        return Some("a remote is configured under the push URL's own name".into());
    }
    let pinned = pin(config, name, url);
    let rewrites: Vec<(String, String)> = config.iter()
        .filter(|(k, v)| k.starts_with("url.") && !v.is_empty() && !pinned.contains(&(k.clone(), v.clone())))
        .map(|(k, v)| (k.rsplit('.').next().unwrap_or("").to_owned(), v.clone())).collect();
    if rewrites.iter().any(|(var, v)| var == "insteadof" && v.starts_with(QUERY_ALIAS)) {
        return Some("a rewrite rule on the guard's own query names".into());
    }
    let pushed: Vec<&str> = urls.iter().chain(&pushurls).map(String::as_str).chain([name, url]).collect();
    if rewrites.iter().any(|(var, v)| var == "pushinsteadof" && pushed.iter().any(|u| u.starts_with(v.as_str()))) {
        return Some(seat_boundary(url).unwrap_or_else(|| "a pushInsteadOf rewrite".into()));
    }
    if rewrites.iter().any(|(var, v)| var == "insteadof" && url.starts_with(v.as_str())) {
        return Some(seat_boundary(url).unwrap_or_else(|| "an insteadOf rewrite of the push URL".into()));
    }
    if argv.is_none() {
        return Some(ARGV_UNREADABLE.into());
    }
    None
}

/// gen3 `_proof_failure`.
fn proof_failure(repo: &Repo, config: Option<&Config>, name: &str, url: Option<&str>, argv: Option<&[String]>) -> Option<String> {
    let Some(url) = url else { return Some(NO_URL.into()) };
    let mut cause = match config {
        None => Some(CONFIG_UNREADABLE.to_owned()),
        Some(c) => unproven(c, name, url, argv),
    };
    if cause.as_deref() == Some(ARGV_UNREADABLE) && repo.var(SPECULATE_ENV).as_deref() == Some("1") {
        cause = Some(PROBE_UNREADABLE.into());
    }
    cause.map(|c| not_proven(&c))
}

/// gen3 `_pinned`: a fresh alias for `url` and the environment that pins it, so the query reads exactly that URL.
fn pinned(repo: &Repo, url: &str) -> Result<(String, Vec<(String, String)>), String> {
    let count = repo.env.iter().rev().find(|(k, _)| k == "GIT_CONFIG_COUNT").map(|(_, v)| v.clone())
        .or_else(|| std::env::var("GIT_CONFIG_COUNT").ok()).unwrap_or_default();
    if !count.bytes().all(|b| b.is_ascii_digit()) {
        return Err("the command-line config count cannot be read".into());
    }
    let n: u64 = if count.is_empty() { 0 } else { count.parse().map_err(|_| "the command-line config count cannot be read".to_owned())? };
    let seed = format!("{}:{:?}:{url}", std::process::id(), std::time::SystemTime::now());
    let name = format!("{QUERY_ALIAS}{}", &fleetd_infra::crypto::sha256_hex(seed.as_bytes())[..32]);
    Ok((name.clone(), vec![("GIT_CONFIG_COUNT".into(), (n + 1).to_string()), (format!("GIT_CONFIG_KEY_{n}"), format!("url.{url}.insteadOf")),
        (format!("GIT_CONFIG_VALUE_{n}"), name)]))
}

fn ls_remote_failure(rc: i32, err: &str) -> String {
    let low = err.to_lowercase();
    if UNREACHABLE_MARKERS.iter().any(|m| low.contains(m)) { "not reachable".into() } else { format!("ls-remote exited {rc}") }
}

#[derive(PartialEq, Clone, Copy, Debug)]
enum State {
    Read,
    Empty,
    Unreadable,
    Unproven,
}

struct Destination {
    state: State,
    branch: Option<String>,
    tip: Option<String>,
    advertised: Vec<String>,
    why: Option<String>,
}

fn branch_name(r: &str) -> Option<String> {
    let rest = r.strip_prefix("refs/heads/")?;
    let ok = !rest.is_empty() && rest.split('/').all(|p| !p.is_empty() && p.bytes().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-')));
    ok.then(|| rest.to_owned())
}

/// gen3 `_destination`.
fn destination(repo: &Repo, name: &str, url: Option<&str>, config: Option<&Config>, argv: Option<&[String]>) -> Destination {
    let d = |state, advertised, why: Option<String>| Destination { state, branch: None, tip: None, advertised, why };
    if let Some(why) = proof_failure(repo, config, name, url, argv) {
        return d(State::Unproven, Vec::new(), Some(why));
    }
    let url = url.unwrap_or_default();
    let (query, env) = match pinned(repo, url) {
        Ok(p) => p,
        Err(why) => return d(State::Unreadable, Vec::new(), Some(why)),
    };
    let mut read = None;
    for attempt in 0..LS_REMOTE_ATTEMPTS {
        if attempt > 0 {
            std::thread::sleep(Duration::from_secs(2));
        }
        if let Ok(r) = git(repo, &["ls-remote", "--symref", "--upload-pack=git-upload-pack", &query], Some(""), LS_REMOTE_TIMEOUT, &env, &[]) {
            read = Some(r);
            break;
        }
    }
    let Some((rc, out, err)) = read else { return d(State::Unreadable, Vec::new(), Some("ls-remote timed out".into())) };
    if rc != 0 {
        return d(State::Unreadable, Vec::new(), Some(ls_remote_failure(rc, &err)));
    }
    let (mut branch, mut tip, mut advertised) = (None, None, Vec::new());
    for ln in out.lines() {
        let (left, r) = ln.split_once('\t').unwrap_or((ln, ""));
        if !r.is_empty() && left.starts_with("ref: ") {
            if r == "HEAD" {
                branch = branch_name(&left[5..]);
            }
            continue;
        }
        if r.is_empty() || !is_sha(left) {
            return d(State::Unreadable, Vec::new(), Some("ls-remote returned no parseable refs".into()));
        }
        advertised.push(left.to_owned());
        if r == "HEAD" {
            tip = Some(left.to_owned());
        }
    }
    if advertised.is_empty() {
        return d(State::Empty, Vec::new(), None);
    }
    if tip.is_none() {
        return d(State::Unreadable, advertised, Some("it advertises no default branch".into()));
    }
    Destination { state: State::Read, branch, tip, advertised, why: None }
}

fn batch_check(repo: &Repo, feed: &str) -> Result<String, String> {
    let (rc, out, _) = g(repo, &["cat-file", "--batch-check=%(objectname) %(objecttype)"], Some(feed))?;
    if rc != 0 {
        return Err(format!("object listing failed (exited {rc})"));
    }
    Ok(out)
}

/// gen3 `_held_commits`: the advertised shas that are commits here.
fn held_commits(repo: &Repo, shas: &[String]) -> Result<Vec<String>, String> {
    let mut want: Vec<&String> = Vec::new();
    for s in shas {
        if !want.contains(&s) {
            want.push(s);
        }
    }
    if want.is_empty() {
        return Ok(Vec::new());
    }
    let feed: String = want.iter().map(|s| format!("{s}\n")).collect();
    let mut have = Vec::new();
    for ln in batch_check(repo, &feed)?.lines() {
        let f: Vec<&str> = ln.split_whitespace().collect();
        if f.len() == 2 && f[1] == "commit" && want.iter().any(|w| *w == f[0]) && !have.iter().any(|h: &String| h == f[0]) {
            have.push(f[0].to_owned());
        }
    }
    Ok(have)
}

/// gen3 `_commit_of`.
fn commit_of(repo: &Repo, rev: &str) -> Result<Option<String>, String> {
    let out = batch_check(repo, &format!("{rev}^{{commit}}\n"))?;
    let f: Vec<&str> = out.lines().next().unwrap_or("").split_whitespace().collect();
    Ok((f.len() == 2 && f[1] == "commit" && is_sha(f[0])).then(|| f[0].to_owned()))
}

/// gen3 `_shares`.
fn shares(repo: &Repo, commit: &str, base: &str) -> Result<bool, String> {
    match g(repo, &["merge-base", commit, base], None)?.0 {
        0 => Ok(true),
        1 => Ok(false),
        rc => Err(format!("merge-base failed (exited {rc})")),
    }
}

fn walk_feed(tips: &[String], held: &[String]) -> String {
    tips.iter().map(|t| format!("{t}\n")).chain(held.iter().map(|h| format!("^{h}\n"))).collect()
}

fn outgoing_commits(repo: &Repo, tips: &[String], held: &[String]) -> Result<Vec<String>, String> {
    let (rc, out, _) = g(repo, &["rev-list", "--stdin"], Some(&walk_feed(tips, held)))?;
    if rc != 0 {
        return Err(format!("commit walk failed (exited {rc})"));
    }
    if out.lines().any(|l| !is_sha(l)) {
        return Err("unreadable commit walk".into());
    }
    Ok(out.lines().map(str::to_owned).collect())
}

/// gen3 `_unshared`: how many commits the tips carry that the held ones do not.
fn unshared(repo: &Repo, tips: &[String], held: &[String]) -> Result<usize, String> {
    Ok(outgoing_commits(repo, tips, held)?.len())
}

const TRAILERS: &str = "[fab public-trailers]";
const MESSAGE_BATCH: usize = 64;
const MESSAGE_BYTES: usize = 8 << 20;

fn commit_message(raw: &[u8]) -> Option<&[u8]> {
    raw.windows(2).position(|w| w == b"\n\n").map(|at| &raw[at + 2..])
}

/// Parse the raw cat-file batch by object length, never a delimiter inside a message.
fn message_batch<'a>(shas: &'a [String], mut raw: &[u8]) -> Result<Option<&'a str>, String> {
    let unread = || "unreadable outgoing commit message".to_owned();
    let mut first = None;
    for sha in shas {
        let eol = raw.iter().position(|b| *b == b'\n').ok_or_else(unread)?;
        let head = std::str::from_utf8(&raw[..eol]).map_err(|_| unread())?;
        let mut fields = head.split(' ');
        if fields.next() != Some(sha.as_str()) || fields.next() != Some("commit") {
            return Err(unread());
        }
        let size: usize = fields.next().and_then(|s| s.parse().ok()).ok_or_else(unread)?;
        raw = &raw[eol + 1..];
        if fields.next().is_some() || raw.get(size) != Some(&b'\n') {
            return Err(unread());
        }
        let body = commit_message(&raw[..size]).ok_or_else(unread)?;
        if first.is_none() && body.split(|b| matches!(*b, b'\n' | b'\r')).any(|line| super::provenance::fleet_line(line, false)) {
            first = Some(sha.as_str());
        }
        raw = &raw[size + 1..];
    }
    if !raw.is_empty() {
        return Err(unread());
    }
    Ok(first)
}

fn outgoing_fleet_line(repo: &Repo, tips: &[String], held: &[String]) -> Result<Option<String>, String> {
    for shas in outgoing_commits(repo, tips, held)?.chunks(MESSAGE_BATCH) {
        let feed: String = shas.iter().map(|sha| format!("{sha}\n")).collect();
        let read = repo.git_read(&["cat-file", "--batch"], Some(feed.as_bytes()), &[], MESSAGE_BYTES);
        if !read.ok() || read.out.len() >= MESSAGE_BYTES {
            return Err("outgoing commit messages could not be read within bounds".into());
        }
        if let Some(sha) = message_batch(shas, &read.out)? {
            return Ok(Some(sha.to_owned()));
        }
    }
    Ok(None)
}

fn trailer_refusal(label: &str, evidence: Result<Option<String>, String>, visibility: impl FnOnce() -> &'static str) -> Option<String> {
    let sha = match evidence {
        Ok(Some(sha)) => sha,
        Ok(None) => return None,
        Err(why) => return Some(format!("{TRAILERS} REFUSED: {why}")),
    };
    let why = match visibility() {
        "PRIVATE" => return None,
        "PUBLIC" => "is PUBLIC",
        _ => "is not proven private",
    };
    Some(format!("{TRAILERS} REFUSED: outgoing commit {} carries a Fleet-* line; {label} {why}", short(&sha)))
}

/// Gen3's pre-push public-trailers rider, with the same destination proof and outgoing range as the history decision.
/// Neither a tracking ref nor a commit-time allowlist is evidence of current visibility.
fn guard_trailers(repo: &Repo, url: Option<&str>, label: &str, tips: &[String], held: &[String], mut verdict: (bool, Vec<String>)) -> (bool, Vec<String>) {
    if verdict.0 || tips.is_empty() {
        return verdict;
    }
    if url.and_then(|u| super::provenance::local_path(u, &repo.root)).and_then(|p| std::fs::canonicalize(p).ok()).is_some_and(|p| p.is_dir()) {
        return verdict;
    }
    if let Some(line) = trailer_refusal(label, outgoing_fleet_line(repo, tips, held), || hostpath::visibility(url).0) {
        verdict.0 = true;
        verdict.1.push(line);
    }
    verdict
}

/// gen3 `_new_roots`.
fn new_roots(repo: &Repo, tips: &[String], held: &[String]) -> Result<Vec<String>, String> {
    let (rc, out, _) = g(repo, &["rev-list", "--max-parents=0", "--stdin"], Some(&walk_feed(tips, held)))?;
    if rc != 0 {
        return Err(format!("root walk failed (exited {rc})"));
    }
    let mut roots: Vec<String> = Vec::new();
    for l in out.lines().filter(|l| is_sha(l)) {
        if !roots.iter().any(|r| r == l) {
            roots.push(l.to_owned());
        }
    }
    Ok(roots)
}

/// gen3 `_catch_up`: fetch the destination's default-branch tip (objects only); None when it arrived, else why not.
fn catch_up(repo: &Repo, url: &str, tip: &str, timeout: u64) -> Result<Option<String>, String> {
    if timeout == 0 {
        return Ok(Some("the catch-up fetch is off (shared_history.catch_up_timeout_s)".into()));
    }
    let (query, env) = match pinned(repo, url) {
        Ok(p) => p,
        Err(why) => return Ok(Some(why)),
    };
    let args = ["fetch", "--quiet", "--no-tags", "--no-write-fetch-head", "--no-auto-maintenance", "--recurse-submodules=no",
        "--upload-pack=git-upload-pack", &query, tip];
    let (rc, _, err) = match git(repo, &args, Some(""), Duration::from_secs(timeout), &env, &[]) {
        Ok(r) => r,
        Err(e) if e.ends_with("timed out") => return Ok(Some(format!("the catch-up fetch timed out after {timeout}s"))),
        Err(e) => return Err(e),
    };
    if rc != 0 {
        let low = err.to_lowercase();
        let why = if UNREACHABLE_MARKERS.iter().any(|m| low.contains(m)) { "not reachable".to_owned() } else { format!("fetch exited {rc}") };
        return Ok(Some(format!("the catch-up fetch failed: {why}")));
    }
    if commit_of(repo, tip)?.as_deref() != Some(tip) {
        return Ok(Some("the catch-up fetch did not bring that tip".into()));
    }
    Ok(None)
}

/// gen3 `_destination_visibility` without the visibility cache (a cache could only turn UNKNOWN into PUBLIC, which refuses
/// alike, or say an advisory PRIVATE, which gen3 does not trust either).
fn destination_visibility(url: Option<&str>) -> (&'static str, String, String) {
    let (state, why) = hostpath::visibility(url);
    let source = if state != "UNKNOWN" {
        "source LIVE"
    } else if url.and_then(hostpath::github_slug).is_some() {
        "source LIVE failed; cache unavailable"
    } else {
        "source NONE; destination identity unproven"
    };
    (state, why, format!("visibility {state} ({source})"))
}

fn publishes(repo: &Repo, offenders: &[String], evidence: &[String], label: &str, holds: &str) -> Result<String, String> {
    Ok(format!("{TAG}   it would publish {} commit(s) that {label} {holds} (pushed tip {})", unshared(repo, offenders, evidence)?,
        offenders.iter().map(|t| short(t)).collect::<Vec<_>>().join(", ")))
}

/// gen3 `_judge_empty`: a destination with no branch yet.
fn judge_empty(repo: &Repo, url: Option<&str>, label: &str, tips: &[String], bare: &[String]) -> Result<(bool, Vec<String>), String> {
    let (visibility, unknown, evidence) = destination_visibility(url);
    let provenance = format!("{TAG} {label}: {evidence}");
    let new = format!("{TAG} {label} has no branch yet (a brand-new repository), ");
    if visibility == "PRIVATE" {
        return Ok((false, vec![provenance, format!("{new}and it is private: passed")]));
    }
    if unknown == hostpath::NOT_GITHUB {
        return Ok((false, vec![format!("{new}and it is not a GitHub remote: passed")]));
    }
    let what = if visibility == "PUBLIC" { "it is PUBLIC".to_owned() } else { format!("its visibility is UNKNOWN ({unknown}), treated as public") };
    let mut lines = vec![provenance, format!("{TAG} REFUSED: {label} has no branch yet (a brand-new repository), and {what}")];
    if !tips.is_empty() {
        lines.push(format!("{TAG}   it carries {} new root commit(s) that {label} does not hold", new_roots(repo, tips, &[])?.len()));
        lines.push(publishes(repo, tips, &[], label, "does not hold")?);
    }
    if !bare.is_empty() {
        lines.push(format!("{TAG}   {} carries no commit (a tag of a tree or a blob), and {label} does not hold it", bare.iter().map(|s| short(s)).collect::<Vec<_>>().join(", ")));
    }
    lines.push(format!("{TAG} {OWNER_DOOR}"));
    Ok((true, lines))
}

/// gen3 `_declared_roots`.
fn declared_roots(repo: &Repo) -> Result<Vec<String>, String> {
    let (rc, out, _) = g(repo, &["config", "--local", "--get-all", ACCEPT_ROOTS_KEY], None)?;
    if rc == 1 {
        return Ok(Vec::new());
    }
    if rc != 0 {
        return Err(format!("config read failed (exited {rc})"));
    }
    Ok(out.lines().map(str::trim).filter(|v| is_sha(v)).map(str::to_owned).collect())
}

/// gen3 `_declared_door`: (admitted, lines, the roots no declaration names).
fn declared_door(repo: &Repo, url: Option<&str>, label: &str, roots: &[String]) -> Result<(bool, Vec<String>, Vec<String>), String> {
    let declared = declared_roots(repo)?;
    let missing: Vec<String> = roots.iter().filter(|r| !declared.contains(r)).cloned().collect();
    if !missing.is_empty() || roots.is_empty() {
        return Ok((false, vec![format!("{TAG}   new root(s) not declared in this repo's config: {}", missing.join(", "))], missing));
    }
    let Some(url) = url.filter(|u| !u.is_empty()) else {
        return Ok((false, vec![format!("{TAG}   every new root is declared, but no destination URL was given to measure")], Vec::new()));
    };
    let (visibility, unknown, evidence) = destination_visibility(Some(url));
    if visibility != "PRIVATE" {
        let extra = if unknown.is_empty() { String::new() } else { format!(" ({unknown})") };
        return Ok((false, vec![format!("{TAG}   every new root is declared, but {label} is not measured private: {evidence}{extra}")], Vec::new()));
    }
    Ok((true, vec![format!("{TAG} {label}: {evidence}"), format!("{TAG} {label}: {} new root commit(s) joined to its default branch through a merge, each declared in {ACCEPT_ROOTS_KEY} ({}), and it is private: passed",
        roots.len(), roots.iter().map(|r| short(r)).collect::<Vec<_>>().join(", "))], Vec::new()))
}

/// gen3 `_judge_default`: the push against the destination's default branch, whose tip this repository holds.
#[allow(clippy::too_many_arguments)]
fn judge_default(repo: &Repo, label: &str, branch: Option<&str>, tip: &str, tips: &[String], held: &[String], mut out: Vec<String>, url: Option<&str>) -> Result<(bool, Vec<String>), String> {
    let default = format!("the default branch {} of {label}", branch.unwrap_or("HEAD"));
    let seen = format!("(tip {})", short(tip));
    let roots = new_roots(repo, tips, held)?;
    let mut disjoint = Vec::new();
    for t in tips {
        if !shares(repo, t, tip)? {
            disjoint.push(t.clone());
        }
    }
    let apart = !disjoint.is_empty() && unshared(repo, &disjoint, held)? > 0;
    if roots.is_empty() && !apart {
        if !disjoint.is_empty() {
            out.push(format!("{TAG} WARNING: this push shares no history with {default}, but {label} already holds every commit it carries: passed"));
        } else {
            out.push(format!("{TAG} {label}: shares history with its default branch {}, and carries no new root commit", branch.unwrap_or("HEAD")));
        }
        return Ok((false, out));
    }
    let mut offenders = Vec::new();
    for t in tips {
        let one = std::slice::from_ref(t);
        if !new_roots(repo, one, held)?.is_empty() || (disjoint.contains(t) && unshared(repo, one, held)? > 0) {
            offenders.push(t.clone());
        }
    }
    let (head, detail, mut door, missing) = if apart {
        let detail = if roots.is_empty() {
            format!("it carries no new root commit: {label} holds its root on a ref other than its default branch")
        } else {
            format!("it carries {} new root commit(s) that {label} does not hold", roots.len())
        };
        (format!("this push shares no history with {default} {seen}"), detail, Vec::new(), Vec::new())
    } else {
        let (admitted, door, missing) = declared_door(repo, url, label, &roots)?;
        if admitted {
            out.extend(door);
            return Ok((false, out));
        }
        (format!("this push carries {} new root commit(s) that {label} does not hold", roots.len()), format!("it joins that history to {default} {seen} through a merge"), door, missing)
    };
    out.push(format!("{TAG} REFUSED: {head}"));
    out.push(format!("{TAG}   {detail}"));
    out.push(publishes(repo, &offenders, held, label, "does not hold")?);
    out.append(&mut door);
    if !missing.is_empty() {
        out.push(format!("{TAG} a merge of our own private history into a PRIVATE destination passes when each new root is declared: git config --local --add {ACCEPT_ROOTS_KEY} <full sha>, for {}", missing.join(", ")));
    }
    out.push(format!("{TAG} {OWNER_DOOR}"));
    Ok((true, out))
}

/// gen3 `_judge_push`: (refused, the lines to print), or the scan failure.
pub fn judge_push(repo: &Repo, name: &str, url: Option<&str>, pushes: &[String], catch_up_s: u64, argv: Option<&[String]>) -> Result<(bool, Vec<String>), String> {
    let repo = &repo.original_objects();
    let (mut out, mut tips, mut bare) = (Vec::new(), Vec::<String>::new(), Vec::<String>::new());
    let mut seen = Vec::new();
    for sha in pushes {
        if seen.contains(sha) {
            continue;
        }
        seen.push(sha.clone());
        match commit_of(repo, sha)? {
            None => bare.push(sha.clone()),
            Some(c) if !tips.contains(&c) => tips.push(c),
            Some(_) => {}
        }
    }
    if tips.is_empty() && bare.is_empty() {
        return Ok((false, out));
    }
    let marker = repo.var(RELEASE_MARKER).unwrap_or_default();
    let release = !tips.is_empty() && bare.is_empty() && !marker.is_empty() && tips.iter().all(|t| *t == marker);
    let config = remote_config(repo);
    let label = remote_label(config.as_ref(), name);
    let dest = destination(repo, name, url, config.as_ref(), argv);
    if release {
        // The owner's publication door exempts ancestry only; it never exempts private message content.
        let proven_url = url.filter(|_| dest.state != State::Unproven);
        let held = held_commits(repo, &dest.advertised)?;
        let (refused, mut lines) = guard_trailers(repo, proven_url, &label, &tips, &held, (false, out));
        if !refused {
            lines.push(format!("{TAG} the release publish of {}: passed", short(&marker)));
        }
        return Ok((refused, lines));
    }
    if dest.state == State::Empty {
        let verdict = judge_empty(repo, url, &label, &tips, &bare)?;
        return Ok(guard_trailers(repo, url, &label, &tips, &[], verdict));
    }
    let leak: Vec<&String> = bare.iter().filter(|s| !dest.advertised.contains(s)).collect();
    if !leak.is_empty() {
        out.push(format!("{TAG} REFUSED: {} carries no commit (a tag of a tree or a blob): its content has no history to judge by, and {label} does not hold it",
            leak.iter().map(|s| short(s)).collect::<Vec<_>>().join(", ")));
        out.push(format!("{TAG} {OWNER_DOOR}"));
        return Ok((true, out));
    }
    out.extend(bare.iter().map(|s| format!("{TAG} {} carries no commit: {label} already holds it", short(s))));
    if tips.is_empty() {
        return Ok((false, out));
    }
    if dest.state == State::Unproven {
        let why = dest.why.clone().unwrap_or_default();
        let seat_head = format!("{NOT_PROVEN_HEAD}{SEAT_NO_PUSH_PREFIX}");
        if why.starts_with(&seat_head) {
            let cause = &why[NOT_PROVEN_HEAD.len()..why.len() - 1];
            out.push(format!("{TAG} REFUSED: {cause}; post the tip to the meld room for AGREED"));
            return Ok((true, out));
        }
        out.push(format!("{TAG} REFUSED: the default branch of {label} cannot be read ({why}), and this push carries {} new root commit(s) that {label} is not known to hold",
            new_roots(repo, &tips, &[])?.len()));
        out.push(match blind(&why) {
            Some(b) => format!("{TAG}   {b}, so where this push goes is not proven, and no remote-tracking ref is evidence of what its destination holds"),
            None => format!("{TAG}   the remote-tracking refs of {label} describe its fetch URL, not where this push goes, and are no evidence of what its destination holds"),
        });
        out.push(publishes(repo, &tips, &[], &label, "is not known to hold")?);
        out.push(format!("{TAG} {OWNER_DOOR}"));
        return Ok((true, out));
    }
    let mut held = held_commits(repo, &dest.advertised)?;
    let mut caught = None;
    let tip = dest.tip.clone().unwrap_or_default();
    if dest.state == State::Read && !held.contains(&tip) {
        caught = catch_up(repo, url.unwrap_or_default(), &tip, catch_up_s)?;
        if caught.is_none() {
            held = held_commits(repo, &dest.advertised)?;
            out.push(format!("{TAG} {label}: fetched the tip {} of its default branch, which this repo did not have, to judge against it", short(&tip)));
        }
    }
    if dest.state == State::Read && held.contains(&tip) {
        let verdict = judge_default(repo, &label, dest.branch.as_deref(), &tip, &tips, &held, out, url)?;
        return Ok(guard_trailers(repo, url, &label, &tips, &held, verdict));
    }
    let (why, lead) = if dest.state == State::Read {
        (format!("its tip is not in this repo, and {}", caught.as_deref().unwrap_or("None")),
         "the tip of that branch is not in this repo until it is fetched (`git fetch`, then push again)".to_owned())
    } else if !dest.advertised.is_empty() {
        (dest.why.clone().unwrap_or_default(), "the destination advertises no default branch".to_owned())
    } else {
        (dest.why.clone().unwrap_or_default(), "the destination cannot be read".to_owned())
    };
    if !held.is_empty() && unshared(repo, &tips, &held)? == 0 {
        out.push(format!("{TAG} WARNING: the default branch of {label} cannot be read ({why}), but {label} already holds every commit this push carries: passed"));
        return Ok((false, out));
    }
    let roots = new_roots(repo, &tips, &held)?;
    let head = if roots.is_empty() {
        format!("this push carries no new root commit, but carries commits {label} is not known to hold")
    } else {
        format!("this push carries {} new root commit(s) that {label} is not known to hold", roots.len())
    };
    out.push(format!("{TAG} REFUSED: the default branch of {label} cannot be read ({why}), and {head}"));
    out.push(format!("{TAG}   {lead}, so this push cannot be checked against that branch: no remote-tracking ref stands in for it, and only a push whose every commit {label} advertises passes"));
    let mut offenders = Vec::new();
    for t in &tips {
        if unshared(repo, std::slice::from_ref(t), &held)? > 0 {
            offenders.push(t.clone());
        }
    }
    out.push(publishes(repo, &offenders, &held, &label, "is not known to hold")?);
    out.push(format!("{TAG} {OWNER_DOOR}"));
    Ok((true, out))
}

/// `fleetd commit-guard shared-history [--catch-up-timeout=SECONDS] [remote [url]]`, the pre-push ref lines on stdin. `argv` reads
/// the git push this runs under (`push_argv` in a hook; a test hands its own).
pub fn main(args: &[String], repo: &Repo, stdin: &mut dyn Read, err: &mut dyn Write, argv: &dyn Fn() -> Option<Vec<String>>) -> i32 {
    let mut args = args.to_vec();
    let mut catch_up_s = Some(CATCH_UP_TIMEOUT_S);
    if let Some(v) = args.first().and_then(|a| a.strip_prefix(CATCH_UP_FLAG)) {
        catch_up_s = (!v.is_empty() && v.bytes().all(|b| b.is_ascii_digit())).then(|| v.parse().ok()).flatten();
        args.remove(0);
    }
    let Some(catch_up_s) = catch_up_s.filter(|_| args.len() <= 2) else {
        let _ = writeln!(err, "usage: fleetd commit-guard shared-history [{CATCH_UP_FLAG}SECONDS] [remote [url]]  (run by the fab pre-push guard; stdin = git pre-push ref lines)");
        return 2;
    };
    let mut raw = String::new();
    if stdin.read_to_string(&mut raw).is_err() {
        let _ = writeln!(err, "{TAG} REFUSED: unreadable pre-push input");
        return 2;
    }
    let records = match hostpath::ref_records(&raw) {
        Ok(r) => r,
        Err(why) => {
            let _ = writeln!(err, "{TAG} REFUSED: {why}");
            return 2;
        }
    };
    let pushes: Vec<String> = records.iter().filter(|r| !r[1].bytes().all(|b| b == b'0')).map(|r| r[1].clone()).collect();
    if pushes.is_empty() {
        return 0;
    }
    let found = argv();
    match judge_push(repo, args.first().map_or("", String::as_str), args.get(1).map(String::as_str), &pushes, catch_up_s, found.as_deref()) {
        Ok((refused, lines)) => {
            for l in lines {
                let _ = writeln!(err, "{l}");
            }
            i32::from(refused)
        }
        Err(why) => {
            let _ = writeln!(err, "{TAG} REFUSED: history check failed — {why}");
            2
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn s(v: &[&str]) -> Vec<String> {
        v.iter().map(|w| w.to_string()).collect()
    }

    #[test]
    fn outgoing_reads_use_the_same_object_view_as_the_sender() {
        let mut repo = Repo::at(".");
        repo.env.push(("GIT_GRAFT_FILE".into(), "custom-grafts".into()));
        let view = repo.original_objects();
        assert_eq!(view.var("GIT_NO_REPLACE_OBJECTS").as_deref(), Some("1"));
        assert_eq!(view.var("GIT_GRAFT_FILE").as_deref(), Some("custom-grafts"));
    }

    #[test]
    fn outgoing_message_batch_checks_raw_message_lines_and_complete_records() {
        let shas = ["1".repeat(40), "2".repeat(40)];
        let ordinary = b"tree object\n\nRoutine update\n\nSigned-off-by: Example\n";
        let private = b"tree object\n\nPrivate note\n\nFleet-Session: synthetic\n";
        let mut batch = format!("{} commit {}\n", shas[0], ordinary.len()).into_bytes();
        batch.extend_from_slice(ordinary);
        batch.push(b'\n');
        assert_eq!(message_batch(&shas[..1], &batch).unwrap(), None);
        batch.extend(format!("{} commit {}\n", shas[1], private.len()).as_bytes());
        batch.extend_from_slice(private);
        batch.push(b'\n');
        assert_eq!(message_batch(&shas, &batch).unwrap(), Some(shas[1].as_str()));
        batch.pop();
        assert!(message_batch(&shas, &batch).is_err());
    }

    #[test]
    fn private_message_lines_need_current_private_visibility() {
        let tagged = || Ok(Some("1".repeat(40)));
        assert!(trailer_refusal("origin", tagged(), || "PUBLIC").unwrap().contains("is PUBLIC"));
        assert!(trailer_refusal("origin", tagged(), || "UNKNOWN").unwrap().contains("not proven private"));
        assert!(trailer_refusal("origin", tagged(), || "PRIVATE").is_none());
        let unexpected = || panic!("visibility should not be queried without a positive message finding");
        assert!(trailer_refusal("origin", Ok(None), unexpected).is_none());
        assert!(trailer_refusal("origin", Err("message is unreadable".into()), unexpected).unwrap().contains("REFUSED: message is unreadable"));
    }

    #[test]
    fn the_push_argv_and_config_that_move_a_push_are_named() {
        assert_eq!(argv_moves_the_push(&s(&["git", "push", "--receive-pack=x", "o"])), Some("a receive-pack in the push argv"));
        assert_eq!(argv_moves_the_push(&s(&["git", "push", "--exec=x", "o"])), Some("a receive-pack in the push argv"));
        assert_eq!(argv_moves_the_push(&s(&["git", "-c", "url.x.insteadOf=y", "push"])), Some("a config override in the push argv"));
        assert_eq!(argv_moves_the_push(&s(&["git", "-c", "user.name=x", "push"])), None);
        assert!(hook_run(&s(&["/usr/bin/git", "-C", "/r", "hook", "run", "pre-push", "--", "o", "u"])));
        let cfg: Config = vec![("remote.origin.url".into(), "/a".into()), ("url.DISABLED-seat:.pushinsteadof".into(), "/a".into())];
        let argv = s(&["git", "push", "origin"]);
        assert_eq!(unproven(&cfg, "origin", "/a", Some(&argv)).as_deref(), Some("a pushInsteadOf rewrite"));
        let cfg: Config = vec![("remote.origin.url".into(), "/a".into())];
        assert_eq!(unproven(&cfg, "origin", "/a", Some(&argv)), None);
        assert_eq!(unproven(&cfg, "origin", "/a", None).as_deref(), Some(ARGV_UNREADABLE));
        assert_eq!(seat_boundary("DISABLED-me:/x").as_deref(), Some("this seat does not push: DISABLED-me"));
        assert_eq!(seat_boundary("DISABLED-me://x"), None);
    }
}
