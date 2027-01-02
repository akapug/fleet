//! Console Work page list "Changes you can take out" and its two owner buttons (Take out / Keep).

use crate::decisions::DecisionStore;
use crate::engine_lands::{self, STILL_READING};
use crate::owner_reads::{read_json_opt, read_regular, valid_word_token};
use crate::owner_writes::{append_jsonl, e400, e503, now_iso, trim_s, verb_refused, WriteRes};
use crate::press;
use crate::render::{ago_words, esc};
use fleetd_infra::child::capped;
use fleetd_land::kinds::{Danger, Oid};
use fleetd_land::lands::Land;
use serde_json::{json, Map, Value};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::{Mutex, MutexGuard};
use Subject::Raw;
use std::time::Duration;

const KEPT_REL: &str = "land/veto/kept.jsonl";
const MAX_KEPT_BYTES: usize = 4 << 20;
const GIT_TIMEOUT: Duration = Duration::from_secs(5);
const GIT_CAP: usize = 64 * 1024;
const SUBJECT_BATCH_CAP: usize = 2 << 20;
/// 12 days of Fleet's history were 3.8 MB of commits with their parents.
const WALK_CAP: usize = 64 << 20;
const SUBJECT_BATCH_CHUNK: usize = 64;
const SUBJECT_CACHE_MAX: usize = 4096;
/// A flagged landing that another model family has read clean leaves the veto list after 24 hours —
/// a live (or live-status-unknown, fail-closed) deletion holds `OLDER_READERS_MS` (72 h) from landing —
/// and one nobody has clean-read leaves his list `OLDER_READERS_MS` after landing, counted below as
/// waiting for our own readers; one with a finding stays however old, unless the commit the finding
/// names as its cure has itself landed and been read (`landed_and_read`).
const AUTO_CLEAR_MS: u64 = 24 * 3_600 * 1_000;
/// How long the list holds a change nobody has settled: 72 hours from landing.
const OLDER_READERS_MS: u64 = 72 * 3_600 * 1_000;

fn now_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_millis() as u64)
}

/// What the Work list does with a flagged landing at `now_ms`.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Disposition {
    /// Carded on his list.
    Shown,
    /// Off the list entirely once its time is done.
    Cleared,
    /// Off his list, counted in the one line under it as waiting for our own readers.
    Waiting,
}

fn landed_and_read(landed: &engine_lands::Landed) -> HashSet<Oid> {
    let mut read = HashSet::new();
    for l in landed {
        if l.out.is_none() && l.clean_read_at_ms.is_some() {
            read.insert(l.commit.clone());
            if let Some((tip, _)) = &l.asked {
                read.insert(tip.clone());
            }
        }
    }
    read
}

/// What is known of one store: the landing the last walk ended at, the cures it was asked for, and which landing brought each.
type Brought = (Oid, HashSet<Oid>, HashMap<Oid, Oid>);

/// Which landing brought each of `fixes` to main, as the landing's commit.
fn brought_by(repo: &Path, landed: &engine_lands::Landed, from: usize, fixes: &HashSet<&Oid>) -> HashMap<Oid, Oid> {
    static KNOWN: Mutex<BTreeMap<PathBuf, Brought>> = Mutex::new(BTreeMap::new());
    let known = || KNOWN.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
    let (Some(first), Some(last)) = (landed.get(from), landed.last()) else { return HashMap::new() };
    let mut held = known().get(repo).map(|(_, _, placed)| placed.clone()).unwrap_or_default();
    let owed: HashSet<Oid> = fixes.iter().filter(|f| !held.contains_key(**f)).map(|f| (**f).clone()).collect();
    if owed.is_empty() || known().get(repo).is_some_and(|(at, asked, _)| *at == last.commit && owed.is_subset(asked)) {
        return held;
    }
    let mut cmd = Command::new("git");
    cmd.arg("-C").arg(repo).args(["rev-list", "--parents", last.commit.as_str()]).arg(format!("^{}", first.parent.as_str())).env("GIT_CONFIG_GLOBAL", "/dev/null");
    let Ok(out) = capped(&mut cmd, None, GIT_TIMEOUT, WALK_CAP) else { return held };
    if !out.ok() || out.out.len() >= WALK_CAP {
        return held;
    }
    let text = out.out_text();
    let mut parents: HashMap<&str, Vec<&str>> = text.lines().filter_map(|l| { let mut ids = l.split(' '); Some((ids.next()?, ids.collect())) }).collect();
    for l in &landed[from..] {
        for (top, by) in [(&l.parent, None), (&l.commit, Some(&l.commit))] {
            let mut todo = vec![top.as_str()];
            while let Some(id) = todo.pop() {
                let Some(next) = parents.remove(id) else { continue };
                todo.extend(next);
                if let (Some(by), Some(fix)) = (by, owed.iter().find(|f| f.as_str() == id)) {
                    held.insert(fix.clone(), by.clone());
                }
            }
        }
    }
    known().insert(repo.to_owned(), (last.commit.clone(), owed, held.clone()));
    held
}

fn cured_inside_a_lane(global: &Path, project: &str, landed: &engine_lands::Landed, cures: &HashSet<Oid>) -> HashSet<Oid> {
    let keys: HashSet<&Oid> = landed.iter().flat_map(|l| std::iter::once(&l.commit).chain(l.asked.as_ref().map(|(tip, _)| tip))).collect();
    let owed: Vec<(usize, &Oid)> = landed
        .iter()
        .enumerate()
        .filter(|(_, l)| l.out.is_none() && l.unread && !l.dangers.is_empty() && l.has_open_finding())
        .filter_map(|(at, l)| l.cured.as_ref().map(|(_, fix)| (at, fix)))
        .filter(|(_, fix)| !keys.contains(fix))
        .collect();
    let (Some((from, _)), Some(repo)) = (owed.first(), project_repo(global, project)) else { return HashSet::new() };
    let placed = brought_by(&repo, landed, *from, &owed.iter().map(|(_, fix)| *fix).collect());
    let at: HashMap<&Oid, usize> = landed.iter().enumerate().map(|(at, l)| (&l.commit, at)).collect();
    owed.into_iter()
        .filter(|(found, fix)| placed.get(*fix).is_some_and(|by| cures.contains(by) && at.get(by).is_some_and(|by| by >= found)))
        .map(|(found, _)| landed[found].commit.clone())
        .collect()
}

