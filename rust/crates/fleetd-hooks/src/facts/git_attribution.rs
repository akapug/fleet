//! Bounded git fact readers for `seat-attribution` (`rules/seat_attribution.ts`).
//!
//! Ported from Gen3 `fleetd/hooks/rungs/seat_attribution.py`, `fleetd/attribution.py`,
//! and `rust/crates/fleetd-rulehost/src/git_attribution.rs`:
//! - `git.rev_parse`: `git -C <at> rev-parse --verify <rev>^{commit}`
//! - `git.published_tips`: config walk + push URL + live `ls-remote --refs` (with tracking-ref fallback)
//! - `git.other_remote_tips`: live `ls-remote` branch/tag tips from sibling remotes
//! - `git.scan_commits`: `git -C <at> rev-list` + column-0 credit trailer / footer / identity scan

use std::collections::{BTreeSet, HashMap};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::{Arc, Condvar, Mutex, OnceLock};
use std::time::{Duration, Instant};

use serde_json::{json, Value};

use super::attribution_clean;
use super::git::{find_git_dir, git_common_dir, git_head_info};
use super::{is_py_space, LiveFactContext};
// The credit grammar is shared with the rail pre-push's authorship rung (fleetd-gates commitguard rail_push.rs).
pub(super) use fleetd_infra::attribution::{credit, py_casefold};
use fleetd_infra::attribution::py_splitlines;

const MAX_ATTR_STDOUT: usize = 16 << 20;

pub(super) enum AttrGitErr { InvalidTimeout, Timeout, Truncated, Spawn }
#[derive(Clone, Copy)]
enum LiveErr { Unreadable, Truncated }

#[cfg(test)]
#[derive(Clone, Debug)]
struct GitCallLog {
    subcmd: String,
    argc: usize,
    had_stdin: bool,
}

#[cfg(test)]
thread_local! {
    static TEST_GIT_LOG: std::cell::RefCell<Option<Vec<GitCallLog>>> = const { std::cell::RefCell::new(None) };
}

fn run_attr_git_with(
    dir: Option<&str>,
    git_dir: Option<&Path>,
    args: &[&str],
    stdin: Option<&[u8]>,
    seconds: f64,
) -> Result<(i32, String), AttrGitErr> {
    if !seconds.is_finite() || seconds <= 0.0 { return Err(AttrGitErr::InvalidTimeout); }
    let timeout = Duration::try_from_secs_f64(seconds).map_err(|_| AttrGitErr::InvalidTimeout)?;
    #[cfg(test)]
    TEST_GIT_LOG.with(|cell| {
        if let Some(log) = cell.borrow_mut().as_mut() {
            let subcmd = args.iter().copied().find(|a| !a.starts_with('-')).unwrap_or("").to_string();
            log.push(GitCallLog { subcmd, argc: args.len(), had_stdin: stdin.is_some() });
        }
    });
    let mut cmd = Command::new("git");
    cmd.args(fleetd_infra::child::QUIET_GIT);
    if let Some(d) = dir { cmd.arg("-C").arg(d); }
    if let Some(gd) = git_dir { cmd.arg("--git-dir").arg(gd); }
    cmd.args(args)
        .env("GIT_OPTIONAL_LOCKS", "0")
        .env("GIT_TERMINAL_PROMPT", "0")
        .env("GIT_NO_LAZY_FETCH", "1");
    let got = fleetd_infra::child::capped(&mut cmd, stdin, timeout, MAX_ATTR_STDOUT + 1)
        .map_err(|_| AttrGitErr::Spawn)?;
    if !got.finished() { return Err(AttrGitErr::Timeout); }
    if got.out.len() > MAX_ATTR_STDOUT { return Err(AttrGitErr::Truncated); }
    Ok((got.code().unwrap_or(-1), got.out_text()))
}

pub(super) fn run_attr_git(at: &str, args: &[&str], stdin: Option<&[u8]>, seconds: f64) -> Result<(i32, String), AttrGitErr> {
    run_attr_git_with(Some(at), None, args, stdin, seconds)
}

