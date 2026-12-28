
use fleetd_infra::filecache::{meta_stamp, FileStamp, StatCache};
use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Instant, SystemTime};

use serde_json::{json, Value};

use super::git::{cached_registry, find_git_dir, git_common_dir, run_git_bounded_ex_with, GitRun};
use super::{LiveFactContext, LiveReader};

/// `state.read` ([`super::live_reader`]): the act's shared read clock is the call's, so the instant the first state.read
/// starts is the act's first read, and every later read sees what the budget has left.
pub(crate) static READERS: &[(&str, LiveReader)] = &[("state.read", |c, a| read_state(c, &c.state_read_first, a))];

/// `state_claim.read_budget_ms`'s shipped default (shipped_fleet.json), restated for the code fallback.
const READ_BUDGET_MS_DEFAULT: f64 = 400.0;
/// `state_claim.read_budget_ms`'s catalog ceiling (shipped_fleet.json `max`), restated for the code clamp.
const READ_BUDGET_MS_MAX: f64 = 60_000.0;
/// `state_claim.headroom_share`'s shipped default: the share of the call's remaining deadline reserved
/// so a timed-out `state.read` child can be `killpg`+reaped and QuickJS can finish answering first.
const HEADROOM_SHARE_DEFAULT: f64 = 0.25;
/// `state_claim.headroom_min_ms`'s shipped default: below this much call time left no child is spawned.
const HEADROOM_MIN_MS_DEFAULT: f64 = 40.0;
/// `state_claim.headroom_max_ms`'s shipped default: the most headroom reserved, so the read budget governs.
const HEADROOM_MAX_MS_DEFAULT: f64 = 300.0;
/// The most `state_claim.headroom_share` may reserve: past the whole remaining call there is nothing left to read.
const HEADROOM_SHARE_MAX: f64 = 1.0;

/// Headroom reserved before `ctx.deadline` so a timed-out `state.read` child can be
/// `killpg`+reaped and QuickJS can finish answering before `apart::call_cap` fires.
pub(super) fn call_deadline_headroom_ms(left_ms: f64, _settings: &BTreeMap<String, Value>) -> f64 {
    let share = HEADROOM_SHARE_DEFAULT.min(HEADROOM_SHARE_MAX);
    let min_ms = HEADROOM_MIN_MS_DEFAULT;
    let max_ms = HEADROOM_MAX_MS_DEFAULT.max(min_ms);
    (left_ms * share).clamp(min_ms, max_ms)
}

fn read_state(
    ctx: &LiveFactContext,
    first_read: &Mutex<Option<Instant>>,
    args: &Value,
) -> Result<Value, String> {
    let obj = args
        .as_object()
        .ok_or("state.read wants {read, subject, object}")?;
    let read = obj.get("read").and_then(Value::as_str).unwrap_or("");
    let subject = obj
        .get("subject")
        .and_then(Value::as_str)
        .unwrap_or("")
        .trim();
    if subject.is_empty() {
        return Err("state.read.subject must be a non-empty string".into());
    }
    let object = obj.get("object").and_then(Value::as_str);
    // The act's shared budget (state_claim.read_budget_ms, default 400): the first read starts the clock, each read
    // is bounded by what remains, and a spent budget answers "not read in time" without touching the system. A git
    // that cannot even spawn reads the same way — holds stays null either way, never a benign default.
    let budget_ms = ctx
        .settings
        .get("state_claim.read_budget_ms")
        .and_then(Value::as_f64)
        .unwrap_or(READ_BUDGET_MS_DEFAULT)
        .max(0.0);
    let began = {
        let mut slot = first_read.lock().unwrap_or_else(|e| e.into_inner());
        *slot.get_or_insert_with(Instant::now)
    };
    let mut remaining_ms = budget_ms - began.elapsed().as_secs_f64() * 1000.0;
    // Never wait past the hook call's own deadline (leaving headroom for child reap and the rule/duty to finish answering).
    if let Some(call_deadline) = ctx.deadline {
        let left_ms = call_deadline.saturating_duration_since(Instant::now()).as_secs_f64() * 1000.0;
        let headroom_ms = call_deadline_headroom_ms(left_ms, &ctx.settings);
        remaining_ms = remaining_ms.min(left_ms - headroom_ms);
    }
    if remaining_ms <= 0.0 {
        return Ok(holds(None, "not read in time".into()));
    }
    let secs = (remaining_ms / 1000.0).max(0.005);
    let read_deadline = Instant::now() + fleetd_infra::time::safe_duration_secs(secs);
    let paths: Vec<&str> = obj
        .get("paths")
        .and_then(Value::as_array)
        .map(|a| a.iter().filter_map(Value::as_str).map(str::trim).filter(|p| !p.is_empty()).take(MAX_PATHS).collect())
        .unwrap_or_default();
    let answer = match read {
        "live" => read_live(ctx, subject, &paths, read_deadline),
        "landed" => read_landed(ctx, subject, &paths, read_deadline),
        "assigned" => read_assigned(ctx, subject, object),
        "exists" => read_exists(ctx, subject, Some(read_deadline)),
        "stuck" => read_stuck(ctx, subject),
        "task_state" => return read_task_state(ctx, subject, object),
        "owner_cards" => return read_owner_cards(ctx, subject, object, read_deadline),
        other => {
            return Err(format!(
                "state.read.read must be live|landed|assigned|exists|stuck|task_state|owner_cards, not {other:?}"
            ))
        }
    }?;
    if Instant::now() >= read_deadline {
        return Ok(answer);
    }
    Ok(with_session(ctx, answer, subject, &paths))
}

/// The most claim paths one read resolves checkouts from, and the most checkouts one git read tries.
const MAX_PATHS: usize = 4;
const MAX_CHECKOUTS: usize = 4;
/// How much of the session's transcript, from its end, an unread claim's session check reads.
const SESSION_SCAN_BYTES: u64 = 4 << 20;
/// Tools whose input is words sent, not a read: a brief or a message naming a sha is no reading of it.
const SPEAKING_TOOLS: [&str; 5] = ["Agent", "Task", "Workflow", "SendMessage", "TeamCreate"];

/// Remaining read deadline from `ctx.state_read_first` + `state_claim.read_budget_ms` and `ctx.deadline`.
fn remaining_deadline(ctx: &LiveFactContext) -> Option<Instant> {
    let budget_deadline = ctx
        .state_read_first
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .map(|began| {
            let budget_ms = ctx
                .settings
                .get("state_claim.read_budget_ms")
                .and_then(Value::as_f64)
                .filter(|v| v.is_finite())
                .unwrap_or(READ_BUDGET_MS_DEFAULT)
                .clamp(0.0, READ_BUDGET_MS_MAX);
            began + fleetd_infra::time::safe_duration_secs(budget_ms / 1000.0)
        });
    match (ctx.deadline, budget_deadline) {
        (Some(a), Some(b)) => Some(a.min(b)),
        (a, b) => a.or(b),
    }
}

/// An unread answer (`holds` null, not a spent budget) gains `session`: the subject or claim path this session's own
/// earlier tool calls read, when they did, while time remains in the act's read budget and call deadline.
fn with_session(ctx: &LiveFactContext, mut answer: Value, subject: &str, paths: &[&str]) -> Value {
    if !answer["holds"].is_null() || answer["source"].as_str() == Some("not read in time") {
        return answer;
    }
    let deadline = remaining_deadline(ctx);
    if deadline.is_some_and(|d| Instant::now() >= d) {
        return answer;
    }
    let mut needles: Vec<&str> = vec![subject];
    needles.extend(paths.iter().copied());
    if let Some(seen) = session_read(ctx, &needles, deadline) {
        if let Some(map) = answer.as_object_mut() {
            map.insert("session".into(), Value::String(seen));
        }
    }
    answer
}

const SESSION_COLD_MAX_BYTES: u64 = 1 << 20;

/// The first needle a tool call of this session read: a tool_use input of a reading tool (never a brief's or a
/// message's words, never the asking call's own tool_use) or a tool_result, in the transcript's last
/// `SESSION_SCAN_BYTES`. None when the transcript does not read, holds none, or — past
/// `SESSION_COLD_MAX_BYTES` with a cold tail — is not read at all: the sibling rungs' wider windows hold the
/// same transcript tail, so the warm answer costs ~0 bytes and a cold one is skipped, the claim then said
/// UNREAD rather than wrongly.
fn session_read(ctx: &LiveFactContext, needles: &[&str], deadline: Option<Instant>) -> Option<String> {
    if deadline.is_some_and(|d| Instant::now() >= d) {
        return None;
    }
    let path = ctx
        .payload
        .get("agent_transcript_path")
        .or_else(|| ctx.payload.get("transcript_path"))
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())?;
    let own = ctx.payload.get("tool_use_id").and_then(Value::as_str).unwrap_or("");
    let tail = match crate::transcript_tail::read_tail_if_warm(Path::new(path), SESSION_SCAN_BYTES, &ctx.settings) {
        Some(tail) => tail,
        None => {
            let small = fs::symlink_metadata(path)
                .ok()
                .is_some_and(|m| m.is_file() && m.len() <= SESSION_COLD_MAX_BYTES);
            if !small {
                return None;
            }
            crate::transcript_tail::read_tail(Path::new(path), SESSION_SCAN_BYTES, &ctx.settings).ok()?
        }
    };
    let raw = tail.as_slice();
    let slice = if tail.truncated {
        raw.iter().position(|&b| b == b'\n').map_or(raw, |i| &raw[i + 1..])
    } else {
        raw
    };
    let text = String::from_utf8_lossy(slice);
    for (idx, line) in text.lines().enumerate() {
        if idx & 63 == 0 && deadline.is_some_and(|d| Instant::now() >= d) {
            return None;
        }
        if !needles.iter().any(|n| line.contains(n)) {
            continue;
        }
        let Ok(row) = serde_json::from_str::<Value>(line) else { continue };
        let Some(blocks) = row.pointer("/message/content").and_then(Value::as_array) else { continue };
        for block in blocks {
            let said = match block.get("type").and_then(Value::as_str) {
                Some("tool_use") => {
                    let name = block.get("name").and_then(Value::as_str).unwrap_or("");
                    let id = block.get("id").and_then(Value::as_str).unwrap_or("");
                    if SPEAKING_TOOLS.contains(&name) || (!own.is_empty() && id == own) {
                        continue;
                    }
                    block.get("input").map(Value::to_string).unwrap_or_default()
                }
                Some("tool_result") => block.get("content").map(Value::to_string).unwrap_or_default(),
                _ => continue,
            };
            if let Some(n) = needles.iter().find(|n| said.contains(**n)) {
                return Some((*n).to_string());
            }
        }
    }
    None
}


fn holds(hit: Option<bool>, source: String) -> Value {
    json!({ "holds": hit, "source": source })
}

fn sha_like(subject: &str) -> bool {
    (7..=40).contains(&subject.len()) && subject.bytes().all(|b| b.is_ascii_hexdigit())
}

#[cfg(test)]
thread_local! {
    static STATE_CLAIM_GIT_CALLS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

/// Discovery and ancestry share the act's deadline, including across checkouts.
fn git_before(git_bin: Option<&Path>, at: &str, args: &[&str], deadline: Instant) -> GitRun {
    let secs = deadline.saturating_duration_since(Instant::now()).as_secs_f64();
    if secs <= 0.0 { return GitRun::OutOfTime; }
    #[cfg(test)]
    STATE_CLAIM_GIT_CALLS.with(|c| c.set(c.get() + 1));
    run_git_bounded_ex_with(git_bin, at, args, secs)
}

const REMOTE_CONFIG_CACHE_CAP: usize = 64;
const REMOTE_CONFIG_MAX_BYTES: u64 = 256 << 10;

#[derive(Clone)]
struct ParsedRemotes {
    remotes: Vec<String>,
    branch_main_remote: Option<String>,
}

#[derive(Default)]
struct RemoteConfigCache {
    seq: u64,
    entries: std::collections::HashMap<PathBuf, (u64, FileStamp, Option<ParsedRemotes>)>,
}

static REMOTE_CONFIG_CACHE: OnceLock<Mutex<RemoteConfigCache>> = OnceLock::new();

fn remote_config_cache() -> &'static Mutex<RemoteConfigCache> {
    REMOTE_CONFIG_CACHE.get_or_init(|| {
        fleetd_infra::heap::register(|| {
            use fleetd_infra::heap::Reading;
            let r = Reading::new(
                "hooks.state_claim.remote_config_cache",
                "facts/state_claim.rs:REMOTE_CONFIG_CACHE",
                "stat-keyed git config remote and branch.main.remote cache",
            )
            .bound(REMOTE_CONFIG_CACHE_CAP);
            let Some(held) = REMOTE_CONFIG_CACHE.get() else {
                return Some(vec![r.entries(0)]);
            };
            Some(vec![r.read(held, |r, c| r.entries(c.entries.len()))])
        });
        Mutex::new(RemoteConfigCache::default())
    })
}

