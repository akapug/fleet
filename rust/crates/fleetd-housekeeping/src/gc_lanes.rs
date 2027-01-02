//! 70 finished lanes lay since December 29 with nobody handing them in
//! (journal/2026-12-31-unlanded-lanes.md); most were overtaken by then, because nobody asked in time. Nothing NEW is
//! watched here: the hourly work pass ([`crate::gc_work::work_gc_walk`]) already walks every registered project and
//! judges its rooms, and [`fleetd_tasks::lanes_unlanded`] already knows how to ask git for the lanes a trunk does not
//! reach, their author (the `Fleet-Seat` trailer) and whether the trunk holds their content. This is the row that tells
//! each author, ONE row per author with all of its quiet finished lanes:
//!
//! The ask is said ONCE per lane and tip through the resident's own say ledger (`gc.lanes`, the same law `gc.landed`
//! and `gc.pushed` keep), so a second pass is silent; a lane that moves to a new tip is a new `about`.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

use serde_json::{json, Value};

use fleetd_tasks::lanes_unlanded::{self as ask, Lane};
use fleetd_tasks::workgc::LandDoc;

pub const MIN_AGE_S: f64 = 2.0 * 3600.0;
/// A lane older than this was overtaken long ago and its author has had the day; the room sweeper keeps its room.
pub const MAX_AGE_S: f64 = 48.0 * 3600.0;
/// The ref prefix whose names are the lanes.
const LANE_REFS: &str = "refs/heads/lane/";
/// The trunk a lane is judged against, and the remote-tracking ref that stands in when the checkout has no local one.
const TRUNK: &str = "refs/heads/main";
const TRUNK_REMOTE: &str = "refs/remotes/origin/main";
/// git's deadline for one project's two calls.
const GIT_S: f64 = 20.0;
/// The say ledger's kind for these rows.
pub const SAY_KIND: &str = "gc.lanes";
pub const PROBE_S: std::time::Duration = std::time::Duration::from_secs(60);

/// What one pass spends asking git about rooms the work pass never proved: the say ledger a lane already told
/// at this tip is read from, and when this pass stops asking — shared across every project the pass reads.
pub struct Probe<'a> {
    /// The resident's say ledger: a lane already told at this tip ([`SAY_KIND`] episode sent) is never probed.
    pub say: &'a fleetd_bones::say::SayBook,
    /// No room is asked after this moment ([`PROBE_S`] from the start of the pass).
    pub until: std::time::Instant,
    /// The task rows, read once a project: a lane whose row has ended since its tip is settled ([`ended_lanes`]).
    pub tasks: &'a fleetd_tasks::Tasks,
}

/// One lane the ask would tell its author about: its name, how old its tip is, the seat that wrote it, the project
/// checkout its ref lives in, and whether it has a folder to enter.
#[derive(Clone, Debug, PartialEq)]
pub struct Owed {
    pub lane: String,
    pub tip: String,
    /// Whether the lane has NO folder to enter — a `.room-gone` tombstone or no folder at all — so the way back in
    /// is [`row_text`]'s claim, not `fleet land enter`.
    pub no_folder: bool,
    pub project: String,
    pub age_s: f64,
    pub seat: String,
}

#[derive(Clone, Debug, PartialEq)]
pub struct Unproven {
    /// The project checkout the lane's ref lives in.
    pub project: String,
    pub lane: String,
    pub tip: String,
    pub age_s: f64,
    /// The seat that wrote the tip or holds its claim; empty when neither names one.
    pub seat: String,
}

#[derive(Clone, Debug, PartialEq)]
pub struct Seatless {
    /// The project checkout the lane's ref lives in.
    pub project: String,
    pub lane: String,
    pub tip: String,
    pub age_s: f64,
}

/// What one project's ask read: the lanes to tell about, the lanes whose rooms git could not prove clean or dirty,
/// why git was not read whole (None when it was), and the finished lanes no author could be named for.
#[derive(Default, Debug)]
pub struct Read {
    pub owed: Vec<Owed>,
    pub unproven: Vec<Unproven>,
    pub why: Option<String>,
    /// Finished lanes judged not on main that carry no `Fleet-Seat` trailer and no claim and no proven superseded
    /// receipt: named once a day to the land expert, never guessed at and never asked of an author that does not exist.
    pub seatless: Vec<Seatless>,
}

