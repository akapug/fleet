//! The finished lanes nobody handed in, each named ONCE to its owner. [`Unhanded::look`] runs in the background
//! pass that reads the old lanes ([`super::old::clauses`], at most every ten minutes); [`Unhanded::take`] hands a
//! seat its line once and writes down that it did. It only names: nothing is entered, released or deleted.
//!
//! A lane is named when its last commit is older than `work.unhanded_h` and younger than [`STALE_H`], it merges clean into
//! the trunk and changes it, no lease stands on it, its room (if any) holds no process and no uncommitted file, the door
//! does not hold its tip, and nothing says it is finished with: not a red or probe lane, not carried by another lane, its
//! commits not on the trunk under other ids, its task not named there since, not cut again under a longer name, not filed
//! superseded.

use super::old;
use crate::custody::Book;
use crate::git::{Git, How};
use crate::settings::Settings;
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock, PoisonError};

/// The names one line carries, the oldest first.
const NAMED: usize = 3;
const STALE_H: u64 = 48;
/// The words of a lane name or a commit subject that say it was never meant for the trunk.
const NOT_FOR_MAIN: [&str; 9] = ["red", "redarm", "probe", "rescue", "wip", "measure", "diag", "bench", "throwaway"];

/// What the landing system holds of one lane's tip.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Door {
    Waits,
    /// Refused, in three words.
    Refused(&'static str),
}

/// By (branch, tip), for the checkout at a path. None: nothing lands there by the door.
pub type Doors<'a> = dyn Fn(&Path) -> Option<BTreeMap<(String, String), Door>> + 'a;

/// By (checkout, tip).
type Dull = HashMap<(PathBuf, String), f64>;

/// How long a dull tip is not merged again. After it one that conflicted is judged against the trunk of the day.
const DULL_S: f64 = 6.0 * 3600.0;

#[derive(Clone)]
struct Row {
    key: String,
    name: String,
    at: i64,
    refused: Option<&'static str>,
    door: bool,
}

#[derive(Default)]
struct State {
    /// Tips that conflicted or held nothing the trunk lacks, and when: not merged again for [`DULL_S`].
    dull: Dull,
    pending: BTreeMap<String, Vec<Row>>,
}

#[derive(Default)]
pub struct Unhanded {
    state: Mutex<State>,
}

/// Maximum repositories held in the incremental trunk-history cache.
const TRUNK_HISTORY_CAP: usize = 32;

struct MainCommit {
    committed: i64,
    authored: String,
    tasks: Vec<String>,
    landed_lane: Option<String>,
}

struct TrunkHistory {
    seq: u64,
    tip_sha: String,
    since_epoch: i64,
    commits: Vec<MainCommit>,
}

#[derive(Default)]
struct TrunkCache {
    seq: u64,
    entries: HashMap<(PathBuf, String), TrunkHistory>,
}

struct TrunkSummary {
    on_main: HashSet<String>,
    named_at: HashMap<String, i64>,
    landed: Vec<String>,
}

static TRUNK_HISTORY_CACHE: OnceLock<Mutex<TrunkCache>> = OnceLock::new();

fn trunk_history_cache() -> &'static Mutex<TrunkCache> {
    TRUNK_HISTORY_CACHE.get_or_init(|| {
        fleetd_infra::heap::register(|| {
            use fleetd_infra::heap::Reading;
            let r = Reading::new(
                "tasks.work.unhanded_trunk_cache",
                "work/unhanded.rs:TRUNK_HISTORY_CACHE",
                "TRUNK_HISTORY_CAP",
            )
            .bound(TRUNK_HISTORY_CAP);
            let Some(held) = TRUNK_HISTORY_CACHE.get() else {
                return Some(vec![r.entries(0).bytes(0)]);
            };
            Some(vec![r.read(held, |r, c| {
                let bytes: u64 = c.entries.values().map(|h| {
                    h.commits.iter().map(|m| {
                        (m.authored.len()
                            + m.tasks.iter().map(String::len).sum::<usize>()
                            + m.landed_lane.as_ref().map_or(0, String::len)
                            + 64) as u64
                    }).sum::<u64>() + 128
                }).sum();
                r.entries(c.entries.len()).bytes(bytes)
            })])
        });
        Mutex::new(TrunkCache::default())
    })
}

