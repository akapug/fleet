//! What a change must not bring, asked once when it is handed in, over the commits it brings: no commit that credits a
//! model (the old lander's authorship rung, scripts/land asking `fleetd commit-guard authorship`), and no work row's tip
//! on a release or export path (the old door's never-ship intake). Both are the old readers and the old words.
//! And the project's own pre-push is asked here, before a reader is, and not first at the push.

use super::{git, lanetask, never_ship};
use crate::commitguard::{git::Repo as WorkTree, rail_push};
use fleetd_infra::time::UtcTimestamp;
use fleetd_land::enter_merge::{only_blind, Merge, Merger, Repo, Take};
use fleetd_land::kinds::{Commits, Fault, Place, Project};
use fleetd_land::right::Entry;
use serde_json::{Map, Value};
use std::path::Path;
use std::time::Duration;

const GIT_BOUND: Duration = Duration::from_secs(30);
const WHY_CAP: usize = 240;

/// What the closed/held-task guard at `fleet land enter` read for one task row named in a lane.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum TaskRowState {
    Open,
    Held { kind: String, time: String, by: String, why: String },
    Closed { abandoned: bool, time: String, by: String, why: String },
    Absent,
}

/// Every task row id (`task/N`) cited by a lane's branch name (explicit `task-N`/`task/N`/`task_N`/`taskN`,
/// short `tNNNNN`/`t-NNNNN`, or bare 5-6 digit task number), in appearance order without duplicates.
pub fn task_ids_from_lane(branch: &str) -> Vec<String> {
    fleetd_tasks::custody::lane_task_ids(branch)
}

fn closed_time(row: &Map<String, Value>) -> String {
    let closed = row.get("closed").and_then(Value::as_object);
    let from_val = |v: &Value| -> Option<String> {
        if let Some(secs) = v.as_f64() {
            return UtcTimestamp::from_unix_parts(secs.floor() as i64, 0).map(UtcTimestamp::format_utc_seconds);
        }
        v.as_str().map(str::trim).filter(|s| !s.is_empty()).map(str::to_owned)
    };
    closed
        .and_then(|c| c.get("at")).and_then(from_val)
        .or_else(|| row.get("closed_at").and_then(from_val))
        .or_else(|| row.get("ts").and_then(from_val))
        .or_else(|| row.get("at").and_then(from_val))
        .unwrap_or_else(|| "unknown time".to_owned())
}

/// Classify a task row (native or routed) for the closed/held-task guard at `fleet land enter`.
pub fn classify_task_row(row: Option<&Map<String, Value>>) -> TaskRowState {
    let Some(row) = row else { return TaskRowState::Absent };
    if !fleetd_tasks::record::closed(row) {
        let now = fleetd_tasks::clock::now();
        if let Some(hold) = fleetd_tasks::actuator::row_hold_or_drop(row, now, 72.0 * 3600.0) {
            let time = hold
                .at
                .and_then(|secs| UtcTimestamp::from_unix_parts(secs.floor() as i64, 0).map(UtcTimestamp::format_utc_seconds))
                .unwrap_or_else(|| closed_time(row));
            let flat = never_ship::one_line(&hold.why);
            let why = if flat.chars().count() > WHY_CAP {
                format!("{}...", flat.chars().take(WHY_CAP).collect::<String>())
            } else {
                flat
            };
            return TaskRowState::Held { kind: hold.kind.to_owned(), time, by: hold.by, why };
        }
        return TaskRowState::Open;
    }
    let state = fleetd_tasks::record::s(row, "state");
    let status = fleetd_tasks::record::s(row, "status");
    let abandoned = state == "abandoned" || matches!(status, "archived" | "abandoned" | "dropped");
    let closed = row.get("closed").and_then(Value::as_object);
    let text = |v: Option<&Value>| v.and_then(Value::as_str).map(str::trim).filter(|s| !s.is_empty()).map(str::to_owned);
    let by = closed.and_then(|c| text(c.get("by")))
        .or_else(|| text(row.get("closed_by")))
        .or_else(|| text(row.get("by")))
        .unwrap_or_else(|| "unknown".to_owned());
    let raw_why = closed.and_then(|c| text(c.get("why")))
        .or_else(|| text(row.get("closed_reason")))
        .or_else(|| text(row.get("note")))
        .unwrap_or_else(|| "no reason recorded".to_owned());
    let flat = never_ship::one_line(&raw_why);
    let why = if flat.chars().count() > WHY_CAP {
        format!("{}...", flat.chars().take(WHY_CAP).collect::<String>())
    } else {
        flat
    };
    TaskRowState::Closed { abandoned, time: closed_time(row), by, why }
}

