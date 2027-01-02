//! The lanes a seat still holds a lease on and works in no more, and their two readers: the clause the seat hears
//! ([`clauses`], said by the width note when it changes) and `fab work release --old` ([`release`]), which gives back what
//! that clause counts. Nothing here ends a lane by itself, and a branch always stays.
//!
//! A lane is old when nothing moved in it for `work.old_lane_h` (its lease was not taken again and its branch got no commit)
//! and its last commit is safe elsewhere: on the trunk, or on the remote branch of its own name.
//!
//! A lane whose lease ended is in no ledger, but its branch still records who held it (`fabLeaseHolder`). Pushed, not on the
//! trunk and untouched for the stalled-lane idle window, it is named to that seat too: nothing else would ask for it again.

use super::{refused, release_lane, Opts, Panes, Stop, BUSY};
use crate::custody::Book;
use crate::git::Git;
use crate::settings::Settings;
use crate::Caller;
use fleetd_infra::filecache::FileStamp;
use serde_json::Value;
use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant, UNIX_EPOCH};

const RECORDED_CACHE_CAP: usize = 32;
const LANE_LOGS: &str = "logs/refs/heads/lane";

type RecordedCacheEntry = (PathBuf, FileStamp, Vec<(String, String)>);

static RECORDED_CACHE: OnceLock<Mutex<Vec<RecordedCacheEntry>>> = OnceLock::new();

fn recorded_cache() -> &'static Mutex<Vec<RecordedCacheEntry>> {
    RECORDED_CACHE.get_or_init(|| {
        Mutex::new(Vec::new())
    })
}

/// The lanes a clause names; the rest are a count.
const NAMED: usize = 3;
/// How long one `--old` goes on to the next lane: a caller waits for its answer, and the next call takes the rest.
const RELEASE_FOR: Duration = Duration::from_secs(40);
/// [`recorded`]'s answer: the (lane, seat) pairs it read, or why the config did not read.
type Recorded = Result<(Vec<(String, String)>, Option<String>), String>;

struct Lane {
    name: String,
    root: PathBuf,
    lease: String,
    landed: bool,
    moved: f64,
    admin: Option<PathBuf>,
}

/// One seat's leases, and the old lanes among them, the last to grow old first.
#[derive(Default)]
struct Held {
    leases: usize,
    old: Vec<Lane>,
    /// Pushed lanes of an ended lease that are not on the trunk: last move, name, and the checkout it lives in, so the
    /// clause can name a lane of another project by its project and give the release command its `--repo`.
    stalled: Vec<(f64, String, PathBuf)>,
    rooms: Vec<Lane>,
    not_old: BTreeMap<String, String>,
    not_old_info: BTreeMap<String, (PathBuf, String)>,
}