/// Fail-closed parser for simple `[remote "<name>"]` and `[branch "main"] remote = <name>` entries in
/// `<common>/config`. Returns `None` on `[include*]`, quoted/escaped values, or unusual syntax so the caller
/// falls back to `git remote` + `git config`.
fn parse_simple_git_remotes(text: &str) -> Option<ParsedRemotes> {
    let mut remotes: Vec<String> = Vec::new();
    let mut branch_main_remote: Option<String> = None;
    let mut in_branch_main = false;
    for raw_line in text.lines() {
        let line = raw_line.trim();
        if line.is_empty() || line.starts_with('#') || line.starts_with(';') {
            continue;
        }
        if line.starts_with('[') {
            in_branch_main = false;
            let end = line.find(']')?;
            // Decline trailing config key on the same line as a section header.
            if !line[end + 1..].trim().is_empty() && !line[end + 1..].trim().starts_with(['#', ';']) {
                return None;
            }
            let inner = line[1..end].trim();
            let low = inner.to_ascii_lowercase();
            if low == "include" || low.starts_with("include ") || low.starts_with("includeif") {
                return None;
            }
            if let Some((sec, rest)) = inner.split_once(char::is_whitespace) {
                let sec_low = sec.to_ascii_lowercase();
                let rest = rest.trim();
                let sub = rest.strip_prefix('"').and_then(|s| s.strip_suffix('"'))?;
                if sub.contains('\\') || sub.contains('"') {
                    return None;
                }
                if sec_low == "remote" {
                    if !sub.is_empty() && !remotes.iter().any(|r| r == sub) {
                        remotes.push(sub.to_owned());
                    }
                } else if sec_low == "branch" && sub == "main" {
                    in_branch_main = true;
                }
            }
            continue;
        }
        if in_branch_main {
            let Some((k, v)) = line.split_once('=') else { continue };
            if k.trim().eq_ignore_ascii_case("remote") {
                if v.contains('"') || v.contains('\\') {
                    return None;
                }
                let val = v.split(['#', ';']).next().unwrap_or("").trim();
                if val.is_empty() {
                    return None;
                }
                branch_main_remote = Some(val.to_owned());
            }
        }
    }
    Some(ParsedRemotes { remotes, branch_main_remote })
}

fn read_remotes_no_spawn(at: &str) -> Option<ParsedRemotes> {
    use std::io::Read as _;
    let (_, common) = fleetd_infra::revlist_cache::gitdirs_no_spawn(Path::new(at))?;
    let cfg_path = common.join("config");
    let meta = fs::symlink_metadata(&cfg_path).ok()?;
    if !meta.file_type().is_file() || meta.len() > REMOTE_CONFIG_MAX_BYTES {
        return None;
    }
    let stamp = FileStamp::from_meta(&meta);
    {
        let mut cache = remote_config_cache().lock().unwrap_or_else(|p| p.into_inner());
        if cache.entries.get(&common).is_some_and(|(_, st, _)| *st == stamp) {
            cache.seq = cache.seq.wrapping_add(1);
            let seq = cache.seq;
            if let Some(entry) = cache.entries.get_mut(&common) {
                entry.0 = seq;
                return entry.2.clone();
            }
        }
    }
    // fail-open-allow: unreadable git config declines zero-spawn remote cache and falls through to git
    let file = fleetd_infra::fs::open_no_follow(&cfg_path, fs::OpenOptions::new().read(true), true).ok()?;
    let fmeta = file.metadata().ok()?;
    if !fmeta.is_file() || fmeta.len() > REMOTE_CONFIG_MAX_BYTES {
        return None;
    }
    let fstamp = FileStamp::from_meta(&fmeta);
    let mut buf = Vec::with_capacity(fmeta.len() as usize);
    // fail-open-allow: failed git config read declines zero-spawn remote cache and falls through to git
    file.take(REMOTE_CONFIG_MAX_BYTES + 1).read_to_end(&mut buf).ok()?;
    if (buf.len() as u64) > REMOTE_CONFIG_MAX_BYTES {
        return None;
    }
    let parsed = std::str::from_utf8(&buf).ok().and_then(parse_simple_git_remotes);
    let mut cache = remote_config_cache().lock().unwrap_or_else(|p| p.into_inner());
    if !cache.entries.contains_key(&common) && cache.entries.len() >= REMOTE_CONFIG_CACHE_CAP {
        if let Some(oldest) = cache.entries.iter().min_by_key(|(_, (s, _, _))| *s).map(|(k, _)| k.clone()) {
            cache.entries.remove(&oldest);
        }
    }
    cache.seq = cache.seq.wrapping_add(1);
    let seq = cache.seq;
    cache.entries.insert(common, (seq, fstamp, parsed.clone()));
    parsed
}

/// A tracking ref can outlive its remote. Use the sole configured remote, or main's fetch remote
/// (Git defaults to origin) when there are several. Never guess among forks or fall back to local main.
fn main_tip(git_bin: Option<&Path>, at: &str, deadline: Instant) -> Option<(String, String)> {
    let remote = if git_bin.is_none() {
        if let Some(cfg) = read_remotes_no_spawn(at) {
            match cfg.remotes.as_slice() {
                [] => return None,
                [sole] => sole.clone(),
                many => {
                    let preferred = cfg.branch_main_remote.unwrap_or_else(|| "origin".to_owned());
                    if !many.iter().any(|name| name == &preferred) {
                        return None;
                    }
                    preferred
                }
            }
        } else {
            let GitRun::Exited(0, names) = git_before(git_bin, at, &["remote"], deadline) else { return None };
            let mut remotes = names.lines();
            let first = remotes.next()?;
            if remotes.next().is_none() {
                first.to_owned()
            } else {
                let preferred = match git_before(git_bin, at, &["config", "--get", "branch.main.remote"], deadline) {
                    GitRun::Exited(0, name) => name.trim_end().to_owned(),
                    GitRun::Exited(1, _) => "origin".to_owned(),
                    _ => return None,
                };
                if !names.lines().any(|name| name == preferred) { return None; }
                preferred
            }
        }
    } else {
        let GitRun::Exited(0, names) = git_before(git_bin, at, &["remote"], deadline) else { return None };
        let mut remotes = names.lines();
        let first = remotes.next()?;
        if remotes.next().is_none() {
            first.to_owned()
        } else {
            let preferred = match git_before(git_bin, at, &["config", "--get", "branch.main.remote"], deadline) {
                GitRun::Exited(0, name) => name.trim_end().to_owned(),
                GitRun::Exited(1, _) => "origin".to_owned(),
                _ => return None,
            };
            if !names.lines().any(|name| name == preferred) { return None; }
            preferred
        }
    };
    // Pin the exact tracking ref: a tag or local branch named <remote>/main must not answer.
    let label = format!("{remote}/main");
    let full = format!("refs/remotes/{label}");
    if git_bin.is_none() {
        if let Some(oid) = fleetd_infra::revlist_cache::resolve_commit_ref_no_spawn(Path::new(at), &full) {
            return Some((oid, label));
        }
    }
    let GitRun::Exited(0, oid) = git_before(git_bin, at, &["show-ref", "--verify", "--hash", &full], deadline) else { return None };
    Some((oid.trim().to_owned(), label))
}

/// The shared checkout `dir` stands in: its repository resolved to its common dir's worktree (the main checkout for a
/// linked worktree). None when `dir` is in no git worktree.
fn checkout_of(dir: &str) -> Option<String> {
    let gitdir = find_git_dir(dir)?;
    let common = git_common_dir(&gitdir);
    Path::new(&common)
        .parent()
        .and_then(|p| p.to_str())
        .map(str::to_string)
}

/// Where a git read of this claim runs, in order: the call cwd's shared checkout, then the checkout of each claim path
/// (an absolute path's own repository; a relative one under every registered git project root that holds it, active
/// projects first), at most `MAX_CHECKOUTS`.
fn checkouts(ctx: &LiveFactContext, paths: &[&str]) -> Vec<String> {
    fn push(c: String, out: &mut Vec<String>) {
        if !out.contains(&c) && out.len() < MAX_CHECKOUTS {
            out.push(c);
        }
    }
    let mut out: Vec<String> = Vec::new();
    for path in paths {
        if path.starts_with('/') {
            if let Some(c) = checkout_of(path) {
                push(c, &mut out);
            }
        }
    }
    if let Some(c) = ctx.scalars.cwd.as_deref().and_then(checkout_of) {
        push(c, &mut out);
    }
    if paths.is_empty() {
        return out;
    }
    let reg = cached_registry(ctx);
    // Registered git projects' roots, active ones first (a stable sort keeps the registry's order inside each).
    let mut roots: Vec<(bool, &str)> = reg
        .roots
        .iter()
        .filter_map(|(root, key)| {
            let row = reg.projects.get(key);
            let kind = row.and_then(|v| v.get("kind")).and_then(Value::as_str);
            let status = row.and_then(|v| v.get("status")).and_then(Value::as_str);
            matches!(kind, None | Some("git")).then_some((status != Some("active"), root.as_str()))
        })
        .collect();
    roots.sort_by_key(|(inactive, _)| *inactive);
    for path in paths {
        if path.starts_with('/') {
            continue; // asked above, first
        }
        let rel = path.trim_start_matches("./");
        for (_, root) in roots.iter().filter(|(_, root)| Path::new(root).join(rel).exists()) {
            if let Some(c) = checkout_of(root) {
                push(c, &mut out);
            }
        }
    }
    out
}

/// `git merge-base --is-ancestor <subject> <rev>` in each checkout until one knows both (an unknown object is
/// unreadable there, so the next is asked). The source names the checkout when it was not the cwd's.
fn ancestor_holds_in(ctx: &LiveFactContext, places: &[String], subject: &str, release: Option<&str>, deadline: Instant) -> Value {
    if places.is_empty() {
        return holds(None, "git merge-base unreadable: no shared checkout for the call's cwd, and the claim names no path a registered checkout holds".into());
    }
    let cwd = ctx.scalars.cwd.as_deref().and_then(checkout_of);
    let git_bin = ctx.git_bin.as_deref();
    for at in places {
        let target = match release {
            Some(sha) => Some((sha.to_owned(), sha.to_owned())),
            None => main_tip(git_bin, at, deadline),
        };
        let Some((oid, rev)) = target else { continue };
        let anc_res = if git_bin.is_none() {
            fleetd_infra::revlist_cache::is_ancestor(Path::new(at), subject, &oid, || {
                match git_before(git_bin, at, &["merge-base", "--is-ancestor", subject, &oid], deadline) {
                    GitRun::Exited(0, _) => Ok(true),
                    GitRun::Exited(1, _) => Ok(false),
                    GitRun::OutOfTime => Err(true),
                    _ => Err(false),
                }
            })
        } else {
            match git_before(git_bin, at, &["merge-base", "--is-ancestor", subject, &oid], deadline) {
                GitRun::Exited(0, _) => Ok(true),
                GitRun::Exited(1, _) => Ok(false),
                GitRun::OutOfTime => Err(true),
                _ => Err(false),
            }
        };
        let (hit, tag) = match anc_res {
            Ok(true) => (Some(true), "an ancestor"),
            Ok(false) => (Some(false), "not an ancestor"),
            Err(true) => return holds(None, "not read in time".into()),
            Err(false) => continue,
        };
        let place = if cwd.as_deref() == Some(at.as_str()) { String::new() } else { format!(" (in {at})") };
        return holds(hit, format!("git merge-base --is-ancestor {subject} {rev}: {tag}{place}"));
    }
    if Instant::now() >= deadline { return holds(None, "not read in time".into()); }
    holds(None, String::new())
}

/// The live release: `FLEET_RELEASE_ROOT` when the host names it (duty.rs's running release), else the door's
/// `current` pointer under the fleet global dir (`release/current`, then `current`, as resolve_rules_dir reads them).
/// `sha` is the release directory's name — the commit the door selected.
struct LiveRelease {
    sha: String,
    root: PathBuf,
}

fn live_release(ctx: &LiveFactContext) -> Option<LiveRelease> {
    if let Some(dir) = ctx
        .environ
        .get("FLEET_RELEASE_ROOT")
        .map(String::as_str)
        .filter(|s| !s.is_empty())
    {
        let root = PathBuf::from(dir);
        if root.is_dir() {
            let sha = root
                .file_name()
                .and_then(|n| n.to_str())
                .unwrap_or("")
                .to_string();
            return Some(LiveRelease { sha, root });
        }
    }
    for rel in ["release/current", "current"] {
        let link = ctx.global_dir.join(rel);
        let Ok(target) = fs::read_link(&link) else {
            continue;
        };
        let root = if target.is_absolute() {
            target.clone()
        } else {
            link.parent()
                .map(|p| p.join(&target))
                .unwrap_or_else(|| target.clone())
        };
        if !root.is_dir() {
            continue;
        }
        let sha = target
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or("")
            .to_string();
        return Some(LiveRelease { sha, root });
    }
    // Last: the release this very process runs from.
    let root = running_release_root()?;
    let sha = root
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("")
        .to_string();
    Some(LiveRelease { sha, root })
}