/// `place` is the change as `folder_head` read it on `branch`; `global` is the fleet home's `_global`. Ok holds what the
/// author is told and is not refused for.
pub(super) fn ask(
    global: &Path,
    entry: &Entry,
    project: &Project,
    branch: &str,
    place: &Place,
    because: Option<&str>,
    tasks: Option<&dyn super::ports::TaskDoor>,
) -> Result<Vec<String>, Fault> {
    let mut notes = authorship(global, entry, place)?;
    notes.extend(closed_task_rows(global, Some(&entry.lane), branch, because, tasks)?);
    notes.extend(work_rows(global, entry, branch, place, tasks)?);
    draft_only_tests(entry, place)?;
    notes.extend(hooks(entry, project, place)?);
    Ok(notes)
}

/// What a pull request is asked where its commits are not here: that its branch is of no closed row, and of none that never
/// ships. Whom its commits name is the project's own look's ([fleetd_land::kinds::Requests::look]), its hooks are asked before
/// the forge is.
pub(super) fn ask_request(global: &Path, entry: &Entry, branch: &str, because: Option<&str>, tasks: Option<&dyn super::ports::TaskDoor>) -> Result<Vec<String>, Fault> {
    let mut notes = closed_task_rows(global, Some(&entry.lane), branch, because, tasks)?;
    for row in lanetask::lane_task(&entry.lane, branch).rows() {
        let read = never_ship::row_in_with(global, &row, tasks).map_err(|e| Fault(format!("never-ship: {}", never_ship::one_line(&e))))?;
        notes.extend(read.absent);
        if read.intent.as_deref().and_then(fleetd_infra::intent::read) == Some("probe") {
            return Err(Fault(format!("never-ship: {row} is a probe, and what of it may ship is seen in its folder alone. Next: fleet land enter there, without --request")));
        }
    }
    Ok(notes)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum RowSource {
    LaneName,
    Claim,
    Both,
}

impl RowSource {
    fn place(self) -> &'static str {
        match self {
            Self::LaneName => "from the lane name",
            Self::Claim => "the row this lane was claimed for",
            Self::Both => "from the lane name and the row this lane was claimed for",
        }
    }
}