fn parse_main_commits(raw: &str) -> Vec<MainCommit> {
    let mut out = Vec::new();
    for row in raw.split('\x1e') {
        let mut f = row.splitn(4, '\x1f');
        let (Some(at), Some(committed), Some(subject), Some(body)) = (f.next(), f.next(), f.next(), f.next()) else { continue };
        let committed: i64 = committed.parse().unwrap_or(0);
        let tasks: Vec<String> = tasks_named(body).map(str::to_owned).collect();
        let landed_lane = subject
            .strip_prefix("land lane/")
            .map(|rest| rest.split([':', ' ', '~']).next().unwrap_or("").to_owned());
        out.push(MainCommit {
            committed,
            authored: format!("{at} {subject}"),
            tasks,
            landed_lane,
        });
    }
    out
}

fn summarize_trunk(commits: &[MainCommit], cutoff: i64) -> TrunkSummary {
    let (mut on_main, mut named_at, mut landed) = (HashSet::new(), HashMap::<String, i64>::new(), Vec::new());
    for c in commits {
        if c.committed < cutoff {
            continue;
        }
        on_main.insert(c.authored.clone());
        for task in &c.tasks {
            let last = named_at.entry(task.clone()).or_default();
            *last = (*last).max(c.committed);
        }
        if let Some(lane) = &c.landed_lane {
            landed.push(lane.clone());
        }
    }
    TrunkSummary { on_main, named_at, landed }
}

type GitRead<'a> = dyn Fn(&[&str], Option<&[u8]>) -> Result<String, String> + 'a;

fn load_trunk_history(
    root: &Path,
    trunk: &str,
    now: f64,
    git: &Git,
    read: &GitRead<'_>,
) -> Result<TrunkSummary, String> {
    let tip_sha = match fleetd_infra::revlist_cache::resolve_ref_sha_no_spawn(root, trunk) {
        Some(sha) => sha,
        None => read(&["rev-parse", "--verify", trunk], None)?.trim().to_owned(),
    };
    let cutoff = now.floor() as i64 - (2 * STALE_H * 3600) as i64;
    let key = (std::fs::canonicalize(root).unwrap_or_else(|_| root.to_path_buf()), trunk.to_owned());
    let cache = trunk_history_cache();
    let prev_sha = {
        let mut guard = cache.lock().unwrap_or_else(PoisonError::into_inner);
        let next_seq = guard.seq.wrapping_add(1);
        if let Some(entry) = guard.entries.get_mut(&key) {
            if entry.since_epoch <= cutoff && entry.tip_sha == tip_sha {
                entry.commits.retain(|c| c.committed >= cutoff);
                entry.since_epoch = cutoff;
                entry.seq = next_seq;
                let summary = summarize_trunk(&entry.commits, cutoff);
                guard.seq = next_seq;
                return Ok(summary);
            }
            if entry.since_epoch <= cutoff {
                Some(entry.tip_sha.clone())
            } else {
                None
            }
        } else {
            None
        }
    };
    if let Some(prev) = prev_sha {
        let ff = fleetd_infra::revlist_cache::is_ancestor(root, &prev, &tip_sha, || {
            let got = git.call(root, &["merge-base", "--is-ancestor", &prev, &tip_sha], How { read: true, ..How::default() });
            match got.code {
                0 => Ok(true),
                1 => Ok(false),
                _ => Err(got.err),
            }
        });
        if matches!(ff, Ok(true)) {
            let range = format!("{prev}..{tip_sha}");
            let delta = read(&["log", "--format=%x1e%at%x1f%ct%x1f%s%x1f%B", &range], None)?;
            let added = parse_main_commits(&delta);
            let mut guard = cache.lock().unwrap_or_else(PoisonError::into_inner);
            let next_seq = guard.seq.wrapping_add(1);
            if let Some(entry) = guard.entries.get_mut(&key) {
                if entry.tip_sha == prev && entry.since_epoch <= cutoff {
                    entry.commits.extend(added);
                    entry.commits.retain(|c| c.committed >= cutoff);
                    entry.tip_sha = tip_sha;
                    entry.since_epoch = cutoff;
                    entry.seq = next_seq;
                    let summary = summarize_trunk(&entry.commits, cutoff);
                    guard.seq = next_seq;
                    return Ok(summary);
                }
            }
        }
    }
    let lately = format!("--since={}.hours.ago", 2 * STALE_H);
    let main = read(&["log", &lately, "--format=%x1e%at%x1f%ct%x1f%s%x1f%B", &tip_sha], None)?;
    let commits = parse_main_commits(&main);
    let summary = summarize_trunk(&commits, cutoff);
    let mut guard = cache.lock().unwrap_or_else(PoisonError::into_inner);
    if guard.entries.len() >= TRUNK_HISTORY_CAP && !guard.entries.contains_key(&key) {
        if let Some(oldest) = guard.entries.iter().min_by_key(|(_, e)| e.seq).map(|(k, _)| k.clone()) {
            guard.entries.remove(&oldest);
        }
    }
    let next_seq = guard.seq.wrapping_add(1);
    guard.seq = next_seq;
    guard.entries.insert(key, TrunkHistory { seq: next_seq, tip_sha, since_epoch: cutoff, commits });
    Ok(summary)
}

