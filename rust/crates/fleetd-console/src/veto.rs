//! Console Work page list "Changes you can take out" and its two owner buttons (Take out / Keep).
//!
//! Reads flagged unread landings from `crate::engine_lands::read(&global)` (populated by `fleetd-land`
//! when `dangers_mode = "flag"`), overlays live-vs-not-live release status and the owner's durable KEEP
//! ledger (`<global>/land/veto/kept.jsonl`, append-only JSONL under lock, kept outside dotless `land/*.jsonl`
//! so `engine_lands::read` and `lands::Every::read` never scan it as a landing log), auto-clears landings
//! that another family has read clean after 24 hours (keeping unread, finding-flagged, and live/unknown
//! deletions until KEEP or TAKE OUT), renders ONE unified list ordered deletions/migrations -> money/logins
//! -> guards (newest first within tier), and wires:
//! - `POST /api/owner/land/take-out` -> `fleet land undo <commit> <why>` of exactly that landing
//! - `POST /api/owner/land/keep` -> durable confirmation that removes the landing from the list.

use crate::decisions::DecisionStore;
use crate::engine_lands::{self, STILL_READING};
use crate::owner_reads::{read_json_opt, read_regular, valid_word_token};
use crate::owner_writes::{append_jsonl, e400, e503, now_iso, trim_s, verb_refused, WriteRes};
use crate::press;
use crate::render::{ago_words, esc};
use fleetd_infra::child::capped;
use fleetd_land::kinds::Danger;
use fleetd_land::lands::Land;
use serde_json::{json, Map, Value};
use std::collections::{BTreeMap, BTreeSet, HashSet};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::{Mutex, OnceLock};
use std::time::Duration;

const KEPT_REL: &str = "land/veto/kept.jsonl";
const MAX_KEPT_BYTES: usize = 4 << 20;
const GIT_TIMEOUT: Duration = Duration::from_secs(5);
const GIT_CAP: usize = 64 * 1024;
const SUBJECT_BATCH_CAP: usize = 2 << 20;
const SUBJECT_BATCH_CHUNK: usize = 64;
const SUBJECT_CACHE_MAX: usize = 2048;
/// A flagged landing that another model family has read clean leaves the veto list after 24 hours;
/// one unread (or with a finding), or live (or live-status-unknown) and a deletion, stays until KEEP or TAKE OUT.
const AUTO_CLEAR_MS: u64 = 24 * 3_600 * 1_000;

fn now_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_millis() as u64)
}

/// Whether a flagged landing has aged off the Work veto list on its own:
/// - Another family has read it clean (`clean_read_at_ms == Some(clean_at)`, no findings),
/// - At least `AUTO_CLEAR_MS` (24 h) have elapsed since `max(land.at_ms, clean_at)`,
/// - AND it is NOT a live (or live-status-unknown, fail-closed) deletion / one-way migration.
fn auto_cleared(land: &Land, status: LiveStatus, is_deletion: bool, now_ms: u64) -> bool {
    if !land.finding_by.is_empty() {
        return false;
    }
    if is_deletion && status != LiveStatus::NotLive {
        return false;
    }
    let Some(clean_at) = land.clean_read_at_ms else {
        return false;
    };
    let since = land.at_ms.max(clean_at);
    now_ms.saturating_sub(since) >= AUTO_CLEAR_MS
}