fn closed_task_rows(
    global: &Path,
    lane_dir: Option<&Path>,
    branch: &str,
    because: Option<&str>,
    tasks: Option<&dyn super::ports::TaskDoor>,
) -> Result<Vec<String>, Fault> {
    let mut ids: Vec<(String, RowSource)> = task_ids_from_lane(branch)
        .into_iter()
        .map(|id| (id, RowSource::LaneName))
        .collect();
    if let Some(recorded) = lane_dir.and_then(|dir| lanetask::lane_task(dir, branch).recorded) {
        match ids.iter_mut().find(|(id, _)| *id == recorded) {
            Some((_, source)) => *source = RowSource::Both,
            None => ids.push((recorded, RowSource::Claim)),
        }
    }
    if ids.is_empty() {
        return Ok(Vec::new());
    }
    let lane = branch.strip_prefix("lane/").unwrap_or(branch);
    let rebind = |id: &str, source: RowSource| match source {
        RowSource::LaneName => String::new(),
        RowSource::Claim => format!("; or bind another row with `fab work claim {lane} --task <row>`"),
        RowSource::Both => format!("; `fab work claim {lane} --task <row>` changes the claim, though the lane name still cites {id}"),
    };
    let mut fallback: Option<fleetd_tasks::Tasks> = None;
    let mut notes = Vec::new();
    for (id, source) in ids {
        let place = source.place();
        let reading = never_ship::ask_until_answered(&never_ship::RealClock, || {
            match tasks.and_then(|t| t.row_state(global, &id)) {
                Some(res) => res,
                None => {
                    let store = fallback.get_or_insert_with(|| fleetd_tasks::Tasks::open(global));
                    store.row_strict(&id).map(|row| classify_task_row(row.as_ref()))
                }
            }
        });
        match reading {
            Ok(TaskRowState::Open) => {}
            Ok(TaskRowState::Held { kind, time, by, why }) => {
                match because {
                    None => {
                        return Err(Fault(format!(
                            "{id}, {place}, is marked {kind} at {time} by {by}: {why}; enter again with --because 'REASON' (the hold lifted or a row that asks for it){}",
                            rebind(&id, source)
                        )));
                    }
                    Some(reason) => {
                        notes.push(format!(
                            "{id}, {place}, is marked {kind} at {time} by {by}; entering with reason: {}",
                            never_ship::one_line(reason.trim())
                        ));
                    }
                }
            }
            Ok(TaskRowState::Closed { abandoned, time, by, why }) => {
                let verb = if abandoned { "closed (abandoned)" } else { "closed" };
                match because {
                    None => {
                        return Err(Fault(format!(
                            "{id}, {place}, was {verb} at {time} by {by}: {why}; enter again with --because 'REASON' (its reopening or a row that asks for it){}",
                            rebind(&id, source)
                        )));
                    }
                    Some(reason) => {
                        notes.push(format!(
                            "{id}, {place}, was {verb} at {time} by {by}; entering with reason: {}",
                            never_ship::one_line(reason.trim())
                        ));
                    }
                }
            }
            Ok(TaskRowState::Absent) => {
                notes.push(format!("{id}, {place}, did not read (no such row in task record); letting lane enter"));
            }
            Err(why) => {
                notes.push(format!("{id}, {place}, did not read ({}); letting lane enter", never_ship::one_line(&why)));
            }
        }
    }
    Ok(notes)
}

/// The push the engine would make, made as a dry run from the author's folder: the change merged onto main of now. A
/// conflict is the engine's to say.
fn hooks(entry: &Entry, project: &Project, place: &Place) -> Result<Vec<String>, Fault> {
    let Some(guard) = project.guard.as_ref().map(|g| entry.root.join(g)) else { return Ok(Vec::new()) };
    let ran = git::run(&entry.lane, &["rev-parse", "--absolute-git-dir"], GIT_BOUND, &[]);
    if !ran.ok() {
        return Err(Fault(format!("{}: {}", entry.lane.display(), ran.said(200))));
    }
    // Where the row names a person, the hooks are asked of the commit as it would be published, and not of the lane's.
    let by = project.person.as_ref().filter(|_| project.commits == Commits::Squash);
    let mut merger = Merger::new(Repo {
        store: ran.out.trim().into(),
        remote: Some(project.url.clone()),
        trunk: project.trunk.clone(),
        joins: project.joins.clone(),
        name: by.map(|p| p.name.clone()).unwrap_or_default(),
        email: by.map(|p| p.email.clone()).unwrap_or_default(),
        swaps: 0,
        guard: Some(guard),
    });
    merger.squash = by.is_some();
    let asked = || -> Result<Option<String>, String> {
        let head = merger.head()?;
        let take = Take { tip: place.commit.clone(), over: None, joins_history: true, message: "asked at hand-in".into() };
        match merger.merge(&head, &take) {
            Merge::Clean(merged) => merger.hook_says(&head, &merged.place.commit, &entry.lane),
            Merge::Unknown(why) => Err(why),
            Merge::Conflict(_) | Merge::AlreadyIn => Ok(None),
        }
    };
    match asked() {
        Ok(None) => Ok(Vec::new()),
        // It judged nothing for want of a sign-in. The push asks it anew, and there the change waits, or gets the no it earns.
        Ok(Some(words)) if only_blind(&words) => Ok(Vec::new()),
        Ok(Some(words)) => Err(Fault(format!("the project's pre-push hook refuses it, in its own words:\n{words}"))),
        // Not an answer of the hooks: they are asked again at the push.
        Err(why) => Ok(vec![format!("the pre-push hook was not asked now: {why}")]),
    }
}