/// One commit beyond the trunk.
struct Commit {
    parents: Vec<String>,
    authored: String,
    subject: String,
    seat: String,
}

fn book_path(root: &Path) -> PathBuf {
    root.join(".state/unhanded_said.json")
}

fn dull_path(root: &Path) -> PathBuf {
    root.join(".state/unhanded_dull.json")
}

/// The dull tips the process before this one judged. A cache: one that is absent or does not read is empty, and the
/// tips are merged again.
fn kept_dull(root: &Path, now: f64) -> Dull {
    let rows: Vec<(PathBuf, String, f64)> = fleetd_infra::fs::read_regular(&dull_path(root)).ok() // fail-open-allow: a cache
        .and_then(|bytes| serde_json::from_slice(&bytes).ok()).unwrap_or_default(); // fail-open-allow: a cache
    rows.into_iter().filter(|r| (0.0..DULL_S).contains(&(now - r.2))).map(|(checkout, tip, at)| ((checkout, tip), at)).collect()
}

fn keep_dull(root: &Path, dull: &Dull) {
    let mut rows: Vec<_> = dull.iter().map(|((checkout, tip), at)| (checkout, tip, at)).collect();
    rows.sort_by(|a, b| (a.0, a.1).cmp(&(b.0, b.1)));
    if let Ok(bytes) = serde_json::to_vec(&rows) {
        let _ = fleetd_infra::fs::replace_unsynced(&dull_path(root), &bytes, fleetd_infra::fs::ReplaceOptions { mode: 0o600 });
    }
}

/// The keys already said. An absent book is empty; one that does not read is an error, so nothing is said twice.
fn said(root: &Path) -> Result<BTreeMap<String, String>, String> {
    match fleetd_infra::fs::read_regular(&book_path(root)) {
        Ok(bytes) => serde_json::from_slice(&bytes).map_err(|e| format!("unhanded book: {e}")),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(BTreeMap::new()),
        Err(e) => Err(format!("unhanded book: {e}")),
    }
}

fn not_for_main(words: &str) -> bool {
    let lower = words.to_ascii_lowercase();
    lower.contains("not for landing") || lower.contains("never lands")
        || lower.split(|c: char| !c.is_ascii_alphanumeric()).any(|w| NOT_FOR_MAIN.contains(&w) || w.starts_with("board"))
}

fn tasks_named(text: &str) -> impl Iterator<Item = &str> {
    text.split("task/").skip(1).filter_map(|rest| {
        let end = rest.find(|c: char| !c.is_ascii_digit()).unwrap_or(rest.len());
        (end > 0).then(|| &rest[..end])
    })
}

/// Whether `longer` is `name` cut again: `nameb`, `name-2`, `name-v2`, `name-recut`.
fn cut_again(name: &str, longer: &str) -> bool {
    let Some(rest) = longer.strip_prefix(name) else { return false };
    let rest = rest.strip_prefix('-').unwrap_or(rest);
    let number = rest.strip_prefix('v').unwrap_or(rest);
    matches!(rest, "a" | "b" | "c" | "d" | "recut") || (number.len() == 1 && number.bytes().all(|b| b.is_ascii_digit()))
}

/// The working directory of every process that shows one.
fn working_dirs() -> Vec<PathBuf> {
    let Ok(all) = std::fs::read_dir("/proc") else { return Vec::new() };
    all.flatten().filter_map(|e| std::fs::read_link(e.path().join("cwd")).ok()).collect()
}