/// Every seat's lanes, or `only` one's, and why a checkout did not answer.
fn held(tasks_root: &Path, book: &Book, settings: &Settings, only: Option<&str>) -> Result<(BTreeMap<String, Held>, Vec<String>), String> {
    let (mut seats, mut unread) = (BTreeMap::<String, Held>::new(), Vec::new());
    if settings.old_lane_h <= 0.0 {
        return Ok((seats, unread));
    }
    let grants = book.read()?;
    let mut by_root: BTreeMap<PathBuf, Vec<(&str, &str, &str, f64)>> = BTreeMap::new();
    for (res, grant) in grants.all_live() {
        let word = |key: &str| grant.get(key).and_then(Value::as_str).unwrap_or("");
        let (seat, Some(lane)) = (word("holder"), res.strip_prefix("worktree:").and_then(|r| r.split_once(':')).map(|(_, l)| l)) else { continue };
        if seat.is_empty() {
            continue;
        }
        // Every seat's lease names a repository to look in: a seat whose own leases all ended still has rooms there.
        let (theirs, root) = (only.is_none_or(|o| o == seat), word("repo").strip_suffix("/.git"));
        if theirs {
            seats.entry(seat.to_owned()).or_default().leases += 1;
        }
        if let (Some(root), Some(since)) = (root, crate::clock::parse_stamp(word("ts"))) {
            let lanes = by_root.entry(root.into()).or_default();
            if theirs {
                lanes.push((lane, seat, word("lease"), since));
            }
        }
    }
    // A sweep can remove the checkout's last grant. The lanes registry supplies roots only, never
    // holders. Check the named checkout itself, not an enclosing repo; collapse linked rooms and aliases
    // to the same root a claim records. A registry failure must not hide roots the ledger still names.
    match crate::lanes::projects(tasks_root) {
        Err(why) => unread.push(format!("project registry: {why}")),
        Ok(projects) => {
            for project in projects.values() {
                if project.get("retired").is_some_and(|v| !matches!(v, Value::Null | Value::Bool(false)))
                    || project.get("kind").is_some_and(|v| !v.is_null() && v != "git")
                {
                    continue;
                }
                let Some(path) = project.get("path").and_then(Value::as_str).map(Path::new) else { continue };
                if !path.is_absolute() || !path.join(".git").exists() { continue; }
                let Some(root) = super::checkout_root(path) else { continue };
                if by_root.contains_key(&root) { continue; }
                // Only a stranded room warrants another config read: lease_locked needs the worktree
                // records and safe returns the lane logs we use to prove age. Never filter grant roots.
                let Some((_, common)) = crate::vcs::common_of(&root) else { continue };
                if common.join("worktrees").is_dir() && common.join(LANE_LOGS).is_dir() {
                    by_root.entry(root).or_default();
                }
            }
        }
    }
    let before = grants.now - settings.old_lane_h * 3600.0;
    let stalled_before = grants.now - settings.stalled_idle_h as f64 * 3600.0;
    for (root, lanes) in by_root {
        let held: BTreeSet<&str> = lanes.iter().map(|l| l.0).collect();
        let ended: Vec<(String, String)> = match recorded(settings, &root) {
            Ok((ended, None)) => ended
                .into_iter()
                .filter(|(lane, seat)| !held.contains(lane.as_str()) && only.is_none_or(|o| o == seat))
                .collect(),
            Ok((_, Some(why))) => {
                unread.push(why);
                continue;
            }
            Err(why) => {
                unread.push(format!("{}: {why}", root.display()));
                continue;
            }
        };
        if lanes.is_empty() && ended.is_empty() {
            continue;
        }
        let (landed, pushed, logs, tips) = match safe(settings, &root, tasks_root, lanes.iter().map(|l| l.0).chain(ended.iter().map(|e| e.0.as_str()))) {
            Ok(got) => got,
            Err(why) => {
                unread.push(format!("{}: {why}", root.display()));
                continue;
            }
        };
        for (lane, seat, lease, since) in lanes {
            let grew = std::fs::metadata(logs.join(lane)).and_then(|m| m.modified()).ok().and_then(|t| t.duration_since(UNIX_EPOCH).ok());
            // A branch whose log does not read may have moved a moment ago.
            let moved = grew.map(|t| t.as_secs_f64().max(since));
            let why = match moved {
                None => Some("its branch log did not read, so its age is UNKNOWN".to_owned()),
                Some(at) if at > before => Some(format!("it moved {:.1} h ago, inside {} h", (grants.now - at) / 3600.0, settings.old_lane_h)),
                Some(_) if !landed.contains(lane) && !pushed.contains(lane) => Some("it is neither landed on the trunk nor pushed to a remote".to_owned()),
                // Old: it is given back, and there is nothing to say.
                Some(_) => None,
            };
            let row = Lane { name: lane.to_owned(), root: root.clone(), lease: lease.to_owned(), landed: landed.contains(lane), admin: None, moved: moved.unwrap_or_default() };
            if let Some(why) = why {
                seats.entry(seat.to_owned()).or_default().not_old.insert(lane.to_owned(), why);
                seats.entry(seat.to_owned()).or_default().not_old_info.insert(lane.to_owned(), (root.clone(), lease.to_owned()));
            } else {
                seats.entry(seat.to_owned()).or_default().old.push(row);
            }
        }
        let gone = superseded(tasks_root, settings, &root, &ended, &tips, grants.now);
        let locked = if ended.is_empty() { BTreeMap::new() } else { lease_locked(&logs) };
        for (lane, seat) in ended {
            if locked.contains_key(&lane) && (landed.contains(&lane) || pushed.contains(&lane)) {
                let grew = std::fs::metadata(logs.join(&lane)).and_then(|m| m.modified()).ok().and_then(|t| t.duration_since(UNIX_EPOCH).ok());
                if let Some(moved) = grew.map(|t| t.as_secs_f64()).filter(|at| *at <= before) {
                    let row = Lane { name: lane.clone(), root: root.clone(), lease: String::new(), landed: landed.contains(&lane), admin: locked.get(&lane).cloned(), moved };
                    seats.entry(seat.clone()).or_default().rooms.push(row);
                }
            }
            if landed.contains(&lane) || !pushed.contains(&lane) || gone.contains(&lane) {
                continue;
            }
            let grew = std::fs::metadata(logs.join(&lane)).and_then(|m| m.modified()).ok().and_then(|t| t.duration_since(UNIX_EPOCH).ok());
            if let Some(moved) = grew.map(|t| t.as_secs_f64()).filter(|at| *at <= stalled_before) {
                let held = seats.entry(seat).or_default();
                // The clause names this lane, so the command answers for it too, and never "you hold no live lease on it".
                held.not_old.insert(lane.clone(), format!("its lease ended already and it is not on the trunk: `fab work claim {lane} --repo {repo}` takes it back to land it, or `fab work release lane/{lane} --repo {repo} --superseded REASON --tip SHA --by SHA` if it never will", repo = root.display()));
                held.stalled.push((moved, lane, root.clone()));
            }
        }
    }
    for held in seats.values_mut() {
        held.old.sort_by(|a, b| b.moved.total_cmp(&a.moved));
        held.rooms.sort_by(|a, b| b.moved.total_cmp(&a.moved));
        held.stalled.sort_by(|a, b| b.0.total_cmp(&a.0));
    }
    Ok((seats, unread))
}