fn is_hex40(s: &str) -> bool {
    matches!(s.len(), 40 | 64) && s.bytes().all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

fn kept_path(global: &Path) -> PathBuf {
    global.join(KEPT_REL)
}

fn kept_key(project: &str, commit: &str) -> String {
    format!("{project}:{commit}")
}

fn read_kept_set(global: &Path) -> Result<HashSet<String>, String> {
    let path = kept_path(global);
    let Some(bytes) = read_regular(&path, MAX_KEPT_BYTES)? else {
        return Ok(HashSet::new());
    };
    let text = std::str::from_utf8(&bytes).map_err(|e| format!("{}: invalid UTF-8: {e}", path.display()))?;
    let mut set = HashSet::new();
    for (idx, line) in text.lines().enumerate() {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let val: Value = serde_json::from_str(trimmed).map_err(|e| format!("{}:{}: malformed JSON: {e}", path.display(), idx + 1))?;
        let Some(project) = val.get("project").and_then(Value::as_str).map(str::trim).filter(|s| !s.is_empty()) else {
            return Err(format!("{}:{}: missing project", path.display(), idx + 1));
        };
        let Some(commit) = val.get("commit").and_then(Value::as_str).map(str::trim).filter(|s| !s.is_empty()) else {
            return Err(format!("{}:{}: missing commit", path.display(), idx + 1));
        };
        set.insert(kept_key(project, commit));
    }
    Ok(set)
}

/// Optional per-project live release pointer (`<global>/land/<project>.live.json`) or fleet's own
/// live release manifest (`console_follow::live_release_dir` / current exe's `artifact-manifest.json`).
#[derive(Clone, Debug)]
pub(crate) struct LiveRelease {
    pub(crate) commit: String,
    pub(crate) flipped_at_s: Option<i64>,
}

pub(crate) fn read_live_release(global: &Path, project: &str) -> Option<LiveRelease> {
    let pointer = global.join("land").join(format!("{project}.live.json"));
    if let Ok(Some((Value::Object(doc), _))) = read_json_opt(&pointer, 1 << 20) {
        let commit = doc.get("commit").and_then(Value::as_str).map(str::trim).filter(|s| !s.is_empty())?.to_owned();
        let flipped_at_s = doc
            .get("flipped_at")
            .or_else(|| doc.get("minted_at"))
            .and_then(|v| v.as_i64().or_else(|| v.as_f64().map(|f| f as i64)));
        return Some(LiveRelease { commit, flipped_at_s });
    }
    // Fall back to the live release symlink/manifest under the fleet artifact estate
    // (`<global>/artifacts/fleet`, matching `seats_readiness.rs`) or legacy/test estate roots.
    let estates = [
        global.join("artifacts/fleet"),
        global.to_path_buf(),
        global.parent().unwrap_or(global).to_path_buf(),
    ];
    if let Some(dir) = estates.iter().find_map(|e| crate::console_follow::live_release_dir(e)) {
        let manifest = read_json_opt(&dir.join("artifact-manifest.json"), 1 << 20).ok().flatten().map(|(v, _)| v);
        let matches_repo = match (
            project_checkout(global, project),
            manifest.as_ref().and_then(|m| m.get("home_repo")).and_then(Value::as_str),
        ) {
            (Some(checkout), Some(home)) => std::fs::canonicalize(&checkout).ok() == std::fs::canonicalize(home).ok(),
            _ => project == "fleet",
        };
        if !matches_repo {
            return None;
        }
        let commit = manifest
            .as_ref()
            .and_then(|m| m.get("commit"))
            .and_then(Value::as_str)
            .map(str::to_owned)
            .or_else(|| dir.file_name().and_then(|n| n.to_str()).map(str::to_owned))?;
        let flipped_at_s = manifest
            .as_ref()
            .and_then(|m| m.get("minted_at"))
            .and_then(|v| v.as_i64().or_else(|| v.as_f64().map(|f| f as i64)))
            .or_else(|| {
                std::fs::metadata(&dir)
                    .ok()
                    .and_then(|m| m.modified().ok())
                    .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
                    .map(|d| d.as_secs() as i64)
            });
        return Some(LiveRelease { commit, flipped_at_s });
    }
    None
}

fn project_checkout(global: &Path, project: &str) -> Option<PathBuf> {
    let reg = read_json_opt(&global.join("registry.json"), 4 << 20).ok().flatten()?.0;
    let raw = reg.get("projects")?.get(project)?.get("path")?.as_str()?;
    let p = PathBuf::from(raw);
    p.is_dir().then_some(p)
}

pub(crate) fn project_repo(global: &Path, project: &str) -> Option<PathBuf> {
    let store = global.join("land").join(project);
    if store.is_dir() { Some(store) } else { project_checkout(global, project) }
}

#[derive(Default)]
struct SubjectCache {
    tick: u64,
    entries: BTreeMap<(PathBuf, String), (u64, Option<String>)>,
}

impl SubjectCache {
    fn get(&mut self, repo: &Path, tip: &str) -> Option<Option<String>> {
        let key = (repo.to_path_buf(), tip.to_owned());
        if let Some((t, val)) = self.entries.get_mut(&key) {
            self.tick = self.tick.wrapping_add(1);
            *t = self.tick;
            return Some(val.clone());
        }
        None
    }

    fn insert(&mut self, repo: &Path, tip: &str, val: Option<String>) {
        let key = (repo.to_path_buf(), tip.to_owned());
        // An older batch can finish after a fetch and a successful lookup.
        if val.is_none() && matches!(self.entries.get(&key), Some((_, Some(_)))) {
            return;
        }
        if !self.entries.contains_key(&key) && self.entries.len() >= SUBJECT_CACHE_MAX {
            if let Some(oldest) = self.entries.iter().min_by_key(|(_, (t, _))| *t).map(|(k, _)| k.clone()) {
                self.entries.remove(&oldest);
            }
        }
        self.tick = self.tick.wrapping_add(1);
        let tick = self.tick;
        self.entries.insert(key, (tick, val));
    }
}

static SUBJECT_CACHE: OnceLock<Mutex<SubjectCache>> = OnceLock::new();

fn subject_cache() -> &'static Mutex<SubjectCache> {
    SUBJECT_CACHE.get_or_init(|| {
        fleetd_infra::heap::register(|| Some(vec![subject_cache_census()]));
        Mutex::new(SubjectCache::default())
    })
}

fn subject_cache_census() -> fleetd_infra::heap::Reading {
    let r = fleetd_infra::heap::Reading::new(
        "console.veto.subjects",
        "veto.rs:SUBJECT_CACHE",
        "SUBJECT_CACHE_MAX (2048) LRU commit subject cache",
    )
    .bound(SUBJECT_CACHE_MAX);
    let Some(cache) = SUBJECT_CACHE.get() else {
        return r.entries(0).bytes(0);
    };
    r.read(cache, |r, st| {
        let bytes: usize = st
            .entries
            .iter()
            .map(|((p, s), (_, v))| {
                p.as_os_str().len() + s.capacity() + v.as_ref().map_or(0, String::capacity) + 96
            })
            .sum();
        r.entries(st.entries.len()).bytes(bytes as u64)
    })
}

fn parse_commit_subject(body: &[u8]) -> Option<String> {
    let text = std::str::from_utf8(body).ok()?;
    let msg = text.split_once("\n\n")?.1;
    msg.lines().next().map(str::to_owned).filter(|s| !s.is_empty())
}

/// Parse `git cat-file --batch` stdout for `tips` (in request order): handles missing objects without aborting.
fn parse_cat_file_batch(raw: &[u8], tips: &[&str]) -> Vec<(String, Option<String>)> {
    let mut out = Vec::with_capacity(tips.len());
    let mut pos = 0usize;
    let mut idx = 0usize;
    while pos < raw.len() && idx < tips.len() {
        let Some(nl) = raw[pos..].iter().position(|&b| b == b'\n') else { break };
        let header = std::str::from_utf8(&raw[pos..pos + nl]).unwrap_or("");
        pos += nl + 1;
        let tip = tips[idx].to_owned();
        idx += 1;
        let parts: Vec<&str> = header.split_whitespace().collect();
        if parts.len() == 3 {
            let kind = parts[1];
            let Ok(size) = parts[2].parse::<usize>() else { break };
            if pos.saturating_add(size) > raw.len() {
                break;
            }
            let body = &raw[pos..pos + size];
            pos = pos.saturating_add(size);
            if pos < raw.len() && raw[pos] == b'\n' {
                pos += 1;
            }
            let subj = (kind == "commit").then(|| parse_commit_subject(body)).flatten();
            out.push((tip, subj));
        } else {
            // `<sha> missing` or `<sha> ambiguous`: negative-cache as None so we don't re-spawn git.
            out.push((tip, None));
        }
    }
    out
}