impl Unhanded {
    /// Read every checkout a lease names. One that does not read adds nothing this time.
    pub fn look(&self, tasks: &crate::Tasks, doors: &Doors) -> Result<(), String> {
        let settings = Settings::load(tasks.root())?;
        let mut found = BTreeMap::<String, Vec<Row>>::new();
        if settings.unhanded_h > 0.0 {
            {
                let mut state = self.state.lock().unwrap_or_else(PoisonError::into_inner);
                let now = fleetd_infra::time::UtcTimestamp::now().map_or(0.0, |t| t.as_unix_f64());
                if state.dull.is_empty() {
                    state.dull = kept_dull(tasks.root(), now);
                }
                state.dull.retain(|_, at| (0.0..DULL_S).contains(&(now - *at)));
            }
            let grants = Book::open(tasks.root(), &settings).read()?;
            let mut held: BTreeMap<PathBuf, BTreeSet<String>> = BTreeMap::new();
            for (res, grant) in grants.all_live() {
                let repo = grant.get("repo").and_then(serde_json::Value::as_str).unwrap_or("");
                if let (Some(root), Some(lane)) = (repo.strip_suffix("/.git"), crate::custody::worktree_lane(res)) {
                    held.entry(root.into()).or_default().insert(lane.to_owned());
                }
            }
            let seen = Seen { told: said(tasks.root())?, doors, now: grants.now };
            for (root, leased) in held {
                if let Err(why) = self.checkout(tasks, &settings, &root, &leased, &seen, &mut found) {
                    eprintln!("unhanded lanes: {} not read: {why}", root.display());
                }
            }
        }
        self.state.lock().unwrap_or_else(PoisonError::into_inner).pending = found;
        Ok(())
    }