/// The physical package of this executable, not the release selected by the caller or a follow pointer.
/// As in the front's phase.rs, packaged executables are under `<estate>/{releases,releases-staging}/<sha>/bin/`.
pub(crate) fn running_release_root() -> Option<PathBuf> {
    let exe = fleetd_infra::proc::own_exe().and_then(fs::canonicalize).ok()?;
    let bin = exe.parent()?;
    let root = bin.parent()?;
    let channel = root.parent()?.file_name()?.to_str()?;
    (bin.file_name()? == "bin" && matches!(channel, "releases" | "releases-staging"))
        .then(|| root.to_path_buf())
}

fn read_live(ctx: &LiveFactContext, subject: &str, paths: &[&str], deadline: Instant) -> Result<Value, String> {
    let Some(rel) = live_release(ctx) else {
        return Ok(holds(None, "release follow status unreadable: no follow record".into()));
    };
    if sha_like(subject) {
        if !sha_like(&rel.sha) {
            let name = if rel.sha.is_empty() { "<none>" } else { &rel.sha };
            return Ok(holds(None, format!("release follow status unreadable: the live release {name} names no commit")));
        }
        if rel.sha.len() >= subject.len() && rel.sha[..subject.len()].eq_ignore_ascii_case(subject) {
            return Ok(holds(
                Some(true),
                format!("release follow: the live release {} matches {subject}", rel.sha),
            ));
        }
        return Ok(ancestor_holds_in(ctx, &checkouts(ctx, paths), subject, Some(&rel.sha), deadline));
    }
    Ok(match tables_hold(&rel.root, subject, false, Some(deadline)) {
        Err(unread) if unread == "not read in time" => holds(None, unread),
        Err(unread) => holds(None, format!("release follow: the live release {} carries no readable {unread}; {subject} unread", rel.sha)),
        Ok(Some(table)) => holds(Some(true), format!("release follow: the live release {} carries {subject} ({table})", rel.sha)),
        Ok(None) => holds(Some(false), format!("release follow: the live release {} holds no rule, verb or setting {subject}", rel.sha)),
    })
}

fn read_landed(ctx: &LiveFactContext, subject: &str, paths: &[&str], deadline: Instant) -> Result<Value, String> {
    Ok(ancestor_holds_in(ctx, &checkouts(ctx, paths), subject, None, deadline))
}

fn read_exists(ctx: &LiveFactContext, subject: &str, deadline: Option<Instant>) -> Result<Value, String> {
    let Some(rel) = live_release(ctx) else {
        return Ok(holds(None, "release follow status unreadable: no follow record".into()));
    };
    Ok(match tables_hold(&rel.root, subject, true, deadline) {
        Err(unread) if unread == "not read in time" => holds(None, unread),
        Err(unread) => holds(None, format!("the live release {} carries no readable {unread}; {subject} unread", rel.sha)),
        Ok(Some(table)) => holds(Some(true), format!("{table} table: {subject} is in the live release {}", rel.sha)),
        Ok(None) => holds(Some(false), format!("the live release {} holds no rule, verb, setting or fact {subject}", rel.sha)),
    })
}

fn read_assigned(ctx: &LiveFactContext, subject: &str, object: Option<&str>) -> Result<Value, String> {
    let Some(obj) = object.filter(|s| !s.is_empty()) else {
        return Ok(holds(None, "task ledger: no object seat named".into()));
    };
    match super::refocus_goal::tasks_of(ctx).and_then(|tasks| tasks.row_nonblocking(subject)) {
        Ok(Some(row)) => {
            let owner = fleetd_tasks::record::owner_of(&row);
            Ok(holds(Some(owner == obj), format!("task ledger: {subject} owner {owner}")))
        }
        Ok(None) => Ok(holds(None, format!("task ledger: {subject} not in the folded view; absence not proven"))),
        Err(why) => Ok(holds(None, format!("task ledger unreadable: {why}"))),
    }
}

fn read_task_state(ctx: &LiveFactContext, subject: &str, object: Option<&str>) -> Result<Value, String> {
    let Some(claimed) = object.map(str::trim).filter(|s| !s.is_empty()) else {
        return Ok(holds(None, "task ledger: no claimed state".into()));
    };
    match super::refocus_goal::tasks_of(ctx).and_then(|tasks| tasks.row_nonblocking(subject)) {
        Ok(Some(row)) => {
            let state = match fleetd_tasks::record::s(&row, "state") {
                "" => fleetd_tasks::record::s(&row, "status"),
                s => s,
            };
            if state.is_empty() {
                return Ok(holds(None, format!("task ledger: {subject} carries no state")));
            }
            let is_closed = fleetd_tasks::record::closed(&row);
            let matched = match claimed {
                "open" => Some(!is_closed),
                "closed" => Some(is_closed),
                "done" => Some(state.eq_ignore_ascii_case("done")),
                "abandoned" => Some(state.eq_ignore_ascii_case("abandoned")),
                _ => None,
            };
            let owner = fleetd_tasks::record::owner_of(&row);
            let owner_part = if owner.is_empty() { String::new() } else { format!(" (owner {owner})") };
            Ok(holds(matched, format!("task ledger: {subject} is {state}{owner_part}")))
        }
        Ok(None) => Ok(holds(None, format!("task ledger: {subject} not in the folded view"))),
        Err(why) => Ok(holds(None, format!("task ledger unreadable: {why}"))),
    }
}

/// Default freshness window (2 h) for unqualified owner-card absence claims when the transcript holds no
/// earlier card/ask check timestamp.
const RECENT_CARD_WINDOW_S: f64 = 7200.0;

fn owner_zone(ctx: &LiveFactContext) -> fleetd_infra::time::Zone {
    if let Some(tz) = ctx.environ.get("TZ").map(|s| s.trim().trim_start_matches(':')).filter(|s| !s.is_empty()) {
        if tz.eq_ignore_ascii_case("UTC") || tz.eq_ignore_ascii_case("GMT") {
            return fleetd_infra::time::Zone::utc();
        }
        if let Ok(z) = fleetd_infra::time::Zone::load(Path::new("/usr/share/zoneinfo"), tz) {
            return z;
        }
    }
    fleetd_infra::time::Zone::local()
}

fn tz_token_zone(tok: &str) -> Option<fleetd_infra::time::Zone> {
    let zone_name = match tok.to_ascii_uppercase().as_str() {
        "Z" | "UTC" | "GMT" => return Some(fleetd_infra::time::Zone::utc()),
        "PT" | "PST" | "PDT" => "America/Los_Angeles",
        "MT" | "MST" | "MDT" => "America/Denver",
        "CT" | "CST" | "CDT" => "America/Chicago",
        "ET" | "EST" | "EDT" => "America/New_York",
        _ => return None,
    };
    fleetd_infra::time::Zone::load(Path::new("/usr/share/zoneinfo"), zone_name).ok()
}

fn fixed_tz_offset_s(tok: &str) -> Option<i64> {
    match tok.to_ascii_uppercase().as_str() {
        "Z" | "UTC" | "GMT" => Some(0),
        "PST" => Some(-8 * 3600),
        "PDT" => Some(-7 * 3600),
        "MST" => Some(-7 * 3600),
        "MDT" => Some(-6 * 3600),
        "CST" => Some(-6 * 3600),
        "CDT" => Some(-5 * 3600),
        "EST" => Some(-5 * 3600),
        "EDT" => Some(-4 * 3600),
        _ => None,
    }
}

/// Parse a claimed time/window expression into a Unix epoch relative to `ctx.now_epoch` and `owner_zone(ctx)`.
fn parse_since_epoch(ctx: &LiveFactContext, raw: &str) -> Option<f64> {
    let s = raw.trim().trim_end_matches(['.', ',', ';', ')', ']']);
    if s.is_empty() {
        return None;
    }
    if let Some(ts) = fleetd_infra::time::UtcTimestamp::parse_iso_utc(s) {
        return Some(ts.as_unix_f64());
    }
    let parts: Vec<&str> = s.split_whitespace().collect();
    // Relative duration: "2 hours", "45 minutes", "30m", "2h", "1 day".
    if parts.len() == 1 || parts.len() == 2 {
        let (num_s, unit_s) = if parts.len() == 2 {
            (parts[0], parts[1])
        } else {
            let split = parts[0].find(|c: char| !c.is_ascii_digit() && c != '.').unwrap_or(parts[0].len());
            (&parts[0][..split], &parts[0][split..])
        };
        if let Ok(n) = num_s.parse::<f64>() {
            let mult = match unit_s.to_ascii_lowercase().as_str() {
                "m" | "min" | "mins" | "minute" | "minutes" => Some(60.0),
                "h" | "hr" | "hrs" | "hour" | "hours" => Some(3600.0),
                "d" | "day" | "days" => Some(86_400.0),
                _ => None,
            };
            if let Some(m) = mult {
                if n.is_finite() && n > 0.0 && n * m <= 30.0 * 86_400.0 {
                    return Some(ctx.now_epoch - n * m);
                }
            }
        }
    }
    let first = parts[0];
    let mut clock = first;
    let mut ampm: Option<bool> = None; // Some(true) = PM, Some(false) = AM
    let mut tz_tok: Option<&str> = None;
    let low = clock.to_ascii_lowercase();
    if let Some(c) = low.strip_suffix("am") {
        clock = &first[..c.len()];
        ampm = Some(false);
    } else if let Some(c) = low.strip_suffix("pm") {
        clock = &first[..c.len()];
        ampm = Some(true);
    } else if low.ends_with('z') {
        clock = &first[..first.len() - 1];
        tz_tok = Some("Z");
    }
    for &p in parts.get(1..).unwrap_or(&[]) {
        let pl = p.to_ascii_lowercase();
        if pl == "am" || pl == "a.m." {
            ampm = Some(false);
        } else if pl == "pm" || pl == "p.m." {
            ampm = Some(true);
        } else if tz_tok.is_none() {
            tz_tok = Some(p);
        }
    }
    let (h_s, m_s) = clock.split_once(':')?;
    let mut hour: i64 = h_s.parse().ok()?;
    let min: i64 = m_s.parse().ok()?;
    if !(0..60).contains(&min) {
        return None;
    }
    match ampm {
        Some(false) => {
            if !(1..=12).contains(&hour) { return None; }
            if hour == 12 { hour = 0; }
        }
        Some(true) => {
            if !(1..=12).contains(&hour) { return None; }
            if hour != 12 { hour += 12; }
        }
        None => {
            if !(0..24).contains(&hour) { return None; }
        }
    }
    let now_s = ctx.now_epoch.floor() as i64;
    let wall_epoch = if let Some(off) = tz_tok.and_then(fixed_tz_offset_s) {
        let days = (i128::from(now_s) + i128::from(off)).div_euclid(86_400) as i64;
        let mut t = days * 86_400 + hour * 3600 + min * 60 - off;
        if t > now_s + 60 {
            t -= 86_400;
        }
        t
    } else {
        let zone = tz_tok.and_then(tz_token_zone).unwrap_or_else(|| owner_zone(ctx));
        let (y, mo, d) = zone.date_at(now_s);
        let days = fleetd_infra::time::days_from_civil(y, mo, d);
        let mut t = zone.wall_to_utc(days * 86_400 + hour * 3600 + min * 60);
        if t > now_s + 60 {
            t = zone.wall_to_utc((days - 1) * 86_400 + hour * 3600 + min * 60);
        }
        t
    };
    Some(wall_epoch as f64)
}