/// (lane, seat) of every branch of the checkout `root` that records who last held its lease, or why the config did not read.
pub(super) fn recorded(settings: &Settings, root: &Path) -> Recorded {
    let cfg = fleetd_infra::revlist_cache::gitdirs_no_spawn(root).map(|(_, common)| common.join("config"));
    let before = cfg.as_deref().and_then(fleetd_infra::filecache::settled_file);
    let cache = recorded_cache();
    if let (Some(path), Some((stamp, true))) = (cfg.as_deref(), before) {
        let mut held = cache.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(pos) = held.iter().position(|(p, s, _)| p == path && *s == stamp) {
            let lanes = held[pos].2.clone();
            fleetd_infra::filecache::touch(&mut held, pos);
            return Ok((lanes, None));
        }
    }
    let git = Git { timeout: settings.git_timeout };
    let got = git.run(root, &["config", "--get-regexp", r"^branch\.lane/.*\.fableaseholder$"]);
    let lanes: Vec<(String, String)> = got.out.lines().filter_map(|l| {
        let (key, seat) = l.split_once(' ')?;
        Some((key.strip_prefix("branch.lane/")?.strip_suffix(".fableaseholder")?.to_owned(), seat.to_owned()))
    }).collect();
    match got.code {
        0 | 1 => {
            if let (Some(path), Some((stamp, true))) = (cfg, before) {
                if fleetd_infra::filecache::settled_file(&path).is_some_and(|(after, settled)| settled && after == stamp) {
                    let mut held = cache.lock().unwrap_or_else(|e| e.into_inner());
                    fleetd_infra::filecache::hold_newest(&mut held, RECORDED_CACHE_CAP, (path, stamp, lanes.clone()), |a, b| a.0 == b.0);
                } else {
                    cache.lock().unwrap_or_else(|e| e.into_inner()).retain(|(p, _, _)| p != &path);
                }
            }
            Ok((lanes, None))
        }
        _ => {
            if let Some(path) = cfg {
                cache.lock().unwrap_or_else(|e| e.into_inner()).retain(|(p, _, _)| p != &path);
            }
            Ok((
                Vec::new(),
                Some(format!("{}: the lease records did not read ({})", root.display(), super::unread_why(&got))),
            ))
        }
    }
}

/// The `ended` lanes whose holder filed their tip as superseded (`fab work release BRANCH --superseded`): finished with.
pub(super) fn superseded(state: &Path, settings: &Settings, root: &Path, ended: &[(String, String)], tips: &BTreeMap<String, String>, now: f64) -> BTreeSet<String> {
    let Ok((_, common)) = super::trunk_here(settings, &Git { timeout: settings.git_timeout }, root) else { return BTreeSet::new() };
    let mut by_seat: BTreeMap<&str, Vec<(String, &str)>> = BTreeMap::new();
    for (lane, seat) in ended {
        if let Some(tip) = tips.get(lane) {
            by_seat.entry(seat).or_default().push((format!("lane/{lane}"), tip));
        }
    }
    by_seat.into_iter().flat_map(|(seat, rows)| {
        let rows = rows.iter().map(|(lane, tip)| ((lane.as_str(), *tip), 0)).collect();
        crate::retire::superseded_tips(state, &common, seat, &rows, now)
    }).filter_map(|(lane, _, _)| Some(lane.strip_prefix("lane/")?.to_owned())).collect()
}

type Safe = (BTreeSet<String>, BTreeSet<String>, PathBuf, BTreeMap<String, String>);