    fn checkout(&self, tasks: &crate::Tasks, settings: &Settings, root: &Path, leased: &BTreeSet<String>, seen: &Seen, found: &mut BTreeMap<String, Vec<Row>>) -> Result<(), String> {
        let git = Git { timeout: settings.board.walk_timeout };
        let read = |args: &[&str], stdin: Option<&[u8]>| {
            let got = git.call(root, args, How { stdin, raw: true, read: true, ..How::default() });
            if got.ok() { Ok(got.out) } else { Err(format!("git {}: {}", args[0], got.err)) }
        };
        let (trunk, _) = super::trunk_here(settings, &git, root)?;
        let refs = read(&["for-each-ref", "--format=%(objectname) %(committerdate:unix) %(refname)", "refs/heads/lane", "refs/remotes/origin/lane"], None)?;
        // Each lane's newest tip, of those young enough to matter.
        let mut lanes = BTreeMap::<&str, (&str, i64)>::new();
        for line in refs.lines() {
            let mut word = line.splitn(3, ' ');
            let (Some(sha), Some(at), Some(name)) = (word.next(), word.next(), word.next()) else { continue };
            let (Some((_, lane)), Ok(at)) = (name.split_once("/lane/"), at.parse::<i64>()) else { continue };
            if lanes.get(lane).is_none_or(|had| at > had.1) {
                lanes.insert(lane, (sha, at));
            }
        }
        lanes.retain(|_, (_, at)| seen.now - *at as f64 <= (STALE_H * 3600) as f64);
        if lanes.is_empty() {
            return Ok(());
        }
        let input: String = lanes.values().map(|l| format!("{}\n", l.0)).chain([format!("^{trunk}\n")]).collect();
        let log = read(&["log", "--stdin", "--format=%x1e%H%x1f%P%x1f%at%x1f%s%x1f%(trailers:key=Fleet-Seat,valueonly,separator=%x2c)"], Some(input.as_bytes()))?;
        let commits: HashMap<&str, Commit> = log.split('\x1e').filter_map(|row| {
            let mut f = row.trim_end_matches('\n').split('\x1f');
            let (sha, parents, at, subject, seat) = (f.next()?, f.next()?, f.next()?, f.next()?, f.next()?);
            let commit = Commit {
                parents: parents.split(' ').map(str::to_owned).collect(),
                authored: format!("{at} {subject}"),
                subject: subject.to_owned(),
                seat: seat.split(',').next().unwrap_or("").trim().to_owned(),
            };
            Some((sha, commit))
        }).collect();
        // Each lane's commits beyond the trunk, and all that stand below each tip.
        let mut mine = BTreeMap::<&str, (&str, i64, Vec<&Commit>)>::new();
        let mut below = HashSet::<&str>::new();
        for (lane, (tip, at)) in &lanes {
            let (mut walk, mut walked, mut own) = (vec![*tip], HashSet::new(), Vec::new());
            while let Some(sha) = walk.pop() {
                let Some((sha, commit)) = commits.get_key_value(sha) else { continue };
                if !walked.insert(*sha) {
                    continue;
                }
                walk.extend(commit.parents.iter().map(String::as_str));
                if commit.parents.len() < 2 {
                    own.push(commit);
                }
            }
            own.sort_by(|a, b| b.authored.cmp(&a.authored));
            let Some(newest) = own.first() else { continue };
            if not_for_main(lane) || not_for_main(&newest.subject) || commits.get(tip).is_some_and(|c| not_for_main(&c.subject)) {
                continue;
            }
            below.extend(walked.into_iter().filter(|sha| sha != tip));
            mine.insert(lane, (tip, *at, own));
        }
        let quiet = settings.unhanded_h * 3600.0;
        let key = |lane: &str, tip: &str| format!("{}|{lane}|{tip}", root.display());
        let dull = self.state.lock().unwrap_or_else(PoisonError::into_inner).dull.clone();
        let mut one_a_tip = HashSet::new();
        mine.retain(|lane, (tip, at, _)| {
            !below.contains(*tip)
                && one_a_tip.insert(*tip)
                && seen.now - *at as f64 >= quiet
                && !leased.contains(*lane)
                && !seen.told.contains_key(&key(lane, tip))
                && !dull.contains_key(&(root.to_path_buf(), (*tip).to_owned()))
        });
        if mine.is_empty() {
            return Ok(());
        }
        // What the trunk got lately (cached incrementally per `(repo, trunk)` tip OID): commits by identity, the tasks
        // they name and when, and the lanes they landed.
        let main = load_trunk_history(root, &trunk, seen.now, &git, &read)?;
        mine.retain(|lane, (_, at, own)| {
            !own.iter().all(|c| main.on_main.contains(&c.authored))
                && !own.iter().flat_map(|c| tasks_named(&c.subject)).any(|t| main.named_at.get(t).is_some_and(|last| last > at))
                && !main.landed.iter().any(|other| cut_again(lane, other))
        });
        if mine.is_empty() {
            return Ok(());
        }
        let trunk_tree = read(&["rev-parse", &format!("{trunk}^{{tree}}")], None)?;
        let input: String = mine.values().map(|m| format!("{trunk} {}\n", m.0)).collect();
        let merged = read(&["merge-tree", "--stdin", "--no-messages", "--name-only", "-z"], Some(input.as_bytes()))?;
        let mut fields = merged.split('\0');
        let mut changes = BTreeSet::new();
        for (lane, (tip, ..)) in &mine {
            let (Some(status), Some(tree)) = (fields.next(), fields.next()) else { return Err("git merge-tree answered short".into()) };
            for path in fields.by_ref() {
                if path.is_empty() {
                    break;
                }
            }
            if status == "1" && tree != trunk_tree.trim() {
                changes.insert(*lane);
            } else {
                self.state.lock().unwrap_or_else(PoisonError::into_inner).dull.insert((root.to_path_buf(), (*tip).to_owned()), seen.now);
            }
        }
        if changes.len() < mine.len() {
            keep_dull(tasks.root(), &self.state.lock().unwrap_or_else(PoisonError::into_inner).dull);
        }
        mine.retain(|lane, _| changes.contains(lane));
        if mine.is_empty() {
            return Ok(());
        }
        let door = (seen.doors)(root);
        let worktrees = read(&["worktree", "list", "--porcelain"], None)?;
        let mut rooms = HashMap::new();
        let mut path = "";
        for line in worktrees.lines() {
            if let Some(p) = line.strip_prefix("worktree ") {
                path = p;
            } else if let Some(lane) = line.strip_prefix("branch refs/heads/lane/") {
                rooms.insert(lane, path);
            }
        }
        let busy = working_dirs();
        let holders = old::recorded(settings, root)?.0;
        let ended: Vec<(String, String)> = mine.iter().map(|(lane, m)| {
            let seat = m.2.first().map(|c| c.seat.clone()).filter(|s| !s.is_empty())
                .or_else(|| holders.iter().find(|h| h.0 == *lane).map(|h| h.1.clone()));
            ((*lane).to_owned(), seat.unwrap_or_default())
        }).collect();
        let tips = mine.iter().map(|(lane, m)| ((*lane).to_owned(), m.0.to_owned())).collect();
        let superseded = old::superseded(tasks.root(), settings, root, &ended, &tips, seen.now);
        for (lane, seat) in ended {
            let Some((tip, at, _)) = mine.get(lane.as_str()) else { continue };
            let held = door.as_ref().and_then(|d| d.get(&(format!("lane/{lane}"), (*tip).to_owned())));
            if held == Some(&Door::Waits) || superseded.contains(&lane) {
                continue;
            }
            if rooms.get(lane.as_str()).is_some_and(|room| busy.iter().any(|cwd| cwd.starts_with(room)) || (Path::new(room).is_dir() && super::holds_files(&git, room))) {
                continue;
            }
            let Some(owner) = owner_of(tasks, root, &seat) else { continue };
            let refused = match held {
                Some(Door::Refused(why)) => Some(*why),
                _ => None,
            };
            found.entry(owner).or_default().push(Row { key: key(&lane, tip), name: lane, at: *at, refused, door: door.is_some() });
        }
        Ok(())
    }