/// Newest timestamp in this session's transcript tail when a reading tool checked `owner-decisions.jsonl`,
/// `owner-asks.jsonl`, `fleet decide`, or `fleet asks`. Uses the same warm-or-small tail read as `session_read`.
fn session_last_card_check(ctx: &LiveFactContext, deadline: Option<Instant>) -> Option<f64> {
    if deadline.is_some_and(|d| Instant::now() >= d) {
        return None;
    }
    let path = ctx
        .payload
        .get("agent_transcript_path")
        .or_else(|| ctx.payload.get("transcript_path"))
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())?;
    let tail = match crate::transcript_tail::read_tail_if_warm(Path::new(path), SESSION_SCAN_BYTES, &ctx.settings) {
        Some(tail) => tail,
        None => {
            let small = fs::symlink_metadata(path)
                .ok()
                .is_some_and(|m| m.is_file() && m.len() <= SESSION_COLD_MAX_BYTES);
            if !small {
                return None;
            }
            crate::transcript_tail::read_tail(Path::new(path), SESSION_SCAN_BYTES, &ctx.settings).ok()?
        }
    };
    let raw = tail.as_slice();
    let slice = if tail.truncated {
        raw.iter().position(|&b| b == b'\n').map_or(raw, |i| &raw[i + 1..])
    } else {
        raw
    };
    const CARD_MARKERS: [&str; 4] = ["owner-decisions.jsonl", "owner-asks.jsonl", "fleet decide", "fleet asks"];
    let text = String::from_utf8_lossy(slice);
    let mut latest: Option<f64> = None;
    for (idx, line) in text.lines().enumerate() {
        if idx & 63 == 0 && deadline.is_some_and(|d| Instant::now() >= d) {
            break;
        }
        if !CARD_MARKERS.iter().any(|m| line.contains(m)) {
            continue;
        }
        let Ok(row) = serde_json::from_str::<Value>(line) else { continue };
        let row_ts = row
            .get("timestamp")
            .or_else(|| row.get("ts"))
            .and_then(|v| match v {
                Value::String(s) => fleetd_infra::time::parse_ts_epoch(s),
                Value::Number(n) => n.as_f64().map(|x| if x > 1e12 { x / 1000.0 } else { x }),
                _ => None,
            });
        let Some(ts) = row_ts else { continue };
        let Some(blocks) = row.pointer("/message/content").and_then(Value::as_array) else { continue };
        let is_read = blocks.iter().any(|b| match b.get("type").and_then(Value::as_str) {
            Some("tool_use") => {
                let name = b.get("name").and_then(Value::as_str).unwrap_or("");
                !SPEAKING_TOOLS.contains(&name)
                    && b.get("input")
                        .map(Value::to_string)
                        .is_some_and(|s| CARD_MARKERS.iter().any(|m| s.contains(m)))
            }
            Some("tool_result") => b
                .get("content")
                .map(Value::to_string)
                .is_some_and(|s| CARD_MARKERS.iter().any(|m| s.contains(m))),
            _ => false,
        });
        if is_read {
            latest = Some(latest.map_or(ts, |prev| prev.max(ts)));
        }
    }
    latest
}

fn read_owner_cards(
    ctx: &LiveFactContext,
    subject: &str,
    object: Option<&str>,
    deadline: Instant,
) -> Result<Value, String> {
    let decisions = crate::settle::ownerask::oa_cards(&ctx.global_dir, "owner-decisions.jsonl");
    let asks = crate::settle::ownerask::oa_cards(&ctx.global_dir, "owner-asks.jsonl");
    if decisions.is_none() && asks.is_none() {
        return Ok(holds(None, "owner-decisions.jsonl and owner-asks.jsonl unread".into()));
    }
    struct CardHit {
        ledger: &'static str,
        kind: &'static str,
        id: String,
        who: String,
        status: String,
        title: String,
        latest_ts: f64,
        latest_str: String,
    }
    let collect = |only_open: bool, cutoff: Option<f64>| -> Option<CardHit> {
        let mut best: Option<CardHit> = None;
        for (ledger, kind, held) in [
            ("owner-decisions.jsonl", "decision", decisions.as_deref()),
            ("owner-asks.jsonl", "ask", asks.as_deref()),
        ] {
            let Some(map) = held else { continue };
            for (rid, row) in map {
                let Some(obj) = row.as_object() else { continue };
                let status = obj.get("status").and_then(Value::as_str).unwrap_or("").trim();
                if only_open {
                    if status != "open" { continue; }
                } else if status == "withdrawn" {
                    continue;
                }
                let mut latest_ts: Option<f64> = None;
                let mut latest_str = String::new();
                for cand in [
                    obj.get("ts").and_then(Value::as_str),
                    obj.get("last_updated").and_then(Value::as_str),
                    obj.get("verdict").and_then(|v| v.get("ts")).and_then(Value::as_str),
                ]
                .into_iter()
                .flatten()
                {
                    if let Some(ep) = fleetd_infra::time::parse_ts_epoch(cand) {
                        if latest_ts.is_none_or(|prev| ep >= prev) {
                            latest_ts = Some(ep);
                            latest_str = cand.to_string();
                        }
                    }
                }
                let Some(ts) = latest_ts else { continue };
                if let Some(cut) = cutoff {
                    if ts <= cut || ts > ctx.now_epoch + 300.0 {
                        continue;
                    }
                }
                if best.as_ref().is_none_or(|b| ts > b.latest_ts) {
                    let who = obj
                        .get("asker")
                        .or_else(|| obj.get("source"))
                        .and_then(Value::as_str)
                        .unwrap_or("")
                        .trim()
                        .to_string();
                    let raw_title = if kind == "decision" {
                        obj.get("title").and_then(Value::as_str).unwrap_or("")
                    } else {
                        obj.get("do")
                            .and_then(Value::as_str)
                            .filter(|s| !s.trim().is_empty())
                            .or_else(|| obj.get("ask").and_then(Value::as_str))
                            .unwrap_or("")
                    };
                    let title: String = raw_title
                        .split_whitespace()
                        .collect::<Vec<_>>()
                        .join(" ")
                        .chars()
                        .take(72)
                        .collect();
                    best = Some(CardHit {
                        ledger,
                        kind,
                        id: rid.clone(),
                        who,
                        status: status.to_string(),
                        title,
                        latest_ts: ts,
                        latest_str,
                    });
                }
            }
        }
        best
    };

    let format_hit = |h: CardHit, reason: &str| -> String {
        let by = if h.who.is_empty() { String::new() } else { format!("by {}, ", h.who) };
        let st = if h.status.is_empty() { String::new() } else { format!("{}, ", h.status) };
        let title = if h.title.is_empty() { String::new() } else { format!(": \"{}\"", h.title) };
        format!("{} has {reason} {} {} ({by}{st}{}{title})", h.ledger, h.kind, h.id, h.latest_str)
    };

    match subject {
        "open" => match collect(true, None) {
            Some(hit) => Ok(holds(Some(false), format_hit(hit, "open"))),
            None => Ok(holds(Some(true), "no open owner cards or asks".into())),
        },
        "since" => {
            if let Some(cut) = object.and_then(|o| parse_since_epoch(ctx, o)) {
                match collect(false, Some(cut)) {
                    Some(hit) => Ok(holds(Some(false), format_hit(hit, "newer"))),
                    None => Ok(holds(Some(true), format!("no owner card or ask newer than {}", object.unwrap_or("")))),
                }
            } else {
                let cut = session_last_card_check(ctx, Some(deadline))
                    .unwrap_or(ctx.now_epoch - RECENT_CARD_WINDOW_S);
                match collect(false, Some(cut)) {
                    Some(hit) => Ok(holds(Some(false), format_hit(hit, "newer"))),
                    None => Ok(holds(Some(true), "no newer owner card or ask".into())),
                }
            }
        }
        _ => {
            let last_check = session_last_card_check(ctx, Some(deadline));
            let cut = last_check.unwrap_or(ctx.now_epoch - RECENT_CARD_WINDOW_S);
            match collect(false, Some(cut)) {
                Some(hit) => Ok(holds(Some(false), format_hit(hit, "newer"))),
                None => Ok(holds(Some(true), "no newer owner card or ask".into())),
            }
        }
    }
}

/// The upper bound on the seat-facts file one `stuck` read reads (the publisher bounds it at 8 MiB; a seat's own row is
/// a fraction of that, and a reader that cannot bound what it reads is no reader).
const SEAT_FACTS_MAX_BYTES: u64 = 8 << 20;

/// The verdict age a verdict stamp in the FUTURE reads as (seconds). A stamp ahead of this process's clock is a clock
/// disagreement between the publisher's host and this one, not a fresh verdict: the publisher's own writer already
/// clamps `at` at 0 (`usagefold.rs` `write_seat_facts` reads `at.max(0.0)`), so a stamp below 0 never reaches here,
/// and a stamp above `now` is the only negative age a subtraction can produce. Clamping to 0 keeps that disagreement
/// from reading as an infinitely fresh verdict; the reading stays the word's own, since the seat did publish one.
const VERDICT_AGE_FLOOR_S: f64 = 0.0;

const STUCK_FRESH_S: f64 = 600.0;

fn read_stuck(ctx: &LiveFactContext, subject: &str) -> Result<Value, String> {
    let fresh_s = STUCK_FRESH_S;
    let path = ctx.global_dir.join(".state/rulehost/seat-facts.json");
    let bytes = match fleetd_infra::filecache::read_bounded(&path, SEAT_FACTS_MAX_BYTES) {
        Ok(bytes) => bytes,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
            return Ok(holds(None, format!("seat-facts.json is absent: the seats duty's last verdict is unread, so {subject} is unchecked")))
        }
        Err(err) => return Ok(holds(None, format!("seat-facts.json unreadable: {err}, so {subject} is unchecked"))),
    };
    let doc: Value = match fleetd_infra::json::decode(&bytes) {
        Ok(doc) => doc,
        Err(err) => return Ok(holds(None, format!("seat-facts.json invalid JSON: {err}, so {subject} is unchecked"))),
    };
    let seat = doc
        .get("seats")
        .and_then(Value::as_object)
        .and_then(|seats| seats.get(subject));
    let Some(seat) = seat else {
        return Ok(holds(None, format!("seat-facts.json holds no seat {subject}, so its last verdict is unread")));
    };
    let word = seat
        .get("live")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|w| !w.is_empty());
    let Some(word) = word else {
        return Ok(holds(None, format!("seat-facts.json gives {subject} no live verdict word, so its last verdict is unread")));
    };
    let at = doc.get("at").and_then(Value::as_f64).filter(|v| v.is_finite());
    let age = at.map(|at| (ctx.now_epoch - at).max(VERDICT_AGE_FLOOR_S));
    match age {
        Some(age) if age > fresh_s => Ok(holds(
            None,
            format!(
                "the seats duty's last verdict for {subject} ({word}) is {age:.0} s old, past state_claim.stuck_fresh_s {fresh_s:.0} s: unchecked"
            ),
        )),
        // The duty's own `Unknown` says it could not read the seat: no verdict either way, so the claim is unchecked
        // rather than guessed at — the same "rather than guessing" the staleness leg above already applies.
        Some(age) if word.eq_ignore_ascii_case(fleetd_seats::state::UNKNOWN) => Ok(holds(
            None,
            format!("the seats duty's last verdict for {subject} reads Unknown: it could not read the seat, so the claim is unchecked ({:.0} s old)", age),
        )),
        Some(age) => Ok(holds(
            Some(stuck_word_holds(word)),
            format!(
                "the seats duty's last computed verdict for {subject} reads {word} (seat-facts.json, {:.0} s old)",
                age
            ),
        )),
        None => Ok(holds(None, format!("seat-facts.json carries no `at` stamp, so {subject}'s last verdict is unchecked"))),
    }
}

/// Does a seats duty verdict word hold a "X is stuck" claim? Only a verdict that says the seat is WORKING reads the
/// claim's contrary: the duty computed a seat that is moving, so "stuck" is false and the rung refuses it. Every
/// other fresh verdict leaves the claim standing — `Stuck` itself confirms it, and a walled, idle, frozen, paused,
/// cut-off, asleep, gone or crashed state does not contradict it: this rung refuses only what the system reads
/// otherwise, and none of those words says the seat is working. (`Unknown` never reaches here: the caller reads it
/// UNREAD above.)
fn stuck_word_holds(word: &str) -> bool {
    !word.eq_ignore_ascii_case(fleetd_seats::state::WORKING)
}

/// Which of the selected release's tables names `subject`: rules (`rules/*.ts`), facts (`rules/host.d.ts`, for
/// `exists` only), settings (the embedded catalog when this process runs from the release, else the catalogs it
/// ships) or verbs (the `routes.json` it ships). These are the files scripts/stage-fleetd puts in a release; the
/// `ledger/` this read before is the source tree's and no release carries it, so every name read UNREAD. Ok(None)
/// only when every table was read and none names it; Err names the unread tables, so missing evidence is never "the
/// release holds no such thing".
fn tables_hold(
    root: &Path,
    subject: &str,
    include_facts: bool,
    deadline: Option<Instant>,
) -> Result<Option<&'static str>, String> {
    let mut unread: Vec<&str> = Vec::new();
    let stem = subject.replace('-', "_");
    if !root.join("rules").is_dir() {
        unread.push("rules/");
    } else if !stem.contains('/') && root.join("rules").join(format!("{stem}.ts")).is_file() {
        return Ok(Some("rule"));
    }
    if include_facts {
        match read_host_dts_fact_table(&root.join("rules/host.d.ts")) {
            Ok(section) if section.contains(&format!("\"{subject}\":")) => return Ok(Some("fact")),
            Ok(_) => {}
            Err(_) => unread.push("rules/host.d.ts"),
        }
    }
    let bound = running_release_root()
        .is_some_and(|running| fs::canonicalize(root).is_ok_and(|selected| selected == running));
    if bound && super::hooks_catalog().resolve_key(subject).is_some() {
        return Ok(Some("setting"));
    }
    let names = release_names(root, deadline).map_err(|()| "not read in time".to_string())?;
    if names.settings.as_ref().is_some_and(|keys| keys.contains(subject)) {
        return Ok(Some("setting"));
    }
    if names.settings.is_none() {
        unread.push("settings catalog");
    }
    match &names.verbs {
        Some(verbs) if verb_named(verbs, subject) => return Ok(Some("verb")),
        Some(_) => {}
        None => unread.push(ROUTES),
    }
    if unread.is_empty() { Ok(None) } else { Err(unread.join(", ")) }
}