/// Of `lanes` in the checkout `root`: those the trunk holds, those whose remote branch is at the same commit, and the folder
/// of the branches' logs. The trunk is the one this checkout last saw: no fetch.
fn safe<'a>(settings: &Settings, root: &Path, tasks_root: &Path, lanes: impl Iterator<Item = &'a str>) -> Result<Safe, String> {
    let git = Git { timeout: settings.git_timeout };
    let (trunk, common) = super::trunk_here(settings, &git, root)?;
    let (mine, theirs): (Vec<String>, Vec<String>) = lanes.map(|l| (format!("refs/heads/lane/{l}"), format!("refs/remotes/origin/lane/{l}"))).unzip();
    let list = |more: &[&str], refs: &[String]| {
        let mut args = vec!["for-each-ref", "--format=%(objectname) %(refname)"];
        args.extend(more);
        args.extend(refs.iter().map(String::as_str));
        let got = git.run(root, &args);
        if !got.ok() {
            return Err(format!("its branches did not list: {}", got.err));
        }
        Ok(got.out.lines().filter_map(|l| {
            let (sha, name) = l.split_once(' ')?;
            Some((name.split_once("/lane/")?.1.to_owned(), sha.to_owned()))
        }).collect::<BTreeMap<String, String>>())
    };
    let merged: BTreeSet<String> = list(&["--merged", &trunk], &mine)?.into_keys().collect();
    let (here, there) = (list(&[], &mine)?, list(&[], &theirs)?);
    let pushed = here.iter().filter(|(lane, sha)| there.get(*lane) == Some(*sha)).map(|(lane, _)| lane.clone()).collect();
    let landed: BTreeSet<String> = if settings.land_record_first == "on" {
        let doc = crate::workgc::land_doc_for(tasks_root);
        let project = super::project_of_root(tasks_root, root);
        merged.into_iter().chain(here.iter().filter(|(_, tip)| {
            crate::vcs::record_word(&doc, tip, project.as_deref()) == crate::vcs::RecordWord::Landed
        }).map(|(lane, _)| lane.clone())).collect()
    } else {
        merged
    };
    Ok((landed, pushed, common.join(LANE_LOGS), here))
}

/// The verdict's `state` is one of the words `lanes_landed` prints (vcs.rs:1364), not the `RETIRABLE` state word
/// inside `lane_judged`: a patch-equivalent tip comes back as `LANE_LANDED`. `LANE_UNSTARTED`, `LANE_UNLANDED` and
/// `LANE_UNKNOWN` mean the reading did not answer, so the lane stays.
fn landed_by_list(tasks_root: &Path, settings: &Settings, root: &Path, lane: &str) -> bool {
    let git = Git { timeout: settings.git_timeout };
    let (_trunk, common) = match super::trunk_here(settings, &git, root) {
        Ok(pair) => pair,
        Err(_) => return false,
    };
    let asked: BTreeSet<String> = std::iter::once(lane.to_owned()).collect();
    let doc = crate::workgc::land_doc_for(tasks_root);
    let project = super::project_of_root(tasks_root, root);
    let first = settings.land_record_first == "on";
    let shadow = (!first).then(|| tasks_root.join(".state/land-record-shadow.jsonl"));
    let mut resident = crate::board::Resident::new(settings);
    let walk = Git { timeout: settings.board.walk_timeout };
    let mut repo = crate::vcs::Repo::new(resident.kept(settings), &git, &walk, root.to_path_buf(), common, crate::vcs::CAPS, settings.board.watch_max);
    let verdict = repo.lanes_landed(&asked, &doc, project.as_deref(), first, shadow.as_deref()).remove(lane);
    verdict.map_or(false, |v| v.state == crate::vcs::LANE_LANDED)
}

/// The lanes whose room still carries a lease's lock, from git's own record of the rooms beside the branch logs at `logs`.
fn lease_locked(logs: &Path) -> BTreeMap<String, PathBuf> {
    let Some(rooms) = logs.ancestors().nth(4).and_then(|common| std::fs::read_dir(common.join("worktrees")).ok()) else { return BTreeMap::new() };
    rooms.flatten().filter_map(|room| {
        // fail-open-allow: a room git gives no lock or no branch for is not counted; the release reads both again
        let word = |name: &str| std::fs::read_to_string(room.path().join(name)).ok();
        word("locked").filter(|why| why.starts_with("lease:"))?;
        Some((word("HEAD")?.trim().strip_prefix("ref: refs/heads/lane/")?.to_owned(), room.path()))
    }).collect()
}