/// Batch-prefetch uncached commit subjects for `repo` using `git cat-file --batch` (1 process per 64 SHAs instead of
/// 1 `git log` per commit, and negative-caches missing/empty commits).
fn prefetch_subjects(repo: &Path, tips: &[&str]) {
    let mut missing = Vec::new();
    let mut seen = HashSet::new();
    {
        let mut cache = subject_cache().lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        for &tip in tips {
            if tip.is_empty() || tip.contains('\n') || !seen.insert(tip) {
                continue;
            }
            // A miss saves per-row retries in this draw, not the next batch after a fetch.
            if cache.get(repo, tip).flatten().is_none() {
                missing.push(tip);
            }
        }
    }
    for chunk in missing.chunks(SUBJECT_BATCH_CHUNK) {
        let mut stdin = String::new();
        for tip in chunk {
            stdin.push_str(tip);
            stdin.push('\n');
        }
        let mut cmd = Command::new("git");
        cmd.arg("-C")
            .arg(repo)
            .args(["cat-file", "--batch"])
            .env("GIT_CONFIG_GLOBAL", "/dev/null");
        let Ok(out) = capped(&mut cmd, Some(stdin.as_bytes()), GIT_TIMEOUT, SUBJECT_BATCH_CAP) else {
            continue;
        };
        if !out.ok() {
            continue;
        }
        let parsed = parse_cat_file_batch(&out.out, chunk);
        let mut cache = subject_cache().lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        for (tip, subj) in parsed {
            let subj = subj.map(|s| plain_subject(&s)).filter(|s| !s.is_empty());
            cache.insert(repo, &tip, subj);
        }
    }
}

/// How many merges of main at the end of a lane are stepped over to its own newest commit.
const MERGES_STEPPED: usize = 4;

/// The first line of the author's own commit of each of these landings, by its tip, in one git call for all projects:
/// git walks the first project's repository and reads the others' objects beside it. A lane that ends in merges of main
/// is told by the newest commit before them, asked in a second such call.
pub(crate) fn first_lines(global: &Path, lands: &[(&str, &Land)]) -> BTreeMap<String, String> {
    let projects: BTreeSet<&str> = lands.iter().map(|(project, _)| *project).collect();
    let repos: Vec<PathBuf> = projects.into_iter().filter_map(|p| project_repo(global, p)).collect();
    let Some((first, others)) = repos.split_first() else { return BTreeMap::new() };
    let beside: Vec<PathBuf> = others.iter().map(|r| if r.join(".git/objects").is_dir() { r.join(".git/objects") } else { r.join("objects") }).collect();
    let read = |names: &[&str]| {
        let mut cmd = Command::new("git");
        cmd.arg("-C").arg(first).args(["cat-file", "--batch"]).env("GIT_CONFIG_GLOBAL", "/dev/null");
        if let Ok(beside) = std::env::join_paths(beside.clone()) {
            cmd.env("GIT_ALTERNATE_OBJECT_DIRECTORIES", beside);
        }
        // A list cut at the cap keeps what was read whole.
        match capped(&mut cmd, Some(format!("{}\n", names.join("\n")).as_bytes()), GIT_TIMEOUT, SUBJECT_BATCH_CAP) {
            Ok(out) if out.ok() => parse_cat_file_batch(&out.out, names),
            _ => Vec::new(),
        }
    };
    let tips: Vec<&str> = lands.iter().map(|(_, l)| tip_of(l)).filter(|t| !t.is_empty() && !t.contains('\n')).collect();
    let mut subjects: BTreeMap<String, String> = read(&tips).into_iter().filter_map(|(tip, s)| Some((tip, s?))).collect();
    // Only a merge into the lane has the lane as its first parent: a landing's own commit has main there.
    let into_lane = |s: &str| s.to_ascii_lowercase().starts_with("merge ") && s.contains(" into ");
    let merged: Vec<&str> = tips.iter().copied().filter(|t| subjects.get(*t).is_some_and(|s| into_lane(s))).collect();
    if !merged.is_empty() {
        let back: Vec<String> = merged.iter().flat_map(|t| (1..=MERGES_STEPPED).map(move |n| format!("{t}~{n}"))).collect();
        let before = read(&back.iter().map(String::as_str).collect::<Vec<_>>());
        for (tip, chain) in merged.iter().zip(before.chunks(MERGES_STEPPED)) {
            if let Some(own) = chain.iter().filter_map(|(_, s)| s.as_deref()).find(|s| !into_lane(s)) {
                subjects.insert((*tip).to_owned(), own.to_owned());
            }
        }
    }
    subjects
}

/// The commit a landing's author handed in: the key of [first_lines].
pub(crate) fn tip_of(land: &Land) -> &str {
    land.asked.as_ref().map_or(land.commit.as_str(), |(tip, _)| tip.as_str())
}

/// The subject of the author's own commit, without its `fix(x):` head and task number: what a change is about when
/// its landing names no file.
fn own_subject(global: &Path, project: &str, land: &Land) -> Option<String> {
    let repo = project_repo(global, project)?;
    let tip = tip_of(land);
    if let Some(known) = subject_cache().lock().unwrap_or_else(std::sync::PoisonError::into_inner).get(&repo, tip) {
        return known;
    }
    prefetch_subjects(&repo, &[tip]);
    subject_cache()
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .get(&repo, tip)
        .flatten()
}