fn authorship(global: &Path, entry: &Entry, place: &Place) -> Result<Vec<String>, Fault> {
    let args = ["--base", place.parent.as_str(), place.commit.as_str()].map(String::from);
    let (mut out, mut err) = (Vec::new(), Vec::new());
    let rc = rail_push::land_authorship(&args, &WorkTree::at(&entry.lane), global, &mut out, &mut err);
    let (out, err) = (String::from_utf8_lossy(&out), String::from_utf8_lossy(&err));
    match rc {
        0 => Ok(err.lines().map(String::from).collect()),
        // One line per refused tip, `TIP<TAB>words`; there is one tip.
        1 => Err(Fault(out.trim_end().split_once('\t').map_or(out.trim_end(), |(_, words)| words).to_owned())),
        _ => Err(Fault(err.trim_end().to_owned())),
    }
}

fn draft_only_tests(entry: &Entry, place: &Place) -> Result<(), Fault> {
    let diff = ["diff", "-U0", "--no-renames", place.parent.as_str(), place.commit.as_str()];
    let ran = git::run(&entry.lane, &diff, GIT_BOUND, &[]);
    if !ran.ok() {
        return Err(Fault(format!("draft-only test check did not read diff: {}", ran.said(200))));
    }
    let hits = fleetd_tasks::brief::draft_only_diff_hits(&ran.out);
    if hits.is_empty() {
        return Ok(());
    }
    let files: Vec<&str> = hits.iter().map(|(f, _)| f.as_str()).collect();
    Err(Fault(format!(
        "draft test marked DRAFT ONLY does not enter the suite by itself ({}): keep it (removing DRAFT ONLY) only if it guards a fault that would hurt, else leave it out before landing",
        files.join(", ")
    )))
}

fn work_rows(
    global: &Path,
    entry: &Entry,
    branch: &str,
    place: &Place,
    tasks: Option<&dyn super::ports::TaskDoor>,
) -> Result<Vec<String>, Fault> {
    let refuse = |e: String| Fault(format!("never-ship: {}", never_ship::one_line(&e)));
    let mut notes = Vec::new();
    for row in lanetask::lane_task(&entry.lane, branch).rows() {
        let read = never_ship::row_in_with(global, &row, tasks).map_err(refuse)?;
        notes.extend(read.absent);
        // The one reading: a row that still says `work` reads as `probe`, so it still refuses.
        if read.intent.as_deref().and_then(fleetd_infra::intent::read) != Some("probe") {
            continue;
        }
        // Main's own selectors, never the change's; both sides of a rename.
        let manifest = never_ship::manifest_at(&entry.lane, &format!("refs/remotes/{}/{}", entry.remote, entry.branch)).map_err(refuse)?;
        let diff = ["diff", "--name-only", "--no-renames", "-z", place.parent.as_str(), place.commit.as_str()];
        let ran = git::run(&entry.lane, &diff, GIT_BOUND, &[]);
        if !ran.ok() {
            return Err(refuse(format!("{row}: the paths of the change did not read: {}", ran.said(200))));
        }
        let paths: Vec<String> = ran.out.split_terminator('\0').map(String::from).collect();
        never_ship::check(manifest.as_deref(), Some(&row), read.intent.as_deref(), &paths).map_err(|no| refuse(never_ship::words(&no)))?;
    }
    Ok(notes)
}
