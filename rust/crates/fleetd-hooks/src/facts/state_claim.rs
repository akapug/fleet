//! `state.read`: the state-claim rule's read of the system at the act (gap row
//! `blackbox/06-hooks-rulehost/gap-state-claim-check.json`, task/13148).
//!
//! args `{read, subject, object}` answer `{holds, source}`:
//!   `live`      the subject in the live release — a sha by `git merge-base --is-ancestor` against the release's
//!               commit, a name by that release's rule, verb and setting tables;
//!   `landed`    ancestry against a configured remote's main in the project's shared checkout;
//!   `assigned`  the task ledger's owner of the subject task equals `object`;
//!   `exists`    the subject in the live release's verb table, settings catalog, rule ids or fact table.
//! `holds` null means no reader could answer; an unreadable source is never a benign default.
//! WHERE a git read runs (12-09): the call cwd's shared checkout first, then the checkouts the claim's own `paths` name
//! (an absolute path's repository; a relative path under a registered git project's root, `registry.json`), the first
//! that knows the subject answering. A brief sent from a directory that is no checkout and naming
//! `rust/crates/...` reads in fleet-gen5, never "no shared checkout" against an author who had read it.
//! SESSION (12-09): an answer that stays null says, in `session`, which of the subject or its paths this session's own
//! tool calls (its transcript's last `SESSION_SCAN_BYTES`, the asking call's own tool_use left out) read, so the rule
//! says nothing of a claim its author read and the hook could not.
//! COST: every state.read of one act shares `state_claim.read_budget_ms`, measured from the act's first read (the
//! call's fact context is built per call, so its clock, `LiveFactContext::state_read_first`, is the act's). Each read is bounded by what remains
//! of it; a spent budget answers `holds: null` with source "not read in time" without touching the system, and the
//! rule — not this reader — decides that no further claim is read.

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Instant, SystemTime};

use serde_json::{json, Value};

use super::git::{cached_registry, find_git_dir, git_common_dir, run_git_bounded_ex, GitRun};
use super::{LiveFactContext, LiveReader};

/// `state.read` ([`super::live_reader`]): the act's shared read clock is the call's, so the instant the first state.read
/// starts is the act's first read, and every later read sees what the budget has left.
pub(crate) static READERS: &[(&str, LiveReader)] = &[("state.read", |c, a| read_state(c, &c.state_read_first, a))];