pub(crate) fn plain_subject(subject: &str) -> String {
    let mut s = subject.trim();
    if let Some((head, rest)) = s.split_once(": ") {
        let kind = head.split(['(', '!']).next().unwrap_or("");
        if !kind.is_empty() && kind.bytes().all(|b| b.is_ascii_lowercase()) && (head.len() == kind.len() || head.ends_with([')', '!'])) {
            s = rest;
        }
    }
    let words: Vec<&str> = s.split_whitespace().filter(|w| !w.trim_start_matches('(').starts_with("task/")).collect();
    words.join(" ")
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum LiveStatus {
    NotLive,
    Live,
    Unknown,
}

fn prefetch_under_live(repo: &Path, live_sha: &str, commits: &[&str]) {
    let full = |sha: &str| (sha.len() == 40 || sha.len() == 64) && sha.bytes().all(|b| b.is_ascii_hexdigit());
    let held = |commit: &str| fleetd_infra::revlist_cache::is_ancestor(repo, commit, live_sha, || Err::<bool, ()>(())).is_ok();
    let missing: Vec<&str> = commits.iter().copied().filter(|c| full(c) && !held(c)).collect();
    if missing.is_empty() || !full(live_sha) {
        return;
    }
    let stdin = format!("{}\n^{live_sha}\n", missing.join("\n"));
    let mut cmd = Command::new("git");
    cmd.arg("-C").arg(repo).args(["rev-list", "--stdin"]).env("GIT_CONFIG_GLOBAL", "/dev/null");
    let Ok(out) = capped(&mut cmd, Some(stdin.as_bytes()), GIT_TIMEOUT, SUBJECT_BATCH_CAP) else { return };
    // A list cut at the cap would read as "under" for what it left out.
    if !out.ok() || out.out.len() >= SUBJECT_BATCH_CAP {
        return;
    }
    let text = out.out_text();
    let beyond: HashSet<&str> = text.lines().collect();
    for commit in missing {
        let _ = fleetd_infra::revlist_cache::is_ancestor(repo, commit, live_sha, || Ok::<bool, ()>(!beyond.contains(commit)));
    }
}

fn landing_live_status(global: &Path, project: &str, landed_all: &[Land], idx: usize, live: Option<&LiveRelease>) -> LiveStatus {
    let Some(live) = live else { return LiveStatus::Unknown };
    let landing = &landed_all[idx];
    let commit = landing.commit.as_str();
    let live_sha = live.commit.as_str();
    if commit == live_sha || (live_sha.len() >= 7 && commit.starts_with(live_sha)) || (commit.len() >= 7 && live_sha.starts_with(commit)) {
        return LiveStatus::Live;
    }
    // Fast path: if live_sha is a landing or parent in this project's own chronological landing log, compare order directly.
    if let Some(live_idx) = landed_all.iter().rposition(|l| l.commit.as_str() == live_sha || (live_sha.len() >= 7 && l.commit.as_str().starts_with(live_sha))) {
        return if idx <= live_idx { LiveStatus::Live } else { LiveStatus::NotLive };
    }
    if landed_all[..=idx].iter().any(|l| l.parent.as_str() == live_sha || (live_sha.len() >= 7 && l.parent.as_str().starts_with(live_sha))) {
        return LiveStatus::NotLive;
    }
    // Fallback: ask git merge-base --is-ancestor in the project's bare store or registered checkout.
    if let Some(repo) = project_repo(global, project) {
        let held = fleetd_infra::revlist_cache::is_ancestor(&repo, commit, live_sha, || {
            let mut cmd = Command::new("git");
            cmd.args(["-C"]).arg(&repo).args(["merge-base", "--is-ancestor", commit, live_sha]).env("GIT_CONFIG_GLOBAL", "/dev/null");
            match capped(&mut cmd, None, GIT_TIMEOUT, GIT_CAP).map(|out| out.code()) {
                Ok(Some(0)) => Ok(true),
                Ok(Some(1)) => Ok(false),
                _ => Err(()),
            }
        });
        return held.map_or(LiveStatus::Unknown, |under| if under { LiveStatus::Live } else { LiveStatus::NotLive });
    }
    LiveStatus::Unknown
}

fn danger_label(land: &Land, d: Danger) -> String {
    match land.danger_where.get(&d).map(String::as_str).map(str::trim).filter(|s| !s.is_empty()) {
        Some(at) => format!("{}: {at}", d.name()),
        None => d.name().to_owned(),
    }
}

/// Why the owner sees a change: one clause for each danger.
fn why_clause(d: Danger) -> &'static str {
    match d {
        Danger::Deletes => "it can delete data",
        Danger::OneWayMigration => "it changes stored data in a way that cannot be turned back",
        Danger::Money => "it touches money",
        Danger::Login => "it touches how people sign in",
        Danger::Public => "it changes what the public can see",
        Danger::Guard => "it changes a check that protects you",
        Danger::Door => "it changes this list or how changes get in",
        Danger::Asked => "its author asked for a second look",
    }
}

fn why_sentence(land: &Land) -> String {
    let mut dangers: Vec<Danger> = land.dangers.iter().copied().collect();
    dangers.sort_by_key(|d| d.veto_rank());
    let clauses: Vec<&str> = dangers.into_iter().map(why_clause).collect();
    format!("You see it because {}.", clauses.join(", and "))
}

/// The files a change touched; None when its landing names none.
fn plain_sentence(land: &Land) -> Option<String> {
    let files: Vec<&str> = land
        .paths
        .iter()
        .take(3)
        .map(|p| p.rsplit('/').next().unwrap_or(p.as_str()))
        .collect();
    if files.is_empty() {
        return None;
    }
    let more = if land.paths.len() > 3 { format!(" and {} more", land.paths.len() - 3) } else { String::new() };
    Some(format!("Changed {}{more}.", files.join(", ")))
}

fn read_sentence(land: &Land) -> String {
    if !land.finding_by.is_empty() {
        let found = format!("Another model family read it and found a problem (reported by {}).", land.finding_by.join(", "));
        match &land.cured {
            Some((who, commit)) => format!("{found} {who} says commit {} fixes it.", commit.as_str().get(..12).unwrap_or(commit.as_str())),
            None => format!("{found} No fix is named yet."),
        }
    } else if land.read_by.is_empty() {
        "No other model family has read it yet.".to_owned()
    } else if land.clean_read_at_ms.is_none() {
        format!("Read by {}; it needs a second model family too.", land.read_by.join(", "))
    } else {
        "Another model family has read it and found nothing.".to_owned()
    }
}

fn running_sentence(status: LiveStatus, flipped_at_s: Option<i64>) -> String {
    match status {
        LiveStatus::NotLive => "Not running yet.".to_owned(),
        LiveStatus::Live => flipped_at_s.map_or_else(
            || "Already running.".to_owned(),
            |at| format!("Already running; the last release was {} ago.", ago_words((now_ms() as i64 / 1000 - at).max(0))),
        ),
        LiveStatus::Unknown => "Not known whether it runs already.".to_owned(),
    }
}

/// What a press of Take out does to this change: `fleet land undo` puts a revert on main, so what runs changes with the
/// next release, and data that running code already deleted or moved stays so.
fn take_out_sentence(project: &str, live_state: &str, irreversible: bool) -> String {
    let name = esc(project);
    let mut said = match live_state {
        "not_live" => format!("Take out removes the change from {name}'s code before it starts running."),
        "live" => format!("Take out removes the change from {name}'s code; it stops running with the next release."),
        _ => format!("Take out removes the change from {name}'s code; if it runs already, it stops with the next release."),
    };
    if irreversible {
        match live_state {
            "not_live" => {}
            "live" => said.push_str(" What it has already deleted or converted does not come back."),
            _ => said.push_str(" What it has already deleted or converted, if anything, does not come back."),
        }
    }
    said
}

/// Reads the unified "Landed, yours to veto" document across every project with a landing log.
pub(crate) fn read_list(global: &Path) -> Value {
    read_list_at(global, now_ms())
}