const HOST_DTS_CACHE_CAP: usize = 16;
const HOST_DTS_MAX_BYTES: u64 = 2 << 20;

static HOST_DTS_CACHE: OnceLock<Mutex<StatCache<PathBuf, Arc<String>>>> = OnceLock::new();

fn host_dts_cache() -> &'static Mutex<StatCache<PathBuf, Arc<String>>> {
    HOST_DTS_CACHE.get_or_init(|| Mutex::new(StatCache::new(HOST_DTS_CACHE_CAP)))
}

fn settled_host_dts_stamp(meta: &fs::Metadata) -> Option<FileStamp> {
    if !meta.file_type().is_file() {
        return None;
    }
    let (stamp, settled) = meta_stamp(meta);
    settled.then_some(stamp)
}

pub(super) fn host_dts_census() -> Vec<fleetd_infra::heap::Reading> {
    use fleetd_infra::heap::{bytes_of, Reading};
    let Some(cache) = HOST_DTS_CACHE.get() else {
        return Vec::new();
    };
    vec![Reading::new(
        "hooks.state_claim.host_dts",
        "facts/state_claim.rs:HOST_DTS_CACHE",
        "HOST_DTS_CACHE_CAP",
    )
    .bound(HOST_DTS_CACHE_CAP)
    .read(cache, |r, held| {
        let bytes: usize = held.shallow_bytes()
            + held
                .iter()
                .map(|(p, _, s, _)| bytes_of(p) as usize + s.capacity() + 64)
                .sum::<usize>();
        r.entries(held.len()).bytes(bytes as u64)
    })]
}

/// Stat-cached extraction of `rules/host.d.ts`'s `interface FactTable` section so repeated
/// `state.read` probes skip re-reading ~60 KiB off disk when settled.
fn read_host_dts_fact_table(path: &Path) -> Result<Arc<String>, ()> {
    let pre_stamp = match fs::symlink_metadata(path) {
        Ok(m) if m.file_type().is_file() => settled_host_dts_stamp(&m),
        _ => return Err(()),
    };
    if let Some(stamp) = pre_stamp {
        if let Ok(mut guard) = host_dts_cache().lock() {
            if let Some(section) = guard.get_matching(path, &stamp) {
                return Ok(Arc::clone(section));
            }
        }
    }
    let (bytes, cut, meta) = fleetd_infra::fs::read_no_follow_meta(path, HOST_DTS_MAX_BYTES, false)
        .map_err(|_| ())?;
    if cut {
        return Err(());
    }
    let text = String::from_utf8(bytes).map_err(|_| ())?;
    let extracted = match text.find("interface FactTable") {
        Some(at) => {
            let section = &text[at..];
            let end = section.find("\n}\n").unwrap_or(section.len());
            section[..end].to_owned()
        }
        None => String::new(),
    };
    let arc = Arc::new(extracted);
    if let Some(stamp) = settled_host_dts_stamp(&meta) {
        if let Ok(mut guard) = host_dts_cache().lock() {
            guard.put(path.to_path_buf(), stamp, Arc::clone(&arc), 0);
        }
    }
    Ok(arc)
}

/// `subject` as a verb of the release's route table, matched on the words after the product name, at word boundaries in
/// either direction.
fn verb_named(verbs: &BTreeSet<String>, subject: &str) -> bool {
    let wanted = normalize_verb(subject);
    !wanted.is_empty() && verbs.iter().any(|verb| verb_prefix_match(verb, &wanted))
}