/// A room's git dir, from its own `.git` file's `gitdir:` line, or None when it holds none.
/// fail-open-allow: a folder whose `.git` does not read holds no room this ask can judge, and says so as unclean.
fn admin_dir(folder: &Path) -> Option<PathBuf> {
    // fail-open-allow: the room's own `.git` file, read the way the work pass reads it (`retire::read_small`); one that
    // does not read holds no room this ask can judge, and it says so by calling the folder unclean.
    let rel = fleetd_infra::fs::read_regular(&folder.join(".git")).map(|b| String::from_utf8_lossy(&b).into_owned()).ok()?.trim().strip_prefix("gitdir: ")?.trim().to_string();
    if rel.is_empty() {
        return None;
    }
    Some(if rel.starts_with('/') { PathBuf::from(rel) } else { folder.join(rel) })
}

/// What the work pass's kept answers prove about a lane's room folder.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FolderState {
    /// A kept answer proves it clean inside its bound.
    Clean,
    /// A kept answer proves it dirty.
    Dirty,
    Unproven,
}

/// The room folder's state as the work pass's kept answers prove it, read the way the work pass reads it (called from [`pass`]): never a process of its own.
pub fn folder_state(folder: &Path) -> FolderState {
    let Some(common) = fleetd_infra::routeread::common_gitdir(folder) else { return FolderState::Unproven };
    let Some(admin) = admin_dir(folder) else { return FolderState::Unproven };
    // The work pass's own kept answers: dirty is proved by a live `git status` it ran, and clean by one it ran inside
    // its bound. Neither read here spawns git.
    let trunk_ignores = |_: &str| String::new();
    if fleetd_tasks::workgc::room_is_dirty(folder, &admin, &common, &trunk_ignores, KEEP_BYTES) {
        return FolderState::Dirty;
    }
    if fleetd_tasks::workgc::room_is_clean(folder, &admin, &common, crate::unix_now_f64() as i64, KEEP_BYTES) {
        return FolderState::Clean;
    }
    FolderState::Unproven
}

/// The work pass's kept-answer budget for a room's dirt and cleanness (`work.git_kept_bytes`'s default).
const KEEP_BYTES: usize = 8 << 20;

/// The trunk of `at`, by the name its remote gives it (`main` without one): the newer of the local branch and the
/// remote-tracking one (by committer epoch, ties to the local one), so a stale local branch never false-pages lanes
/// already landed. None when neither resolves.
pub fn trunk_of(at: &str) -> Result<Option<String>, String> {
    let (local, remote) = match fleetd_infra::trunk::start_from(Path::new(at), None)? {
        Some(trunk) => (format!("refs/heads/{}", trunk.branch()), trunk.name),
        None => (TRUNK.to_owned(), TRUNK_REMOTE.to_owned()),
    };
    let out = ask::git_out(
        at,
        &["for-each-ref", "--format=%(refname)%00%(objecttype)%00%(objectname)%00%(committerdate:unix)", &local, &remote],
        GIT_S,
        None,
    )?;
    let mut best: Option<(String, i64)> = None;
    for line in out.lines() {
        let mut it = line.split('\0');
        let Some(name) = it.next().map(str::trim) else { continue };
        let Some(obj_type) = it.next().map(str::trim) else { continue };
        let Some(oid) = it.next().map(str::trim) else { continue };
        let epoch: i64 = it.next().and_then(|s| s.trim().parse().ok()).unwrap_or(0);
        if obj_type != "commit" || (name != local && name != remote) || !ask::is_oid(oid) {
            continue;
        }
        let better = match &best {
            None => true,
            Some((cur_name, cur_epoch)) => epoch > *cur_epoch || (epoch == *cur_epoch && name == local && *cur_name != local),
        };
        if better {
            best = Some((name.to_string(), epoch));
        }
    }
    Ok(best.map(|(name, _)| name))
}

/// The seat each lane's claim record names — `branch.lane/<lane>.fabLeaseHolder`, what `fab work claim` writes and the
/// lease record `fab work list` reads — for the tips that carry no `Fleet-Seat` trailer (some projects' commits name
/// none). One `git config --local --list`, read only when a candidate lane needs it; a git that will not answer names
/// no seats, so those lanes count as seatless rather than guess.
fn lane_holders(at: &str) -> BTreeMap<String, String> {
    let Ok(out) = ask::git_out(at, &["config", "--local", "--list"], GIT_S, None) else { return BTreeMap::new() };
    out.lines()
        .filter_map(|line| {
            let (key, seat) = line.split_once('=')?;
            let lane = key.strip_prefix("branch.lane/")?.strip_suffix(".fableaseholder")?;
            let seat = seat.trim();
            (!seat.is_empty()).then(|| (format!("lane/{lane}"), seat.to_string()))
        })
        .collect()
}