/// When each seat last claimed or released a lane, by this process, which serves both verbs. A clause read before that
/// moment may name what the seat just gave back.
static WORKED: Mutex<BTreeMap<(PathBuf, String), f64>> = Mutex::new(BTreeMap::new());

pub(super) fn note_worked(tasks_root: &Path, seat: &str) {
    let now = std::time::SystemTime::now().duration_since(UNIX_EPOCH).map_or(0.0, |t| t.as_secs_f64());
    WORKED.lock().unwrap_or_else(|e| e.into_inner()).insert((tasks_root.to_path_buf(), seat.to_owned()), now);
}

/// Unix seconds of `seat`'s last claim or release here, 0 when it made none.
pub fn worked_at(tasks_root: &Path, seat: &str) -> f64 {
    WORKED.lock().unwrap_or_else(|e| e.into_inner()).get(&(tasks_root.to_path_buf(), seat.to_owned())).copied().unwrap_or(0.0)
}

/// The newest of `lanes` by name, the rest as a count.
fn named(lanes: &[Lane]) -> String {
    let names: Vec<&str> = lanes.iter().take(NAMED).map(|l| l.name.as_str()).collect();
    let more = if lanes.len() > NAMED { format!(" and {} more", lanes.len() - NAMED) } else { String::new() };
    format!("{}{more}", names.join(", "))
}

/// What `release` would refuse a lane for, read from its room in one pass.
enum Keeps {
    /// Nothing: the lane goes back.
    Free,
    /// Files the room holds that no commit holds.
    Files,
    /// A room whose git directory holds no `index`. Git then names every tracked path as deleted, so the room reads as
    /// holding the whole tree as work. It holds none: the deletions are the missing index, and a commit there would
    /// record their deletion against the trunk. This is never "uncommitted files", and never a lane to commit.
    NoIndex,
}

fn keeps(git: &Git, lane: &Lane) -> Keeps {
    let Ok((path, Some(room))) = super::room_of(git, &lane.root, &lane.name, true) else { return Keeps::Free };
    if room.branch.as_deref() != Some(&format!("refs/heads/lane/{}", lane.name)) {
        return Keeps::Free;
    }
    let dirt = super::dirty_of(git, &path);
    if dirt.no_index {
        Keeps::NoIndex
    } else if dirt.kept() {
        Keeps::Files
    } else {
        Keeps::Free
    }
}

/// What each seat with old lanes hears: how many the one command ends, the newest by name, and apart from them those it
/// cannot end, for their rooms hold uncommitted files. A checkout that did not read adds nothing.
pub fn clauses(tasks: &crate::Tasks) -> Result<BTreeMap<String, String>, String> {
    clauses_with_panes(tasks, &|| {
        let state = tasks.custody_domain().map_or_else(|| tasks.root().to_owned(), |domain| domain.state_root);
        let word = std::env::var(fleetd_seats::host::METAHARNESS_ENV).unwrap_or_default();
        fleetd_seats::duty::pane_census(tasks.root(), &state, &word)
    })
}

/// Read the linked room from its registration, not a guessed checkout path. No Git or remote per room.
fn notice_path(lane: &Lane, limit: u64) -> Option<String> {
    let admin = lane.admin.as_ref()?;
    crate::retire::notice_admin(admin, limit).ok()?;
    let link = crate::retire::read_small(&admin.join("gitdir"), limit, true).ok()?;
    let git = admin.join(std::str::from_utf8(&link).ok()?.trim_end_matches(['\r', '\n']));
    let room = git.parent()?.canonicalize().ok()?;
    if !admin.join("index").is_file() || crate::vcs::gitdir_of(&room)? != admin.canonicalize().ok()? {
        return None;
    }
    Some(room.to_str()?.to_owned())
}

/// The width tick must not pay a GC pass's full status time (128 x ~230 ms). Share its count
/// ceiling, but spend at most two seconds starting and waiting for statuses across ALL seats.
/// Resume after the last attempted admin, even on timeout. No GC cursor or stale clean answers.
const NOTICE_STATUS_FOR: Duration = Duration::from_secs(2);
static NOTICE_AFTER: Mutex<BTreeMap<PathBuf, PathBuf>> = Mutex::new(BTreeMap::new());