pub(super) fn is_oid(s: &str) -> bool {
    (s.len() == 40 || s.len() == 64) && s.bytes().all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

fn req_seconds(obj: &serde_json::Map<String, Value>, label: &str) -> Result<f64, String> {
    obj.get("seconds").and_then(Value::as_f64).ok_or_else(|| format!("{label} wants seconds: number"))
}

fn req_str_list(obj: &serde_json::Map<String, Value>, key: &str, label: &str) -> Result<Vec<String>, String> {
    let arr = obj.get(key).and_then(Value::as_array).ok_or_else(|| format!("{label} wants {key}: string[]"))?;
    arr.iter().map(|v| v.as_str().map(str::to_string).ok_or_else(|| format!("{label} {key} must be strings"))).collect()
}

enum LocalDest {
    SelfRepo,
    Worktree(PathBuf),
    Bare(PathBuf),
}

fn config_needs_ls_remote(cfg_path: &Path) -> bool {
    match fleetd_infra::fs::read_regular(cfg_path) {
        Ok(bytes) => {
            let low = String::from_utf8_lossy(&bytes).to_ascii_lowercase();
            low.contains("hiderefs") || low.contains("[include")
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => false,
        Err(_) => true,
    }
}

fn for_each_ref_prefixes(patterns: &[&str]) -> Option<Vec<String>> {
    if patterns.is_empty() { return Some(vec!["refs/".into()]); }
    let mut out = Vec::with_capacity(patterns.len());
    for pat in patterns {
        let prefix = pat.strip_suffix('*')?;
        if !prefix.starts_with("refs/") || !prefix.ends_with('/') || prefix.contains(['*', '?', '[']) {
            return None;
        }
        out.push(prefix.to_string());
    }
    Some(out)
}

/// Whether `destination` names a repository on this machine (`.`, `file:`, or a path), whatever its config asks of the
/// read; [`local_dest`] answers None for one that wants ls-remote.
fn names_local_path(destination: &str) -> bool {
    destination == "."
        || destination.starts_with("file:")
        || !(destination.contains("://") || destination.split_once(':').is_some_and(|(host, _)| !host.contains('/')))
}

fn local_dest(at: &str, destination: &str) -> Option<LocalDest> {
    if destination == "." {
        let gd = find_git_dir(at)?;
        let common = git_common_dir(&gd);
        return (!config_needs_ls_remote(&Path::new(&common).join("config"))).then_some(LocalDest::SelfRepo);
    }
    if destination.is_empty() || destination.starts_with('-') { return None; }
    let resolved = if let Some(rest) = destination.strip_prefix("file:///") {
        if rest.contains('%') { return None; }
        PathBuf::from(format!("/{rest}"))
    } else if destination.contains("://")
        || destination.split_once(':').is_some_and(|(host, _)| !host.contains('/'))
    {
        return None;
    } else {
        let p = Path::new(destination);
        if p.is_absolute() { p.to_path_buf() } else { Path::new(at).join(p) }
    };
    if resolved.join(".git").exists() {
        let gd = find_git_dir(resolved.to_str()?)?;
        let common = git_common_dir(&gd);
        if config_needs_ls_remote(&Path::new(&common).join("config")) { return None; }
        Some(LocalDest::Worktree(resolved))
    } else if resolved.join("HEAD").is_file() && resolved.join("objects").is_dir() {
        if config_needs_ls_remote(&resolved.join("config")) { return None; }
        Some(LocalDest::Bare(resolved))
    } else {
        None
    }
}

/// Partition `<oid> <objecttype>` rows into commit OIDs, peeling only annotated `tag` objects via stdin
/// `cat-file --batch-check` (zero `rev-parse` argv explosion) and failing closed on non-commit objects.
fn commits_from_typed_rows(at: &str, typed_rows: &str, seconds: f64) -> Result<Vec<String>, LiveErr> {
    let (mut commits, mut tags) = (BTreeSet::new(), BTreeSet::new());
    for row in py_splitlines(typed_rows) {
        let Some((oid, ty)) = row.split_once(' ') else { return Err(LiveErr::Unreadable); };
        match ty {
            "missing" => {}
            "commit" => {
                if !is_oid(oid) { return Err(LiveErr::Unreadable); }
                commits.insert(oid.to_string());
            }
            "tag" => {
                if !is_oid(oid) { return Err(LiveErr::Unreadable); }
                tags.insert(oid);
            }
            _ => return Err(LiveErr::Unreadable),
        }
    }
    if !tags.is_empty() {
        let mut tag_in = String::with_capacity(tags.len() * 52);
        for oid in &tags {
            tag_in.push_str(oid);
            tag_in.push_str("^{commit}\n");
        }
        let (rc, peeled) = match run_attr_git(
            at,
            &["cat-file", "--batch-check=%(objectname) %(objecttype)"],
            Some(tag_in.as_bytes()),
            seconds,
        ) {
            Ok(res) => res,
            Err(AttrGitErr::Truncated) => return Err(LiveErr::Truncated),
            Err(_) => return Err(LiveErr::Unreadable),
        };
        if rc != 0 { return Err(LiveErr::Unreadable); }
        let lines = py_splitlines(&peeled);
        if lines.len() != tags.len() { return Err(LiveErr::Unreadable); }
        for row in lines {
            let Some((oid, ty)) = row.split_once(' ') else { return Err(LiveErr::Unreadable); };
            if ty != "commit" || !is_oid(oid) { return Err(LiveErr::Unreadable); }
            commits.insert(oid.to_string());
        }
    }
    Ok(commits.into_iter().collect())
}

fn resolve_local_oids(at: &str, unique_oids: &[String], seconds: f64) -> Result<Vec<String>, LiveErr> {
    if unique_oids.is_empty() { return Ok(Vec::new()); }
    let mut batch_in = String::with_capacity(unique_oids.len() * 41);
    for oid in unique_oids {
        batch_in.push_str(oid);
        batch_in.push('\n');
    }
    let (rc, present) = match run_attr_git(
        at,
        &["cat-file", "--batch-check=%(objectname) %(objecttype)"],
        Some(batch_in.as_bytes()),
        seconds,
    ) {
        Ok(res) => res,
        Err(AttrGitErr::Truncated) => return Err(LiveErr::Truncated),
        Err(_) => return Err(LiveErr::Unreadable),
    };
    if rc != 0 { return Err(LiveErr::Unreadable); }
    commits_from_typed_rows(at, &present, seconds)
}

type LsRemoteKey = (Option<String>, String, Vec<String>);

struct LsFlight {
    state: Mutex<Option<Result<Arc<Vec<String>>, LiveErr>>>,
    cv: Condvar,
}

fn in_flight_ls() -> &'static Mutex<HashMap<LsRemoteKey, Arc<LsFlight>>> {
    static MAP: OnceLock<Mutex<HashMap<LsRemoteKey, Arc<LsFlight>>>> = OnceLock::new();
    MAP.get_or_init(|| Mutex::new(HashMap::new()))
}

struct FlightGuard {
    key: LsRemoteKey,
    flight: Arc<LsFlight>,
    finished: bool,
}

impl FlightGuard {
    fn finish(&mut self, res: Result<Arc<Vec<String>>, LiveErr>) {
        if self.finished { return; }
        self.finished = true;
        // Remove BEFORE waking waiters: zero TTL caching, strictly in-flight coalescing only.
        {
            let mut map = in_flight_ls().lock().unwrap_or_else(|e| e.into_inner());
            if map.get(&self.key).is_some_and(|cur| Arc::ptr_eq(cur, &self.flight)) {
                map.remove(&self.key);
            }
        }
        *self.flight.state.lock().unwrap_or_else(|e| e.into_inner()) = Some(res);
        self.flight.cv.notify_all();
    }
}

impl Drop for FlightGuard {
    fn drop(&mut self) { self.finish(Err(LiveErr::Unreadable)); }
}

fn fetch_ls_remote_oids(at: &str, destination: &str, patterns: &[&str], seconds: f64) -> Result<Arc<Vec<String>>, LiveErr> {
    if destination.is_empty() || destination.starts_with('-') {
        return Err(LiveErr::Unreadable);
    }
    let mut ls_args = vec!["ls-remote", "--refs", "--", destination];
    if patterns.is_empty() { ls_args.push("refs/*"); } else { ls_args.extend_from_slice(patterns); }
    let (rc, out) = match run_attr_git(at, &ls_args, None, seconds) {
        Ok(res) => res,
        Err(AttrGitErr::Truncated) => return Err(LiveErr::Truncated),
        Err(_) => return Err(LiveErr::Unreadable),
    };
    if rc != 0 { return Err(LiveErr::Unreadable); }
    if out.is_empty() { return Ok(Arc::new(Vec::new())); }
    let mut unique = BTreeSet::new();
    for line in py_splitlines(&out) {
        let Some((oid, ref_name)) = line.split_once('\t') else { return Err(LiveErr::Unreadable); };
        if !ref_name.starts_with("refs/") || !is_oid(oid) { return Err(LiveErr::Unreadable); }
        unique.insert(oid.to_string());
    }
    Ok(Arc::new(unique.into_iter().collect()))
}

/// Coalesce strictly overlapping concurrent `ls-remote` calls (0 ms TTL: never cached after completion).
fn ls_remote_oids_in_flight(at: &str, destination: &str, patterns: &[&str], seconds: f64) -> Result<Arc<Vec<String>>, LiveErr> {
    if !seconds.is_finite() || seconds <= 0.0 { return Err(LiveErr::Unreadable); }
    let Ok(budget) = Duration::try_from_secs_f64(seconds) else { return Err(LiveErr::Unreadable); };
    let deadline = Instant::now() + budget;
    let key: LsRemoteKey = (
        find_git_dir(at).map(|g| git_common_dir(&g)),
        destination.to_string(),
        if patterns.is_empty() { vec!["refs/*".into()] } else { patterns.iter().map(|s| (*s).to_string()).collect() },
    );
    let existing = {
        let mut map = in_flight_ls().lock().unwrap_or_else(|e| e.into_inner());
        if let Some(flight) = map.get(&key) {
            Some(Arc::clone(flight))
        } else {
            let flight = Arc::new(LsFlight { state: Mutex::new(None), cv: Condvar::new() });
            map.insert(key.clone(), Arc::clone(&flight));
            let mut guard = FlightGuard { key, flight, finished: false };
            drop(map);
            let res = fetch_ls_remote_oids(at, destination, patterns, seconds);
            guard.finish(res.clone());
            return res;
        }
    };
    if let Some(flight) = existing {
        let mut st = flight.state.lock().unwrap_or_else(|e| e.into_inner());
        while st.is_none() {
            let Some(rem) = deadline.checked_duration_since(Instant::now()) else {
                return Err(LiveErr::Unreadable);
            };
            let (guard, timed) = flight.cv.wait_timeout(st, rem).unwrap_or_else(|e| e.into_inner());
            st = guard;
            if timed.timed_out() && st.is_none() { return Err(LiveErr::Unreadable); }
        }
        match st.clone().unwrap() {
            Ok(oids) => return Ok(oids),
            Err(LiveErr::Truncated) => return Err(LiveErr::Truncated),
            Err(LiveErr::Unreadable) => {
                // Leader may have had a shorter timeout; retry once if our own budget remains.
                let Some(rem) = deadline.checked_duration_since(Instant::now()) else {
                    return Err(LiveErr::Unreadable);
                };
                if rem.as_secs_f64() > 0.05 {
                    return fetch_ls_remote_oids(at, destination, patterns, rem.as_secs_f64());
                }
                return Err(LiveErr::Unreadable);
            }
        }
    }
    Err(LiveErr::Unreadable)
}

fn live_commits(at: &str, destination: &str, seconds: f64, patterns: &[&str]) -> Result<Vec<String>, LiveErr> {
    if let (Some(dest), Some(prefixes)) = (local_dest(at, destination), for_each_ref_prefixes(patterns)) {
        match dest {
            LocalDest::SelfRepo => {
                let mut args: Vec<&str> = Vec::with_capacity(2 + prefixes.len());
                args.extend(["for-each-ref", "--format=%(objectname) %(objecttype)"]);
                args.extend(prefixes.iter().map(String::as_str));
                let (rc, out) = match run_attr_git(at, &args, None, seconds) {
                    Ok(res) => res,
                    Err(AttrGitErr::Truncated) => return Err(LiveErr::Truncated),
                    Err(_) => return Err(LiveErr::Unreadable),
                };
                if rc != 0 { return Err(LiveErr::Unreadable); }
                if out.is_empty() { return Ok(Vec::new()); }
                return commits_from_typed_rows(at, &out, seconds);
            }
            LocalDest::Worktree(ref path) | LocalDest::Bare(ref path) => {
                let mut args: Vec<&str> = Vec::with_capacity(2 + prefixes.len());
                args.extend(["for-each-ref", "--format=%(objectname)"]);
                args.extend(prefixes.iter().map(String::as_str));
                let run = if matches!(dest, LocalDest::Bare(_)) {
                    run_attr_git_with(None, Some(path), &args, None, seconds)
                } else {
                    let Some(path_str) = path.to_str() else { return Err(LiveErr::Unreadable); };
                    run_attr_git(path_str, &args, None, seconds)
                };
                let (rc, out) = match run {
                    Ok(res) => res,
                    Err(AttrGitErr::Truncated) => return Err(LiveErr::Truncated),
                    Err(_) => return Err(LiveErr::Unreadable),
                };
                if rc != 0 { return Err(LiveErr::Unreadable); }
                let unique: BTreeSet<String> = py_splitlines(&out).into_iter().map(str::to_string).collect();
                if unique.iter().any(|o| !is_oid(o)) { return Err(LiveErr::Unreadable); }
                let oids: Vec<String> = unique.into_iter().collect();
                return resolve_local_oids(at, &oids, seconds);
            }
        }
    }
    let oids = ls_remote_oids_in_flight(at, destination, patterns, seconds)?;
    resolve_local_oids(at, &oids, seconds)
}

fn tracking_commits(at: &str, target: &str, destination: &str, seconds: f64) -> Vec<String> {
    if target.is_empty() || target.starts_with('-') || target.contains(['*', '?', '[', '\\']) { return Vec::new(); }
    let Ok((0, fetched)) = run_attr_git(at, &["remote", "get-url", "--all", "--", target], None, seconds) else { return Vec::new(); };
    if py_splitlines(&fetched) != [destination] { return Vec::new(); }
    let prefix = format!("refs/remotes/{target}/");
    let Ok((0, refs)) = run_attr_git(at, &["for-each-ref", "--format=%(objectname) %(objecttype)", &prefix], None, seconds) else {
        return Vec::new();
    };
    let unique: BTreeSet<String> = py_splitlines(&refs).into_iter()
        .filter_map(|row| { let (oid, kind) = row.split_once(' ').unwrap_or((row, "")); (kind == "commit" && is_oid(oid)).then(|| oid.to_string()) })
        .collect();
    unique.into_iter().collect()
}

pub(crate) fn read_git_rev_parse(args: &Value) -> Result<Value, String> {
    let obj = args.as_object().ok_or("git.rev_parse wants object")?;
    let at = obj.get("at").and_then(Value::as_str).ok_or("git.rev_parse wants at: string")?;
    let rev = obj.get("rev").and_then(Value::as_str).ok_or("git.rev_parse wants rev: string")?;
    let secs = req_seconds(obj, "git.rev_parse")?;
    let spec = format!("{rev}^{{commit}}");
    Ok(match run_attr_git(at, &["rev-parse", "--verify", "--end-of-options", &spec], None, secs) {
        Ok((rc, out)) => json!({ "rc": rc, "out": out }),
        Err(_) => Value::Null,
    })
}

fn escape_ere(s: &str) -> String {
    const ERE_META: &str = ".^$*+?()[]{}\\|";
    let mut out = String::with_capacity(s.len());
    for ch in s.chars() {
        if ERE_META.contains(ch) { out.push('\\'); }
        out.push(ch);
    }
    out
}

fn resolve_default_target(at: &str, secs: f64) -> Option<String> {
    let (_gitdir, cur) = git_head_info(at);
    let Some(b) = cur else {
        let Ok((rc, out)) = run_attr_git(at, &["config", "--get", "remote.pushDefault"], None, secs) else {
            return None;
        };
        if rc == 0 {
            let trimmed = out.trim_matches(is_py_space);
            if !trimmed.is_empty() { return Some(trimmed.to_string()); }
        }
        return Some("origin".to_string());
    };
    let pat = format!("^(branch\\.{}\\.(pushremote|remote)|remote\\.pushdefault)$", escape_ere(&b));
    let Ok((rc, out)) = run_attr_git(at, &["config", "--null", "--get-regexp", &pat], None, secs) else {
        return None;
    };
    if rc != 0 { return Some("origin".to_string()); }
    let push_key = format!("branch.{b}.pushremote");
    let rem_key = format!("branch.{b}.remote");
    let (mut push_remote, mut push_default, mut branch_remote) = (None, None, None);
    for rec in out.split('\0').filter(|r| !r.is_empty()) {
        let (k, v) = rec.split_once('\n').unwrap_or((rec, ""));
        let val = {
            let t = v.trim_matches(is_py_space);
            (!t.is_empty()).then(|| t.to_string())
        };
        if k == push_key { push_remote = val; }
        else if k == "remote.pushdefault" { push_default = val; }
        else if k == rem_key { branch_remote = val; }
    }
    Some(push_remote.or(push_default).or(branch_remote).unwrap_or_else(|| "origin".to_string()))
}

/// `ctx`, the live call, lets a push whose whole history is clean skip the destination's read
/// ([`attribution_clean`]); a local destination is always read live.
pub(crate) fn read_git_published_tips(ctx: Option<&LiveFactContext>, args: &Value) -> Result<Value, String> {
    let obj = args.as_object().ok_or("git.published_tips wants object")?;
    let at = obj.get("at").and_then(Value::as_str).ok_or("git.published_tips wants at: string")?;
    let target_arg = match obj.get("target") {
        None | Some(Value::Null) => None,
        Some(Value::String(s)) => Some(s.clone()),
        _ => return Err("git.published_tips target must be a string or null".into()),
    };
    let secs = req_seconds(obj, "git.published_tips")?;
    let named = target_arg.clone();
    let target = match target_arg {
        Some(t) => t,
        None => match resolve_default_target(at, secs) {
            Some(t) => t,
            None => return Ok(json!({ "ok": false, "commits": [], "target": null, "destination": null })),
        },
    };
    let Ok((rc, out)) = run_attr_git(at, &["remote", "get-url", "--push", "--all", "--", &target], None, secs) else {
        return Ok(json!({ "ok": false, "commits": [], "target": null, "destination": null }));
    };
    let destination = if rc == 0 {
        let urls = py_splitlines(&out);
        if urls.len() != 1 { return Ok(json!({ "ok": false, "commits": [], "target": null, "destination": null })); }
        urls[0].to_string()
    } else {
        target.clone()
    };
    if let Some(ctx) = ctx.filter(|_| !names_local_path(&destination)) {
        if let Some(mut clean) = attribution_clean::tips_for_push(ctx, at, named.as_deref(), secs) {
            // The mark carries the clean path to `git.scan_commits` (the rule hands `commits` on as its exclusions).
            clean.push(attribution_clean::CLEAN_MARK.to_string());
            return Ok(json!({ "ok": false, "commits": clean, "target": target, "destination": destination, "clean": true }));
        }
    }
    match live_commits(at, &destination, secs, &["refs/*"]) {
        Ok(commits) => Ok(json!({ "ok": true, "commits": commits, "target": target, "destination": destination })),
        Err(LiveErr::Truncated) => Err("git.published_tips output truncated".into()),
        Err(LiveErr::Unreadable) => {
            let tracking = tracking_commits(at, &target, &destination, secs);
            Ok(json!({ "ok": false, "commits": tracking, "target": target, "destination": destination }))
        }
    }
}

pub(crate) fn read_git_other_remote_tips(args: &Value) -> Result<Value, String> {
    let obj = args.as_object().ok_or("git.other_remote_tips wants object")?;
    let at = obj.get("at").and_then(Value::as_str).ok_or("git.other_remote_tips wants at: string")?;
    let target = match obj.get("target") {
        None | Some(Value::Null) => None,
        Some(Value::String(s)) => Some(s.as_str()),
        _ => return Err("git.other_remote_tips target must be a string or null".into()),
    };
    let destination = match obj.get("destination") {
        None | Some(Value::Null) => None,
        Some(Value::String(s)) => Some(s.as_str()),
        _ => return Err("git.other_remote_tips destination must be a string or null".into()),
    };
    let secs = req_seconds(obj, "git.other_remote_tips")?;
    let (rc, out) = match run_attr_git(at, &["remote"], None, secs) {
        Ok(res) => res,
        Err(AttrGitErr::Truncated) => return Err("git.other_remote_tips output truncated".into()),
        Err(_) => return Ok(json!([])),
    };
    if rc != 0 { return Ok(json!([])); }
    let mut extra = BTreeSet::new();
    for name in py_splitlines(&out) {
        if name.is_empty() || target == Some(name) { continue; }
        let (rc, fetched) = match run_attr_git(at, &["remote", "get-url", "--all", "--", name], None, secs) {
            Ok(res) => res,
            Err(AttrGitErr::Truncated) => return Err("git.other_remote_tips output truncated".into()),
            Err(_) => continue,
        };
        if rc != 0 { continue; }
        let urls = py_splitlines(&fetched);
        if urls.len() != 1 || destination == Some(urls[0]) { continue; }
        match live_commits(at, urls[0], secs, &["refs/heads/*", "refs/tags/*"]) {
            Ok(commits) => extra.extend(commits),
            Err(LiveErr::Truncated) => return Err("git.other_remote_tips output truncated".into()),
            Err(LiveErr::Unreadable) => {}
        }
    }
    Ok(Value::Array(extra.into_iter().map(Value::String).collect()))
}

pub(crate) fn read_git_scan_commits(args: &Value) -> Result<Value, String> {
    let obj = args.as_object().ok_or("git.scan_commits wants object")?;
    let at = obj.get("at").and_then(Value::as_str).ok_or("git.scan_commits wants at: string")?;
    let revs = req_str_list(obj, "revs", "git.scan_commits")?;
    let excluded = req_str_list(obj, "excluded", "git.scan_commits")?;
    let cap = obj.get("cap").and_then(Value::as_i64).ok_or("git.scan_commits wants cap: integer")?;
    let secs = req_seconds(obj, "git.scan_commits")?;
    let marks: Vec<String> = req_str_list(obj, "marks", "git.scan_commits")?.into_iter().map(|s| py_casefold(&s)).collect();
    let models: Vec<String> = req_str_list(obj, "models", "git.scan_commits")?.into_iter().map(|s| py_casefold(&s)).collect();
    let mut rev_flags: Vec<&str> = Vec::new();
    let mut rev_refs: Vec<&str> = Vec::new();
    for r in &revs {
        match r.as_str() {
            "--all" | "--branches" | "--tags" => rev_flags.push(r.as_str()),
            s if s.starts_with('-') => return Ok(Value::Null),
            s => rev_refs.push(s),
        }
    }
    let words = attribution_clean::words_key(&marks, &models);
    let marked = excluded.iter().any(|e| e == attribution_clean::CLEAN_MARK);
    let tips: Vec<String> = excluded.iter().filter(|e| *e != attribution_clean::CLEAN_MARK).cloned().collect();
    let held = tips.iter().all(|e| is_oid(e)) && attribution_clean::all_held(at, &words, &tips);
    if marked || held {
        // The clean path (`git.published_tips` skipped the destination and marked its answer), or exclusions that are
        // all tips held clean: read every commit, uncapped, past the held tips only while every one is still held, else
        // past none. The mark alone never vouches for an exclusion. A failed read is never "the push fails on its own"
        // (a held tip can fail by itself): the held tips are forgotten and the whole history is read, else null.
        let past = if held { tips } else { Vec::new() };
        let mut git_args: Vec<&str> = Vec::with_capacity(5 + rev_flags.len() + rev_refs.len());
        git_args.extend(["--no-replace-objects", "rev-list", "--no-commit-header", SCAN_FORMAT]);
        git_args.extend(rev_flags.iter().copied());
        git_args.push("--end-of-options");
        git_args.extend(rev_refs.iter().copied());
        if !past.is_empty() {
            let mut input = String::with_capacity(past.len() * 42);
            for sha in &past {
                input.push('^');
                input.push_str(sha);
                input.push('\n');
            }
            let mut with_past: Vec<&str> = Vec::with_capacity(6 + rev_flags.len() + rev_refs.len());
            with_past.extend(["--no-replace-objects", "rev-list", "--no-commit-header", SCAN_FORMAT, "--stdin"]);
            with_past.extend(rev_flags.iter().copied());
            with_past.push("--end-of-options");
            with_past.extend(rev_refs.iter().copied());
            if let Ok((0, out)) = run_attr_git(at, &with_past, Some(input.as_bytes()), secs) {
                return Ok(credit_hit(&out, &marks, &models));
            }
            attribution_clean::forget(at, &words);
        }
        return Ok(match run_attr_git(at, &git_args, None, secs) {
            Ok((0, out)) => credit_hit(&out, &marks, &models),
            _ => Value::Null,
        });
    }
    let max_count = format!("--max-count={cap}");
    let use_stdin = !excluded.is_empty() && excluded.iter().all(|s| !s.contains(['\n', '\r']));
    let (rc, out) = if use_stdin {
        let mut seen = BTreeSet::new();
        let mut stdin_buf = String::with_capacity(excluded.len().saturating_mul(42));
        for sha in &excluded {
            if seen.insert(sha.as_str()) {
                stdin_buf.push('^');
                stdin_buf.push_str(sha);
                stdin_buf.push('\n');
            }
        }
        let mut git_args: Vec<&str> = Vec::with_capacity(8 + rev_flags.len() + rev_refs.len());
        git_args.extend([
            "--no-replace-objects",
            "rev-list",
            "--no-commit-header",
            &max_count,
            SCAN_FORMAT,
            "--stdin",
        ]);
        git_args.extend(rev_flags.iter().copied());
        git_args.push("--end-of-options");
        git_args.extend(rev_refs.iter().copied());
        let Ok(res) = run_attr_git(at, &git_args, Some(stdin_buf.as_bytes()), secs) else {
            return Ok(Value::Null);
        };
        res
    } else {
        let neg: Vec<String> = excluded.iter().map(|sha| format!("^{sha}")).collect();
        let mut git_args: Vec<&str> = Vec::with_capacity(7 + rev_flags.len() + rev_refs.len() + neg.len());
        git_args.extend(["--no-replace-objects", "rev-list", "--no-commit-header", &max_count, SCAN_FORMAT]);
        git_args.extend(rev_flags.iter().copied());
        git_args.push("--end-of-options");
        git_args.extend(rev_refs.iter().copied());
        git_args.extend(neg.iter().map(String::as_str));
        let Ok(res) = run_attr_git(at, &git_args, None, secs) else { return Ok(Value::Null); };
        res
    };
    if rc != 0 { return Ok(json!({ "rc": rc, "hit": null })); }
    Ok(credit_hit(&out, &marks, &models))
}

const SCAN_FORMAT: &str = "--format=%x1e%H%x00%an%x00%ae%x00%cn%x00%ce%x00%B";

/// The first commit of a [`SCAN_FORMAT`] listing that credits a model, as `git.scan_commits` answers it.
fn credit_hit(out: &str, marks: &[String], models: &[String]) -> Value {
    for row in out.split('\x1e') {
        let mut parts = row.splitn(6, '\x00');
        let (Some(sha), Some(an), Some(ae), Some(cn), Some(ce), Some(msg)) =
            (parts.next(), parts.next(), parts.next(), parts.next(), parts.next(), parts.next()) else { continue; };
        let author = format!("{an} <{ae}>");
        let committer = format!("{cn} <{ce}>");
        if let Some(said) = credit(msg, &author, &committer, marks, models) {
            return json!({ "rc": 0, "hit": [sha, said] });
        }
    }
    json!({ "rc": 0, "hit": null })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use std::path::{Path, PathBuf};
    use std::sync::atomic::{AtomicU64, Ordering};

    static TMP_SEQ: AtomicU64 = AtomicU64::new(1);

    struct TmpDir(PathBuf);
    impl TmpDir {
        fn new(tag: &str) -> Self {
            let n = TMP_SEQ.fetch_add(1, Ordering::Relaxed);
            let p = std::env::temp_dir().join(format!("g5-git-attr-{tag}-{}-{n}", std::process::id()));
            let _ = fs::remove_dir_all(&p);
            fs::create_dir_all(&p).expect("mkdir tmp");
            Self(p)
        }
        fn path(&self) -> &Path { &self.0 }
    }
    impl Drop for TmpDir {
        fn drop(&mut self) { let _ = fs::remove_dir_all(&self.0); }
    }

    fn record_git<T>(f: impl FnOnce() -> T) -> (T, Vec<GitCallLog>) {
        TEST_GIT_LOG.with(|c| *c.borrow_mut() = Some(Vec::new()));
        let res = f();
        let log = TEST_GIT_LOG.with(|c| c.borrow_mut().take()).unwrap_or_default();
        (res, log)
    }

    fn git(dir: &Path, args: &[&str]) -> String {
        let out = Command::new("git")
            .arg("-C")
            .arg(dir)
            .args(args)
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("GIT_TERMINAL_PROMPT", "0")
            .output()
            .expect("spawn git");
        assert!(
            out.status.success(),
            "git {:?} failed: {}",
            args,
            String::from_utf8_lossy(&out.stderr)
        );
        String::from_utf8_lossy(&out.stdout).trim().to_string()
    }

    fn git_stdin(dir: &Path, args: &[&str], input: &str) {
        use std::io::Write;
        use std::process::Stdio;
        let mut child = Command::new("git")
            .arg("-C")
            .arg(dir)
            .args(args)
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .expect("spawn git");
        child.stdin.as_mut().unwrap().write_all(input.as_bytes()).unwrap();
        let out = child.wait_with_output().unwrap();
        assert!(out.status.success(), "git {:?} failed: {}", args, String::from_utf8_lossy(&out.stderr));
    }

    fn init_repo(dir: &Path) {
        fs::create_dir_all(dir).unwrap();
        git(dir, &["init", "-q", "-b", "main"]);
        git(dir, &["config", "user.name", "Owner Name"]);
        git(dir, &["config", "user.email", "owner@example.com"]);
    }

    fn commit(dir: &Path, name: &str, body: &str, msg: &str) -> String {
        fs::write(dir.join(name), body).unwrap();
        git(dir, &["add", name]);
        git(dir, &["commit", "-q", "-m", msg]);
        git(dir, &["rev-parse", "HEAD"])
    }

    #[test]
    fn p0_1_option_injection_in_destination_and_rev_parse_never_executes_or_parses_flags() {
        let tmp = TmpDir::new("p0-1-opt");
        let bare = tmp.path().join("other.git");
        fs::create_dir_all(&bare).unwrap();
        git(&bare, &["init", "-q", "--bare"]);

        let repo = tmp.path().join("work");
        init_repo(&repo);
        let c1 = commit(&repo, "a.txt", "1\n", "clean base");
        git(&repo, &["push", "-q", bare.to_str().unwrap(), "main"]);

        let marker = tmp.path().join("pwned");
        let payload = format!("--upload-pack=touch {}", marker.display());

        // 1. Direct target starting with `-`: must never spawn ls-remote or execute payload.
        let (res, log) = record_git(|| {
            read_git_published_tips(None, &json!({
                "at": repo.to_str().unwrap(),
                "target": payload,
                "seconds": 5.0,
            }))
            .unwrap()
        });
        assert_eq!(res["ok"], json!(false), "leading-dash target must fail closed: {res}");
        assert!(!marker.exists(), "upload-pack payload must never execute");
        assert!(
            !log.iter().any(|c| c.subcmd == "ls-remote"),
            "leading-dash destination must be rejected before spawning ls-remote: {log:?}"
        );

        // 1b. Empty target: must fail closed before spawning ls-remote.
        let (res_empty, log_empty) = record_git(|| {
            read_git_published_tips(None, &json!({
                "at": repo.to_str().unwrap(),
                "target": "",
                "seconds": 5.0,
            }))
            .unwrap()
        });
        assert_eq!(res_empty["ok"], json!(false), "empty target must fail closed: {res_empty}");
        assert!(
            !log_empty.iter().any(|c| c.subcmd == "ls-remote"),
            "empty destination must be rejected before spawning ls-remote: {log_empty:?}"
        );

        // 2. Remote URL in .git/config starting with `-`: must never spawn ls-remote or execute payload.
        git(&repo, &["config", "remote.evil.url", &payload]);
        let (res2, log2) = record_git(|| {
            read_git_published_tips(None, &json!({
                "at": repo.to_str().unwrap(),
                "target": "evil",
                "seconds": 5.0,
            }))
            .unwrap()
        });
        assert_eq!(res2["ok"], json!(false), "leading-dash remote URL must fail closed: {res2}");
        assert!(!marker.exists(), "configured upload-pack payload must never execute");
        assert!(
            !log2.iter().any(|c| c.subcmd == "ls-remote"),
            "leading-dash configured URL must be rejected before spawning ls-remote: {log2:?}"
        );

        // 3. Remote literally named `-v`: `--` before <target>/<name> lets remote get-url read it cleanly.
        git(&repo, &["remote", "add", "--", "-v", bare.to_str().unwrap()]);
        let dash_pub = read_git_published_tips(None, &json!({
            "at": repo.to_str().unwrap(),
            "target": "-v",
            "seconds": 5.0,
        }))
        .unwrap();
        assert_eq!(dash_pub["ok"], json!(true), "remote named -v must resolve via `--`: {dash_pub}");
        assert!(dash_pub["commits"].as_array().unwrap().contains(&json!(c1)), "{dash_pub}");

        let other = read_git_other_remote_tips(&json!({
            "at": repo.to_str().unwrap(),
            "target": "origin",
            "destination": null,
            "seconds": 5.0,
        }))
        .unwrap();
        assert!(
            other.as_array().unwrap().contains(&json!(c1)),
            "other_remote_tips must pass `--` before remote name `-v`: {other}"
        );

        // 4. rev-parse --verify must pass --end-of-options so flag-like revs are never parsed as options.
        let rp = read_git_rev_parse(&json!({
            "at": repo.to_str().unwrap(),
            "rev": "--git-path=foo",
            "seconds": 5.0,
        }))
        .unwrap();
        assert_ne!(
            rp["rc"],
            json!(0),
            "rev-parse --verify must reject flag-like rev via --end-of-options: {rp}"
        );
    }

    #[test]
    fn p0_3b_git_replace_cannot_hide_ai_credit_on_live_scan_path() {
        let tmp = TmpDir::new("p0-3b-replace");
        let repo = tmp.path().join("work");
        init_repo(&repo);
        let base = commit(&repo, "a.txt", "0\n", "clean base");
        let bad = commit(&repo, "b.txt", "1\n", "work\n\nCo-Authored-By: Claude <bot@example.com>");
        let tree = git(&repo, &["rev-parse", "HEAD^{tree}"]);
        let clean_copy = git(&repo, &["commit-tree", &tree, "-p", &base, "-m", "clean replacement"]);
        git(&repo, &["replace", &bad, &clean_copy]);

        // Both live scan branches: stdin (non-empty excluded) and non-stdin (empty excluded).
        for excluded in [vec![base.clone()], Vec::new()] {
            let scan = read_git_scan_commits(&json!({
                "at": repo.to_str().unwrap(),
                "revs": [bad],
                "excluded": excluded,
                "cap": 200,
                "seconds": 5.0,
                "marks": ["anthropic"],
                "models": ["claude"],
            }))
            .unwrap();
            assert_eq!(scan["rc"], json!(0), "{scan}");
            assert_eq!(
                scan["hit"][0],
                json!(bad),
                "git replace must never hide an AI-credited commit on live scan path: {scan}"
            );
        }
    }

    #[test]
    fn p0_3c_scan_commits_supports_ref_selectors_and_rejects_unknown_flags() {
        let tmp = TmpDir::new("p0-3c-sel");
        let repo = tmp.path().join("work");
        init_repo(&repo);
        let base = commit(&repo, "a.txt", "0\n", "clean base");

        git(&repo, &["checkout", "-q", "-b", "side-ai"]);
        let side_bad = commit(&repo, "side.txt", "1\n", "side\n\nCo-Authored-By: Claude <bot@example.com>");

        git(&repo, &["checkout", "-q", "--detach", &base]);
        let tag_bad = commit(&repo, "tag.txt", "2\n", "tagged\n\nCo-Authored-By: Claude <bot@example.com>");
        git(&repo, &["tag", "v-dirty", &tag_bad]);
        git(&repo, &["checkout", "-q", "main"]);

        // --branches finds side-ai while HEAD (main) is clean.
        let by_branches = read_git_scan_commits(&json!({
            "at": repo.to_str().unwrap(),
            "revs": ["--branches"],
            "excluded": [base],
            "cap": 200,
            "seconds": 5.0,
            "marks": ["anthropic"],
            "models": ["claude"],
        }))
        .unwrap();
        assert_eq!(by_branches["rc"], json!(0), "--branches must scan all branches: {by_branches}");
        assert_eq!(by_branches["hit"][0], json!(side_bad), "{by_branches}");

        // --tags finds v-dirty while HEAD (main) is clean (also with empty excluded / non-stdin path).
        for excluded in [vec![base.clone()], Vec::new()] {
            let by_tags = read_git_scan_commits(&json!({
                "at": repo.to_str().unwrap(),
                "revs": ["--tags"],
                "excluded": excluded,
                "cap": 200,
                "seconds": 5.0,
                "marks": ["anthropic"],
                "models": ["claude"],
            }))
            .unwrap();
            assert_eq!(by_tags["rc"], json!(0), "--tags must scan all tags: {by_tags}");
            assert_eq!(by_tags["hit"][0], json!(tag_bad), "{by_tags}");
        }

        // --all finds unpublished AI commit across all refs.
        let by_all = read_git_scan_commits(&json!({
            "at": repo.to_str().unwrap(),
            "revs": ["--all"],
            "excluded": [base],
            "cap": 200,
            "seconds": 5.0,
            "marks": ["anthropic"],
            "models": ["claude"],
        }))
        .unwrap();
        assert_eq!(by_all["rc"], json!(0), "--all must scan all refs: {by_all}");
        assert!(by_all["hit"].is_array(), "{by_all}");

        // Combined selector + explicit ref (`HEAD` + `--tags` as emitted for --follow-tags).
        let by_combo = read_git_scan_commits(&json!({
            "at": repo.to_str().unwrap(),
            "revs": ["HEAD", "--tags"],
            "excluded": [base],
            "cap": 200,
            "seconds": 5.0,
            "marks": ["anthropic"],
            "models": ["claude"],
        }))
        .unwrap();
        assert_eq!(by_combo["rc"], json!(0), "HEAD + --tags must scan both: {by_combo}");
        assert_eq!(by_combo["hit"][0], json!(tag_bad), "{by_combo}");

        // Unknown leading-`-` option must fail closed (Null), never return rc != 0.
        let bad_flag = read_git_scan_commits(&json!({
            "at": repo.to_str().unwrap(),
            "revs": ["--upload-pack=evil"],
            "excluded": [],
            "cap": 200,
            "seconds": 5.0,
            "marks": ["anthropic"],
            "models": ["claude"],
        }))
        .unwrap();
        assert!(bad_flag.is_null(), "unknown leading-dash rev must fail closed as Null: {bad_flag}");
    }

    #[test]
    fn scan_commits_uses_stdin_for_large_excluded_set_without_argv_explosion() {
        let tmp = TmpDir::new("scan-stdin");
        let repo = tmp.path().join("repo");
        init_repo(&repo);
        let base = commit(&repo, "base.txt", "0\n", "legacy\n\nCo-Authored-By: Claude <bot@example.com>");
        let mut excluded = vec![base.clone()];
        for i in 1..400 {
            excluded.push(format!("{i:040x}"));
        }
        // Only valid SHAs exist in git; create 400 refs pointing to `base` and duplicate/distinct commits.
        let mut real_excluded = vec![base.clone()];
        for i in 0..5 {
            let c = commit(&repo, "f.txt", &format!("{i}\n"), &format!("published {i}"));
            real_excluded.push(c);
        }
        // Duplicate the 6 real commits to 600 entries to simulate large excluded lists cleanly.
        let mut large_excluded = Vec::with_capacity(600);
        while large_excluded.len() < 600 {
            large_excluded.extend(real_excluded.iter().cloned());
        }
        large_excluded.truncate(600);
        let tip_clean = commit(&repo, "clean.txt", "ok\n", "clean commit");

        let (ans, log) = record_git(|| {
            read_git_scan_commits(&json!({
                "at": repo.to_str().unwrap(),
                "revs": [tip_clean],
                "excluded": large_excluded,
                "cap": 200,
                "seconds": 5.0,
                "marks": ["anthropic"],
                "models": ["claude"],
            }))
            .unwrap()
        });
        assert_eq!(ans, json!({ "rc": 0, "hit": null }));
        assert_eq!(log.len(), 1, "expected 1 rev-list call, got {log:?}");
        assert!(log[0].had_stdin, "rev-list must feed excluded commits via --stdin, got {log:?}");
        assert!(log[0].argc <= 16, "rev-list must not explode argv ({} args): {log:?}", log[0].argc);

        let tip_bad = commit(&repo, "bad.txt", "bad\n", "bad\n\nCo-Authored-By: Claude <bot@example.com>");
        let (bad_ans, bad_log) = record_git(|| {
            read_git_scan_commits(&json!({
                "at": repo.to_str().unwrap(),
                "revs": [tip_bad],
                "excluded": large_excluded,
                "cap": 200,
                "seconds": 5.0,
                "marks": ["anthropic"],
                "models": ["claude"],
            }))
            .unwrap()
        });
        assert_eq!(bad_ans["rc"], json!(0));
        assert_eq!(bad_ans["hit"][0], json!(tip_bad));
        assert!(bad_log[0].had_stdin && bad_log[0].argc <= 16);
    }

    #[test]
    fn published_tips_skips_rev_parse_peel_and_uses_for_each_ref_locally() {
        let tmp = TmpDir::new("pub-perf");
        let bare = tmp.path().join("origin.git");
        fs::create_dir_all(&bare).unwrap();
        git(&bare, &["init", "-q", "--bare"]);

        let repo = tmp.path().join("work");
        init_repo(&repo);
        let base = commit(&repo, "a.txt", "0\n", "base\n\nCo-Authored-By: Claude <bot@example.com>");
        let c2 = commit(&repo, "b.txt", "1\n", "second");
        git(&repo, &["remote", "add", "origin", bare.to_str().unwrap()]);
        git(&repo, &["push", "-q", "origin", "main"]);

        // Seed 250 refs on the bare remote (with duplicate OIDs) plus an annotated tag + nested tag.
        let mut updates = String::new();
        for i in 0..250 {
            let oid = if i % 2 == 0 { &base } else { &c2 };
            updates.push_str(&format!("create refs/heads/lane/b{i} {oid}\n"));
        }
        git_stdin(&bare, &["update-ref", "--stdin"], &updates);
        git(&repo, &["tag", "-a", "-m", "t1", "v1", &base]);
        let t1 = git(&repo, &["rev-parse", "refs/tags/v1"]);
        git(&repo, &["tag", "-a", "-m", "t2", "v2", &t1]);
        git(&repo, &["push", "-q", "origin", "refs/tags/v1", "refs/tags/v2"]);

        // 1. Bare local remote: must NOT spawn rev-parse peel, must bound argv <= 16, and must peel tags.
        let (res, log) = record_git(|| {
            read_git_published_tips(None, &json!({
                "at": repo.to_str().unwrap(),
                "target": "origin",
                "seconds": 5.0,
            }))
            .unwrap()
        });
        assert_eq!(res["ok"], json!(true));
        let commits: Vec<&str> = res["commits"].as_array().unwrap().iter().map(|v| v.as_str().unwrap()).collect();
        assert!(commits.contains(&base.as_str()) && commits.contains(&c2.as_str()), "missing published commits: {commits:?}");
        assert!(
            !log.iter().any(|c| c.subcmd == "rev-parse"),
            "live_commits must not spawn rev-parse peel: {log:?}"
        );
        assert!(
            log.iter().all(|c| c.argc <= 16),
            "published_tips must not explode argv: {log:?}"
        );

        // 2. Local `.` push with commit-only refs: single for-each-ref (no ls-remote, no cat-file, no rev-parse).
        git(&repo, &["tag", "-d", "v1", "v2"]);
        let (dot_res, dot_log) = record_git(|| {
            read_git_published_tips(None, &json!({
                "at": repo.to_str().unwrap(),
                "target": ".",
                "seconds": 5.0,
            }))
            .unwrap()
        });
        assert_eq!(dot_res["ok"], json!(true));
        assert!(
            !dot_log.iter().any(|c| matches!(c.subcmd.as_str(), "ls-remote" | "cat-file" | "rev-parse")),
            "dot push with commit refs must use for-each-ref directly without ls-remote/cat-file/rev-parse: {dot_log:?}"
        );
    }

    #[test]
    fn bare_push_resolves_push_remote_in_one_config_call_with_regex_metachars() {
        let tmp = TmpDir::new("cfg-single");
        let bare = tmp.path().join("origin.git");
        fs::create_dir_all(&bare).unwrap();
        git(&bare, &["init", "-q", "--bare"]);

        let repo = tmp.path().join("work");
        init_repo(&repo);
        commit(&repo, "a.txt", "0\n", "base");
        git(&repo, &["checkout", "-q", "-b", "lane/Foo.Bar+1"]);
        git(&repo, &["remote", "add", "up", bare.to_str().unwrap()]);
        git(&repo, &["push", "-q", "up", "lane/Foo.Bar+1"]);
        git(&repo, &["config", "branch.lane/Foo.Bar+1.remote", "up"]);
        // Distractor branch with lowercased name must NOT match case-sensitive subsection.
        git(&repo, &["config", "branch.lane/foo.bar+1.pushRemote", "wrong"]);

        let (res, log) = record_git(|| {
            read_git_published_tips(None, &json!({
                "at": repo.to_str().unwrap(),
                "target": null,
                "seconds": 5.0,
            }))
            .unwrap()
        });
        assert_eq!(res["ok"], json!(true));
        assert_eq!(res["target"], json!("up"));
        let cfg_calls = log.iter().filter(|c| c.subcmd == "config").count();
        assert_eq!(cfg_calls, 1, "bare push must resolve target in 1 git config call, got {log:?}");
    }

    #[test]
    fn non_commit_refs_fail_closed_and_deleted_remote_branch_never_cached() {
        let tmp = TmpDir::new("fail-closed");
        let bare = tmp.path().join("origin.git");
        fs::create_dir_all(&bare).unwrap();
        git(&bare, &["init", "-q", "--bare"]);

        let repo = tmp.path().join("work");
        init_repo(&repo);
        let c1 = commit(&repo, "a.txt", "0\n", "clean");
        let ai = commit(&repo, "b.txt", "1\n", "ai\n\nCo-Authored-By: Claude <bot@example.com>");
        git(&repo, &["remote", "add", "origin", bare.to_str().unwrap()]);
        git(&repo, &["push", "-q", "origin", "main"]);

        // 1. Live push sees `ai` published; deleting the remote branch must immediately remove it (no stale cache).
        let first = read_git_published_tips(None, &json!({
            "at": repo.to_str().unwrap(),
            "target": "origin",
            "seconds": 5.0,
        }))
        .unwrap();
        assert_eq!(first["ok"], json!(true));
        assert!(first["commits"].as_array().unwrap().iter().any(|v| v == &json!(ai)));

        git(&bare, &["update-ref", "refs/heads/main", &c1]);
        let second = read_git_published_tips(None, &json!({
            "at": repo.to_str().unwrap(),
            "target": "origin",
            "seconds": 5.0,
        }))
        .unwrap();
        assert_eq!(second["ok"], json!(true));
        assert!(
            !second["commits"].as_array().unwrap().iter().any(|v| v == &json!(ai)),
            "deleted/rewound remote commit must NEVER stay cached as published: {second}"
        );

        // 2. A ref pointing to a tree object must fail closed (ok: false), not silently skip.
        let tree = git(&repo, &["rev-parse", "HEAD^{tree}"]);
        git(&bare, &["update-ref", "refs/snap/tree", &tree]);
        let with_tree = read_git_published_tips(None, &json!({
            "at": repo.to_str().unwrap(),
            "target": "origin",
            "seconds": 5.0,
        }))
        .unwrap();
        assert_eq!(with_tree["ok"], json!(false), "tree ref must fail closed: {with_tree}");
    }

    fn push_ctx(cwd: &Path, command: &str) -> LiveFactContext {
        let payload = json!({
            "hook_event_name": "PreToolUse", "tool_name": "Bash", "cwd": cwd.to_str().unwrap(),
            "tool_input": { "command": command },
        })
        .as_object()
        .unwrap()
        .clone();
        let scalars = super::super::Scalars::from_payload_with_seat(crate::Event::PreToolUse, &payload, None);
        let mut settings = std::collections::BTreeMap::new();
        settings.insert("judge.attribution_marks".to_string(), json!(["anthropic"]));
        settings.insert("judge.attribution_models".to_string(), json!(["claude"]));
        LiveFactContext::new(cwd.join("g"), cwd.join("s"), scalars, payload, Default::default(), settings,
            super::super::FactCaps::default(), None)
    }

    fn clean_ask(at: &str, target: Option<&str>) -> Value {
        json!({ "at": at, "target": target, "seconds": 5.0 })
    }

    fn clean_repo(tag: &str) -> (TmpDir, PathBuf) {
        let tmp = TmpDir::new(tag);
        let repo = tmp.path().join("work");
        init_repo(&repo);
        let repo = fs::canonicalize(&repo).unwrap();
        commit(&repo, "a.txt", "0\n", "clean root");
        // A network destination: the clean path never reads it, and a live read of it fails.
        git(&repo, &["remote", "add", "origin", "https://127.0.0.1:9/fleet/x.git"]);
        (tmp, repo)
    }

    #[test]
    fn clean_history_push_skips_the_destination_and_scan_reads_past_held_tips_uncapped() {
        let (tmp, repo) = clean_repo("clean-skip");
        let tip = commit(&repo, "b.txt", "1\n", "clean work mentioning claude in prose");
        let at = repo.to_str().unwrap();
        let ctx = push_ctx(&repo, "git push origin main");
        let ask = clean_ask(at, Some("origin"));

        // 1. A wholly clean history: no destination read, nothing taken as published, the pushed tip held clean.
        let (res, log) = record_git(|| read_git_published_tips(Some(&ctx), &ask).unwrap());
        assert_eq!((&res["clean"], &res["ok"]), (&json!(true), &json!(false)), "{res}");
        assert!(res["commits"].as_array().unwrap().contains(&json!(tip)), "{res}");
        assert!(!log.iter().any(|c| c.subcmd == "ls-remote"), "a clean history must not read the destination: {log:?}");
        // 2. Held: zero rev-list calls (every source is already a held clean tip) and no scan.
        let (again, log2) = record_git(|| read_git_published_tips(Some(&ctx), &ask).unwrap());
        assert_eq!(again["clean"], json!(true), "{again}");
        assert_eq!(log2.iter().filter(|c| c.subcmd == "rev-list").count(), 0, "a held tip costs zero rev-list calls: {log2:?}");

        // 3. The ref moved past the held tips: a credit under more commits than `cap` is still read.
        let bad = commit(&repo, "c.txt", "2\n", "credited\n\nCo-Authored-By: Claude <bot@example.com>");
        let mut top = String::new();
        for i in 0..3 {
            top = commit(&repo, "d.txt", &format!("{i}\n"), "clean on top");
        }
        let scan = read_git_scan_commits(&json!({
            "at": at, "revs": [top], "excluded": again["commits"], "cap": 1, "seconds": 5.0,
            "marks": ["anthropic"], "models": ["claude"],
        }))
        .unwrap();
        assert_eq!(scan["hit"][0], json!(bad), "past held clean tips every commit is read, not the first cap: {scan}");

        // 4. A credited history is never skipped: the destination is read live.
        let (live, log3) = record_git(|| read_git_published_tips(Some(&ctx), &ask).unwrap());
        assert!(live.get("clean").is_none(), "{live}");
        assert!(log3.iter().any(|c| c.subcmd == "ls-remote"), "{log3:?}");

        // 5. Local destinations are always read live: `.`, and a local bare whose config asks for ls-remote.
        let (clean_tmp, clean) = clean_repo("clean-local");
        let bare = clean_tmp.path().join("hidden.git");
        fs::create_dir_all(&bare).unwrap();
        git(&bare, &["init", "-q", "--bare"]);
        git(&bare, &["config", "uploadpack.hideRefs", "refs/hidden/"]);
        git(&clean, &["remote", "add", "hidden", bare.to_str().unwrap()]);
        let cat = clean.to_str().unwrap();
        let dot = read_git_published_tips(Some(&push_ctx(&clean, "git push . HEAD:refs/heads/x")), &clean_ask(cat, Some("."))).unwrap();
        assert!(dot.get("clean").is_none(), "{dot}");
        let (hidden, hlog) = record_git(|| {
            read_git_published_tips(Some(&push_ctx(&clean, "git push hidden main")), &clean_ask(cat, Some("hidden"))).unwrap()
        });
        assert!(hidden.get("clean").is_none() && hlog.iter().any(|c| c.subcmd == "ls-remote"), "{hidden} {hlog:?}");
        drop(tmp);
    }

    // codex 613ce571 (1): only a push whose command line alone selects its refs is read on the clean path; git config
    // (push.default, remote.<name>.push, the upstream) and ref-selecting options take the live read.
    #[test]
    fn clean_history_path_only_reads_a_push_whose_command_line_names_its_refs() {
        let (_tmp, repo) = clean_repo("clean-select");
        commit(&repo, "b.txt", "1\n", "clean work");
        let at = repo.to_str().unwrap();
        let clean = |command: &str, target: Option<&str>| -> Value {
            let (res, log) = record_git(|| read_git_published_tips(Some(&push_ctx(&repo, command)), &clean_ask(at, target)).unwrap());
            assert_eq!(res.get("clean").is_some(), !log.iter().any(|c| c.subcmd == "ls-remote"), "{command}: {res} {log:?}");
            res
        };
        assert_eq!(clean("git push origin main", Some("origin"))["clean"], json!(true));
        for (command, target) in [
            ("git push", None),
            ("git push origin", Some("origin")),
            ("git push --all origin", Some("origin")),
            ("git push --tags origin main", Some("origin")),
            ("git push --fol origin main", Some("origin")),
            ("git push --mirror origin", Some("origin")),
            ("git push origin :", Some("origin")),
        ] {
            assert!(clean(command, target).get("clean").is_none(), "{command} selects refs the command line does not name");
        }
        git(&repo, &["config", "remote.origin.push", "refs/heads/other:refs/heads/main"]);
        assert!(clean("git push", None).get("clean").is_none(), "a bare push under remote.origin.push");
        assert!(clean("git push origin main", Some("origin")).get("clean").is_none(), "a named push under remote.origin.push");
    }

    // codex 613ce571 (2): a held tip that no longer reads (its object pruned) never turns the post-proof scan into "the
    // push fails on its own": the held tips are forgotten and the pushed history is read whole.
    #[test]
    fn a_held_tip_that_fails_to_read_never_answers_the_push_fails_on_its_own() {
        let (_tmp, repo) = clean_repo("clean-pruned");
        let at = repo.to_str().unwrap();
        git(&repo, &["checkout", "-q", "-b", "side"]);
        let side = commit(&repo, "s.txt", "1\n", "clean side work");
        let held = read_git_published_tips(Some(&push_ctx(&repo, "git push origin side")), &clean_ask(at, Some("origin"))).unwrap();
        assert_eq!(held["clean"], json!(true), "{held}");
        assert!(held["commits"].as_array().unwrap().contains(&json!(side)), "{held}");
        git(&repo, &["checkout", "-q", "main"]);
        git(&repo, &["branch", "-q", "-D", "side"]);
        git(&repo, &["reflog", "expire", "--expire=now", "--all"]);
        git(&repo, &["gc", "-q", "--prune=now"]);
        let bad = commit(&repo, "c.txt", "2\n", "credited\n\nCo-Authored-By: Claude <bot@example.com>");
        let scan = read_git_scan_commits(&json!({
            "at": at, "revs": [bad], "excluded": held["commits"], "cap": 200, "seconds": 5.0,
            "marks": ["anthropic"], "models": ["claude"],
        }))
        .unwrap();
        assert_eq!(scan["hit"][0], json!(bad), "a held tip that fails to read must not answer rc != 0: {scan}");
    }

    // codex a8e3d68f: the clean path's proof evicted between `git.published_tips` and `git.scan_commits` never sends the
    // scan to the capped live branch over the answer's tips: it reads the whole history, uncapped.
    #[test]
    fn a_proof_evicted_between_the_two_facts_reads_the_whole_history_uncapped() {
        let (_tmp, repo) = clean_repo("clean-evicted");
        commit(&repo, "b.txt", "1\n", "clean work");
        let at = repo.to_str().unwrap();
        let answer = read_git_published_tips(Some(&push_ctx(&repo, "git push origin main")), &clean_ask(at, Some("origin"))).unwrap();
        assert_eq!(answer["clean"], json!(true), "{answer}");
        super::super::attribution_clean::forget(at, &super::super::attribution_clean::words_key(&["anthropic".into()], &["claude".into()]));
        let bad = commit(&repo, "c.txt", "2\n", "credited\n\nCo-Authored-By: Claude <bot@example.com>");
        let mut top = String::new();
        for i in 0..3 {
            top = commit(&repo, "d.txt", &format!("{i}\n"), "clean on top");
        }
        let scan = read_git_scan_commits(&json!({
            "at": at, "revs": [top], "excluded": answer["commits"], "cap": 1, "seconds": 5.0,
            "marks": ["anthropic"], "models": ["claude"],
        }))
        .unwrap();
        assert!(scan.is_null() || scan["hit"][0] == json!(bad), "an evicted proof must refuse or cannot-decide, never pass: {scan}");
    }

    // neon 1a0a11f4: a push source written as revision syntax (an exclusion, a range) once fed rev-list raw, so the clean
    // read skipped the excluded commits and held the rest as clean tips; the next plain push of the same ref then counted
    // nothing past them and passed a credited commit. Every source is resolved to one commit first, or the push is read live.
    #[test]
    fn a_range_or_exclusion_source_never_holds_a_tip_over_a_credited_commit() {
        for poison in ["{c1}..lane", "lane ^{c1}", "+{c1}..lane:refs/heads/x"] {
            let (_tmp, repo) = clean_repo("clean-poison");
            let at = repo.to_str().unwrap();
            git(&repo, &["checkout", "-q", "-b", "lane"]);
            let c1 = commit(&repo, "c.txt", "1\n", "credited\n\nCo-Authored-By: Claude <bot@example.com>");
            let c2 = commit(&repo, "d.txt", "2\n", "clean on top");
            let words = poison.replace("{c1}", &c1);
            let first = read_git_published_tips(Some(&push_ctx(&repo, &format!("git push origin {words}"))), &clean_ask(at, Some("origin"))).unwrap();
            let plain = read_git_published_tips(Some(&push_ctx(&repo, "git push origin lane")), &clean_ask(at, Some("origin"))).unwrap();
            assert!(plain.get("clean").is_none(), "after {words}, a plain push of a credited history must not be clean: {plain}");
            let excluded = first["commits"].as_array().unwrap().iter().chain(plain["commits"].as_array().unwrap()).cloned().collect::<Vec<_>>();
            let scan = read_git_scan_commits(&json!({
                "at": at, "revs": [c2], "excluded": excluded, "cap": 200, "seconds": 5.0,
                "marks": ["anthropic"], "models": ["claude"],
            }))
            .unwrap();
            assert_eq!(scan["hit"][0], json!(c1), "after {words}, the credited commit must be found: {scan}");
            assert!(first.get("clean").is_none(), "{words}: revision syntax must take the live read: {first}");
            // The not-clean mark is keyed by the resolved commit: the same tip named by its id skips the walk.
            let (by_id, log) = record_git(|| {
                read_git_published_tips(Some(&push_ctx(&repo, &format!("git push origin {c2}:refs/heads/y"))), &clean_ask(at, Some("origin"))).unwrap()
            });
            assert!(by_id.get("clean").is_none(), "{by_id}");
            assert!(!log.iter().any(|c| c.subcmd == "rev-list"), "a tip marked not clean by name is not walked again by id: {log:?}");
        }
    }

    #[test]
    fn clean_history_path_reads_only_sources_that_resolve_to_one_commit() {
        let (_tmp, repo) = clean_repo("clean-revsyntax");
        let at = repo.to_str().unwrap();
        git(&repo, &["checkout", "-q", "-b", "lane"]);
        let c1 = commit(&repo, "c.txt", "1\n", "clean one");
        let c2 = commit(&repo, "d.txt", "2\n", "clean two");
        git(&repo, &["tag", "-a", "-m", "t", "tg"]);
        let clean = |words: &str| -> Value {
            super::super::attribution_clean::forget(at, &super::super::attribution_clean::words_key(&["anthropic".into()], &["claude".into()]));
            read_git_published_tips(Some(&push_ctx(&repo, &format!("git push origin {words}"))), &clean_ask(at, Some("origin"))).unwrap()
        };
        for words in [
            format!("{c1}..lane"),
            format!("{c1}...lane"),
            "lane^!".to_string(),
            "lane^@".to_string(),
            "lane^-".to_string(),
            format!("+^{c1}:refs/heads/x"),
            format!("lane ^{c1}"),
            "nope".to_string(),
        ] {
            assert!(clean(&words).get("clean").is_none(), "{words} names no single commit: the live read");
        }
        for words in ["lane".to_string(), format!("{c2}:refs/heads/x"), "lane~0:refs/heads/y".to_string(), "tg".to_string(), format!("+{c1}:refs/heads/z")] {
            let res = clean(&words);
            assert_eq!(res["clean"], json!(true), "{words} names one commit: the fast path: {res}");
        }
    }
}