/// One project's ask: the lanes its author is told about. `doc` is the bound land doc: its `waits` are the tips handed
/// in at the door with no answer, and a tip standing in its `rows` without an `out` is landed — left out before the
/// content judging, so a squash-landed lane is never named. `state` is the fleet's global root the superseded
/// receipts' intent journal lives under. `probe` is the pass's room-probe budget and ask ledger: lanes whose rooms
/// nobody proved are asked of git there once each, inside it.
pub fn read_project(at: &str, state: &Path, doc: &LandDoc, now: f64, probe: &Probe) -> Read {
    let trunk = match trunk_of(at) {
        Ok(Some(trunk)) => trunk,
        Ok(None) => return Read { why: Some("no main to judge the lanes against".into()), ..Read::default() },
        Err(why) => return Read { why: Some(why), ..Read::default() },
    };
    let (lanes, partial) = match ask::lanes_off_main(at, trunk.as_str(), LANE_REFS, GIT_S) {
        Ok(got) => got,
        Err(why) => return Read { why: Some(why), ..Read::default() },
    };
    // A `for-each-ref` that came near git's own cap may be cut, so its lane list is a lower bound: the project says
    // nothing rather than telling an author about a lane it did not see whole.
    if partial {
        return Read { why: Some("for-each-ref output hit cap; lanes not judged whole".into()), ..Read::default() };
    }
    // Between two and 48 hours old, not waiting at the door, and not a tip the land record says landed: an ask already
    // open is the author's to answer, and a landed tip is off the ask before git is asked about its content.
    let quiet: Vec<Lane> = lanes
        .into_iter()
        .filter(|l| now - l.epoch >= MIN_AGE_S && now - l.epoch <= MAX_AGE_S)
        .filter(|l| !doc.waits.contains(&l.tip) && doc.rows.get(l.tip.as_str()).is_none_or(|row| row.out.is_some()))
        .collect();
    if quiet.is_empty() {
        return Read::default();
    }
    let tips: Vec<String> = quiet.iter().map(|l| l.tip.clone()).collect();
    let (base_commit, base_tree) = match ask::trunk_ids(at, trunk.as_str(), GIT_S) {
        Ok(ids) => ids,
        // A read that could not be made says nothing: the next pass asks again.
        Err(why) => return Read { why: Some(why), ..Read::default() },
    };
    let (landed, cut) = match ask::content_landed(at, &base_commit, &base_tree, &tips, GIT_S) {
        Ok(got) => got,
        Err(why) => return Read { why: Some(why), ..Read::default() },
    };
    // `content_landed` answers one line per tip it judged, in its own order, so pair by tip, not by index. A tip it did
    // not judge may be on main: it is left out of the ask and counted in `why` ("N not judged"), never named — while
    // the tips it DID judge are still asked about.
    let landed_by_tip: BTreeMap<&str, bool> = landed.iter().map(|(tip, holds)| (tip.as_str(), *holds)).collect();
    let mut holders: Option<BTreeMap<String, String>> = None;
    let mut seatless: Vec<Seatless> = Vec::new();
    let mut owed = Vec::new();
    let mut unproven = Vec::new();
    let quiet: Vec<_> = quiet.into_iter().filter(|l| landed_by_tip.get(l.tip.as_str()).copied() == Some(false)).collect();
    let ended = ended_lanes(probe.tasks, &quiet.iter().map(|l| (l.lane.as_str(), l.epoch)).collect::<Vec<_>>());
    for l in quiet.into_iter().filter(|l| !ended.contains(&l.lane)) {
        let folder = lane_root(Path::new(at)).join(lane_name(&l.lane));
        let room_gone = fleetd_tasks::gone::is(&folder);
        let no_folder = room_gone || !folder.is_dir();
        let gate = if no_folder { FolderState::Clean } else { folder_state(&folder) };
        if gate == FolderState::Dirty {
            continue;
        }
        let mut seat = l.seats.first().cloned().unwrap_or_default();
        if seat.is_empty() {
            if holders.is_none() {
                holders = Some(lane_holders(at));
            }
            seat = holders.as_ref().and_then(|h| h.get(&l.lane).cloned()).unwrap_or_default();
        }
        if gate == FolderState::Unproven {
            unproven.push(Unproven { project: at.to_owned(), lane: l.lane, tip: l.tip, age_s: now - l.epoch, seat });
            continue;
        }
        if seat.is_empty() {
            seatless.push(Seatless { project: at.to_owned(), lane: l.lane, tip: l.tip, age_s: now - l.epoch });
            continue;
        }
        owed.push(Owed { lane: l.lane, tip: l.tip, no_folder, project: at.to_owned(), age_s: now - l.epoch, seat });
    }
    let rows: Vec<(String, String, String)> = owed
        .iter()
        .map(|o| (o.seat.clone(), o.lane.clone(), o.tip.clone()))
        .chain(unproven.iter().map(|u| (u.seat.clone(), u.lane.clone(), u.tip.clone())))
        .chain(seatless.iter().map(|s| (String::new(), s.lane.clone(), s.tip.clone())))
        .collect();
    let settled = settled_tips(at, state, &rows, now);
    if !settled.is_empty() {
        let is_settled = |lane: &str, tip: &str| settled.contains(&(lane.to_owned(), tip.to_owned()));
        owed.retain(|o| !is_settled(&o.lane, &o.tip));
        unproven.retain(|u| !is_settled(&u.lane, &u.tip));
        seatless.retain(|s| !is_settled(&s.lane, &s.tip));
    }
    let mut candidates = Vec::with_capacity(unproven.len());
    for u in unproven {
        let told = !u.seat.is_empty()
            && probe.say.episode(SAY_KIND, &key_of(&u.seat, &u.lane, &u.tip)).is_some_and(|ep| ep.sent > 0);
        if told {
            owed.push(Owed { lane: u.lane, tip: u.tip, no_folder: false, project: at.to_owned(), age_s: u.age_s, seat: u.seat });
        } else {
            candidates.push(u);
        }
    }
    let n = candidates.len();
    if n > 0 {
        candidates.rotate_left(((now / 3600.0) as i64).rem_euclid(n as i64) as usize);
    }
    let mut unproven_left = Vec::new();
    for u in candidates {
        if std::time::Instant::now() >= probe.until {
            unproven_left.push(u);
            continue;
        }
        let folder = lane_root(Path::new(at)).join(lane_name(&u.lane));
        match fleetd_tasks::resident::lanefill::room_is_clean(&folder) {
            Ok(true) if u.seat.is_empty() => seatless.push(Seatless { project: u.project, lane: u.lane, tip: u.tip, age_s: u.age_s }),
            Ok(true) => owed.push(Owed { lane: u.lane, tip: u.tip, no_folder: false, project: at.to_owned(), age_s: u.age_s, seat: u.seat }),
            Ok(false) => {}
            Err(_) => unproven_left.push(u),
        }
    }
    Read { owed, unproven: unproven_left, why: cut, seatless }
}