/// Headroom reserved before `ctx.deadline` so a timed-out `state.read` child can be
/// `killpg`+reaped and QuickJS can finish answering before `apart::call_cap` fires.
fn call_deadline_headroom_ms(left_ms: f64) -> f64 {
    (left_ms * 0.25).clamp(40.0, 300.0)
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
        .unwrap_or(400.0)
        .max(0.0);
    let began = {
        let mut slot = first_read.lock().unwrap_or_else(|e| e.into_inner());
        *slot.get_or_insert_with(Instant::now)
    };
    let mut remaining_ms = budget_ms - began.elapsed().as_secs_f64() * 1000.0;
    // Never wait past the hook call's own deadline (leaving headroom for child reap and the rule/duty to finish answering).
    if let Some(call_deadline) = ctx.deadline {
        let left_ms = call_deadline.saturating_duration_since(Instant::now()).as_secs_f64() * 1000.0;
        let headroom_ms = call_deadline_headroom_ms(left_ms);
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
        other => {
            return Err(format!(
                "state.read.read must be live|landed|assigned|exists, not {other:?}"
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
                .unwrap_or(400.0)
                .clamp(0.0, 60_000.0);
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

/// The first needle a tool call of this session read: a tool_use input of a reading tool (never a brief's or a
/// message's words, never the asking call's own tool_use) or a tool_result, in the transcript's last
/// `SESSION_SCAN_BYTES`. None when the transcript does not read or holds none.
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
    let tail = crate::transcript_tail::read_tail(Path::new(path), SESSION_SCAN_BYTES, &ctx.settings).ok()?;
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

/// Discovery and ancestry share the act's deadline, including across checkouts.
fn git_before(at: &str, args: &[&str], deadline: Instant) -> GitRun {
    let secs = deadline.saturating_duration_since(Instant::now()).as_secs_f64();
    if secs <= 0.0 { return GitRun::OutOfTime; }
    run_git_bounded_ex(at, args, secs)
}

/// A tracking ref can outlive its remote. Use the sole configured remote, or main's fetch remote
/// (Git defaults to origin) when there are several. Never guess among forks or fall back to local main.
fn main_tip(at: &str, deadline: Instant) -> Option<(String, String)> {
    let GitRun::Exited(0, names) = git_before(at, &["remote"], deadline) else { return None };
    let mut remotes = names.lines();
    let first = remotes.next()?;
    let remote = if remotes.next().is_none() {
        first.to_owned()
    } else {
        let preferred = match git_before(at, &["config", "--get", "branch.main.remote"], deadline) {
            GitRun::Exited(0, name) => name.trim_end().to_owned(),
            GitRun::Exited(1, _) => "origin".to_owned(),
            _ => return None,
        };
        if !names.lines().any(|name| name == preferred) { return None; }
        preferred
    };
    // Pin the exact tracking ref: a tag or local branch named <remote>/main must not answer.
    let label = format!("{remote}/main");
    let full = format!("refs/remotes/{label}");
    let GitRun::Exited(0, oid) = git_before(at, &["show-ref", "--verify", "--hash", &full], deadline) else { return None };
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
            if let Some(c) = checkout_of(path) {
                push(c, &mut out);
            }
            continue;
        }
        // Every registered root that holds it (fleet-gen5 and its gate checkout both hold rust/crates/...): the git read
        // asks each until one knows the subject.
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
    for at in places {
        let target = match release {
            Some(sha) => Some((sha.to_owned(), sha.to_owned())),
            None => main_tip(at, deadline),
        };
        let Some((oid, rev)) = target else { continue };
        let (hit, tag) = match git_before(at, &["merge-base", "--is-ancestor", subject, &oid], deadline) {
            GitRun::Exited(0, _) => (Some(true), "an ancestor"),
            GitRun::Exited(1, _) => (Some(false), "not an ancestor"),
            GitRun::OutOfTime => return holds(None, "not read in time".into()),
            _ => continue,
        };
        let place = if cwd.as_deref() == Some(at.as_str()) { String::new() } else { format!(" (in {at})") };
        return holds(hit, format!("git merge-base --is-ancestor {subject} {rev}: {tag}{place}"));
    }
    if Instant::now() >= deadline { return holds(None, "not read in time".into()); }
    let target = release.unwrap_or("configured remote main");
    holds(None, format!("git merge-base --is-ancestor {subject} {target}: unreadable in {}", places.join(", ")))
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
fn running_release_root() -> Option<PathBuf> {
    let exe = fs::canonicalize("/proc/self/exe").ok()?;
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
    let owner = if let Some(tasks) = ctx.tasks.get().filter(|t| t.root() == ctx.global_dir) {
        tasks.owner_of(subject)
    } else {
        super::refocus_goal::cached_owner_of(&ctx.global_dir, subject)
    };
    match owner {
        Ok(Some(owner)) => Ok(holds(Some(owner == obj), format!("task ledger: {subject} owner {owner}"))),
        Ok(None) => Ok(holds(Some(false), format!("task ledger: no record {subject}"))),
        Err(why) => Ok(holds(None, format!("task ledger unreadable: {why}"))),
    }
}

/// Which of the selected release's tables names `subject`: rules (`rules/*.ts`), facts (`rules/host.d.ts`, for
/// `exists` only), settings (ledger `setting:` rows and the embedded catalog, if bound to this release), or verbs
/// (ledger `invocation:`/`routes_retired:` rows). Ok(None) only when every table was read and none names it;
/// Err names the unread tables, so missing evidence is never "the release holds no such thing".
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
    let catalog_is_bound = running_release_root()
        .is_some_and(|running| fs::canonicalize(root).is_ok_and(|selected| selected == running));
    if catalog_is_bound {
        if super::hooks_catalog().resolve(subject).is_some() {
            return Ok(Some("setting"));
        }
    } else {
        unread.push("settings catalog");
    }
    match ledger_rows(root, deadline) {
        Ok(Some(rows)) if setting_named(&rows, subject) => return Ok(Some("setting")),
        Ok(Some(rows)) if verb_named(&rows, subject) => return Ok(Some("verb")),
        Ok(Some(_)) => {}
        Ok(None) => unread.push("ledger/"),
        Err(()) => return Err("not read in time".into()),
    }
    if unread.is_empty() { Ok(None) } else { Err(unread.join(", ")) }
}

const HOST_DTS_CACHE_CAP: usize = 16;
const HOST_DTS_RACY_NS: i64 = 2_000_000_000;
const HOST_DTS_MAX_BYTES: u64 = 2 << 20;

type HostDtsStamp = (u64, u64, u64, i64, i64);
type HostDtsCacheMap = std::collections::HashMap<PathBuf, (HostDtsStamp, Arc<String>)>;

static HOST_DTS_CACHE: OnceLock<Mutex<HostDtsCacheMap>> = OnceLock::new();

fn settled_host_dts_stamp(meta: &fs::Metadata) -> Option<HostDtsStamp> {
    use std::os::unix::fs::MetadataExt as _;
    if !meta.file_type().is_file() {
        return None;
    }
    let mtime_ns = meta.mtime().checked_mul(1_000_000_000)?.checked_add(meta.mtime_nsec())?;
    let ctime_ns = meta.ctime().checked_mul(1_000_000_000)?.checked_add(meta.ctime_nsec())?;
    let now = fleetd_infra::time::unix_now_ns()?;
    (now - i128::from(mtime_ns.max(ctime_ns)) > i128::from(HOST_DTS_RACY_NS))
        .then_some((meta.dev(), meta.ino(), meta.size(), mtime_ns, ctime_ns))
}

pub(super) fn host_dts_census() -> Vec<fleetd_infra::heap::Reading> {
    use fleetd_infra::heap::{bytes_of, shallow_hash, Reading};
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
        let bytes: usize = shallow_hash(held)
            + held
                .iter()
                .map(|(p, (_, s))| bytes_of(p) as usize + s.capacity() + 64)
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
        if let Ok(guard) = HOST_DTS_CACHE.get_or_init(Default::default).lock() {
            if let Some((held_stamp, section)) = guard.get(path) {
                if *held_stamp == stamp {
                    return Ok(Arc::clone(section));
                }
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
        if let Ok(mut guard) = HOST_DTS_CACHE.get_or_init(Default::default).lock() {
            if guard.len() >= HOST_DTS_CACHE_CAP && !guard.contains_key(path) {
                guard.clear();
            }
            guard.insert(path.to_path_buf(), (stamp, Arc::clone(&arc)));
        }
    }
    Ok(arc)
}

/// The ledger's `setting:<catalog>.json:<key>` rows are the release's wider settings catalog (gen3's catalogs, which
/// the live fleet still reads); `setting_retired:` rows are keys that existed.
fn setting_named(rows: &BTreeSet<String>, subject: &str) -> bool {
    rows.iter().any(|id| {
        ["setting:", "setting_retired:"].iter().any(|prefix| {
            id.strip_prefix(prefix)
                .and_then(|rest| rest.split_once(".json:"))
                .is_some_and(|(_, key)| key == subject)
        })
    })
}

/// `subject` as a verb of the release's CLI table: the ledger's `invocation:` route/alias rows (fleet and fab
/// products share the words router's one namespace) and its `routes_retired:`/`aliases_retired:` rows — a verb that
/// was retired still names a thing that exists/existed. Matching is on the words after the product name, at word
/// boundaries in either direction.
fn verb_named(rows: &BTreeSet<String>, subject: &str) -> bool {
    const PREFIXES: [&str; 7] = [
        "invocation:routes:fleet ",
        "invocation:aliases:fleet ",
        "invocation:q:fleet ",
        "invocation:routes:fab ",
        "invocation:aliases:fab ",
        "routes_retired:",
        "aliases_retired:",
    ];
    let wanted = normalize_verb(subject);
    if wanted.is_empty() {
        return false;
    }
    rows.iter().any(|id| {
        PREFIXES.iter().any(|p| {
            id.strip_prefix(p)
                .map(|verb| verb_prefix_match(&normalize_verb(verb), &wanted))
                .unwrap_or(false)
        })
    })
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

type LedgerSig = Vec<(PathBuf, u64, Option<SystemTime>)>;
type LedgerCache = BTreeMap<PathBuf, (LedgerSig, Arc<BTreeSet<String>>)>;
const LEDGER_CACHE_MAX: usize = 16;

static LEDGER_CACHE: OnceLock<Mutex<LedgerCache>> = OnceLock::new();

/// Non-blocking heap census of `hooks.state_claim.ledger`.
pub(crate) fn cache_census() -> Value {
    let Some(lock) = LEDGER_CACHE.get() else {
        return json!({"entries": 0, "rows": 0, "bytes": 0, "bound": LEDGER_CACHE_MAX, "skipped": false});
    };
    match lock.try_lock() {
        Ok(map) => {
            let mut rows = 0usize;
            let mut bytes = map.len() * (std::mem::size_of::<(PathBuf, (LedgerSig, Arc<BTreeSet<String>>))>() + 32);
            for (k, (sig, set)) in map.iter() {
                rows = rows.saturating_add(set.len());
                bytes = bytes
                    .saturating_add(k.as_os_str().len())
                    .saturating_add(sig.capacity() * std::mem::size_of::<(PathBuf, u64, Option<SystemTime>)>())
                    .saturating_add(sig.iter().map(|(p, _, _)| p.as_os_str().len()).sum::<usize>())
                    .saturating_add(set.len() * (std::mem::size_of::<String>() + 24))
                    .saturating_add(set.iter().map(String::capacity).sum::<usize>());
            }
            json!({
                "entries": map.len(),
                "rows": rows,
                "bytes": bytes as u64,
                "bound": LEDGER_CACHE_MAX,
                "skipped": false,
            })
        }
        Err(_) => json!({"entries": 0, "rows": 0, "bytes": 0, "bound": LEDGER_CACHE_MAX, "skipped": true}),
    }
}

/// Each ledger dir's rows, held until a ledger file's stat moves; one entry per ledger dir read.
static CACHE: OnceLock<Mutex<LedgerCache>> = OnceLock::new();

/// The state-claim rung's held ledger rows.
pub(crate) fn census() -> Vec<fleetd_infra::heap::Reading> {
    let Some(cache) = CACHE.get() else { return Vec::new() };
    vec![fleetd_infra::heap::Reading::new("hooks.state_claim.ledger_rows", "facts/state_claim.rs:CACHE", "ledger dirs").read(cache, |r, held| {
        r.of(held.values().map(|(_, rows)| rows.len()).sum(), held)
    })]
}

fn ledger_rows(root: &Path, deadline: Option<Instant>) -> Result<Option<Arc<BTreeSet<String>>>, ()> {
    let dir = root.join("ledger");
    let Ok(entries) = fs::read_dir(&dir) else { return Ok(None); };
    let mut sig: LedgerSig = entries.flatten().filter_map(|e| {
        let path = e.path();
        (path.extension().and_then(|x| x.to_str()) == Some("jsonl")).then(|| {
            let m = e.metadata().ok();
            (path, m.as_ref().map(|m| m.len()).unwrap_or(0), m.and_then(|m| m.modified().ok()))
        })
    }).collect();
    sig.sort_by(|a, b| a.0.cmp(&b.0));
    let key = fs::canonicalize(&dir).unwrap_or(dir);
    let cache = LEDGER_CACHE.get_or_init(|| Mutex::new(BTreeMap::new()));
    if let Some((prev, rows)) = cache.lock().unwrap_or_else(|e| e.into_inner()).get(&key) {
        if *prev == sig { return Ok(Some(Arc::clone(rows))); }
    }
    let mut out = BTreeSet::new();
    for (path, _, _) in &sig {
        if deadline.is_some_and(|d| Instant::now() >= d) { return Err(()); }
        let Ok(bytes) = fleetd_infra::fs::read_regular(path) else { return Ok(None); };
        for line in String::from_utf8_lossy(&bytes).lines() {
            if let Ok(v) = fleetd_infra::json::decode::<Value>(line.as_bytes()) {
                if let Some(id) = v.get("id").and_then(Value::as_str) { out.insert(id.to_string()); }
            }
        }
    }
    let rows = Arc::new(out);
    let mut guard = cache.lock().unwrap_or_else(|e| e.into_inner());
    if guard.len() >= LEDGER_CACHE_MAX && !guard.contains_key(&key) { guard.clear(); }
    guard.insert(key, (sig, Arc::clone(&rows)));
    Ok(Some(rows))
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
        let mid = call_deadline_headroom_ms(1050.0);
        assert!(mid > 50.0 && mid <= 300.0, "expected 50 < headroom <= 300 for 1050ms, got {mid}");
        assert!((mid - 262.5).abs() < 1e-6, "got {mid}");

        // Large production budgets (5-10 s) stay capped at 300 ms so read_budget_ms (400 ms) governs.
        for large in [1200.0, 5000.0, 10_000.0] {
            let h = call_deadline_headroom_ms(large);
            assert!(h <= 300.0, "expected headroom <= 300ms for {large}ms, got {h}");
            assert!((h - 300.0).abs() < 1e-6, "got {h}");
            assert!(((400.0_f64).min(large - h) - 400.0).abs() < 1e-6, "read_budget_ms must still govern at {large}ms");
        }

        // Tight deadlines (<= 40 ms) floor headroom at 40 ms so read_state skips spawning a child.
        for tight in [0.0, 20.0, 40.0] {
            let h = call_deadline_headroom_ms(tight);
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
    fn sha_like_bounds() {
        assert!(sha_like("d4297ee494"));
        assert!(sha_like(&"a".repeat(40)));
        assert!(!sha_like("abcdef"));
        assert!(!sha_like(&"a".repeat(41)));
        assert!(!sha_like("state-claim"));
        assert!(!sha_like("task/13148"));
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

    /// Live 12-09: a brief sent from a directory that is no checkout named `rust/crates/...` and a sha, and the read said
    /// "no shared checkout for the call's cwd". The claim's own path names the registered checkout the read runs in.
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
            let other_with_ledger = fixture.join("with-ledger/releases/synthetic-other");
            let different_name = fixture.join("no-ledger/releases/synthetic-other");
            let same_name = fixture.join("no-ledger/releases/synthetic-release");
            assert_setting(&ctx_at(&fixture, None), "state_claim.enabled", Some(true));
            assert_setting(&ctx_at(&fixture, Some(&same_root_alias)), "state_claim.enabled", Some(true));
            assert_setting(&ctx_at(&fixture, Some(&other_with_ledger)), "synthetic.ledger_only", Some(true));
            for other in [&different_name, &same_name] {
                assert_setting(&ctx_at(&fixture, Some(other)), "state_claim.enabled", None);
            }
            return;
        }

        // Run a copy of just this test in a labeled synthetic package, so /proc/self/exe is real evidence.
        let fixture = scratch("synthetic-packaged");
        let running = fixture.join("running/releases-staging/synthetic-release");
        let with_ledger = fixture.join("with-ledger/releases/synthetic-other");
        for rel in [
            &running,
            &with_ledger,
            &fixture.join("no-ledger/releases/synthetic-other"),
            &fixture.join("no-ledger/releases/synthetic-release"),
        ] {
            synthetic_release(rel);
        }
        std::os::unix::fs::symlink(&running, fixture.join("synthetic-release-alias")).unwrap();
        fs::create_dir_all(with_ledger.join("ledger")).unwrap();
        fs::write(with_ledger.join("ledger/synthetic.jsonl"), r#"{"id":"setting:synthetic.json:synthetic.ledger_only"}"#).unwrap();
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

    fn thread_rchar() -> Option<u64> {
        let text = fs::read_to_string("/proc/thread-self/io").ok()?;
        text.lines()
            .find_map(|l| l.strip_prefix("rchar:"))
            .and_then(|v| v.trim().parse::<u64>().ok())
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

        // Warm duty 8's one resident task fold once (as fleetd-front does at startup).
        let tasks = Arc::new(fleetd_tasks::Tasks::open(&global));
        assert!(!tasks.open_rows().unwrap().is_empty());

        let holder = Arc::new(OnceLock::new());
        let _ = holder.set(Arc::clone(&tasks));
        let payload = serde_json::Map::new();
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
        )
        .with_tasks(holder);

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

        // Standalone unbound fallback (no Tasks wired) must also keep RECORD_CACHE warm across calls.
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
            assert!(delta < (1 << 20), "unbound RECORD_CACHE warm reads read {delta} bytes (expected <1 MiB)");
        }
        let _ = fs::remove_dir_all(fixture);
    }
}