fn clean_rooms(root: &Path, settings: &Settings, mut candidates: Vec<(PathBuf, String)>) -> BTreeSet<PathBuf> {
    let mut clean = BTreeSet::new();
    let after = NOTICE_AFTER.lock().unwrap_or_else(|e| e.into_inner()).remove(root);
    if let Some(last) = after {
        let start = candidates.partition_point(|(admin, _)| admin <= &last);
        candidates.rotate_left(start);
    }
    let start = Instant::now();
    let mut tried = 0;
    for (admin, path) in candidates.iter().take(settings.reap_max_per_pass) {
        let left = NOTICE_STATUS_FOR.saturating_sub(start.elapsed());
        // Leave a normal status window for the next room rather than repeatedly timing it out at the edge.
        if left < Duration::from_millis(250) { break; }
        let git = Git { timeout: settings.git_timeout.min(left) };
        let how = crate::git::How { read: true, env: &[("GIT_NO_LAZY_FETCH", "1")], ..Default::default() };
        let dirt = super::dirty_with(&git, path, how);
        tried += 1;
        if !dirt.no_index && !dirt.kept() && start.elapsed() < NOTICE_STATUS_FOR
            && crate::retire::notice_index(admin, settings.retire.index_entry_cap)
        {
            clean.insert(admin.clone());
        }
    }
    if tried > 0 && tried < candidates.len() {
        NOTICE_AFTER.lock().unwrap_or_else(|e| e.into_inner()).insert(root.to_owned(), candidates[tried - 1].0.clone());
    }
    clean
}