/// The lanes whose every named task row ended after their tip was written: the row says what became of the work, so
/// nobody is told to hand in what it overtook. A lane that names no row, or got a commit after its row ended, is
/// asked about, and all are when the rows do not read.
fn ended_lanes(tasks: &fleetd_tasks::Tasks, lanes: &[(&str, f64)]) -> BTreeSet<String> {
    let named: Vec<(&str, f64, Vec<String>)> =
        lanes.iter().map(|(lane, epoch)| (*lane, *epoch, fleetd_tasks::custody::lane_task_ids(&lane_name(lane)))).filter(|(_, _, ids)| !ids.is_empty()).collect();
    if named.is_empty() {
        return BTreeSet::new();
    }
    let ids: BTreeSet<&str> = named.iter().flat_map(|(_, _, ids)| ids.iter().map(String::as_str)).collect();
    let keep = |row: &serde_json::Map<String, Value>| ids.contains(fleetd_tasks::record::s(row, "id")) && fleetd_tasks::record::closed(row);
    let Ok(rows) = tasks.rows_where(keep) else { return BTreeSet::new() };
    let at: BTreeMap<&str, f64> = rows.iter().filter_map(Value::as_object).filter_map(|r| Some((fleetd_tasks::record::s(r, "id"), fleetd_tasks::duetruth::closed_at(r)?))).collect();
    named.into_iter().filter(|(_, epoch, ids)| ids.iter().all(|id| at.get(id.as_str()).is_some_and(|at| at >= epoch))).map(|(lane, ..)| lane.to_owned()).collect()
}