fn normalize_verb(text: &str) -> String {
    let mut s = text.trim().to_lowercase();
    for product in ["fleet ", "fab ", "fleetd "] {
        if let Some(rest) = s.strip_prefix(product) {
            s = rest.to_string();
            break;
        }
    }
    s.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// `a` names `b` or a word-boundary prefix of it, either direction (`chat post` ~ `fleet chat post`).
fn verb_prefix_match(a: &str, b: &str) -> bool {
    a == b
        || a.strip_prefix(b).is_some_and(|r| r.starts_with(' '))
        || b.strip_prefix(a).is_some_and(|r| r.starts_with(' '))
}

/// The route table a release ships at its root (scripts/stage-fleetd): its verbs, their aliases, and the retired ones,
/// which still name a thing that existed.
const ROUTES: &str = "routes.json";
const ROUTE_TABLES: [&str; 5] = ["routes", "aliases", "wraps", "not_yet", "retired"];
/// The settings catalogs a release ships.
const CATALOGS: [&str; 2] = ["fleetd/defaults.json", "fleetd/fab-defaults.json"];
const CATALOG_TABLES: [&str; 2] = ["keys", "retired"];

/// What a release's shipped tables name; None is a table that did not read.
#[derive(Default)]
struct ReleaseNames {
    verbs: Option<BTreeSet<String>>,
    settings: Option<BTreeSet<String>>,
}

type NamesSig = Vec<Option<(u64, Option<SystemTime>)>>;
type NamesCache = BTreeMap<PathBuf, (NamesSig, Arc<ReleaseNames>)>;
const NAMES_CACHE_MAX: usize = 16;

/// Each release's names, held until one of its table files' stat moves.
static NAMES_CACHE: OnceLock<Mutex<NamesCache>> = OnceLock::new();

fn names_size(held: &NamesCache) -> (usize, usize) {
    let sets = || held.values().flat_map(|(_, names)| [&names.verbs, &names.settings]).flatten().flatten();
    (sets().count(), sets().map(|name| name.capacity() + std::mem::size_of::<String>()).sum())
}

/// The state-claim rung's held release names.
pub(crate) fn census() -> Vec<fleetd_infra::heap::Reading> {
    let reading = fleetd_infra::heap::Reading::new("hooks.state_claim.release_names", "facts/state_claim.rs:NAMES_CACHE", "NAMES_CACHE_MAX")
        .bound(NAMES_CACHE_MAX);
    let Some(cache) = NAMES_CACHE.get() else { return vec![reading.bytes(0)] };
    vec![reading
        .read(cache, |r, held| {
            let (_, bytes) = names_size(held);
            r.entries(held.len()).bytes(bytes as u64)
        })]
}

/// The names in `tables` of one shipped JSON file: an object's keys, or a list's strings.
fn table_names(path: &Path, tables: &[&str]) -> Option<BTreeSet<String>> {
    let doc: Value = fleetd_infra::json::decode(&fleetd_infra::fs::read_regular(path).ok()?).ok()?;
    let mut out = BTreeSet::new();
    for table in tables {
        match doc.get(*table) {
            Some(Value::Object(rows)) => out.extend(rows.keys().cloned()),
            Some(Value::Array(rows)) => out.extend(rows.iter().filter_map(Value::as_str).map(str::to_string)),
            _ => {}
        }
    }
    (!out.is_empty()).then_some(out)
}

fn release_names(root: &Path, deadline: Option<Instant>) -> Result<Arc<ReleaseNames>, ()> {
    let files = [ROUTES, CATALOGS[0], CATALOGS[1]].map(|name| root.join(name));
    let sig: NamesSig = files.iter().map(|f| fs::metadata(f).ok().map(|m| (m.len(), m.modified().ok()))).collect();
    let key = fs::canonicalize(root).unwrap_or_else(|_| root.to_path_buf());
    let cache = NAMES_CACHE.get_or_init(Default::default);
    if let Some((held, names)) = cache.lock().unwrap_or_else(|e| e.into_inner()).get(&key) {
        if *held == sig { return Ok(Arc::clone(names)); }
    }
    if deadline.is_some_and(|d| Instant::now() >= d) { return Err(()); }
    let verbs = table_names(&files[0], &ROUTE_TABLES).map(|rows| rows.iter().map(|verb| normalize_verb(verb)).collect());
    // Both catalogs or neither: a key missing from half the settings is not known to be missing.
    let settings = table_names(&files[1], &CATALOG_TABLES).zip(table_names(&files[2], &CATALOG_TABLES)).map(|(mut fleet, fab)| {
        fleet.extend(fab);
        fleet
    });
    let names = Arc::new(ReleaseNames { verbs, settings });
    let mut guard = cache.lock().unwrap_or_else(|e| e.into_inner());
    if guard.len() >= NAMES_CACHE_MAX && !guard.contains_key(&key) { guard.clear(); }
    guard.insert(key, (sig, Arc::clone(&names)));
    Ok(names)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    #[test]
    fn verb_names_match_at_word_boundaries() {
        assert!(verb_prefix_match("chat post", "chat post"));
        assert!(verb_prefix_match("chat post fleet", "chat post"));
        assert!(verb_prefix_match("chat", "chat post"));
        assert!(!verb_prefix_match("chat", "chatroom"));
        assert!(!verb_prefix_match("post", "chat post"));
        assert_eq!(normalize_verb("  Fleet   Chat  POST "), "chat post");
        assert_eq!(normalize_verb("fab release follow"), "release follow");
    }

    #[test]
    fn call_deadline_headroom_scales_above_50ms_and_stays_bounded() {
        // 1050 ms remaining scales headroom to 262.5 ms (well above the old 50 ms cap).
        let mid = call_deadline_headroom_ms(1050.0, &BTreeMap::new());
        assert!(mid > 50.0 && mid <= 300.0, "expected 50 < headroom <= 300 for 1050ms, got {mid}");
        assert!((mid - 262.5).abs() < 1e-6, "got {mid}");

        // Large production budgets (5-10 s) stay capped at 300 ms so read_budget_ms (400 ms) governs.
        for large in [1200.0, 5000.0, 10_000.0] {
            let h = call_deadline_headroom_ms(large, &BTreeMap::new());
            assert!(h <= 300.0, "expected headroom <= 300ms for {large}ms, got {h}");
            assert!((h - 300.0).abs() < 1e-6, "got {h}");
            assert!(((400.0_f64).min(large - h) - 400.0).abs() < 1e-6, "read_budget_ms must still govern at {large}ms");
        }

        // Tight deadlines (<= 40 ms) floor headroom at 40 ms so read_state skips spawning a child.
        for tight in [0.0, 20.0, 40.0] {
            let h = call_deadline_headroom_ms(tight, &BTreeMap::new());
            assert!((h - 40.0).abs() < 1e-6, "got {h}");
            assert!(tight - h <= 0.0, "left_ms <= 40 must leave no spawn budget");
        }

        // End-to-end check: a call deadline with <= 40 ms left returns "not read in time" immediately.
        let home = scratch("tight-headroom");
        let ctx = ctx_at(&home, None).with_deadline(Some(Instant::now() + Duration::from_millis(30)));
        let ans = read_state(&ctx, &ctx.state_read_first, &json!({"read": "landed", "subject": "d4297ee494"})).unwrap();
        assert_eq!(ans["holds"], Value::Null, "{ans}");
        assert_eq!(ans["source"], json!("not read in time"), "{ans}");
        let _ = fs::remove_dir_all(&home);
    }

    #[test]
    fn a_named_repository_is_read_first_and_an_unknown_sha_says_nothing() {
        let home = scratch("named-repo");
        let named = home.join("clockdag-protocol");
        fs::create_dir_all(&named).unwrap();
        let init = |at: &Path| {
            fs::create_dir_all(at).unwrap();
            let out = std::process::Command::new("git")
                .arg("-C").arg(at)
                .args(["-c", "user.name=t", "-c", "user.email=t@t", "init", "-q", "-b", "main"])
                .env("GIT_CONFIG_GLOBAL", "/dev/null")
                .output()
                .unwrap();
            assert!(out.status.success(), "git init {}: {}", at.display(), String::from_utf8_lossy(&out.stderr));
        };
        init(&home);
        init(&named);
        let sha = |at: &Path| {
            let out = std::process::Command::new("git")
                .arg("-C").arg(at)
                .args(["-c", "user.name=t", "-c", "user.email=t@t", "commit", "-q", "--allow-empty", "-m", "one"])
                .env("GIT_CONFIG_GLOBAL", "/dev/null")
                .output()
                .unwrap();
            assert!(out.status.success(), "git commit {}: {}", at.display(), String::from_utf8_lossy(&out.stderr));
            String::from_utf8_lossy(&std::process::Command::new("git").arg("-C").arg(at).args(["rev-parse", "HEAD"]).output().unwrap().stdout).trim().to_string()
        };
        let only_named = sha(&named);
        let out = std::process::Command::new("git")
            .arg("-C").arg(&named)
            .args(["remote", "add", "origin", "/fixture/origin.git"])
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .output()
            .unwrap();
        assert!(out.status.success(), "git remote add: {}", String::from_utf8_lossy(&out.stderr));
        let out = std::process::Command::new("git")
            .arg("-C").arg(&named)
            .args(["update-ref", "refs/remotes/origin/main", "HEAD"])
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .output()
            .unwrap();
        assert!(out.status.success(), "git update-ref: {}", String::from_utf8_lossy(&out.stderr));

        let ctx = ctx_at(&home, None);
        // Both arms: the sha of the named repository reads true THERE, and the source names that folder.
        let ans = read_landed(&ctx, &only_named, &[named.to_str().unwrap()], Instant::now() + Duration::from_secs(5)).unwrap();
        assert_eq!(ans["holds"], json!(true), "{ans} {}", ans["source"]);
        assert!(ans["source"].as_str().unwrap().contains(named.to_str().unwrap()), "{ans}");
        // A commit no folder knows: passed over in silence, never accused at the home.
        let unknown = "4d395603f2";
        let ans = read_landed(&ctx, unknown, &[], Instant::now() + Duration::from_secs(5)).unwrap();
        assert_eq!(ans["holds"], Value::Null, "{ans}");
        assert_eq!(ans["source"], json!(""), "{ans}");
        let _ = fs::remove_dir_all(&home);
    }

    #[test]
    fn sha_like_bounds() {
        assert!(sha_like("d4297ee494"));
        assert!(sha_like(&"a".repeat(40)));
        assert!(!sha_like("abcdef"));
        assert!(!sha_like(&"a".repeat(41)));
        assert!(!sha_like("state-claim"));
        assert!(!sha_like("task/23148"));
    }

    fn ctx_at(cwd: &Path, release: Option<&Path>) -> LiveFactContext {
        let mut payload = serde_json::Map::new();
        payload.insert("cwd".into(), json!(cwd.to_string_lossy()));
        let mut environ = std::collections::BTreeMap::new();
        if let Some(r) = release {
            environ.insert("FLEET_RELEASE_ROOT".to_string(), r.to_string_lossy().into_owned());
        }
        let scalars = super::super::Scalars::from_payload_with_seat(crate::Event::PreToolUse, &payload, None);
        LiveFactContext::new(cwd.join("global"), cwd.join("state"), scalars, payload, environ,
            BTreeMap::new(), super::super::FactCaps::default(), None)
    }

    fn git(at: &Path, args: &[&str]) -> String {
        let out = std::process::Command::new("git").arg("-C").arg(at)
            .args(["-c", "user.name=t", "-c", "user.email=t@t", "-c", "commit.gpgsign=false"]).args(args)
            .env("GIT_CONFIG_GLOBAL", "/dev/null").output().unwrap();
        assert!(out.status.success(), "git {args:?}: {}", String::from_utf8_lossy(&out.stderr));
        String::from_utf8_lossy(&out.stdout).trim().to_string()
    }

    fn soon() -> Instant {
        Instant::now() + Duration::from_secs(3)
    }

    fn scratch(label: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("state-claim-{label}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    /// The landed reader reads git itself: on origin/main holds, off it does not, an unknown object is unread.
    #[test]
    fn landed_reads_the_shared_checkouts_origin_main() {
        let repo = scratch("landed");
        git(&repo, &["init", "-q"]);
        git(&repo, &["commit", "-q", "--allow-empty", "-m", "a"]);
        let on = git(&repo, &["rev-parse", "HEAD"]);
        git(&repo, &["remote", "add", "origin", "."]);
        git(&repo, &["update-ref", "refs/remotes/origin/main", &on]);
        git(&repo, &["commit", "-q", "--allow-empty", "-m", "b"]);
        let off = git(&repo, &["rev-parse", "HEAD"]);
        let ctx = ctx_at(&repo, None);
        assert_eq!(read_landed(&ctx, &on, &[], soon()).unwrap()["holds"], json!(true));
        assert_eq!(read_landed(&ctx, &off, &[], soon()).unwrap()["holds"], json!(false));
        assert_eq!(read_landed(&ctx, "deadbeefdeadbeef", &[], soon()).unwrap()["holds"], Value::Null);
        let _ = fs::remove_dir_all(&repo);
    }

    #[test]
    fn landed_uses_only_the_configured_main_and_never_a_leftover_tracking_ref() {
        let repo = scratch("landed-remote");
        git(&repo, &["init", "-q", "-b", "main"]);
        git(&repo, &["commit", "-q", "--allow-empty", "-m", "old"]);
        git(&repo, &["update-ref", "refs/remotes/origin/main", "HEAD"]);
        git(&repo, &["commit", "-q", "--allow-empty", "-m", "landed"]);
        let tip = git(&repo, &["rev-parse", "HEAD"]);
        let ctx = ctx_at(&repo, None);
        let landed = || read_landed(&ctx, &tip, &[], soon()).unwrap();
        // No configured remote: neither local main nor an orphaned tracking ref is evidence.
        assert_eq!(landed()["holds"], Value::Null);
        git(&repo, &["remote", "add", "github", "."]);
        git(&repo, &["tag", "github/main", "HEAD~"]);
        assert_eq!(landed()["holds"], Value::Null);
        git(&repo, &["update-ref", "refs/remotes/github/main", &tip]);
        let answer = landed();
        assert_eq!(answer["holds"], json!(true), "{answer}");
        assert!(answer["source"].as_str().unwrap().contains("github/main"));
        // With two configured remotes, main's own upstream wins, even over a configured origin.
        git(&repo, &["remote", "add", "origin", "."]);
        git(&repo, &["branch", "--set-upstream-to=refs/remotes/github/main", "main"]);
        assert_eq!(landed()["holds"], json!(true));
        git(&repo, &["config", "branch.main.remote", "missing"]);
        assert_eq!(landed()["holds"], Value::Null);
        let _ = fs::remove_dir_all(&repo);
    }

    /// The claim's own path names the registered checkout the read runs in.
    #[test]
    fn landed_reads_in_the_checkout_the_claims_paths_name() {
        let home = scratch("paths");
        let repo = home.join("proj");
        fs::create_dir_all(repo.join("src")).unwrap();
        git(&repo, &["init", "-q"]);
        fs::write(repo.join("src/lib.rs"), "").unwrap();
        git(&repo, &["add", "src/lib.rs"]);
        git(&repo, &["commit", "-q", "-m", "a"]);
        let on = git(&repo, &["rev-parse", "HEAD"]);
        git(&repo, &["remote", "add", "origin", "."]);
        git(&repo, &["update-ref", "refs/remotes/origin/main", &on]);
        git(&repo, &["commit", "-q", "--allow-empty", "-m", "b"]);
        let off = git(&repo, &["rev-parse", "HEAD"]);
        let away = home.join("not-a-checkout");
        fs::create_dir_all(away.join("global")).unwrap();
        let registry = json!({"version": 1, "projects": {"proj": {"path": repo.to_string_lossy(), "kind": "git", "status": "active"}}});
        fs::write(away.join("global/registry.json"), registry.to_string()).unwrap();
        let ctx = ctx_at(&away, None);
        let blind = read_landed(&ctx, &on, &[], soon()).unwrap();
        assert_eq!(blind["holds"], Value::Null, "{blind}");
        assert!(blind["source"].as_str().unwrap().contains("no shared checkout"), "{blind}");
        let read = read_landed(&ctx, &on, &["src/lib.rs"], soon()).unwrap();
        assert_eq!(read["holds"], json!(true), "{read}");
        assert!(read["source"].as_str().unwrap().contains("(in "), "{read}");
        assert_eq!(read_landed(&ctx, &off, &["src/lib.rs"], soon()).unwrap()["holds"], json!(false));
        // An absolute path names its own repository, registered or not.
        let abs = repo.join("src/lib.rs");
        assert_eq!(read_landed(&ctx, &on, &[abs.to_str().unwrap()], soon()).unwrap()["holds"], json!(true));
        // A path no registered checkout holds is no checkout: unread, never a conviction.
        assert_eq!(read_landed(&ctx, &on, &["nowhere/x.rs"], soon()).unwrap()["holds"], Value::Null);
        let _ = fs::remove_dir_all(&home);
    }

    /// An unread claim whose target this session's own tool calls read says so (`session`); a brief naming it, or the
    /// asking call's own tool_use, is no reading.
    #[test]
    fn an_unread_claim_names_what_the_session_read() {
        let home = scratch("session");
        let transcript = home.join("t.jsonl");
        let line = |v: Value| v.to_string() + "\n";
        let brief = json!({"type": "assistant", "message": {"content": [{"type": "tool_use", "id": "t-brief", "name": "Agent", "input": {"prompt": "0e55cf876 is in the live release"}}]}});
        let own = json!({"type": "assistant", "message": {"content": [{"type": "tool_use", "id": "t-own", "name": "Bash", "input": {"command": "echo 0e55cf876"}}]}});
        fs::write(&transcript, line(brief.clone()) + &line(own.clone())).unwrap();
        let mut payload = serde_json::Map::new();
        payload.insert("cwd".into(), json!(home.to_string_lossy()));
        payload.insert("transcript_path".into(), json!(transcript.to_string_lossy()));
        payload.insert("tool_use_id".into(), json!("t-own"));
        let scalars = super::super::Scalars::from_payload_with_seat(crate::Event::PreToolUse, &payload, payload.get("seat").and_then(serde_json::Value::as_str).filter(|s| !s.is_empty()));
        let ctx = LiveFactContext::new(home.join("global"), home.join("state"), scalars, payload, BTreeMap::new(),
            BTreeMap::new(), super::super::FactCaps::default(), None);
        let unread = || holds(None, "git merge-base unreadable: no shared checkout".into());
        assert!(with_session(&ctx, unread(), "0e55cf876", &[]).get("session").is_none(), "a brief and the call's own tool_use read nothing");
        let read = json!({"type": "assistant", "message": {"content": [{"type": "tool_use", "id": "t-read", "name": "REPL", "input": {"code": "git show origin/main:rust/crates/x/src/lib.rs"}}]}});
        let result = json!({"type": "user", "message": {"content": [{"type": "tool_result", "tool_use_id": "t-log", "content": "0e55cf876 feat: team verbs"}]}});
        fs::write(&transcript, line(brief) + &line(read) + &line(own)).unwrap();
        assert_eq!(with_session(&ctx, unread(), "0e55cf876", &["rust/crates/x/src/lib.rs"])["session"], json!("rust/crates/x/src/lib.rs"));
        fs::write(&transcript, line(result)).unwrap();
        assert_eq!(with_session(&ctx, unread(), "0e55cf876", &[])["session"], json!("0e55cf876"));
        // An answer that read the system, or ran out of time, is never touched.
        assert!(with_session(&ctx, holds(Some(false), "x".into()), "0e55cf876", &[]).get("session").is_none());
        assert!(with_session(&ctx, holds(None, "not read in time".into()), "0e55cf876", &[]).get("session").is_none());
        let _ = fs::remove_dir_all(&home);
    }

    /// An unread claim does not spend transcript I/O in `with_session` once the read deadline or act budget is spent.
    #[test]
    fn with_session_respects_expired_read_deadline() {
        let home = scratch("session-deadline");
        let transcript = home.join("t.jsonl");
        let result = json!({"type": "user", "message": {"content": [{"type": "tool_result", "tool_use_id": "t-log", "content": "0e55cf876 feat: team verbs"}]}});
        fs::write(&transcript, result.to_string() + "\n").unwrap();
        let mut payload = serde_json::Map::new();
        payload.insert("cwd".into(), json!(home.to_string_lossy()));
        payload.insert("transcript_path".into(), json!(transcript.to_string_lossy()));
        let scalars = super::super::Scalars::from_payload_with_seat(crate::Event::PreToolUse, &payload, payload.get("seat").and_then(serde_json::Value::as_str).filter(|s| !s.is_empty()));
        let expired = Instant::now().checked_sub(Duration::from_millis(10)).unwrap_or_else(Instant::now);
        let ctx_deadline = LiveFactContext::new(
            home.join("global"),
            home.join("state"),
            scalars.clone(),
            payload.clone(),
            BTreeMap::new(),
            BTreeMap::new(),
            super::super::FactCaps::default(),
            None,
        ).with_deadline(Some(expired));
        let unread = || holds(None, "git merge-base unreadable: no shared checkout".into());
        assert!(
            with_session(&ctx_deadline, unread(), "0e55cf876", &[]).get("session").is_none(),
            "expired call deadline must skip transcript scan in with_session"
        );
        let ctx_budget = LiveFactContext::new(
            home.join("global"),
            home.join("state"),
            scalars,
            payload,
            BTreeMap::new(),
            BTreeMap::from([("state_claim.read_budget_ms".to_string(), json!(0))]),
            super::super::FactCaps::default(),
            None,
        );
        *ctx_budget.state_read_first.lock().unwrap() = Some(expired);
        assert!(
            with_session(&ctx_budget, unread(), "0e55cf876", &[]).get("session").is_none(),
            "spent state_claim.read_budget_ms must skip transcript scan in with_session"
        );
        let _ = fs::remove_dir_all(&home);
    }

    fn synthetic_release(root: &Path) {
        fs::create_dir_all(root.join("rules")).unwrap();
        fs::create_dir_all(root.join("bin")).unwrap();
        fs::write(root.join("rules/synthetic_rule.ts"), "").unwrap();
        fs::write(root.join("rules/host.d.ts"), "export interface FactTable {\n  \"synthetic.fact\": x;\n}\n").unwrap();
    }

    /// The tables scripts/stage-fleetd ships beside rules/, and no `ledger/`.
    fn ship_tables(root: &Path, setting: &str) {
        fs::create_dir_all(root.join("fleetd")).unwrap();
        fs::write(root.join(ROUTES), r#"{"routes":{"fleet synthetic verb":"new"},"retired":{"fab old-verb":{}}}"#).unwrap();
        fs::write(root.join(CATALOGS[0]), json!({"keys": {setting: {}}}).to_string()).unwrap();
        fs::write(root.join(CATALOGS[1]), r#"{"keys":{"synthetic.fab_key":{}},"retired":["synthetic.gone"]}"#).unwrap();
    }

    /// The live release's own shape, as staged: every name reads, and one no table holds reads as absent, not UNREAD.
    #[test]
    fn a_command_form_the_release_does_not_ship_is_refused_by_name() {
        let fixture = scratch("command-form-refusal");
        let rel = fixture.join("synthetic-release");
        synthetic_release(&rel);
        ship_tables(&rel, "synthetic.shipped_only");
        let ctx = ctx_at(&fixture, Some(&rel));
        for subject in ["fleet chat waiter", "fleet chat wait", "fleet synthetic verb"] {
            let got = read_live(&ctx, subject, &[], soon()).unwrap();
            let source = got["source"].as_str().unwrap_or("");
            if subject == "fleet synthetic verb" {
                assert_eq!(got["holds"], json!(true), "{subject}: {got}");
                assert!(source.contains(subject), "{subject}: {got}");
            } else {
                assert_eq!(got["holds"], json!(false), "{subject}: {got}");
                assert!(
                    source.contains(&format!("holds no rule, verb or setting {subject}")),
                    "{subject}: {got}"
                );
            }
        }
        let _ = fs::remove_dir_all(&fixture);
    }

    #[test]
    fn a_staged_release_answers_verbs_and_settings_without_a_ledger() {
        let fixture = scratch("shipped-tables");
        let rel = fixture.join("synthetic-release");
        synthetic_release(&rel);
        ship_tables(&rel, "synthetic.shipped_only");
        assert!(!rel.join("ledger").exists());
        let ctx = ctx_at(&fixture, Some(&rel));
        for (subject, want) in [
            ("fleet synthetic verb", true), ("fab old-verb", true), ("synthetic.fab_key", true), ("synthetic.gone", true),
            ("synthetic.shipped_only", true), ("synthetic-rule", true), ("never-shipped", false),
        ] {
            let got = read_exists(&ctx, subject, None).unwrap();
            assert_eq!(got["holds"], json!(want), "{subject}: {got}");
        }
        // The files a real release is staged from parse into both tables.
        let repo = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../..");
        let verbs = table_names(&repo.join("go/kept-client/routes.json"), &ROUTE_TABLES).unwrap();
        assert!(verbs.contains("fleet chat react"), "{} verbs", verbs.len());
        for file in ["shipped_fleet.json", "shipped_fab.json"] {
            let keys = table_names(&repo.join("rust/crates/fleetd-store/src/settings").join(file), &CATALOG_TABLES).unwrap();
            assert!(keys.len() > 100, "{file}: {} keys", keys.len());
        }
        let _ = fs::remove_dir_all(fixture);
    }

    fn assert_setting(ctx: &LiveFactContext, subject: &str, expected: Option<bool>) {
        let exists = read_exists(ctx, subject, None).unwrap();
        let live = read_live(ctx, subject, &[], soon()).unwrap();
        for answer in [&exists, &live] {
            assert_eq!(answer["holds"], json!(expected), "{subject}: {answer}");
        }
        if expected == Some(true) {
            assert!(exists["source"].as_str().unwrap().starts_with("setting table:"), "{exists}");
            assert!(live["source"].as_str().unwrap().ends_with("(setting)"), "{live}");
        }
    }

    #[test]
    fn unbound_release_keeps_direct_rule_and_fact_evidence_but_missing_tables_are_unread() {
        let fixture = scratch("synthetic-unbound");
        let rel = fixture.join("synthetic-release");
        synthetic_release(&rel);
        let ctx = ctx_at(&fixture, Some(&rel));
        assert_eq!(read_exists(&ctx, "synthetic-rule", None).unwrap()["holds"], json!(true));
        assert_eq!(read_live(&ctx, "synthetic-rule", &[], soon()).unwrap()["holds"], json!(true));
        assert_eq!(read_exists(&ctx, "synthetic.fact", None).unwrap()["holds"], json!(true));
        assert_eq!(read_live(&ctx, "synthetic.fact", &[], soon()).unwrap()["holds"], Value::Null);
        assert_eq!(read_exists(&ctx, "synthetic verb", None).unwrap()["holds"], Value::Null);
        assert_setting(&ctx, "state_claim.enabled", None);
        let _ = fs::remove_dir_all(fixture);
    }

    #[test]
    fn setting_evidence_follows_the_physical_release() {
        const FIXTURE: &str = "STATE_CLAIM_SYNTHETIC_PACKAGED_FIXTURE";
        if let Some(fixture) = std::env::var_os(FIXTURE) {
            let fixture = PathBuf::from(fixture);
            let same_root_alias = fixture.join("synthetic-release-alias");
            let other_with_tables = fixture.join("with-tables/releases/synthetic-other");
            let different_name = fixture.join("no-tables/releases/synthetic-other");
            let same_name = fixture.join("no-tables/releases/synthetic-release");
            assert_setting(&ctx_at(&fixture, None), "state_claim.enabled", Some(true));
            assert_setting(&ctx_at(&fixture, Some(&same_root_alias)), "state_claim.enabled", Some(true));
            assert_setting(&ctx_at(&fixture, Some(&other_with_tables)), "synthetic.shipped_only", Some(true));
            for other in [&different_name, &same_name] {
                assert_setting(&ctx_at(&fixture, Some(other)), "state_claim.enabled", None);
            }
            return;
        }

        // Run a copy of just this test in a labeled synthetic package, so /proc/self/exe is real evidence.
        let fixture = scratch("synthetic-packaged");
        let running = fixture.join("running/releases-staging/synthetic-release");
        let with_tables = fixture.join("with-tables/releases/synthetic-other");
        for rel in [
            &running,
            &with_tables,
            &fixture.join("no-tables/releases/synthetic-other"),
            &fixture.join("no-tables/releases/synthetic-release"),
        ] {
            synthetic_release(rel);
        }
        std::os::unix::fs::symlink(&running, fixture.join("synthetic-release-alias")).unwrap();
        ship_tables(&with_tables, "synthetic.shipped_only");
        let exe = running.join("bin/synthetic-test");
        let current = std::env::current_exe().unwrap();
        if fs::hard_link(&current, &exe).is_err() {
            fs::copy(&current, &exe).unwrap();
        }
        let exact = concat!(module_path!(), "::setting_evidence_follows_the_physical_release").trim_start_matches("fleetd_hooks::");
        let mut attempts = 0usize;
        let result = loop {
            match std::process::Command::new(&exe).args(["--exact", exact]).env(FIXTURE, &fixture).output() {
                Ok(out) => break out,
                Err(err) if (err.kind() == std::io::ErrorKind::ExecutableFileBusy || err.raw_os_error() == Some(26)) && attempts < 200 => {
                    attempts += 1;
                    std::thread::sleep(Duration::from_millis(10));
                }
                Err(err) => panic!("spawn synthetic test exe failed after {attempts} retries: {err}"),
            }
        };
        let _ = fs::remove_dir_all(fixture);
        let stdout = String::from_utf8_lossy(&result.stdout);
        assert!(result.status.success() && stdout.contains("1 passed"), "{stdout}\n{}", String::from_utf8_lossy(&result.stderr));
    }

    #[test]
    fn bound_release_missing_fab_catalog_marks_settings_catalog_unread() {
        const FIXTURE: &str = "STATE_CLAIM_BOUND_MISSING_FAB_CATALOG_FIXTURE";
        if let Some(fixture) = std::env::var_os(FIXTURE) {
            let fixture = PathBuf::from(fixture);
            let running = fixture.join("running/releases-staging/synthetic-release");
            // Fleet keys in hooks_catalog() still resolve as present on a bound release.
            assert_eq!(tables_hold(&running, "state_claim.enabled", true, None), Ok(Some("setting")));
            // Fab keys omitted by hooks_catalog() MUST report settings catalog unread when fab-defaults.json is absent,
            // never Ok(None) (which would let a false "work.spare_rooms does not exist" claim pass).
            assert_eq!(
                tables_hold(&running, "work.spare_rooms", true, None),
                Err("settings catalog".to_string()),
                "bound release missing fab-defaults.json must mark settings catalog unread"
            );
            let got = read_exists(&ctx_at(&fixture, None), "work.spare_rooms", None).unwrap();
            assert_eq!(got["holds"], Value::Null, "{got}");
            assert!(got["source"].as_str().unwrap_or("").contains("settings catalog"), "{got}");
            return;
        }

        let fixture = scratch("bound-missing-fab");
        let running = fixture.join("running/releases-staging/synthetic-release");
        synthetic_release(&running);
        fs::create_dir_all(running.join("fleetd")).unwrap();
        fs::write(running.join(ROUTES), r#"{"routes":{"fleet chat post":"new"}}"#).unwrap();
        fs::write(running.join(CATALOGS[0]), r#"{"keys":{"state_claim.enabled":{}}}"#).unwrap();
        // Deliberately omit CATALOGS[1] (`fleetd/fab-defaults.json`).
        let exe = running.join("bin/synthetic-test");
        let current = std::env::current_exe().unwrap();
        if fs::hard_link(&current, &exe).is_err() {
            fs::copy(&current, &exe).unwrap();
        }
        let exact = concat!(module_path!(), "::bound_release_missing_fab_catalog_marks_settings_catalog_unread")
            .trim_start_matches("fleetd_hooks::");
        let mut attempts = 0usize;
        // busy-loop-allow: retry transient ETXTBSY if a sibling test thread forked while copying exe
        let result = loop {
            match std::process::Command::new(&exe).args(["--exact", exact]).env(FIXTURE, &fixture).output() {
                Ok(out) => break out,
                Err(err) if (err.kind() == std::io::ErrorKind::ExecutableFileBusy || err.raw_os_error() == Some(26)) && attempts < 200 => {
                    attempts += 1;
                    std::thread::yield_now();
                }
                Err(err) => panic!("spawn synthetic test exe failed after {attempts} retries: {err}"),
            }
        };
        let _ = fs::remove_dir_all(fixture);
        let stdout = String::from_utf8_lossy(&result.stdout);
        assert!(result.status.success() && stdout.contains("1 passed"), "{stdout}\n{}", String::from_utf8_lossy(&result.stderr));
    }

    fn thread_rchar() -> Option<u64> {
        let text = fs::read_to_string("/proc/thread-self/io").ok()?;
        text.lines()
            .find_map(|l| l.strip_prefix("rchar:"))
            .and_then(|v| v.trim().parse::<u64>().ok())
    }

    /// A `LiveFactContext` over `global`/`state` bound to one warm resident task fold (`Tasks::open` + `open_rows`),
    /// as fleetd-front binds it at startup. Shared by the assigned/ledger-goal fold test and the unfolded-view test.
    fn ctx_with_warm_tasks(fixture: &Path, global: &Path, seat: &str) -> LiveFactContext {
        let tasks = Arc::new(fleetd_tasks::Tasks::open(global));
        let _ = tasks.open_rows().unwrap();
        let holder = Arc::new(OnceLock::new());
        let _ = holder.set(Arc::clone(&tasks));
        let payload = serde_json::Map::new();
        let scalars = super::super::Scalars::from_payload_with_seat(crate::Event::PreToolUse, &payload, Some(seat));
        LiveFactContext::new(
            global.to_path_buf(),
            fixture.join("state"),
            scalars,
            payload,
            BTreeMap::new(),
            BTreeMap::new(),
            super::super::FactCaps::default(),
            None,
        )
        .with_tasks(holder)
    }

    fn seed_big_follow(dir: &Path) {
        fs::create_dir_all(dir).unwrap();
        let pad = "p".repeat(3800);
        let mut out = String::with_capacity(7 << 20);
        for i in 0..1700u32 {
            let row = json!({
                "id": format!("task/{i}"),
                "kind": "task",
                "ev": "add",
                "state": "done",
                "owner": "seat-old",
                "title": format!("closed row {i}"),
                "pad": pad,
            });
            out.push_str(&row.to_string());
            out.push('\n');
        }
        out.push_str(&json!({
            "id": "task/9001",
            "kind": "task",
            "ev": "add",
            "state": "open",
            "owner": "seat-alpha",
            "priority": "P0",
            "title": "active row",
            "ts": "2026-12-15T08:00:00Z",
        }).to_string());
        out.push('\n');
        out.push_str(&json!({
            "id": "goal/9002",
            "kind": "goal",
            "ev": "add",
            "state": "open",
            "owner": "seat-alpha",
            "priority": "P0",
            "title": "resident follow goal",
            "ts": "2026-12-15T08:01:00Z",
        }).to_string());
        out.push('\n');
        fs::write(dir.join("follow.jsonl"), out).unwrap();
    }

    #[test]
    fn read_assigned_and_ledger_goal_share_resident_tasks_fold_without_rereading_follow_jsonl() {
        let fixture = scratch("follow-shared-fold");
        let global = fixture.join("global");
        seed_big_follow(&global);
        assert!(fs::metadata(global.join("follow.jsonl")).unwrap().len() >= (6 << 20));

        let ctx = ctx_with_warm_tasks(&fixture, &global, "seat-alpha");

        let before = thread_rchar();
        for _ in 0..5 {
            let ans = read_assigned(&ctx, "task/9001", Some("seat-alpha")).unwrap();
            assert_eq!(ans["holds"], json!(true), "assigned must match warm fold: {ans}");
            let goal = super::super::refocus_goal::ledger_goal(&ctx, "seat-alpha").expect("goal row");
            assert!(goal.0.contains("goal/9002"), "ledger_goal must match warm fold: {goal:?}");
        }
        let after = thread_rchar();
        if let (Some(r0), Some(r1)) = (before, after) {
            let delta = r1.saturating_sub(r0);
            assert!(
                delta < (1 << 20),
                "5 assigned + 5 ledger_goal reads against warm Tasks fold read {delta} bytes (expected <1 MiB, never 10x 6 MiB)"
            );
        }

        // Incremental growth: appending a new owner row is observed immediately with only tail I/O.
        let mut f = fs::OpenOptions::new().append(true).open(global.join("follow.jsonl")).unwrap();
        use std::io::Write;
        writeln!(
            f,
            "{}",
            json!({"id": "task/9001", "kind": "task", "ev": "set", "state": "open", "owner": "seat-beta", "title": "reassigned"})
        )
        .unwrap();
        let r_inc_0 = thread_rchar();
        let updated = read_assigned(&ctx, "task/9001", Some("seat-beta")).unwrap();
        let r_inc_1 = thread_rchar();
        assert_eq!(updated["holds"], json!(true), "incremental append must be observed: {updated}");
        if let (Some(a), Some(b)) = (r_inc_0, r_inc_1) {
            let delta = b.saturating_sub(a);
            assert!(delta < (1 << 20), "incremental append refresh read {delta} bytes (expected <1 MiB)");
        }

        // Standalone unbound fallback (no Tasks wired) must also keep TASKS_CACHE warm across calls.
        let unbound_payload = serde_json::Map::new();
        let unbound_scalars = super::super::Scalars::from_payload_with_seat(crate::Event::PreToolUse, &unbound_payload, Some("seat-beta"));
        let unbound = LiveFactContext::new(
            global.clone(),
            fixture.join("state"),
            unbound_scalars,
            unbound_payload,
            BTreeMap::new(),
            BTreeMap::new(),
            super::super::FactCaps::default(),
            None,
        );
        let first = read_assigned(&unbound, "task/9001", Some("seat-beta")).unwrap();
        assert_eq!(first["holds"], json!(true));
        let u0 = thread_rchar();
        for _ in 0..4 {
            let ans = read_assigned(&unbound, "task/9001", Some("seat-beta")).unwrap();
            assert_eq!(ans["holds"], json!(true));
        }
        let u1 = thread_rchar();
        if let (Some(a), Some(b)) = (u0, u1) {
            let delta = b.saturating_sub(a);
            assert!(delta < (1 << 20), "unbound TASKS_CACHE warm reads read {delta} bytes (expected <1 MiB)");
        }
        let _ = fs::remove_dir_all(fixture);
    }

    #[test]
    fn read_assigned_unfolded_view_never_claims_no_record() {
        let fixture = scratch("unfolded-no-record");
        let global = fixture.join("global");
        fs::create_dir_all(&global).unwrap();

        // Empty routed union (no routes file, no fleet ledger) and an empty native record: the folded view is empty, so
        // row_nonblocking answers Ok(None) for a subject that may well exist in a record this snapshot never folded.
        let ctx = ctx_with_warm_tasks(&fixture, &global, "seat-alpha");

        // The folded view is empty, so task/7777 is not in it. read_assigned must answer holds(null) (UNREAD, absence
        // not proven), never holds(false) "no record": a snapshot that folded nothing cannot prove a row is absent.
        let ans = read_assigned(&ctx, "task/7777", Some("seat-alpha")).unwrap();
        assert_eq!(
            ans["holds"],
            json!(null),
            "an unfolded view must answer holds(null) UNREAD, never holds(false) claiming no record: {ans}"
        );
        assert!(
            ans["source"].as_str().unwrap().contains("not in the folded view"),
            "source must say absence is not proven: {ans}"
        );

        let _ = fs::remove_dir_all(fixture);
    }

    #[test]
    fn part13q_state_claim_main_tip_and_ancestor_cache_avoid_repeated_git_spawns() {
        let nanos = SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_nanos();
        let fixture = std::env::temp_dir().join(format!("fleet-stateclaim-p13q-{}-{nanos}", std::process::id()));
        let _ = fs::remove_dir_all(&fixture);
        let repo = fixture.join("repo");
        fs::create_dir_all(&repo).unwrap();
        let run = |args: &[&str]| {
            let out = std::process::Command::new("git")
                .args(["-c", "user.name=t", "-c", "user.email=t@t", "-c", "commit.gpgsign=false", "-C"])
                .arg(&repo)
                .args(args)
                .output()
                .expect("git");
            assert!(out.status.success(), "git {args:?} failed");
            String::from_utf8_lossy(&out.stdout).trim().to_owned()
        };
        run(&["init", "-q", "-b", "main"]);
        run(&["remote", "add", "origin", "https://example.invalid/demo.git"]);
        fs::write(repo.join("a.txt"), "a\n").unwrap();
        run(&["add", "a.txt"]);
        run(&["commit", "-q", "-m", "c1"]);
        let c1 = run(&["rev-parse", "HEAD"]);
        fs::write(repo.join("b.txt"), "b\n").unwrap();
        run(&["add", "b.txt"]);
        run(&["commit", "-q", "-m", "c2"]);
        run(&["update-ref", "refs/remotes/origin/main", "HEAD"]);

        let payload = serde_json::Map::new();
        let scalars = super::super::Scalars::from_payload_with_seat(crate::Event::PreToolUse, &payload, Some("seat-x"));
        let ctx = LiveFactContext::new(
            fixture.join("global"),
            fixture.join("state"),
            scalars,
            payload,
            BTreeMap::new(),
            BTreeMap::new(),
            super::super::FactCaps::default(),
            None,
        );
        let places = vec![repo.to_string_lossy().into_owned()];
        let dl = || Instant::now() + std::time::Duration::from_secs(5);

        let g0 = STATE_CLAIM_GIT_CALLS.with(std::cell::Cell::get);
        let first = ancestor_holds_in(&ctx, &places, &c1, None, dl());
        let g1 = STATE_CLAIM_GIT_CALLS.with(std::cell::Cell::get);
        let second = ancestor_holds_in(&ctx, &places, &c1, None, dl());
        let g2 = STATE_CLAIM_GIT_CALLS.with(std::cell::Cell::get);

        assert_eq!(first["holds"], json!(true), "{first}");
        assert_eq!(second["holds"], json!(true), "{second}");
        assert_eq!(g1 - g0, 1, "cold ancestor check must resolve main_tip without git and spawn only 1 merge-base");
        assert_eq!(g2 - g1, 0, "warm ancestor check must spawn 0 git processes");
        assert!(
            fleetd_infra::heap::registered()
                .iter()
                .any(|r| r.owner == "hooks.state_claim.remote_config_cache"),
            "remote_config_cache must register with heap census"
        );
        let _ = fs::remove_dir_all(&fixture);
    }

    #[test]
    fn session_and_stuck_reads_hit_warm_caches() {
        let fixture = scratch("warm-reads");
        let global = fixture.join("global");
        fs::create_dir_all(global.join(".state/rulehost")).unwrap();
        // seat-facts verdict file, padded so its first read is unmistakable in rchar.
        let pad = "x".repeat(256 << 10);
        fs::write(
            global.join(".state/rulehost/seat-facts.json"),
            json!({"at": 9_999_999_999.0_f64, "pad": pad, "seats": {"seat-x": {"live": "Working"}}}).to_string(),
        )
        .unwrap();
        let _clk = fleetd_infra::time::advance_test_clock(Duration::from_secs(5));

        // a transcript bigger than SESSION_SCAN_BYTES, its last window holding the needle.
        let transcript = fixture.join("t.jsonl");
        {
            let mut t = String::new();
            let pad = "x".repeat(2000);
            for i in 0..2600u32 {
                t.push_str(&json!({"type":"assistant","message":{"content":[{"type":"tool_use","id":format!("tu_{i}"),"name":"Read","input":{"file_path":format!("/p/{i}"),"pad":pad}}]}}).to_string());
                t.push('\n');
            }
            t.push_str(&json!({"type":"assistant","message":{"content":[{"type":"tool_use","id":"tu_hit","name":"Read","input":{"file_path":"NEEDLE-PATH"}}]}}).to_string());
            t.push('\n');
            fs::write(&transcript, t).unwrap();
        }
        assert!(fs::metadata(&transcript).unwrap().len() > SESSION_SCAN_BYTES);

        let mut payload = serde_json::Map::new();
        payload.insert("agent_transcript_path".into(), json!(transcript.to_string_lossy()));
        payload.insert("tool_use_id".into(), json!("tu_own"));
        let scalars = super::super::Scalars::from_payload_with_seat(crate::Event::PreToolUse, &payload, Some("seat-alpha"));
        let ctx = LiveFactContext::new(
            global.clone(),
            fixture.join("state"),
            scalars,
            payload,
            BTreeMap::new(),
            BTreeMap::new(),
            super::super::FactCaps::default(),
            None,
        );
        let dl = || Some(Instant::now() + Duration::from_secs(10));
        // a debug build's first catalog_default reads the shipped tables once per process — warm it
        // unmeasured so the byte ceilings below see only the rung's own reads.
        let _ = crate::facts::catalog_default("punt.tail_hold_bytes");

        // cold tail: skipped rather than paid a multi-MiB read.
        let c0 = thread_rchar();
        assert_eq!(session_read(&ctx, &["NEEDLE-PATH"], dl()), None);
        let cold = c0.zip(thread_rchar()).map(|(a, b)| b.saturating_sub(a)).unwrap_or(0);
        assert!(cold < (1 << 20), "a cold transcript tail must not be read for the advisory note: {cold} B");

        // warm tail (a sibling rung's wider window): the needle answers with ~0 bytes.
        crate::transcript_tail::read_tail(&transcript, SESSION_SCAN_BYTES, &ctx.settings).unwrap();
        let w0 = thread_rchar();
        assert_eq!(session_read(&ctx, &["NEEDLE-PATH"], dl()).as_deref(), Some("NEEDLE-PATH"));
        let warm = w0.zip(thread_rchar()).map(|(a, b)| b.saturating_sub(a)).unwrap_or(0);
        assert!(warm < (1 << 20), "a warm transcript tail must answer without re-reading: {warm} B");

        // seat-facts: the first read pays the file once, the settled second read pays ~0.
        let s0 = thread_rchar();
        let first = read_stuck(&ctx, "seat-x").unwrap();
        let s1 = thread_rchar();
        let paid = s0.zip(s1).map(|(a, b)| b.saturating_sub(a)).unwrap_or(0);
        let s2 = thread_rchar();
        assert_eq!(read_stuck(&ctx, "seat-x").unwrap(), first);
        let s3 = thread_rchar();
        let again = s2.zip(s3).map(|(a, b)| b.saturating_sub(a)).unwrap_or(0);
        assert!(paid > (64 << 10) && again < (32 << 10), "seat-facts.json must be read once then served settled: paid={paid} B again={again} B");
        let _ = fs::remove_dir_all(&fixture);
    }
}