    /// `seat`'s line, once: what it names is written down first, so no lane is named twice for the same tip.
    pub fn take(&self, root: &Path, seat: &str) -> Option<String> {
        let mut state = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        let mut rows = state.pending.get(seat)?.clone();
        rows.sort_by(|a, b| a.at.cmp(&b.at).then_with(|| a.name.cmp(&b.name)));
        rows.truncate(NAMED);
        let mut told = said(root).ok()?;
        told.extend(rows.iter().map(|r| (r.key.clone(), seat.to_owned())));
        let path = book_path(root);
        std::fs::create_dir_all(path.parent()?).ok()?;
        fleetd_infra::fs::replace_atomic(&path, &serde_json::to_vec(&told).ok()?, fleetd_infra::fs::ReplaceOptions { mode: 0o600 }).ok()?;
        state.pending.remove(seat);
        Some(line(&rows))
    }
}

/// What one look reads of the world apart from the checkouts.
struct Seen<'a> {
    told: BTreeMap<String, String>,
    doors: &'a Doors<'a>,
    now: f64,
}

fn line(rows: &[Row]) -> String {
    let names: Vec<String> = rows.iter().map(|r| r.refused.map_or_else(|| r.name.clone(), |why| format!("{} (refused: {why})", r.name))).collect();
    let came = if rows.iter().any(|r| r.refused.is_some()) { "never got in" } else { "never handed in" };
    let enter = if rows.iter().all(|r| r.door) { "`fleet land enter`" } else { "`fleet land enter` or the project's own way in" };
    let (are, merge, were, folder) = if rows.len() == 1 { ("is", "merges", "was", "its") } else { ("are", "merge", "were", "each one's") };
    format!("{} {are} finished, {merge} clean and {were} {came}: in {folder} folder {enter}, or, one that will never land, `fab work release lane/NAME --superseded REASON --tip SHA --by SHA`", names.join(", "))
}

/// Who hears of a lane `seat` wrote or held: that seat under its name of today, and the project's lead for one that is
/// gone or named by nobody.
fn owner_of(tasks: &crate::Tasks, root: &Path, seat: &str) -> Option<String> {
    use fleetd_seats::duty::{Resolved, SeatNow};
    if let Ok(Resolved::Known(now)) = tasks.who_is_now(seat) {
        if now.state != SeatNow::Gone {
            return Some(now.current);
        }
    }
    let projects = crate::lanes::projects(tasks.root()).ok()?;
    let project = projects.iter().find(|(_, r)| r.get("path").and_then(serde_json::Value::as_str).is_some_and(|p| Path::new(p) == root));
    let lead = project.and_then(|(key, r)| tasks.project_lead(r.get("name").and_then(serde_json::Value::as_str).unwrap_or(key)).ok());
    lead.or_else(|| (!seat.is_empty()).then(|| seat.to_owned()))
}