/// The (lane, tip) pairs among `rows` — (seat, lane, tip), seat "" a lane no seat could be named for — whose tip was
/// filed as superseded (`fab work release --superseded`), settled and never named: the receipt
/// [`fleetd_tasks::retire::superseded_tips`] reads is keyed on the seat, the lane and the exact tip, so a lane that moved
/// to a new tip is asked again and a receipt for another lane settles nothing; another seat's settles it where its
/// successor was proven, and a lane that names no seat is settled by such a one alone. A checkout whose git
/// dir does not read, or a receipt journal that does not, settles nothing either — the lane is asked, the direction
/// that reaches its author.
fn settled_tips(at: &str, state: &Path, rows: &[(String, String, String)], now: f64) -> BTreeSet<(String, String)> {
    if rows.is_empty() {
        return BTreeSet::new();
    }
    let Some((_, common)) = fleetd_tasks::vcs::common_of(Path::new(at)) else { return BTreeSet::new() };
    let mut by_seat: BTreeMap<&str, BTreeMap<(&str, &str), i64>> = BTreeMap::new();
    for (seat, lane, tip) in rows {
        by_seat.entry(seat.as_str()).or_default().insert((lane.as_str(), tip.as_str()), 0);
    }
    by_seat
        .into_iter()
        .flat_map(|(seat, rows)| {
            fleetd_tasks::retire::superseded_tips(state, &common, seat, &rows, now)
                .into_iter()
                .map(|(lane, head, _)| (lane, head))
        })
        .collect()
}

/// `<repo>-wt`, the canonical lane root beside the checkout (the work pass's own).
pub fn lane_root(root: &Path) -> PathBuf {
    let name = root.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
    root.with_file_name(format!("{name}-wt"))
}

/// The folder's own name for a lane: its name past `lane/`, the room's name on the board.
pub fn lane_name(lane: &str) -> String {
    lane.strip_prefix("lane/").unwrap_or(lane).to_string()
}

/// What the ask read and what it would say: one row per author, the projects git could not read whole, the lanes
/// whose rooms' cleanness is unproven, and the seatless lanes.
#[derive(Default, Debug)]
pub struct Got {
    pub rows: Vec<Value>,
    /// (project, why) for every project not read whole this pass.
    pub unread: Vec<(String, String)>,
    pub lanes: usize,
    /// Finished lanes whose rooms git could not prove clean or dirty this pass — a probe error or past the
    /// pass's [`PROBE_S`] — across every project: said once, never asked.
    pub unproven: Vec<Unproven>,
    /// Finished lanes no author could be named for, across every project: named once a day to the land expert.
    pub seatless: Vec<Seatless>,
}

/// Every registered project's finished lanes, grouped by the seat that wrote them (or holds their claim): ONE row per author.
pub fn read_all(repos: &[PathBuf], state: &Path, doc: &LandDoc, now: f64, probe: &Probe) -> Got {
    let mut by_seat: BTreeMap<String, Vec<Owed>> = BTreeMap::new();
    let mut unread = Vec::new();
    let mut unproven = Vec::new();
    let mut lanes = 0;
    let mut seatless: Vec<Seatless> = Vec::new();
    // An unreadable land record proves nothing landed and nothing waits: every project is unread, and none is asked.
    if doc.unreadable {
        unread = repos
            .iter()
            .map(|root| (root.display().to_string(), "the land record could not be read".to_owned()))
            .collect();
        return Got { rows: Vec::new(), unread, lanes: 0, unproven, seatless };
    }
    let n = repos.len();
    let turn = if n > 1 { ((now / 3600.0) as i64).rem_euclid(n as i64) as usize } else { 0 };
    for i in 0..n {
        let root = &repos[(turn + i) % n];
        let at = root.display().to_string();
        let got = read_project(&at, state, doc, now, probe);
        seatless.extend(got.seatless);
        if let Some(why) = got.why {
            unread.push((at.clone(), why));
        }
        lanes += got.owed.len();
        unproven.extend(got.unproven);
        for owed in got.owed {
            by_seat.entry(owed.seat.clone()).or_default().push(owed);
        }
    }
    let rows = by_seat
        .into_iter()
        .map(|(seat, owed)| json!({ "seat": seat, "lanes": owed.iter().map(|o| o.lane.clone()).collect::<Vec<_>>(), "tips": owed.iter().map(|o| o.tip.clone()).collect::<Vec<_>>(), "ages_s": owed.iter().map(|o| o.age_s).collect::<Vec<_>>(), "no_folder": owed.iter().map(|o| o.no_folder).collect::<Vec<_>>(), "projects": owed.iter().map(|o| o.project.clone()).collect::<Vec<_>>() }))
        .collect();
    Got { rows, unread, lanes, unproven, seatless }
}