fn read_list_at(global: &Path, now_ms: u64) -> Value {
    let projects = match engine_lands::read(global) {
        Ok(projects) => projects,
        Err((_, why)) if why == STILL_READING => return json!({"state": "reading", "why": why, "items": []}),
        Err((_, why)) => return json!({"state": "unknown", "why": why, "items": []}),
    };
    let kept = match read_kept_set(global) {
        Ok(kept) => kept,
        Err(why) => return json!({"state": "unknown", "why": why, "items": []}),
    };
    struct Row {
        tier: u8,
        at_ms: u64,
        val: Value,
    }
    let mut rows: Vec<Row> = Vec::new();
    for proj in &projects {
        let live = read_live_release(global, &proj.name);
        let landed = &proj.said.landed;
        let mut eligible: Vec<(usize, &Land, u8, bool, LiveStatus)> = Vec::new();
        if let (Some(live), Some(repo)) = (live.as_ref(), project_repo(global, &proj.name)) {
            let asked = landed.iter().filter(|l| l.out.is_none() && l.unread && !l.dangers.is_empty());
            prefetch_under_live(&repo, &live.commit, &asked.map(|l| l.commit.as_str()).collect::<Vec<_>>());
        }
        for (idx, l) in landed.iter().enumerate() {
            if l.out.is_some() || !l.unread || l.dangers.is_empty() {
                continue;
            }
            if kept.contains(&kept_key(&proj.name, l.commit.as_str())) {
                continue;
            }
            let tier = l.dangers.iter().map(|d| d.veto_rank()).min().unwrap_or(2);
            let is_deletion = l.dangers.contains(&Danger::Deletes) || l.dangers.contains(&Danger::OneWayMigration);
            let status = landing_live_status(global, &proj.name, landed, idx, live.as_ref());
            if auto_cleared(l, status, is_deletion, now_ms) {
                continue;
            }
            eligible.push((idx, l, tier, is_deletion, status));
        }
        if !eligible.is_empty() {
            if let Some(repo) = project_repo(global, &proj.name) {
                let tips: Vec<&str> = eligible.iter().map(|(_, l, ..)| tip_of(l)).collect();
                prefetch_subjects(&repo, &tips);
            }
        }
        for (_, l, tier, is_deletion, status) in eligible {
            let live_text = running_sentence(status, live.as_ref().and_then(|r| r.flipped_at_s));
            let files = plain_sentence(l);
            let sentence = own_subject(global, &proj.name, l)
                .or_else(|| files.clone())
                .unwrap_or_else(|| "What it changes did not read; see Details.".to_owned());
            let live_state = match status {
                LiveStatus::NotLive => "not_live",
                LiveStatus::Live => "live",
                LiveStatus::Unknown => "unknown",
            };
            let mut ordered: Vec<Danger> = l.dangers.iter().copied().collect();
            ordered.sort_by_key(|d| d.veto_rank());
            let dangers: Vec<String> = ordered.into_iter().map(|d| danger_label(l, d)).collect();
            let short = l.commit.as_str().get(..12).unwrap_or(l.commit.as_str());
            rows.push(Row {
                tier,
                at_ms: l.at_ms,
                val: json!({
                    "project": proj.name,
                    "change": l.change.0,
                    "branch": l.branch,
                    "commit": l.commit.as_str(),
                    "short_commit": short,
                    "author": l.author,
                    "dangers": dangers,
                    "why": why_sentence(l),
                    "irreversible": is_deletion,
                    "sentence": sentence,
                    "files": files,
                    "live_state": live_state,
                    "live_text": live_text,
                    "read_by": l.read_by,
                    "finding_by": l.finding_by,
                    "clean_read_at_ms": l.clean_read_at_ms,
                    "read_text": read_sentence(l),
                    "at_ms": l.at_ms,
                }),
            });
        }
    }
    rows.sort_by(|a, b| a.tier.cmp(&b.tier).then_with(|| b.at_ms.cmp(&a.at_ms)));
    let items: Vec<Value> = rows.into_iter().map(|r| r.val).collect();
    json!({"state": "ok", "count": items.len(), "items": items})
}

const HEADING: &str = "Changes you can take out";
const UNDER_HEADING: &str = "They are already in, and doing nothing keeps them. Keep takes one off this list and changes nothing else. A change leaves this list by itself one day after \
    another model family has read it and found nothing, except one that can delete or convert data and may already run.";
/// So many cards are open; the rest are folded.
const SHOWN: usize = 3;

/// One change as a card: what, why, who and whether it was read, whether it runs, then the two presses.
fn card(item: &Value, multi_project: bool) -> String {
    let text = |k: &str| item.get(k).and_then(Value::as_str).unwrap_or("");
    let (project, change, commit, short) = (text("project"), text("change"), text("commit"), text("short_commit"));
    let proj_badge = if multi_project { format!(" <small>{}</small>", esc(project)) } else { String::new() };
    let when = item.get("at_ms").and_then(Value::as_u64).map_or_else(String::new, |at| {
        format!(", {} ago", ago_words((now_ms().saturating_sub(at) / 1000) as i64))
    });
    let irreversible = item.get("irreversible").and_then(Value::as_bool).unwrap_or(true);
    let fixed = json!({"project": project, "commit": commit, "change": change});
    let take_out = format!(
        r#"{}<button class="risky" data-busy="Taking out…">Take out</button>{}"#,
        press::form("/api/owner/land/take-out", &format!("veto-out:{project}:{short}"), &fixed),
        press::END
    );
    let keep = format!(
        r#"{}<button data-busy="Keeping…">Keep</button>{}"#,
        press::form("/api/owner/land/keep", &format!("veto-keep:{project}:{short}"), &fixed),
        press::END
    );
    let flags = item
        .get("dangers")
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .filter_map(Value::as_str)
                .filter(|s| !s.is_empty())
                .map(|s| format!(" <code>{}</code>", esc(s)))
                .collect::<String>()
        })
        .unwrap_or_default();
    format!(
        r#"<div class="card seatcard"><p><b>{}</b>{proj_badge}</p><p>{}{flags}</p><p>By {}{when}. {} {}</p><p class="sub">{}</p><div class="acts">{take_out}{keep}</div><details><summary>Details</summary><p class="sub">{}<br>Commit <code>{}</code><br>Lane <code>{}</code><br>Change <code>{}</code></p></details></div>"#,
        esc(text("sentence")),
        esc(text("why")),
        esc(text("author")),
        esc(text("read_text")),
        esc(text("live_text")),
        take_out_sentence(project, text("live_state"), irreversible),
        esc(text("files")),
        esc(short),
        esc(text("branch")),
        esc(change),
    )
}