/// Where a flagged landing stands against the owner's list:
/// - an open finding keeps it however old — one whose named cure is in [`landed_and_read`] or came
///   inside a lane that was ([`cured_inside_a_lane`]) is no longer open and the landing is judged by the rules
///   below as if it had none;
/// - nobody has clean-read it: `Waiting` once `OLDER_READERS_MS` (72 h) has passed since it landed;
/// - another family read it clean: `Cleared` `AUTO_CLEAR_MS` (24 h) after the later of landing and
///   the read — except a live (or live-status-unknown, fail-closed) deletion, which holds
///   `OLDER_READERS_MS` from landing and then clears without a count.
fn disposition(land: &Land, status: LiveStatus, is_deletion: bool, now_ms: u64, cures: &HashSet<Oid>, inside: &HashSet<Oid>) -> Disposition {
    let settled = land.cured.as_ref().is_some_and(|(_, fix)| cures.contains(fix) || inside.contains(&land.commit));
    if land.has_open_finding() && !settled {
        return Disposition::Shown;
    }
    let Some(clean_at) = land.clean_read_at_ms else {
        return if now_ms.saturating_sub(land.at_ms) >= OLDER_READERS_MS { Disposition::Waiting } else { Disposition::Shown };
    };
    if is_deletion && status != LiveStatus::NotLive {
        return if now_ms.saturating_sub(land.at_ms) >= OLDER_READERS_MS { Disposition::Cleared } else { Disposition::Shown };
    }
    let since = land.at_ms.max(clean_at);
    if now_ms.saturating_sub(since) >= AUTO_CLEAR_MS { Disposition::Cleared } else { Disposition::Shown }
}

fn needs_his_press(land: &Land, now_ms: u64) -> bool {
    now_ms.saturating_sub(land.at_ms) <= OLDER_READERS_MS
        && land.dangers.iter().any(|d| matches!(d, Danger::Deletes | Danger::OneWayMigration | Danger::Money | Danger::Login))
        && land.clean_read_at_ms.is_none()
        && !land.has_open_finding()
}

pub(crate) fn is_hex40(s: &str) -> bool { fleetd_infra::crypto::is_lower_hex(s, 40) }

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

// The same repo and tip can name the raw veto title or a change reached through a merge.
#[derive(Clone, Copy, Eq, PartialEq, Ord, PartialOrd)]
pub(crate) enum Subject { Raw, Resolved }

pub(crate) struct SubjectCache {
    tick: u64,
    entries: BTreeMap<(Subject, PathBuf, String), (u64, Option<String>)>,
}

impl SubjectCache {
    pub(crate) fn get(&mut self, kind: Subject, repo: &Path, tip: &str) -> Option<Option<String>> {
        let (t, val) = self.entries.get_mut(&(kind, repo.to_path_buf(), tip.to_owned()))?;
        self.tick = self.tick.wrapping_add(1);
        *t = self.tick;
        Some(val.clone())
    }