pub fn clauses_with_panes(tasks: &crate::Tasks, panes: Panes) -> Result<BTreeMap<String, String>, String> {
    let settings = Settings::load(tasks.root())?;
    let (mut seats, _) = held(tasks.root(), &Book::open(tasks.root(), &settings), &settings, None)?;
    // Only the notice filters candidates. Release must still explain every refusal on a fresh reading.
    let paths: BTreeMap<_, _> = seats.values().flat_map(|h| &h.rooms).filter_map(|lane| {
        Some((lane.admin.clone()?, notice_path(lane, settings.retire.output_bytes)?))
    }).collect();
    let mut candidates = Vec::new();
    if !paths.is_empty() {
        if let Ok(bound) = panes() {
            let census = crate::board::occupants(&paths.values().map(String::as_str).collect::<Vec<_>>());
            if census.read {
                for (admin, path) in paths {
                    let room = Path::new(&path);
                    if super::room_custody(census.held(room, Path::new(crate::board::PROC)), || Ok(bound.at(room))).is_ok() {
                        candidates.push((admin, path));
                    }
                }
            }
        }
    }
    let free = clean_rooms(tasks.root(), &settings, candidates);
    for h in seats.values_mut() {
        h.rooms.retain(|lane| lane.admin.as_ref().is_some_and(|admin| free.contains(admin)));
    }
    let git = Git { timeout: settings.git_timeout };
    let idle_h = settings.stalled_idle_h;
    let own_of = |seat: &str| -> Option<String> {
        let state = tasks.seat_domain().state_root;
        fleetd_seats::keycheck::recorded_lending_facts(tasks.root(), &state, seat).ok().flatten().and_then(|(p, _)| p)
    };
    let project_key = |p: &str| crate::custodyserve::project_key(tasks.root(), Some(p)).unwrap_or_else(|| p.to_owned());
    let project_of = |root: &Path| super::project_of_root(tasks.root(), root).unwrap_or_else(|| root.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default());
    Ok(seats.into_iter().filter(|(_, h)| !h.old.is_empty() || !h.stalled.is_empty() || !h.rooms.is_empty()).map(|(seat, h)| {
        let stalled = (!h.stalled.is_empty()).then(|| {
            let own = own_of(&seat).map(|o| project_key(&o));
            // The first root among this seat's leases: its project is the seat's own when its record names none.
            let first = h.stalled.iter().map(|(_, _, r)| r.as_path()).next();
            let named = |entry: &(f64, String, PathBuf)| -> String {
                let (_, lane, root) = entry;
                let proj = project_of(root);
                let own_here = own.as_ref().map_or_else(|| first.is_some_and(|f| f == root.as_path()), |o| *o == project_key(&proj));
                if own_here { lane.clone() } else { format!("{proj}:{lane}") }
            };
            let names: Vec<String> = h.stalled.iter().take(NAMED).map(|e| named(e)).collect();
            let more = if h.stalled.len() > NAMED { format!(" and {} more", h.stalled.len() - NAMED) } else { String::new() };
            let (noun, are) = if h.stalled.len() == 1 { ("lane", "is") } else { ("lanes", "are") };
            // When every named lane is of one other project, both claim and release carry --repo ROOT for it.
            let repo_flag = || -> String {
                let roots: Vec<&PathBuf> = h.stalled.iter().take(NAMED).map(|e| &e.2).collect();
                let first = roots.first().copied();
                let all_one = first.is_some_and(|f| roots.iter().all(|r| *r == f));
                if !all_one { return String::new(); }
                let Some(root) = first else { return String::new() };
                let proj = project_of(root);
                let own_here = own.as_ref().map_or_else(|| first.is_some_and(|f| f == root), |o| *o == project_key(&proj));
                if own_here { String::new() } else { format!(" --repo {}", root.display()) }
            };
            let flag = repo_flag();
            format!("{} {noun} of yours whose lease ended {are} pushed, not on the trunk and untouched for {idle_h} h: {}{more}. `fab work claim LANE{flag}` takes one back to land it; one that will never land leaves this line by `fab work release lane/LANE --superseded REASON --tip SHA --by SHA{flag}`", h.stalled.len(), names.join(", "))
        });
        let rooms = (!h.rooms.is_empty()).then(|| {
            let (noun, stand) = if h.rooms.len() == 1 { ("room", "stands") } else { ("rooms", "stand") };
            format!("{} {noun} of yours whose lease ended still {stand} on disk: {}. `fab work release --old` takes each that holds no uncommitted files; branches stay", h.rooms.len(), named(&h.rooms))
        });
        let stalled = match (rooms, stalled) {
            (Some(r), Some(s)) => Some(format!("{r}. {s}")),
            (r, s) => r.or(s),
        };
        if h.old.is_empty() {
            return (seat, stalled.unwrap_or_default());
        }
        let and_stalled = |said: String| stalled.as_ref().map_or_else(|| said.clone(), |s| format!("{said}. {s}"));
        let (kept, free, no_index): (Vec<Lane>, Vec<Lane>, Vec<Lane>) = h.old.into_iter().fold(
            (Vec::new(), Vec::new(), Vec::new()),
            |(mut kept, mut free, mut no_index), l| {
                match keeps(&git, &l) {
                    Keeps::Files => kept.push(l),
                    Keeps::NoIndex => no_index.push(l),
                    Keeps::Free => free.push(l),
                }
                (kept, free, no_index)
            },
        );
        // A room with no index is named beside the others and never as uncommitted files: "commit them there" on one
        // of these would record the deletion of every file in the tree against the trunk.
        let more_no_index = || format!("{} more hold no index and stay: {}. {}", no_index.len(), named(&no_index), super::no_index_why());
        if free.is_empty() {
            let held = if kept.is_empty() {
                format!("hold no index: {}. {}", named(&no_index), super::no_index_why())
            } else {
                format!("hold uncommitted files: {}. Commit them there, or say why they stay", named(&kept))
            };
            let apart = if kept.is_empty() || no_index.is_empty() { String::new() } else { format!(". {}", more_no_index()) };
            return (seat, and_stalled(format!("{} of your {} git lanes are old and {held}{apart}", kept.len() + no_index.len(), h.leases)));
        }
        let landed = free.iter().filter(|l| l.landed).count();
        let apart = if kept.is_empty() { String::new() } else {
            format!(". {} more hold uncommitted files and stay: {}: commit them there, or say why", kept.len(), named(&kept))
        };
        let apart = if no_index.is_empty() { apart } else { format!("{apart}. {}", more_no_index()) };
        let said = format!("{} of your {} git lanes are old: {landed} landed, {} pushed, none touched for {} h: {}. Give back what you are done with: `fab work release --old` ends them all, `fab work release --old LANE...` some. Branches stay, and so does a room with a live process{apart}",
            free.len(), h.leases, free.len() - landed, settings.old_lane_h, named(&free));
        (seat, and_stalled(said))
    }).collect())
}