/// The `[ACT]` row one author is told: every one of its quiet finished lanes with its age and project, and the ways out.
pub fn row_text(lanes: &[(String, f64, bool, String)]) -> String {
    let mut by_project: BTreeMap<&str, Vec<String>> = BTreeMap::new();
    for (name, age, _, project) in lanes {
        by_project.entry(project.as_str()).or_default().push(format!("{name} ({})", age_word(*age)));
    }
    let named: Vec<String> = by_project
        .iter()
        .map(|(project, lanes)| {
            let folder = Path::new(project).file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_else(|| project.to_string());
            format!("in {folder}: {} (release: fab work release <lane> --repo {project})", lanes.join(", "))
        })
        .collect();
    let claims: Vec<String> = lanes
        .iter()
        .filter(|(_, _, gone, _)| *gone)
        .map(|(name, _, _, project)| format!("fab work claim {} --repo {}", name.strip_prefix("lane/").unwrap_or(name), project))
        .collect();
    format!(
        "[ACT] {} finished lane{} of yours {} not on main: {}. For each: fleet land enter in its folder, or release it as its project line says, or say what overtook it.{}",
        lanes.len(),
        if lanes.len() == 1 { "" } else { "s" },
        if lanes.len() == 1 { "is" } else { "are" },
        named.join("; "),
        if claims.is_empty() { String::new() } else { format!(" Its room is gone, so there is no folder to enter: {}.", claims.join(", ")) }
    )
}

/// The ledger key of one lane's ask: its author, the lane and its tip, so a lane that moves asks again, and one that
/// joins or leaves its author's others asks for none of them a second time.
fn key_of(seat: &str, lane: &str, tip: &str) -> String {
    format!("{seat} {lane}@{tip}")
}

/// Most lanes one author is named in its row; the next pass names the others.
const TOLD_PER_SEAT: usize = 12;

/// How long a lane has been quiet, in the words a row uses.
pub fn age_word(age_s: f64) -> String {
    let h = (age_s.max(0.0) / 3600.0).floor();
    if h >= 48.0 {
        format!("{} days", (h / 24.0).floor())
    } else {
        format!("{h} h")
    }
}

/// The say-ledger kind a project not read whole speaks under, to the land expert.
const UNREAD_KIND: &str = "gc.lanes.unread";
/// The say-ledger kind the seatless lanes speak under, one row a day to fleet-demomc-expert.
const SEATLESS_KIND: &str = "gc.lanes.seatless";
const UNPROVEN_KIND: &str = "gc.lanes.unproven";
/// A project unread this long is said to the land expert, then once a day while it stays unread. The episode opens on
/// the first pass that could not read the project, and the ask runs once an hour, so two hours of onset is the third
/// pass running — the order's "three passes in a row".
const UNREAD_ONSET_S: f64 = 2.0 * 3600.0;
const UNREAD_EVERY_S: f64 = 24.0 * 3600.0;

/// A project of `land.next.projects` that could not be read whole three passes in a row is said once a day to
/// fleet-demomc-expert — the silence that let this ask run two hours without ever asking. The episode clears the pass a
/// project reads again, so the count of passes in a row restarts.
fn tell_unread(say: &fleetd_bones::say::SayBook, post: &dyn Fn(&str, &str) -> Result<(), String>, unread: &[(String, String)], now: f64) {
    let standing: BTreeSet<String> = unread.iter().map(|(p, _)| p.clone()).collect();
    let _ = say.reconcile_missing(UNREAD_KIND, &standing, now, 0.0);
    let whys: BTreeMap<String, String> = unread.iter().cloned().collect();
    let items: Vec<(String, fleetd_bones::say::Still)> = unread
        .iter()
        .map(|(p, _)| (p.clone(), fleetd_bones::say::Still::once(now).onset_delay(UNREAD_ONSET_S).repeat_after(UNREAD_EVERY_S)))
        .collect();
    let _ = say.say_group(
        UNREAD_KIND,
        items,
        &fleetd_chat::store::dm_room("fleet-demomc-expert"),
        |_, due| {
            let parts: Vec<String> = due
                .iter()
                .take(8)
                .map(|d| format!("{} ({})", d.about, whys.get(&d.about).map(|w| w.replace('\n', " ")).unwrap_or_default()))
                .collect();
            let more = due.len().saturating_sub(8);
            let more = if more > 0 { format!(" and {more} more") } else { String::new() };
            (!parts.is_empty()).then(|| {
                format!("[FYI] {} registered project(s) could not be read whole three passes running: {}{more}", due.len(), parts.join("; "))
            })
        },
        |room, text| post(room, text),
    );
}