    pub(crate) fn insert(&mut self, kind: Subject, repo: &Path, tip: &str, val: Option<String>) {
        let key = (kind, repo.to_path_buf(), tip.to_owned());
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

pub(crate) fn subject_cache() -> MutexGuard<'static, SubjectCache> {
    static SUBJECT_CACHE: Mutex<SubjectCache> = Mutex::new(SubjectCache { tick: 0, entries: BTreeMap::new() });
    SUBJECT_CACHE.lock().unwrap_or_else(std::sync::PoisonError::into_inner)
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
        let mut cache = subject_cache();
        for &tip in tips {
            if tip.is_empty() || tip.contains('\n') || !seen.insert(tip) {
                continue;
            }
            // A miss saves per-row retries in this draw, not the next batch after a fetch.
            if cache.get(Raw, repo, tip).flatten().is_none() {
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
        let mut cache = subject_cache();
        for (tip, subj) in parsed {
            let subj = subj.map(|s| plain_subject(&s)).filter(|s| !s.is_empty());
            cache.insert(Raw, repo, &tip, subj);
        }
    }
}

/// The commit a landing's author handed in.
pub(crate) fn tip_of(land: &Land) -> &str {
    land.asked.as_ref().map_or(land.commit.as_str(), |(tip, _)| tip.as_str())
}

/// The subject of the author's own commit, without its `fix(x):` head and task number: what a change is about when
/// its landing names no file.
fn own_subject(global: &Path, project: &str, land: &Land) -> Option<String> {
    let repo = project_repo(global, project)?;
    let tip = tip_of(land);
    if let Some(known) = subject_cache().get(Raw, &repo, tip) {
        return known;
    }
    prefetch_subjects(&repo, &[tip]);
    subject_cache().get(Raw, &repo, tip).flatten()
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

fn landing_live_status(global: &Path, project: &str, landed_all: &[std::sync::Arc<Land>], idx: usize, live: Option<&LiveRelease>) -> LiveStatus {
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

/// The read state of a landing with no finding still standing: unread, read short of the bar, or
/// read clean by enough other families.
fn read_state(land: &Land) -> String {
    if land.read_by.is_empty() {
        "No other model family has read it yet.".to_owned()
    } else if land.clean_read_at_ms.is_none() {
        format!("Read by {}; it needs a second model family too.", land.read_by.join(", "))
    } else {
        "Another model family has read it and found nothing.".to_owned()
    }
}

fn read_sentence(land: &Land) -> String {
    fn short(commit: &Oid) -> &str {
        commit.as_str().get(..12).unwrap_or(commit.as_str())
    }
    let open: Vec<&str> = land.finding_by.iter().map(String::as_str).filter(|f| land.finding_stands(f)).collect();
    let back = land.retracted.iter().map(|r| format!("{} took its finding back ({})", r.by, r.why)).collect::<Vec<_>>().join("; ");
    if !open.is_empty() {
        let mut found = format!("Another model family read it and found a problem (reported by {}).", open.join(", "));
        if !back.is_empty() {
            found.push_str(&format!(" {back}."));
        }
        match &land.cured {
            Some((who, commit)) => {
                let mut said = format!("{found} {who} says commit {} fixes it.", short(commit));
                // A cure the author's own side named is told beside the one that counts, when it names another commit.
                if let Some((awho, acommit)) = &land.cured_by_author {
                    if acommit != commit {
                        said.push_str(&format!(" Its author's family names commit {} as the cure too ({awho}).", short(acommit)));
                    }
                }
                said
            }
            None => match &land.cured_by_author {
                Some((who, commit)) => format!(
                    "{found} Cured by its author, {who}: commit {} fixes it; not settled until another family reads.",
                    short(commit)
                ),
                None => format!("{found} No fix is named yet."),
            },
        }
    } else if !land.finding_by.is_empty() {
        format!("Another model family read it and found a problem (reported by {}); {back}. {}", land.finding_by.join(", "), read_state(land))
    } else {
        read_state(land)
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
    let mut waiting: u64 = 0;
    for proj in &projects {
        let live = read_live_release(global, &proj.name);
        let landed = &proj.said.landed;
        let cures = landed_and_read(landed);
        let inside = cured_inside_a_lane(global, &proj.name, landed, &cures);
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
            match disposition(l, status, is_deletion, now_ms, &cures, &inside) {
                Disposition::Cleared => continue,
                Disposition::Waiting => {
                    waiting += 1;
                    continue;
                }
                Disposition::Shown => {}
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
                    "retracted": l.retracted,
                    "clean_read_at_ms": l.clean_read_at_ms,
                    "read_text": read_sentence(l),
                    "at_ms": l.at_ms,
                    "top": needs_his_press(l, now_ms),
                }),
            });
        }
    }
    rows.sort_by(|a, b| a.tier.cmp(&b.tier).then_with(|| b.at_ms.cmp(&a.at_ms)));
    let items: Vec<Value> = rows.into_iter().map(|r| r.val).collect();
    json!({"state": "ok", "count": items.len(), "waiting": waiting, "items": items})
}

const HEADING: &str = "Changes you can take out";
const TOP_HEADING: &str = "Unread changes that touch money, logins, deletions or migrations";
const UNDER_HEADING: &str = "They are already in, and doing nothing keeps them. Keep takes one off this list and changes nothing else. \
    A change leaves this list by itself one day after another model family has read it and found nothing; one that can delete or convert data and may already run, \
    and one nobody has read, leaves three days after landing — the unread ones are counted below. An open finding keeps it however old; one whose cure has landed and been read does not.";
const REST_HEADING: &str = "Every other change on this list";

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

/// The words a search of the folded part looks in: what the card itself says, lowercased.
fn find_text(item: &Value) -> String {
    let mut text = String::new();
    for key in ["sentence", "why", "author", "project", "change", "branch", "read_text", "live_text", "files", "short_commit", "commit"] {
        if let Some(s) = item.get(key).and_then(Value::as_str) {
            text.push(' ');
            text.push_str(s);
        }
    }
    if let Some(dangers) = item.get("dangers").and_then(Value::as_array) {
        for d in dangers.iter().filter_map(Value::as_str) {
            text.push(' ');
            text.push_str(d);
        }
    }
    text.to_lowercase()
}

/// Whether every word of the search stands somewhere in `text` (any order, as the map's find takes them).
fn find_hit(text: &str, words: &[String]) -> bool {
    words.iter().all(|w| text.contains(w.as_str()))
}

/// Renders the owner's list of changes he can take out, on the Work page: first the few landings of the
/// last three days whose money, login, deletion or migration mark nobody has read yet (`top`), then every
/// other shown change folded to its count with a search over them (`veto_q`), each with the same two presses.
pub(crate) fn draw_section(facts: &Map<String, Value>, door: Option<&str>, query: &Map<String, Value>) -> String {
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
    let waiting = veto.get("waiting").and_then(Value::as_u64).unwrap_or(0);
    if items.is_empty() && waiting == 0 {
        return String::new();
    }
    // Keep private words off unsigned responses: show only the count when not signed in. One who is signed in and has no
    // presses here reads why (crate::http).
    if door.is_none() {
        if items.is_empty() {
            return String::new();
        }
        // The heading already says how many: the line under it says only what to do.
        let n = items.len();
        let how = facts.get("no_door").and_then(Value::as_str).map_or_else(|| "Sign in to see them.".to_owned(), |why| format!("They are not listed here: {}", esc(why)));
        return format!(r#"<h2>{HEADING} <small>{n}</small></h2><p class="sub">{how}</p>"#);
    }
    let waiting_line = match waiting {
        0 => String::new(),
        1 => "<p class=\"sub\">1 older change waits for our own readers. You need not do anything.</p>".to_owned(),
        n => format!("<p class=\"sub\">{n} older changes wait for our own readers. You need not do anything.</p>"),
    };
    let multi_project = items.iter().filter_map(|r| r.get("project").and_then(Value::as_str)).collect::<HashSet<_>>().len() > 1;
    let cards = |some: &[&Value]| some.iter().map(|item| card(item, multi_project)).collect::<String>();
    let is_top = |item: &&Value| item.get("top").and_then(Value::as_bool).unwrap_or(false);
    let top: Vec<&Value> = items.iter().filter(is_top).collect();
    let rest: Vec<&Value> = items.iter().filter(|item| !is_top(item)).collect();
    let top_part = if top.is_empty() {
        String::new()
    } else {
        format!(r#"<h3>{TOP_HEADING} <small>{}</small></h3><div class="cards">{}</div>"#, top.len(), cards(&top))
    };
    let rest_part = if rest.is_empty() {
        String::new()
    } else {
        let asked = query.get("veto_q").and_then(Value::as_str).unwrap_or("").trim();
        let words: Vec<&str> = asked.split_whitespace().collect();
        let needle: Vec<String> = words.iter().map(|w| w.to_lowercase()).collect();
        let form = format!(
            r#"<form class="find" method="get" action="/work"><input type="hidden" name="tab" value="now"><input name="veto_q" value="{}" aria-label="Search the other changes" placeholder="Search the other changes"><button type="submit" class="pill">Search</button></form>"#,
            esc(asked)
        );
        let (summary, body) = if needle.is_empty() {
            (format!("{REST_HEADING} <small>{}</small>", rest.len()), format!("{form}<div class=\"cards\">{}</div>", cards(&rest)))
        } else {
            let hits: Vec<&Value> = rest.iter().copied().filter(|item| find_hit(&find_text(item), &needle)).collect();
            let found = if hits.is_empty() { "No other change matches.".to_owned() } else { format!("{} of {} match.", hits.len(), rest.len()) };
            (format!("{REST_HEADING} <small>{}</small>", rest.len()), format!("{form}<p class=\"sub\">{found}</p><div class=\"cards\">{}</div>", cards(&hits)))
        };
        format!(r#"<details class="veto-rest"{}><summary>{summary}</summary>{body}</details>"#, if needle.is_empty() { "" } else { " open" })
    };
    format!(
        r#"<section class="veto-list"><h2>{HEADING} <small>{}</small></h2><p class="sub">{UNDER_HEADING}</p>{top_part}{rest_part}{waiting_line}</section>"#,
        items.len(),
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
    if !fleetd_infra::notary_receipt::is_sha(commit) {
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
    if !fleetd_infra::notary_receipt::is_sha(commit) {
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

    #[test]
    fn veto_list_holds_three_days_and_counts_older_unread_landings() {
        let root = temp_root("veto-72h");
        let land_dir = root.join("land");
        std::fs::create_dir_all(&land_dir).unwrap();
        let now = now_ms();
        let hour = 3_600_000u64;
        let day = 24 * hour;
        let sha = |n: u8| format!("{:040x}", n as u128 + 0x3000);
        let (tree, parent) = (sha(250), sha(251));
        let asked = |id: &str, tip: &str, at_ms: u64| {
            json!({"asked": {"id": id, "project": "fleet", "author": "seat-a", "author_family": "claude", "tip": tip, "base": parent, "asked_at_ms": at_ms}})
        };
        let landed = |id: &str, commit: &str, danger: &str, at_ms: u64| {
            json!({"landed": {"change": id, "author": "seat-a", "place": {"commit": commit, "tree": tree, "parent": parent}, "touched": {"paths": ["checks/x.go"], "parts": [], "dangers": [danger]}, "chosen": [], "asked_at_ms": at_ms, "waited": [], "unread": true}})
        };

        let mut seq = 1u64;
        let mut rows: Vec<String> = Vec::new();
        let mut push = |at_ms: u64, event: Value| {
            rows.push(json!({"seq": seq, "at_ms": at_ms, "event": event}).to_string());
            seq += 1;
        };
        push(now - 9 * day - 2_000, asked("lane/finding-9d", &sha(1), now - 9 * day - 2_000));
        push(now - 9 * day, landed("lane/finding-9d", &sha(1), "guard", now - 9 * day));
        push(now - 8 * day, json!({"read_after": {"change": sha(1), "commits": [sha(1)], "by": "seat-gemini", "family": "gemini", "fix": null, "why": "breaks the guard"}}));
        push(now - 4 * day - 2_000, asked("lane/unread-4d", &sha(2), now - 4 * day - 2_000));
        push(now - 4 * day, landed("lane/unread-4d", &sha(2), "guard", now - 4 * day));
        push(now - 73 * hour - 2_000, asked("lane/del-73h", &sha(3), now - 73 * hour - 2_000));
        push(now - 73 * hour, landed("lane/del-73h", &sha(3), "deletes", now - 73 * hour));
        push(now - 72 * hour, json!({"read": {"tip": sha(3), "by": "seat-codex", "family": "gpt"}}));
        push(now - 71 * hour - 2_000, asked("lane/del-71h", &sha(4), now - 71 * hour - 2_000));
        push(now - 71 * hour, landed("lane/del-71h", &sha(4), "deletes", now - 71 * hour));
        push(now - 70 * hour, json!({"read": {"tip": sha(4), "by": "seat-codex", "family": "gpt"}}));

        std::fs::write(land_dir.join("fleet.jsonl"), format!("{}\n", rows.join("\n"))).unwrap();
        // The live release is the newest landing's commit, so both deletions are live.
        std::fs::write(land_dir.join("fleet.live.json"), json!({"commit": sha(4), "flipped_at": (now - 71 * hour) / 1000}).to_string()).unwrap();

        let list = read_list_at(&root, now);
        let items = list["items"].as_array().expect("items array");
        let changes: Vec<&str> = items.iter().filter_map(|i| i["change"].as_str()).collect();
        assert!(changes.contains(&"lane/del-71h"), "a live deletion read clean at 71 h stands: {list}");
        assert!(changes.contains(&"lane/finding-9d"), "a finding stays however old: {list}");
        assert!(!changes.contains(&"lane/del-73h"), "a live deletion read clean at 73 h is gone: {list}");
        assert!(!changes.contains(&"lane/unread-4d"), "an unread landing of four days is only in the number: {list}");
        assert_eq!(list["waiting"], json!(1), "the one line under the list counts it: {list}");

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn a_settled_finding_leaves_the_list_for_the_waiting_line() {
        let root = temp_root("veto-cured");
        let land_dir = root.join("land");
        std::fs::create_dir_all(&land_dir).unwrap();
        let now = now_ms();
        let day = 24 * 3_600_000u64;
        let sha = |n: u8| format!("{:040x}", n as u128 + 0x4000);
        let (tree, parent) = (sha(250), sha(251));
        let asked = |id: &str, tip: &str, at_ms: u64| {
            json!({"asked": {"id": id, "project": "fleet", "author": "seat-a", "author_family": "claude", "tip": tip, "base": parent, "asked_at_ms": at_ms}})
        };
        let landed = |id: &str, commit: &str, at_ms: u64| {
            json!({"landed": {"change": id, "author": "seat-a", "place": {"commit": commit, "tree": tree, "parent": parent}, "touched": {"paths": ["checks/x.go"], "parts": [], "dangers": ["guard"]}, "chosen": [], "asked_at_ms": at_ms, "waited": [], "unread": true}})
        };
        let found = |tip: &str, fix: Value| {
            json!({"read_after": {"change": tip, "commits": [tip], "by": "seat-gemini", "family": "gemini", "fix": fix, "why": "breaks the guard"}})
        };

        let mut seq = 1u64;
        let mut rows: Vec<String> = Vec::new();
        let mut push = |at_ms: u64, event: Value| {
            rows.push(json!({"seq": seq, "at_ms": at_ms, "event": event}).to_string());
            seq += 1;
        };
        push(now - 8 * day - 2_000, asked("lane/cure-9d", &sha(10), now - 8 * day - 2_000));
        push(now - 8 * day, landed("lane/cure-9d", &sha(11), now - 8 * day));
        push(now - 7 * day, json!({"read": {"tip": sha(11), "by": "seat-codex", "family": "gpt"}}));
        push(now - 9 * day - 2_000, asked("lane/found-9d", &sha(12), now - 9 * day - 2_000));
        push(now - 9 * day, landed("lane/found-9d", &sha(13), now - 9 * day));
        push(now - 8 * day, found(&sha(12), json!(sha(11))));
        push(now - 9 * day - 1_000, asked("lane/found-open", &sha(14), now - 9 * day - 1_000));
        push(now - 9 * day + 1_000, landed("lane/found-open", &sha(15), now - 9 * day + 1_000));
        push(now - 8 * day, found(&sha(14), Value::Null));
        push(now - 9 * day, asked("lane/found-cure-unread", &sha(16), now - 9 * day));
        push(now - 9 * day + 2_000, landed("lane/found-cure-unread", &sha(17), now - 9 * day + 2_000));
        push(now - 8 * day, found(&sha(16), json!(sha(18))));

        std::fs::write(land_dir.join("fleet.jsonl"), format!("{}\n", rows.join("\n"))).unwrap();
        std::fs::write(land_dir.join("fleet.live.json"), json!({"commit": sha(17), "flipped_at": (now - 9 * day) / 1000}).to_string()).unwrap();

        let list = read_list_at(&root, now);
        let items = list["items"].as_array().expect("items array");
        let changes: Vec<&str> = items.iter().filter_map(|i| i["change"].as_str()).collect();
        assert!(changes.contains(&"lane/found-open"), "a finding with no cure stays however old: {list}");
        assert!(changes.contains(&"lane/found-cure-unread"), "a cure that never landed holds it however old: {list}");
        assert!(!changes.contains(&"lane/found-9d"), "a finding whose cure landed and was read leaves the list: {list}");
        assert!(!changes.contains(&"lane/cure-9d"), "the cure itself read clean leaves after a day: {list}");
        assert_eq!(list["waiting"], json!(1), "the settled finding is counted with the older unread: {list}");

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn an_authors_own_cure_shows_but_the_finding_stays_unsettled() {
        let root = temp_root("veto-author-cure");
        let land_dir = root.join("land");
        std::fs::create_dir_all(&land_dir).unwrap();
        let now = now_ms();
        let day = 24 * 3_600_000u64;
        let sha = |n: u8| format!("{:040x}", n as u128 + 0x5000);
        let (tree, parent) = (sha(250), sha(251));
        let asked = |id: &str, tip: &str, at_ms: u64| {
            json!({"asked": {"id": id, "project": "fleet", "author": "seat-a", "author_family": "claude", "tip": tip, "base": parent, "asked_at_ms": at_ms}})
        };
        let landed = |id: &str, commit: &str, at_ms: u64| {
            json!({"landed": {"change": id, "author": "seat-a", "place": {"commit": commit, "tree": tree, "parent": parent}, "touched": {"paths": ["checks/x.go"], "parts": [], "dangers": ["guard"]}, "chosen": [], "asked_at_ms": at_ms, "waited": [], "unread": true}})
        };

        let mut seq = 1u64;
        let mut rows: Vec<String> = Vec::new();
        let mut push = |at_ms: u64, event: Value| {
            rows.push(json!({"seq": seq, "at_ms": at_ms, "event": event}).to_string());
            seq += 1;
        };
        push(now - 8 * day - 2_000, asked("lane/cure-9d", &sha(10), now - 8 * day - 2_000));
        push(now - 8 * day, landed("lane/cure-9d", &sha(11), now - 8 * day));
        push(now - 7 * day, json!({"read": {"tip": sha(11), "by": "seat-codex", "family": "gpt"}}));
        push(now - 9 * day - 2_000, asked("lane/found-author", &sha(12), now - 9 * day - 2_000));
        push(now - 9 * day, landed("lane/found-author", &sha(13), now - 9 * day));
        push(now - 8 * day, json!({"read_after": {"change": sha(12), "commits": [sha(12)], "by": "seat-gemini", "family": "gemini", "fix": null, "why": "breaks the guard"}}));
        push(now - 7 * day, json!({"read_after": {"change": sha(13), "commits": [sha(13)], "by": "seat-bob", "family": "anthropic", "fix": sha(11), "why": "cured by lane/cure-9d"}}));

        std::fs::write(land_dir.join("fleet.jsonl"), format!("{}\n", rows.join("\n"))).unwrap();
        std::fs::write(land_dir.join("fleet.live.json"), json!({"commit": sha(13), "flipped_at": (now - 9 * day) / 1000}).to_string()).unwrap();

        let list = read_list_at(&root, now);
        let items = list["items"].as_array().expect("items array");
        assert_eq!(items.len(), 1, "only the unsettled finding stands: {list}");
        let item = &items[0];
        assert_eq!(item["change"], json!("lane/found-author"));
        let text = item["read_text"].as_str().unwrap_or_default();
        assert!(text.contains("Cured by its author, seat-bob"), "{text}");
        assert!(text.contains(&sha(11)[..12]), "{text}");
        assert!(!items.iter().any(|i| i["change"] == "lane/cure-9d"), "the cure itself read clean leaves after a day: {list}");

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn a_cure_inside_a_lane_settles_as_the_landing_that_brought_it() {
        let root = temp_root("veto-cure-inside");
        let store = root.join("land").join("fleet");
        std::fs::create_dir_all(&store).unwrap();
        let git = |args: &[&str]| {
            let out = Command::new("git")
                .arg("-C")
                .arg(&store)
                .args(["-c", "user.name=t", "-c", "user.email=t@t"])
                .args(args)
                .env("GIT_CONFIG_GLOBAL", "/dev/null")
                .env("GIT_CONFIG_SYSTEM", "/dev/null")
                .output()
                .expect("git runs");
            assert!(out.status.success(), "{args:?}: {}", String::from_utf8_lossy(&out.stderr));
            String::from_utf8_lossy(&out.stdout).trim().to_owned()
        };
        let commit = |what: &str| {
            git(&["commit", "-q", "--allow-empty", "-m", what]);
            git(&["rev-parse", "HEAD"])
        };
        git(&["init", "-q", "-b", "main"]);
        commit("base");
        let (now, day) = (now_ms(), 24 * 3_600_000u64);
        let mut rows: Vec<String> = Vec::new();
        let mut push = |at_ms: u64, event: Value| rows.push(json!({"seq": rows.len() + 1, "at_ms": at_ms, "event": event}).to_string());
        let mut at = now - 9 * day;
        // Lands a lane of two commits: the one inside it, and the commit on main.
        let mut land = |push: &mut dyn FnMut(u64, Value), lane: &str| {
            let parent = git(&["rev-parse", "main"]);
            git(&["checkout", "-q", "-b", lane]);
            let (inside, tip) = (commit("inside"), commit("tip"));
            git(&["checkout", "-q", "main"]);
            git(&["merge", "-q", "--no-ff", "-m", lane, lane]);
            let on_main = git(&["rev-parse", "main"]);
            at += 1_000;
            push(at, json!({"asked": {"id": lane, "project": "fleet", "author": "seat-a", "author_family": "claude", "tip": tip, "base": parent, "asked_at_ms": at}}));
            push(at, json!({"landed": {"change": lane, "author": "seat-a", "place": {"commit": on_main, "tree": git(&["rev-parse", "main^{tree}"]), "parent": parent}, "touched": {"paths": ["checks/x.go"], "parts": [], "dangers": ["guard"]}, "chosen": [], "asked_at_ms": at, "waited": [], "unread": true}}));
            (inside, on_main)
        };
        let read = |commit: &str| json!({"read": {"tip": commit, "by": "seat-codex", "family": "gpt"}});

        let before = land(&mut push, "lane/before");
        let found: Vec<(String, String)> = ["read", "unread", "unread-own", "out", "before", "side", "by-hand"].iter().map(|n| land(&mut push, &format!("lane/found-{n}"))).collect();
        let (good, unread, out) = (land(&mut push, "lane/good"), land(&mut push, "lane/unread"), land(&mut push, "lane/out"));
        let by_hand = commit("pushed by hand");
        let last = land(&mut push, "lane/last");
        git(&["checkout", "-q", "-b", "side"]);
        let side = commit("main never took it");
        for commit in [&before.1, &good.1, &out.1, &last.1] {
            push(now - 8 * day, read(commit));
        }
        push(now - 8 * day, json!({"taken_out": {"change": "lane/out", "commit": "f".repeat(40), "because": {"word": {"by": "seat-a", "why": "broke it"}}, "reds": []}}));
        for ((_, on), fix) in found.iter().zip([&good.0, &unread.0, &unread.1, &out.0, &before.0, &side, &by_hand]) {
            push(now - 7 * day, json!({"read_after": {"change": on, "commits": [on], "by": "seat-gemini", "family": "gemini", "fix": fix, "why": "breaks the guard"}}));
        }
        std::fs::write(root.join("land/fleet.jsonl"), format!("{}\n", rows.join("\n"))).unwrap();

        let list = read_list_at(&root, now);
        let items = list["items"].as_array().expect("items array");
        let held: Vec<&str> = items.iter().filter_map(|i| i["change"].as_str()?.strip_prefix("lane/found-")).collect();
        for name in ["unread", "unread-own", "out", "before", "side", "by-hand"] {
            assert!(held.contains(&name), "{name} holds its finding: {held:?}");
        }
        assert!(!held.contains(&"read"), "a cure inside a lane that stands and was read settles it: {held:?}");

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn a_retracted_finding_leaves_the_list_and_says_it_was_taken_back() {
        let root = temp_root("veto-retract");
        let land_dir = root.join("land");
        std::fs::create_dir_all(&land_dir).unwrap();
        let now = now_ms();
        let day = 24 * 3_600_000u64;
        let hour = 3_600_000u64;
        let sha = |n: u8| format!("{:040x}", n as u128 + 0x7000);
        let (tree, parent) = (sha(250), sha(251));
        let asked = |id: &str, tip: &str, at_ms: u64| {
            json!({"asked": {"id": id, "project": "fleet", "author": "seat-a", "author_family": "claude", "tip": tip, "base": parent, "asked_at_ms": at_ms}})
        };
        let landed = |id: &str, commit: &str, at_ms: u64| {
            json!({"landed": {"change": id, "author": "seat-a", "place": {"commit": commit, "tree": tree, "parent": parent}, "touched": {"paths": ["checks/x.go"], "parts": [], "dangers": ["guard"]}, "chosen": [], "asked_at_ms": at_ms, "waited": [], "unread": true}})
        };

        let mut seq = 1u64;
        let mut rows: Vec<String> = Vec::new();
        let mut push = |at_ms: u64, event: Value| {
            rows.push(json!({"seq": seq, "at_ms": at_ms, "event": event}).to_string());
            seq += 1;
        };
        push(now - 9 * day - 2_000, asked("lane/retracted", &sha(1), now - 9 * day - 2_000));
        push(now - 9 * day, landed("lane/retracted", &sha(1), now - 9 * day));
        push(now - 8 * day, json!({"read_after": {"change": sha(1), "commits": [sha(1)], "by": "seat-gemini", "family": "gemini", "fix": null, "why": "breaks the guard"}}));
        let retract = fleetd_land::words::Retract {
            tip: Oid::try_from(sha(1)).unwrap(),
            commits: vec![],
            by: "seat-gemini".into(),
            family: "gemini".into(),
            why: "looked again: nothing there".into(),
        };
        push(now - hour, json!({"beat": {"part": "enter", "round": 0, "did": fleetd_land::words::say_retract(&retract)}}));
        push(now - 9 * day - 1_000, asked("lane/standing", &sha(2), now - 9 * day - 1_000));
        push(now - 9 * day + 1_000, landed("lane/standing", &sha(2), now - 9 * day + 1_000));
        push(now - 8 * day, json!({"read_after": {"change": sha(2), "commits": [sha(2)], "by": "seat-gemini", "family": "gemini", "fix": null, "why": "still broken"}}));

        std::fs::write(land_dir.join("fleet.jsonl"), format!("{}\n", rows.join("\n"))).unwrap();

        let list = read_list_at(&root, now);
        let items = list["items"].as_array().expect("items array");
        let retracted = items.iter().find(|i| i["change"] == "lane/retracted").expect("the retracted card stands while its read is fresh");
        let text = retracted["read_text"].as_str().unwrap_or_default();
        assert!(text.contains("seat-gemini took its finding back"), "{text}");
        assert!(text.contains("looked again: nothing there"), "{text}");
        assert!(text.contains("found nothing"), "{text}");
        assert_eq!(retracted["retracted"], json!([{"by": "seat-gemini", "why": "looked again: nothing there"}]), "{retracted}");
        assert!(items.iter().any(|i| i["change"] == "lane/standing"), "a finding nobody took back still holds: {list}");

        let _ = std::fs::remove_dir_all(&root);
    }

    /// danger: lost-data: exact 24h/72h boundaries, pre-landing clock start, findings, and live/unknown deletion retention: a finding holds however old, an unread landing waits for our readers at 72 h, and a live deletion read clean clears at 72 h from landing.
    #[test]
    fn disposition_respects_boundaries_findings_and_live_deletions() {
        let t0 = 1_700_000_000_000u64;
        let read_at = t0 + 60_000;
        let none: HashSet<Oid> = HashSet::new();
        let cure = Oid::try_from("c".repeat(40)).unwrap();
        let cures: HashSet<Oid> = [cure.clone()].into_iter().collect();

        // Guard read clean: shown at 24h - 1ms, cleared at exactly 24h.
        let guard = sample_land(t0, Danger::Guard, Some(read_at), false);
        assert_eq!(disposition(&guard, LiveStatus::Live, false, read_at + AUTO_CLEAR_MS - 1, &none, &none), Disposition::Shown);
        assert_eq!(disposition(&guard, LiveStatus::Live, false, read_at + AUTO_CLEAR_MS, &none, &none), Disposition::Cleared);
        assert_eq!(disposition(&guard, LiveStatus::Unknown, false, read_at + AUTO_CLEAR_MS, &none, &none), Disposition::Cleared);

        // Pre-landing read (clean_read_at_ms < land.at_ms): 24h clock runs from land.at_ms.
        let pre_read = sample_land(t0 + 10_000, Danger::Login, Some(t0), false);
        assert_eq!(disposition(&pre_read, LiveStatus::Live, false, t0 + 10_000 + AUTO_CLEAR_MS - 1, &none, &none), Disposition::Shown);
        assert_eq!(disposition(&pre_read, LiveStatus::Live, false, t0 + 10_000 + AUTO_CLEAR_MS, &none, &none), Disposition::Cleared);

        // A finding holds however old, even with a clean read and past every boundary.
        let with_finding = sample_land(t0, Danger::Guard, Some(read_at), true);
        assert_eq!(disposition(&with_finding, LiveStatus::NotLive, false, read_at + 10 * OLDER_READERS_MS, &none, &none), Disposition::Shown);

        // The same finding naming a cure that landed and was read is settled: the landing is judged
        // by the rules below as if it had none — here unread, so it waits for our readers at 72 h.
        let mut settled = sample_land(t0, Danger::Guard, None, true);
        settled.cured = Some(("seat-gemini".to_owned(), cure.clone()));
        assert_eq!(disposition(&settled, LiveStatus::NotLive, false, t0 + OLDER_READERS_MS - 1, &cures, &none), Disposition::Shown);
        assert_eq!(disposition(&settled, LiveStatus::NotLive, false, t0 + OLDER_READERS_MS, &cures, &none), Disposition::Waiting);
        // A cure the set does not know — still on its way, taken out, or never read — holds it however old.
        assert_eq!(disposition(&settled, LiveStatus::NotLive, false, t0 + 10 * OLDER_READERS_MS, &none, &none), Disposition::Shown);

        let mut author_cured = sample_land(t0, Danger::Guard, None, true);
        author_cured.cured_by_author = Some(("alice".to_owned(), cure.clone()));
        assert_eq!(disposition(&author_cured, LiveStatus::NotLive, false, t0 + 10 * OLDER_READERS_MS, &cures, &none), Disposition::Shown);
        let said = read_sentence(&author_cured);
        assert!(said.contains("Cured by its author, alice"), "{said}");
        assert!(said.contains(&cure.as_str()[..12]), "{said}");
        // Beside a cure that counts, the author's own is told only when it names another commit.
        author_cured.cured = Some(("seat-gemini".to_owned(), Oid::try_from("d".repeat(40)).unwrap()));
        let said = read_sentence(&author_cured);
        assert!(said.contains("seat-gemini says commit dddddddddddd fixes it"), "{said}");
        assert!(said.contains("as the cure too (alice)"), "{said}");

        // Unread: shown until 72h from landing, then only counted as waiting for our readers.
        let unread = sample_land(t0, Danger::Guard, None, false);
        assert_eq!(disposition(&unread, LiveStatus::NotLive, false, t0 + OLDER_READERS_MS - 1, &none, &none), Disposition::Shown);
        assert_eq!(disposition(&unread, LiveStatus::NotLive, false, t0 + OLDER_READERS_MS, &none, &none), Disposition::Waiting);

        // Deletion read clean: NotLive leaves after 24h as before; Live and Unknown (fail-closed)
        // hold 72h from landing, then clear without a count.
        let del = sample_land(t0, Danger::Deletes, Some(read_at), false);
        assert_eq!(disposition(&del, LiveStatus::NotLive, true, read_at + AUTO_CLEAR_MS - 1, &none, &none), Disposition::Shown);
        assert_eq!(disposition(&del, LiveStatus::NotLive, true, read_at + AUTO_CLEAR_MS, &none, &none), Disposition::Cleared);
        assert_eq!(disposition(&del, LiveStatus::Live, true, t0 + OLDER_READERS_MS - 1, &none, &none), Disposition::Shown);
        assert_eq!(disposition(&del, LiveStatus::Live, true, t0 + OLDER_READERS_MS, &none, &none), Disposition::Cleared);
        assert_eq!(disposition(&del, LiveStatus::Unknown, true, t0 + OLDER_READERS_MS, &none, &none), Disposition::Cleared);

        // The 72 h runs from landing, not from the read: a deletion landed 100 h ago and read
        // clean an hour ago still clears.
        let late_read = sample_land(t0, Danger::Deletes, Some(t0 + 99 * 3_600_000), false);
        assert_eq!(disposition(&late_read, LiveStatus::Live, true, t0 + 100 * 3_600_000, &none, &none), Disposition::Cleared);
    }
    #[test]
    fn a_visitor_reads_the_count_and_nothing_of_the_change() {
        let facts = json!({"veto": {"state": "ok", "items": [{"sentence": "Changed secret.rs.", "author": "alice", "commit": "a".repeat(40)}]}});
        let html = draw_section(facts.as_object().unwrap(), None, &Map::new());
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
        let mut cache = subject_cache();
        assert_eq!(cache.get(Raw, &repo, &sha1), Some(Some("keep veto subjects fast".to_owned())));
        assert_eq!(cache.get(Raw, &repo, &sha2), Some(Some("guard deletion list".to_owned())));
        assert_eq!(cache.get(Raw, &repo, missing), Some(None));
        // A previous render saw this tip before its object was available.
        cache.entries.remove(&(Raw, repo.clone(), sha2.clone()));
        cache.insert(Raw, &repo, &sha2, None);
        drop(cache);
        prefetch_subjects(&repo, &[&sha2]);
        let mut cache = subject_cache();
        assert_eq!(cache.get(Raw, &repo, &sha2), Some(Some("guard deletion list".to_owned())));
        cache.insert(Raw, &repo, &sha2, None); // an older batch finishing late
        assert_eq!(cache.get(Raw, &repo, &sha2), Some(Some("guard deletion list".to_owned())));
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
        let html = draw_section(&facts, Some("http://127.0.0.1:7434"), &Map::new());
        assert!(html.contains("<code>one_way_migration: migrations/001_drop.sql</code>"), "path flag missing from HTML: {html}");
        assert!(html.contains("<code>one_way_migration: db/schema.txt:14</code>"), "line flag missing from HTML: {html}");
        assert!(html.contains("<code>one_way_migration</code>"), "legacy bare rule missing from HTML: {html}");

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn the_top_holds_only_unread_marked_landings_of_three_days() {
        let root = temp_root("veto-top");
        let land_dir = root.join("land");
        std::fs::create_dir_all(&land_dir).unwrap();
        let now = now_ms();
        let hour = 3_600_000u64;
        let (tree, parent) = ("c".repeat(40), "d".repeat(40));
        let sha = |n: usize| format!("{:040x}", n as u128 + 0x5000);
        let asked = |id: &str, tip: &str, at_ms: u64| {
            json!({"asked": {"id": id, "project": "fleet", "author": "seat-a", "author_family": "claude", "tip": tip, "base": parent, "asked_at_ms": at_ms}})
        };
        let landed = |id: &str, commit: &str, danger: &str, at_ms: u64| {
            json!({"landed": {"change": id, "author": "seat-a", "place": {"commit": commit, "tree": tree, "parent": parent}, "touched": {"paths": ["checks/x.go"], "parts": [], "dangers": [danger]}, "chosen": [], "asked_at_ms": at_ms, "waited": [], "unread": true}})
        };

        let mut seq = 1u64;
        let mut rows: Vec<String> = Vec::new();
        let mut push = |at_ms: u64, event: Value| {
            rows.push(json!({"seq": seq, "at_ms": at_ms, "event": event}).to_string());
            seq += 1;
        };
        // 294 guard landings of the last day, unread: shown, never on top.
        for n in 0..294usize {
            let id = format!("lane/g-{n:03}");
            let tip = sha(n);
            let at = now - hour - (n as u64 % 20) * 60_000;
            push(at - 1_000, asked(&id, &tip, at - 1_000));
            push(at, landed(&id, &tip, "guard", at));
        }
        // 4 money landings nobody has read: the whole top.
        for n in 0..4usize {
            let id = format!("lane/m-{n}");
            let tip = sha(400 + n);
            let at = now - 2 * hour;
            push(at - 1_000, asked(&id, &tip, at - 1_000));
            push(at, landed(&id, &tip, "money", at));
        }
        // A money landing another family read clean an hour ago: settled, below the top.
        let read_tip = sha(410);
        push(now - 3 * hour - 1_000, asked("lane/m-read", &read_tip, now - 3 * hour - 1_000));
        push(now - 3 * hour, landed("lane/m-read", &read_tip, "money", now - 3 * hour));
        push(now - hour, json!({"read": {"tip": read_tip, "by": "seat-codex", "family": "gpt"}}));
        // One read by one family, its author's family unknown: a second family is still missing, so it stays on top.
        let half_tip = sha(412);
        let mut half = asked("lane/m-half", &half_tip, now - 3 * hour - 1_000);
        half["asked"].as_object_mut().unwrap().remove("author_family");
        push(now - 3 * hour - 1_000, half);
        push(now - 3 * hour, landed("lane/m-half", &half_tip, "money", now - 3 * hour));
        push(now - hour, json!({"read": {"tip": half_tip, "by": "seat-codex", "family": "gpt"}}));
        // A money landing with an open finding: our work, below the top.
        let found_tip = sha(411);
        push(now - 3 * hour, asked("lane/m-found", &found_tip, now - 3 * hour));
        push(now - 3 * hour + 1_000, landed("lane/m-found", &found_tip, "money", now - 3 * hour + 1_000));
        push(now - 2 * hour, json!({"read_after": {"change": found_tip, "commits": [found_tip], "by": "seat-gemini", "family": "gemini", "fix": null, "why": "breaks the guard"}}));

        std::fs::write(land_dir.join("fleet.jsonl"), format!("{}\n", rows.join("\n"))).unwrap();
        std::fs::write(land_dir.join("fleet.live.json"), json!({"commit": sha(499), "flipped_at": (now - hour) / 1000}).to_string()).unwrap();

        let list = read_list_at(&root, now);
        let items = list["items"].as_array().expect("items array");
        assert_eq!(items.len(), 301, "every landing of the day stands on the list: {list}");
        let top: Vec<&Value> = items.iter().filter(|i| i["top"].as_bool() == Some(true)).collect();
        let mut top_changes: Vec<&str> = top.iter().filter_map(|i| i["change"].as_str()).collect();
        top_changes.sort_unstable();
        assert_eq!(top_changes, ["lane/m-0", "lane/m-1", "lane/m-2", "lane/m-3", "lane/m-half"], "the top holds the unread money landings and the half-read one, nothing else: {top_changes:?}");
        for gone in ["lane/m-read", "lane/m-found"] {
            let item = items.iter().find(|i| i["change"] == gone).expect("still on the list");
            assert_eq!(item["top"], json!(false), "{gone} is below the top: {item}");
        }

        // The page draws the five on top and folds the other 296 to their count with the search.
        let mut facts = Map::new();
        facts.insert("veto".into(), list);
        let html = draw_section(&facts, Some("http://127.0.0.1:7434"), &Map::new());
        assert!(html.contains("<h3>Unread changes that touch money, logins, deletions or migrations <small>5</small></h3>"), "{html}");
        assert!(html.contains("Every other change on this list <small>296</small>"), "{html}");
        assert!(html.contains("name=\"veto_q\""), "the folded part carries its search: {html}");

        let _ = std::fs::remove_dir_all(&root);
    }
}