/// `--old [LANE...]`: the caller's own old lanes, or those of them it names, each given back as `release LANE --lease ID` does.
pub(super) fn release(tasks: &crate::Tasks, settings: &Settings, opts: &Opts, pos: &[String], cwd: &str, caller: &Caller, panes: Panes) -> Result<Vec<String>, Stop> {
    if opts.keys().any(|k| !["--old", "--seat"].contains(k)) {
        return refused("fab work: --old gives back your own old lanes and takes only their names; nothing released", 2);
    }
    let seat = super::actor("release", opts, caller)?;
    let book = &Book::open(tasks.root(), settings);
    let (mut seats, unread) = held(tasks.root(), book, settings, Some(seat))?;
    let mut own = seats.remove(seat).unwrap_or_default();
    let mut old = std::mem::take(&mut own.old);
    old.append(&mut own.rooms);
    let not_old = std::mem::take(&mut own.not_old);
    let not_old_info = std::mem::take(&mut own.not_old_info);
    let mut lines: Vec<String> = unread.into_iter().map(|why| format!("fab work: UNKNOWN, not looked at: {why}")).collect();
    for p in pos.iter() {
        if old.iter().any(|l| l.name == **p) {
            continue;
        }
        let Some(why) = not_old.get(p.as_str()) else {
            lines.push(format!("fab work: lane/{p} is not an old lane of yours: you hold no live lease on it; it stays"));
            continue;
        };
        if !why.contains("neither landed on the trunk nor pushed") {
            lines.push(format!("fab work: lane/{p} is not an old lane of yours: {why}; it stays"));
            continue;
        }
        let Some((root, lease)) = not_old_info.get(p.as_str()) else {
            lines.push(format!("fab work: lane/{p} is not an old lane of yours: {why}; it stays"));
            continue;
        };
        if !landed_by_list(tasks.root(), settings, root, p) {
            lines.push(format!("fab work: lane/{p} is not an old lane of yours: {why}; it stays"));
            continue;
        }
        // Landed by patch identity: give it back by name, as `release LANE --lease ID` does.
        let mut own: Opts = [("--lease", lease.clone()), ("--repo", root.display().to_string()), ("--seat", seat.to_owned())].into_iter().collect();
        own.retain(|_, word| !word.is_empty());
        let give = || release_lane(tasks, book, settings, &own, std::slice::from_ref(p), cwd, caller, None, panes, false);
        // Another seat's read of the repository refuses for a second at a time; each ask waits for it anew, and the
        // wait ends with the same bound the old lanes' release below uses.
        let named_for = Instant::now();
        let mut got = give();
        while matches!(&got, Err(Stop::Refused(why, _) | Stop::Unknown(why)) if why.contains(BUSY)) && named_for.elapsed() <= RELEASE_FOR {
            got = give();
        }
        match got {
            Ok(said) => {
                lines.push(format!("fab work: lane/{} given back; its branch stays", p));
                lines.extend(said.into_iter().filter(|l| l.contains("job output(s)")));
            }
            Err(Stop::Refused(why, _)) => lines.push(format!("fab work: lane/{} stays yours: {}", p, why.trim_start_matches("fab work: "))),
            Err(Stop::Unknown(why)) => lines.push(format!("fab work: lane/{} stays yours: UNKNOWN: {why}", p)),
        }
    }
    // No second pass over `pos`: the loop above answers every lane the caller NAMED, one line each. A named lane that
    // is in `old` was skipped there and is released below; a named lane it refused got its line there. A pass that
    // pushed again would read one refusal twice — and would push "not an old lane ... neither landed" after a room
    // already told "stays yours: DIRTY".
    let (started, mut left) = (Instant::now(), 0);
    for lane in old.iter().filter(|l| pos.is_empty() || pos.contains(&l.name)) {
        if started.elapsed() > RELEASE_FOR {
            left += 1;
            continue;
        }
        let mut own: Opts = [("--lease", lane.lease.clone()), ("--repo", lane.root.display().to_string()), ("--seat", seat.to_owned())].into_iter().collect();
        own.retain(|_, word| !word.is_empty());
        let give = || release_lane(tasks, book, settings, &own, std::slice::from_ref(&lane.name), cwd, caller, None, panes, false);
        // Another seat's read of the repository refuses for a second at a time; each ask waits for it anew.
        let mut got = give();
        while matches!(&got, Err(Stop::Refused(why, _) | Stop::Unknown(why)) if why.contains(BUSY)) && started.elapsed() <= RELEASE_FOR {
            got = give();
        }
        lines.push(match got {
            Ok(said) => std::iter::once(format!("fab work: lane/{} given back; its branch stays", lane.name))
                .chain(said.into_iter().filter(|l| l.contains("job output(s)"))).collect::<Vec<_>>().join("\n"),
            Err(Stop::Refused(why, _)) => format!("fab work: lane/{} stays yours: {}", lane.name, why.trim_start_matches("fab work: ")),
            Err(Stop::Unknown(why)) => format!("fab work: lane/{} stays yours: UNKNOWN: {why}", lane.name),
        });
    }
    if left > 0 {
        lines.push(format!("fab work: {left} more: run it again"));
    }
    if lines.is_empty() {
        // "you hold no old lane" was read as "you hold no lane".
        lines.push(if own.leases == 0 { "fab work: you hold no lane".into() } else {
            format!("fab work: none of your {} lanes is old (landed or pushed, and untouched for {} h); nothing released. fab work list shows them, fab work release LANE --lease ID gives one back now", own.leases, settings.old_lane_h)
        });
    }
    Ok(lines)
}