fn tell_seatless(say: &fleetd_bones::say::SayBook, post: &dyn Fn(&str, &str) -> Result<(), String>, seatless: &[Seatless], now: f64, clear_after_s: f64) {
    if seatless.is_empty() {
        let _ = say.reconcile_missing(SEATLESS_KIND, &BTreeSet::new(), now, clear_after_s);
        return;
    }
    // Each lane is its name, its age and the head of its tip; the project is said once a project, as the author's
    // own row says it, so a lane is never looked for in the wrong repository.
    let mut by_project: BTreeMap<&str, Vec<String>> = BTreeMap::new();
    for s in seatless {
        by_project.entry(s.project.as_str()).or_default().push(format!("{} ({} @ {})", s.lane, age_word(s.age_s), s.tip.get(..12).unwrap_or(s.tip.as_str())));
    }
    let named: Vec<String> = by_project
        .iter()
        .map(|(project, lanes)| {
            let folder = Path::new(project).file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_else(|| project.to_string());
            format!("in {folder}: {}", lanes.join(", "))
        })
        .collect();
    let text = format!(
        "[ACT] {} finished lane{} name no author — no Fleet-Seat trailer and no claim record — so the sweeper asks nobody for them{}. For each: file it superseded with the sha that overtook it, or give it an owner.",
        seatless.len(),
        if seatless.len() == 1 { "" } else { "s" },
        if named.is_empty() { String::new() } else { format!(": {}", named.join("; ")) }
    );
    let still = fleetd_bones::say::Still::once(now).repeat_after(UNREAD_EVERY_S);
    let _ = say.say(SEATLESS_KIND, "seatless", &fleetd_chat::store::dm_room("fleet-demomc-expert"), &text, &still, |d| post(d.to, d.text));
}

/// The ledger key of one unproven lane's report: its project, lane and tip, so a lane that moves to a new tip is said
/// again and one that lands, ages out or proves clean is said no more. Its own kind, never [`SAY_KIND`]'s: a lane said
/// here as unproven is still asked by the ordinary ask the pass its room proves clean.
fn unproven_key_of(u: &Unproven) -> String {
    format!("{} {}@{}", u.project, u.lane, u.tip)
}

fn tell_unproven(say: &fleetd_bones::say::SayBook, post: &dyn Fn(&str, &str) -> Result<(), String>, unproven: &[Unproven], now: f64, clear_after_s: f64) {
    let standing: BTreeSet<String> = unproven.iter().map(unproven_key_of).collect();
    let _ = say.reconcile_missing(UNPROVEN_KIND, &standing, now, clear_after_s);
    // Every due lane is named: the ledger marks each as said, so one left out would never be said.
    // What each due lane reads as: its project's name, its lane, its age and its author when one is named.
    let named: BTreeMap<String, String> = unproven
        .iter()
        .map(|u| {
            let project = Path::new(&u.project)
                .file_name()
                .map(|n| n.to_string_lossy().into_owned())
                .unwrap_or_else(|| u.project.clone());
            let seat = if u.seat.is_empty() { String::new() } else { format!(", @{}", u.seat) };
            (unproven_key_of(u), format!("{project} {} ({}{})", u.lane, age_word(u.age_s), seat))
        })
        .collect();
    let _ = say.say_group(
        UNPROVEN_KIND,
        unproven.iter().map(|u| (unproven_key_of(u), fleetd_bones::say::Still::once(now))).collect(),
        crate::settings::GCLOOP_ROOM,
        |_, due| {
            let parts: Vec<String> = due.iter().filter_map(|d| named.get(&d.about).cloned()).collect();
            (!parts.is_empty()).then(|| {
                format!(
                    "[FYI] {} finished lane{} are not on main but their rooms have no fresh status answer — the work pass never proved them clean or dirty — so the sweeper did not ask: {}. Check a room with git status; if it is clean, fleet land enter in its folder lands the lane, or say what overtook it.",
                    due.len(),
                    if due.len() == 1 { "" } else { "s" },
                    parts.join(", ")
                )
            })
        },
        |room, text| post(room, text),
    );
}