/// Renders the owner's list of changes he can take out, on the Work page.
pub(crate) fn draw_section(facts: &Map<String, Value>, door: Option<&str>) -> String {
    let Some(veto) = facts.get("veto") else { return String::new() };
    let state = veto.get("state").and_then(Value::as_str).unwrap_or("");
    if state == "reading" {
        return format!(r#"<h2>{HEADING}</h2><p class="sub">Reading the list…</p>"#);
    }
    if state != "ok" {
        let why = veto.get("why").and_then(Value::as_str).unwrap_or("the list did not read");
        return format!(r#"<h2>{HEADING}</h2><p class="notice warn">{}</p>"#, esc(why));
    }
    let items = veto.get("items").and_then(Value::as_array).map_or(&[][..], Vec::as_slice);
    if items.is_empty() {
        return String::new();
    }
    // Keep private words off unsigned responses: show only the count when not signed in. One who is signed in and has no
    // presses here reads why (crate::http).
    if door.is_none() {
        // The heading already says how many: the line under it says only what to do.
        let n = items.len();
        let how = facts.get("no_door").and_then(Value::as_str).map_or_else(|| "Sign in to see them.".to_owned(), |why| format!("They are not listed here: {}", esc(why)));
        return format!(r#"<h2>{HEADING} <small>{n}</small></h2><p class="sub">{how}</p>"#);
    }
    let multi_project = items.iter().filter_map(|r| r.get("project").and_then(Value::as_str)).collect::<HashSet<_>>().len() > 1;
    let cards = |some: &[Value]| some.iter().map(|item| card(item, multi_project)).collect::<String>();
    let (shown, rest) = items.split_at(items.len().min(SHOWN));
    let folded = if rest.is_empty() {
        String::new()
    } else {
        format!(r#"<details><summary>{} more</summary><div class="cards">{}</div></details>"#, rest.len(), cards(rest))
    };
    format!(
        r#"<section class="veto-list"><h2>{HEADING} <small>{}</small></h2><p class="sub">{UNDER_HEADING}</p><div class="cards">{}</div>{folded}</section>"#,
        items.len(),
        cards(shown)
    )
}

/// `POST /api/owner/land/keep`: durably records the owner's KEEP confirmation so the item leaves the veto list.
pub(crate) fn post_keep(store: &DecisionStore, payload: &Map<String, Value>) -> WriteRes {
    let project = trim_s(payload.get("project"));
    let commit = trim_s(payload.get("commit"));
    let change = trim_s(payload.get("change"));
    if project.is_empty() || !valid_word_token(project) {
        return Err(e400("project is required"));
    }
    if !is_hex40(commit) {
        return Err(e400("commit must be a full 40-hex or 64-hex SHA"));
    }
    let path = kept_path(store.global_dir());
    let label = if change.is_empty() { commit[..12].to_owned() } else { change.to_owned() };
    let row = json!({
        "project": project,
        "commit": commit,
        "change": label,
        "by": store.owner_name(),
        "at": now_iso(),
    });
    append_jsonl(&path, &row)?;
    Ok(json!({"ok": true, "said": format!("Kept {label} ({}).", &commit[..12]), "project": project, "commit": commit}))
}

/// `POST /api/owner/land/take-out`: runs `fleet land undo <commit> <why>` of exactly that landing.
pub(crate) fn post_take_out(store: &DecisionStore, payload: &Map<String, Value>) -> WriteRes {
    let project = trim_s(payload.get("project"));
    let commit = trim_s(payload.get("commit"));
    let change = trim_s(payload.get("change"));
    if project.is_empty() || !valid_word_token(project) {
        return Err(e400("project is required"));
    }
    if !is_hex40(commit) {
        return Err(e400("commit must be a full 40-hex or 64-hex SHA"));
    }
    let why = payload
        .get("why")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty() && !s.starts_with('-'))
        .unwrap_or("owner veto from console")
        .to_owned();
    let verb = store.land_verb().ok_or_else(|| verb_refused("Not taken out: this door has no land undo verb bound".into()))?;
    let checkout = project_checkout(store.global_dir(), project);
    let checkout_s = checkout.as_ref().map(|p| p.display().to_string());
    let mut words: Vec<&str> = vec!["land", "undo", commit, &why];
    if let Some(ref dir) = checkout_s {
        words.push("--repo");
        words.push(dir);
    }
    let Some((rc, out)) = verb(&words) else {
        return Err(e503("TAKE OUT did not answer in time; check fleet land heads before pressing twice"));
    };
    if rc != 0 {
        let msg = out.trim();
        let detail = if msg.is_empty() { format!("fleet land undo exited {rc}") } else { msg.to_owned() };
        return Err(verb_refused(format!("Not taken out: {detail}")));
    }
    let label = if change.is_empty() { commit[..12].to_owned() } else { change.to_owned() };
    let said = if out.trim().is_empty() { format!("Took out {label} ({}).", &commit[..12]) } else { out.trim().to_owned() };
    Ok(json!({"ok": true, "said": said, "project": project, "commit": commit}))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_land(at_ms: u64, danger: Danger, clean_read_at_ms: Option<u64>, finding: bool) -> Land {
        serde_json::from_value(json!({
            "change": "lane/x",
            "branch": "lane/x",
            "author": "alice",
            "asked": null,
            "commit": "a".repeat(40),
            "parent": "b".repeat(40),
            "at_ms": at_ms,
            "out": null,
            "dangers": [danger],
            "unread": true,
            "paths": ["checks/x.go"],
            "author_family": "claude",
            "read_by": if clean_read_at_ms.is_some() { vec!["codex"] } else { Vec::<&str>::new() },
            "clean_read_at_ms": clean_read_at_ms,
            "finding_by": if finding { vec!["codex"] } else { Vec::<&str>::new() },
        }))
        .unwrap()
    }

    /// danger: lost-data: exact 24h boundary, pre-landing clock start, findings, and live/unknown
    /// deletion retention must never silently drop an unverified or live deletion from the veto list.
    #[test]
    fn auto_cleared_respects_24h_boundary_live_deletions_and_findings() {
        let t0 = 1_700_000_000_000u64;
        let read_at = t0 + 60_000;

        // Guard read clean: stays at 24h - 1ms, leaves at exactly 24h.
        let guard = sample_land(t0, Danger::Guard, Some(read_at), false);
        assert!(!auto_cleared(&guard, LiveStatus::Live, false, read_at + AUTO_CLEAR_MS - 1));
        assert!(auto_cleared(&guard, LiveStatus::Live, false, read_at + AUTO_CLEAR_MS));
        assert!(auto_cleared(&guard, LiveStatus::Unknown, false, read_at + AUTO_CLEAR_MS));

        // Pre-landing read (clean_read_at_ms < land.at_ms): 24h clock runs from land.at_ms.
        let pre_read = sample_land(t0 + 10_000, Danger::Login, Some(t0), false);
        assert!(!auto_cleared(&pre_read, LiveStatus::Live, false, t0 + 10_000 + AUTO_CLEAR_MS - 1));
        assert!(auto_cleared(&pre_read, LiveStatus::Live, false, t0 + 10_000 + AUTO_CLEAR_MS));

        // Finding blocks auto-clear even if clean_read_at_ms were set.
        let with_finding = sample_land(t0, Danger::Guard, Some(read_at), true);
        assert!(!auto_cleared(&with_finding, LiveStatus::NotLive, false, read_at + 10 * AUTO_CLEAR_MS));

        // Unread stays indefinitely.
        let unread = sample_land(t0, Danger::Guard, None, false);
        assert!(!auto_cleared(&unread, LiveStatus::NotLive, false, t0 + 10 * AUTO_CLEAR_MS));

        // Deletion: Live stays, Unknown stays (fail-closed), NotLive leaves after 24h clean read.
        let del = sample_land(t0, Danger::Deletes, Some(read_at), false);
        assert!(!auto_cleared(&del, LiveStatus::Live, true, read_at + 10 * AUTO_CLEAR_MS));
        assert!(!auto_cleared(&del, LiveStatus::Unknown, true, read_at + 10 * AUTO_CLEAR_MS));
        assert!(!auto_cleared(&del, LiveStatus::NotLive, true, read_at + AUTO_CLEAR_MS - 1));
        assert!(auto_cleared(&del, LiveStatus::NotLive, true, read_at + AUTO_CLEAR_MS));
    }
    #[test]
    fn a_visitor_reads_the_count_and_nothing_of_the_change() {
        let facts = json!({"veto": {"state": "ok", "items": [{"sentence": "Changed secret.rs.", "author": "alice", "commit": "a".repeat(40)}]}});
        let html = draw_section(facts.as_object().unwrap(), None);
        assert!(html.contains("<h2>Changes you can take out <small>1</small></h2><p class=\"sub\">Sign in to see them.</p>"), "{html}");
        assert!(!html.contains("secret") && !html.contains("alice") && !html.contains("<form"), "{html}");
    }

    #[test]
    fn a_commit_subject_loses_its_head_and_task_number() {
        assert_eq!(plain_subject("fix(land,console): keep the list short\n"), "keep the list short");
        assert_eq!(plain_subject("Note: task/12 stays readable"), "Note: stays readable");
    }

    fn temp_root(tag: &str) -> PathBuf {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |d| d.as_nanos());
        std::env::temp_dir().join(format!("{tag}-{}-{nanos}", std::process::id()))
    }

    /// danger: lost-data: live release resolution must read `<global>/artifacts/fleet`
    /// so flagged deletions report live vs not-live accurately instead of failing to Unknown.
    #[test]
    fn read_live_release_finds_artifacts_fleet_release_link() {
        let root = temp_root("veto-live-rel");
        let global = root.join("_global");
        let checkout = root.join("fleet-repo");
        let live_sha = "5b0139b37375eaf1883a280565676c76595657d6";
        let rel_dir = global.join("artifacts/fleet/releases").join(live_sha);
        std::fs::create_dir_all(&checkout).unwrap();
        std::fs::create_dir_all(&rel_dir).unwrap();
        std::fs::write(
            rel_dir.join("artifact-manifest.json"),
            json!({
                "commit": live_sha,
                "minted_at": 1_798_204_017,
                "home_repo": checkout.to_str().unwrap(),
            })
            .to_string(),
        )
        .unwrap();
        std::os::unix::fs::symlink(
            Path::new("releases").join(live_sha),
            global.join("artifacts/fleet/current"),
        )
        .unwrap();
        std::fs::write(
            global.join("registry.json"),
            json!({"version": 1, "projects": {"fleet-main": {"path": checkout.to_str().unwrap()}}}).to_string(),
        )
        .unwrap();

        let got = read_live_release(&global, "fleet-main").expect("must resolve artifacts/fleet live release");
        assert_eq!(got.commit, live_sha);
        assert_eq!(got.flipped_at_s, Some(1_798_204_017));
        assert!(read_live_release(&global, "other-project").is_none());

        let _ = std::fs::remove_dir_all(&root);
    }

    /// The kept answer could be wrong: the one walk must say what `merge-base` says, and hold nothing when it fails.
    #[test]
    fn one_walk_holds_for_each_commit_what_merge_base_says() {
        let repo = std::env::temp_dir().join(format!("veto-under-live-{}", std::process::id()));
        std::fs::create_dir_all(&repo).unwrap();
        let run_git = |args: &[&str]| {
            let out = Command::new("git").arg("-C").arg(&repo).args(["-c", "user.name=t", "-c", "user.email=t@t"]).args(args)
                .env("GIT_CONFIG_GLOBAL", "/dev/null").output().unwrap();
            assert!(out.status.success(), "git {args:?}: {}", String::from_utf8_lossy(&out.stderr));
            String::from_utf8_lossy(&out.stdout).trim().to_owned()
        };
        let commit = |msg: &str| {
            run_git(&["commit", "-q", "--allow-empty", "-m", msg]);
            run_git(&["rev-parse", "HEAD"])
        };
        run_git(&["init", "-q"]);
        let (old, live, after) = (commit("old"), commit("live"), commit("after"));
        let held = |c: &str| fleetd_infra::revlist_cache::is_ancestor(&repo, c, &live, || Err::<bool, ()>(())).ok();
        let lacked = "1111111111111111111111111111111111111111";
        prefetch_under_live(&repo, &live, &[&old, lacked, &after]);
        assert_eq!((held(&old), held(&after), held(lacked)), (None, None, None), "a failed walk holds nothing");
        prefetch_under_live(&repo, &live, &[&old, &after]);
        assert_eq!((held(&old), held(&after)), (Some(true), Some(false)));
        let _ = std::fs::remove_dir_all(&repo);
    }

    /// danger: stuck: veto::own_subject previously spawned one `git log` per commit (~272 spawns/min live)
    /// and never negative-cached missing commits. Batch prefetch via `git cat-file --batch` resolves real
    /// and missing SHAs in one process and caches both positive and negative results.
    #[test]
    fn prefetch_subjects_batches_real_and_missing_commits_and_caches_negatives() {
        let repo = temp_root("veto-subj-batch");
        std::fs::create_dir_all(&repo).unwrap();
        let run_git = |args: &[&str]| {
            let out = Command::new("git")
                .arg("-C")
                .arg(&repo)
                .args(args)
                .env("GIT_CONFIG_GLOBAL", "/dev/null")
                .env("GIT_AUTHOR_NAME", "t")
                .env("GIT_AUTHOR_EMAIL", "t@t")
                .env("GIT_COMMITTER_NAME", "t")
                .env("GIT_COMMITTER_EMAIL", "t@t")
                .output()
                .unwrap();
            assert!(out.status.success(), "git {args:?} failed: {}", String::from_utf8_lossy(&out.stderr));
            String::from_utf8_lossy(&out.stdout).trim().to_owned()
        };
        run_git(&["init", "-q"]);
        std::fs::write(repo.join("a.txt"), "one\n").unwrap();
        run_git(&["add", "a.txt"]);
        run_git(&["commit", "-q", "-m", "feat(console): keep veto subjects fast"]);
        let sha1 = run_git(&["rev-parse", "HEAD"]);
        std::fs::write(repo.join("a.txt"), "two\n").unwrap();
        run_git(&["add", "a.txt"]);
        run_git(&["commit", "-q", "-m", "fix(land): guard deletion list"]);
        let sha2 = run_git(&["rev-parse", "HEAD"]);
        let missing = "0000000000000000000000000000000000000000";

        prefetch_subjects(&repo, &[&sha1, missing, &sha2]);
        let mut cache = subject_cache().lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        assert_eq!(cache.get(&repo, &sha1), Some(Some("keep veto subjects fast".to_owned())));
        assert_eq!(cache.get(&repo, &sha2), Some(Some("guard deletion list".to_owned())));
        assert_eq!(cache.get(&repo, missing), Some(None));
        // A previous render saw this tip before its object was available.
        cache.entries.remove(&(repo.clone(), sha2.clone()));
        cache.insert(&repo, &sha2, None);
        drop(cache);
        prefetch_subjects(&repo, &[&sha2]);
        let mut cache = subject_cache().lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        assert_eq!(cache.get(&repo, &sha2), Some(Some("guard deletion list".to_owned())));
        cache.insert(&repo, &sha2, None); // an older batch finishing late
        assert_eq!(cache.get(&repo, &sha2), Some(Some("guard deletion list".to_owned())));
        drop(cache);
        let _ = std::fs::remove_dir_all(&repo);
    }

    #[test]
    fn owner_list_names_rule_and_path_or_line_and_degrades_on_legacy_rows() {
        let root = temp_root("veto-danger-where");
        let land_dir = root.join("land");
        std::fs::create_dir_all(&land_dir).unwrap();
        let row = |seq: u64, at_ms: u64, id: &str, commit: &str, parent: &str, touched: Value| {
            json!({
                "seq": seq,
                "at_ms": at_ms,
                "event": {
                    "landed": {
                        "change": id,
                        "author": "seat-a",
                        "place": {"commit": commit, "tree": "d".repeat(40), "parent": parent},
                        "touched": touched,
                        "chosen": [],
                        "asked_at_ms": at_ms,
                        "waited": [],
                        "unread": true
                    }
                }
            })
            .to_string()
        };
        let rows = [
            row(
                1,
                1_766_600_010_000,
                "lane/mig-path",
                &"1".repeat(40),
                &"9".repeat(40),
                json!({
                    "paths": ["migrations/001_drop.sql"],
                    "parts": [],
                    "dangers": ["one_way_migration"],
                    "danger_where": {"one_way_migration": "migrations/001_drop.sql"}
                }),
            ),
            row(
                2,
                1_766_600_020_000,
                "lane/mig-line",
                &"2".repeat(40),
                &"1".repeat(40),
                json!({
                    "paths": ["db/schema.txt"],
                    "parts": [],
                    "dangers": ["one_way_migration"],
                    "danger_where": {"one_way_migration": "db/schema.txt:14"}
                }),
            ),
            row(
                3,
                1_766_600_030_000,
                "lane/mig-legacy",
                &"3".repeat(40),
                &"2".repeat(40),
                json!({
                    "paths": ["migrations/old.sql"],
                    "parts": [],
                    "dangers": ["one_way_migration"]
                }),
            ),
        ]
        .join("\n")
            + "\n";
        std::fs::write(land_dir.join("shop.jsonl"), rows).unwrap();

        let list = read_list_at(&root, 1_766_600_050_000);
        let items = list["items"].as_array().expect("items array");
        assert_eq!(items.len(), 3, "all three landings must appear: {list}");
        let dangers_of = |change: &str| -> Vec<String> {
            items
                .iter()
                .find(|i| i["change"] == change)
                .expect("item present")["dangers"]
                .as_array()
                .expect("dangers array")
                .iter()
                .filter_map(Value::as_str)
                .map(str::to_owned)
                .collect()
        };
        assert_eq!(dangers_of("lane/mig-path"), vec!["one_way_migration: migrations/001_drop.sql"]);
        assert_eq!(dangers_of("lane/mig-line"), vec!["one_way_migration: db/schema.txt:14"]);
        assert_eq!(dangers_of("lane/mig-legacy"), vec!["one_way_migration"]);

        let mut facts = Map::new();
        facts.insert("veto".into(), list);
        let html = draw_section(&facts, Some("http://127.0.0.1:7434"));
        assert!(html.contains("<code>one_way_migration: migrations/001_drop.sql</code>"), "path flag missing from HTML: {html}");
        assert!(html.contains("<code>one_way_migration: db/schema.txt:14</code>"), "line flag missing from HTML: {html}");
        assert!(html.contains("<code>one_way_migration</code>"), "legacy bare rule missing from HTML: {html}");

        let _ = std::fs::remove_dir_all(&root);
    }
}