/// Read every registered project and tell each author its quiet finished lanes, once per lane and tip. `post` is the
/// gc sender's writer; `say` is the resident's own ledger, which keeps the ask said once. A project git would not read
/// is named and asked next time — and after three passes running, said once a day to the land expert.
pub fn pass(repos: &[PathBuf], global: &Path, now: f64, say: &fleetd_bones::say::SayBook, post: &dyn Fn(&str, &str) -> Result<(), String>) -> Got {
    // The tips handed in at the door with no answer and the landings the record knows: one bound land doc, never the
    // landing logs themselves.
    let doc = fleetd_tasks::workgc::land_doc_for(global);
    let tasks = fleetd_tasks::Tasks::open(global);
    let got = read_all(repos, global, &doc, now, &Probe { say, until: std::time::Instant::now() + PROBE_S, tasks: &tasks });
    tell_unread(say, post, &got.unread, now);
    // A project that would not read keeps its episodes, or its unmoved lanes are asked for again at the next good pass;
    // only for as long as a lane is asked for at all, so one that never reads does not fill the shared ledger.
    let clear_after_s = if got.unread.is_empty() { 0.0 } else { MAX_AGE_S };
    // A lane without an author whose room was not proved this pass may be seatless still: its day goes on.
    let seatless_clear_s = if got.unproven.iter().any(|u| u.seat.is_empty()) { MAX_AGE_S } else { clear_after_s };
    tell_seatless(say, post, &got.seatless, now, seatless_clear_s);
    tell_unproven(say, post, &got.unproven, now, clear_after_s);
    if got.rows.is_empty() {
        let _ = say.reconcile_missing(SAY_KIND, &BTreeSet::new(), now, clear_after_s);
        return got;
    }
    // ONE row per author, to the room that author's own seat reads, naming only the lanes it was not told of at this
    // tip: each lane and tip is an episode of its own, cleared when the lane landed, moved or aged out.
    let told = |r: &Value| -> Option<(String, Vec<(String, String, f64, bool, String)>)> {
        let seat = r.get("seat")?.as_str()?.to_string();
        let (lanes, tips, ages, gone, projects) = (r.get("lanes")?.as_array()?, r.get("tips")?.as_array()?, r.get("ages_s")?.as_array()?, r.get("no_folder").and_then(Value::as_array), r.get("projects").and_then(Value::as_array));
        let each = lanes.iter().zip(tips).zip(ages).zip(gone.into_iter().flatten()).zip(projects.into_iter().flatten()).filter_map(|((((l, t), a), g), p)| {
            let lane = l.as_str()?;
            Some((key_of(&seat, lane, t.as_str()?), lane.to_string(), a.as_f64()?, g.as_bool().unwrap_or(false), p.as_str()?.to_string()))
        });
        let each = each.collect();
        Some((seat, each))
    };
    let authors: Vec<_> = got.rows.iter().filter_map(told).collect();
    let standing: BTreeSet<String> = authors.iter().flat_map(|(_, each)| each.iter().map(|(key, ..)| key.clone())).collect();
    let _ = say.reconcile_missing(SAY_KIND, &standing, now, clear_after_s);
    for (seat, each) in &authors {
        // The ledger marks every lane handed to it as said, so one the row has no place for waits for the next pass.
        let mut places = TOLD_PER_SEAT;
        let mut each: Vec<_> = each.iter().collect();
        each.retain(|(key, ..)| {
            let said = say.episode(SAY_KIND, key).is_some_and(|ep| ep.sent > 0);
            let named = said || places > 0;
            places -= usize::from(named && !said);
            named
        });
        let _ = say.say_group(
            SAY_KIND,
            each.iter().map(|(key, ..)| (key.clone(), fleetd_bones::say::Still::once(now))).collect(),
            &fleetd_chat::store::dm_room(seat),
            |_, due| {
                let new: BTreeSet<&str> = due.iter().map(|d| d.about.as_str()).collect();
                let lanes: Vec<(String, f64, bool, String)> = each
                    .iter()
                    .filter(|(key, ..)| new.contains(key.as_str()))
                    .map(|(_, lane, age, gone, project)| (lane.clone(), *age, *gone, project.clone()))
                    .collect();
                (!lanes.is_empty()).then(|| row_text(&lanes))
            },
            |room, text| post(room, text),
        );
    }
    got
}

