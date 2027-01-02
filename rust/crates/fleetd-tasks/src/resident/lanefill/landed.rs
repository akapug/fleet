//! What a row's lane already landed on main, and the hold that landing leaves behind.

use super::*;
use serde_json::{json, Map, Value};



pub fn landed_lane_note(row: &str, landed: &[LandedLane]) -> Option<String> {
    if landed.is_empty() {
        return None;
    }
    let parts: Vec<String> = landed.iter().map(|l| format!("{} (lane {})", l.sha, l.lane)).collect();
    Some(format!(
        "Prior lane work for {row} already landed on main at {}: inspect the landed commit against {row}'s done criterion and either propose the close or do what is left.",
        parts.join(", ")
    ))
}

pub struct OnMainNote {
    /// The instruction the helper is launched with.
    pub words: String,
    /// Whether the words ask the helper to look at the criterion first, not to build the missing piece a step named.
    pub look: bool,
}

/// What the next helper on `row` is told when commits on main name it: which, and to run the criterion's check
/// first, with the words that end the row. It takes the place of [`landed_lane_note`].
pub fn on_main_note(global: &Path, row: &Map<String, Value>) -> Option<OnMainNote> {
    const SHOWN: usize = 3;
    // A project whose git does not read leaves the helper with what the lanes say.
    let mut commits = crate::resident::rowclock::on_trunk(global, row).ok()?;
    // The door's own undo of some lane names the row too, and is no work on it.
    commits.retain(|(_, _, said)| !said.starts_with("take out "));
    let (newest, newest_at, _) = commits.first()?;
    let id = row.get("id").and_then(Value::as_str)?;
    let mut named: Vec<String> = commits.iter().take(SHOWN)
        .map(|(sha, at, said)| format!("{} \"{}\" ({})", crate::resident::short12(sha), said.lines().next().unwrap_or(""), crate::clock::iso(*at)))
        .collect();
    if commits.len() > SHOWN {
        named.push(format!("{} older", commits.len() - SHOWN));
    }
    let close = commits.iter().find(|(sha, ..)| crate::verbs::selfclose::unfit(global, row, None, &[sha]).is_none())
        .map_or_else(|| format!("FULL-SHA ({})", crate::verbs::selfclose::NO_COMMIT), |(sha, ..)| crate::resident::short12(sha).to_string());
    let missing = row.get("next").and_then(Value::as_str).filter(|next| !next.trim().is_empty());
    let stepped_at = row.get("next_at").and_then(Value::as_f64).filter(|at| at.is_finite());
    if let (Some(missing), Some(stepped_at)) = (missing, stepped_at) {
        if stepped_at > *newest_at {
            return Some(OnMainNote {
                words: format!(
                    "Already on main for {id}: {}, a part of the work. What is missing was named after it: {missing}. \
                     Build that now, one landing, and read the newest comments for its brief. Landed and more is left: \
                     fleet step {id} --act 'path:line, what is missing' --recheck 6h. Nothing left: run your \
                     check once, on exactly the thing the criterion names, then fab task close {id} {close}.",
                    named.join(", "),
                ),
                look: false,
            });
        }
    }
    Some(OnMainNote {
        words: format!(
            "Already on main for {id}: {}. FIRST, before you read further or build: copy its criterion, underline the thing it names (whose record, which app, which crate, all or one), \
             and run your check on exactly that thing, once. OUT OF YOUR REACH: fab task comment {id} 'NOT SEEN: <why>', and stop; that is a good end too. \
             MET: say what you saw, fab task comment {id} 'SEEN: I ran <what you typed>, it said \"<what came back>\"', then end the row now with the commit that meets it: \
             fab task close {id} {close}, and stop. The answer that it is a proposal its lead confirms is an end too. No second proof, and no test taken apart to see it red. \
             THE CLOSE SAYS IT IS NOT YET IN THE LIVE VERSION: fab task update {id} --after live:{newest}, and stop. \
             ONLY TIME CAN SHOW THE REST (a day live, a later count): fab task update {id} --after at:YYYY-MM-DDTHH:MM:SSZ, and stop. \
             NOT MET: name it, fleet step {id} --act 'path:line, what is missing' --recheck 6h, and do only that.",
            named.join(", "),
        ),
        look: true,
    })
}

/// What `row` asks of its next helper, as one digest: its next step, its criteria, its wait, and the last word anybody but
/// `seat` left. A helper that names what is missing (a STEP) changes it; its report, a close it proposed or its own
/// BLOCKED ended by time do not.
pub(crate) fn asked_of(seat: &str, row: &Map<String, Value>) -> Option<String> {
    let theirs = row.get("comments").and_then(Value::as_array).and_then(|all| {
        all.iter().rfind(|c| c.get("by").and_then(Value::as_str).is_some_and(|by| !by.eq_ignore_ascii_case(seat) && by != "fleetd"))
    });
    let asks = json!([row.get("next"), row.get("criteria"), row.get("criterion"), row.get("after"), theirs]);
    Some(fleetd_infra::crypto::sha256_hex(fleetd_infra::json::encode_compact_sorted(&asks).ok()?.as_bytes())[..16].to_owned())
}

pub fn comment_wakes_look(global: &Path, root: &Path, row: &crate::record::Row, since: f64) -> bool {
    let owners = fleetd_seats::wake::rest::owner_names(global);
    let project = crate::verbs::tagged_project(row);
    row.get("comments")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .any(|c| {
            let by = c.get("by").and_then(Value::as_str).unwrap_or("").trim();
            let at = c.get("at").or_else(|| c.get("ts")).and_then(fleetd_bones::seat_passes::parse_ts_epoch).unwrap_or(0.0);
            at > since
                && !by.is_empty()
                && by != "fleetd"
                && (fleetd_seats::wake::rest::is_owner_name(by, &owners)
                    || crate::actuator::is_project_lead(root, project, by)
                    || by == crate::record::owner_of(row))
        })
}

/// The landed commit SHA on main from `doc.rows` for `asked_tip`, when present and not taken out.
pub(crate) fn row_commit(doc: &crate::workgc::LandDoc, asked_tip: &str) -> Option<String> {
    let row = doc.rows.get(asked_tip)?;
    (row.out.is_none() && !row.commit.is_empty()).then(|| row.commit.to_string())
}

/// The landing timestamp (unix seconds) from `doc.rows` for `asked_tip`, when it was not taken out.
pub(crate) fn row_land_ts(doc: &crate::workgc::LandDoc, asked_tip: &str) -> Option<f64> {
    let row = doc.rows.get(asked_tip)?;
    if row.out.is_some() {
        return None;
    }
    fleetd_bones::seat_passes::parse_ts_epoch(&Value::from(&*row.at)).filter(|ts| ts.is_finite())
}

/// Newest landing timestamp across all active (non-out) landings recorded for `tips`; `None` if any active row's
/// timestamp is unreadable so settle-window checks fail closed.
pub(crate) fn latest_branch_land_ts(doc: &crate::workgc::LandDoc, tips: &BTreeSet<String>) -> Option<f64> {
    let mut latest: Option<f64> = None;
    for t in tips {
        if doc.out.contains(t.as_str()) {
            continue;
        }
        let Some(row) = doc.rows.get(t.as_str()) else { continue };
        if row.out.is_some() {
            continue;
        }
        let ts = row_land_ts(doc, t)?;
        latest = Some(latest.map_or(ts, |prev| prev.max(ts)));
    }
    latest
}

pub(crate) struct LandedProof {
    sha: String,
    land_ts: Option<f64>,
}

pub(crate) fn landed_sha_for_tip(
    lane: &str,
    tip: &LaneTip,
    doc: &crate::workgc::LandDoc,
    repo: &str,
    grant_ts: Option<f64>,
    room: Option<&str>,
) -> Option<LandedProof> {
    if !tip.on_main || doc.unreadable {
        return None;
    }
    if doc.out.contains(&tip.sha) || doc.waits.contains(&tip.sha) {
        return None;
    }
    let branch = if lane.starts_with("lane/") { lane.to_owned() } else { format!("lane/{lane}") };
    if let Some(tips) = doc.lanes.get(&branch).or_else(|| doc.lanes.get(lane)) {
        if tips.contains(&tip.sha) {
            let sha = row_commit(doc, &tip.sha).unwrap_or_else(|| tip.sha.clone());
            let land_ts = match (row_land_ts(doc, &tip.sha), latest_branch_land_ts(doc, tips)) {
                (Some(a), Some(b)) => Some(a.max(b)),
                _ => None,
            };
            return Some(LandedProof { sha, land_ts });
        }
        let mut active: Vec<(f64, &str, Option<f64>, String)> = tips
            .iter()
            .filter(|t| !doc.out.contains(t.as_str()))
            .filter_map(|t| {
                let row = doc.rows.get(t.as_str())?;
                if row.out.is_some() {
                    return None;
                }
                let at = &*row.at;
                let ts = row_land_ts(doc, t);
                let sha = if row.commit.is_empty() { t.clone() } else { row.commit.to_string() };
                Some((ts.unwrap_or(f64::INFINITY), at, ts, sha))
            })
            .collect();
        active.sort_by(|a, b| a.0.total_cmp(&b.0).then_with(|| a.1.cmp(b.1)).then_with(|| a.3.cmp(&b.3)));
        if let Some((_, _, land_ts, sha)) = active.pop() {
            return Some(LandedProof { sha, land_ts });
        }
        if let Some(t) = tips.iter().rev().find(|t| !doc.out.contains(t.as_str())) {
            return Some(LandedProof { sha: t.clone(), land_ts: None });
        }
    }
    let mut elsewhere = false;
    let mut land_ts: Option<f64> = None;
    for (asked, row) in &doc.rows {
        if *row.commit != *tip.sha {
            continue;
        }
        if doc.out.contains(asked.as_str()) || row.out.is_some() {
            continue;
        }
        elsewhere = true;
        if let Some(ts) = row_land_ts(doc, asked) {
            land_ts = Some(land_ts.map_or(ts, |latest| latest.max(ts)));
        }
    }
    if elsewhere && lane_own_work_since(repo, lane, tip, grant_ts, room) {
        return Some(LandedProof { sha: tip.sha.clone(), land_ts });
    }
    tip.own_commit.then(|| LandedProof { sha: tip.sha.clone(), land_ts: tip.commit_ts })
}

pub(crate) fn lane_own_work_since(repo: &str, lane: &str, tip: &LaneTip, grant_ts: Option<f64>, room: Option<&str>) -> bool {
    let Some(since) = grant_ts.filter(|t| t.is_finite()) else { return false };
    lane_branch_committed_since(repo, lane, &tip.sha, since)
        || room.is_some_and(|room| room_head_committed_since(room, &tip.sha, since))
}

/// Whether the lane's worktree room shows a commit of its own after `since` — the grant's own log half of
/// [`lane_own_work_since`], covering commits made in the room off the branch's own reflog (detached HEAD).
/// An unreadable room or absent log answers `false` (no proof, never a guess).
fn room_head_committed_since(room: &str, tip_sha: &str, since: f64) -> bool {
    let Some(gitdir) = crate::vcs::gitdir_of(Path::new(room)) else { return false };
    let Ok(bytes) = crate::retire::read_small(&gitdir.join("logs/HEAD"), 1 << 20, true) else { return false };
    reflog_committed_after(&String::from_utf8_lossy(&bytes), since, tip_sha)
}

/// Whether the lane's branch reflog shows a commit of its own after `since` (epoch seconds) — the "branch log
/// shows a commit after the grant began" half of [`lane_own_work_since`]. Reads `<common>/logs/refs/heads/...`
/// for `lane/<bare>` and `<bare>`; unread or absent logs answer `false` (no proof, never a guess).
fn lane_branch_committed_since(repo: &str, lane: &str, tip_sha: &str, since: f64) -> bool {
    let checkout = repo.strip_suffix("/.git").unwrap_or(repo);
    let bare = lane.strip_prefix("lane/").unwrap_or(lane);
    let trimmed = repo.trim_end_matches('/');
    let common = {
        let p = Path::new(trimmed);
        if p.is_dir() && p.join("HEAD").is_file() {
            Some(p.to_path_buf())
        } else {
            crate::vcs::common_of(Path::new(checkout)).map(|(_, c)| c)
        }
    };
    let Some(common) = common else { return false };
    [format!("refs/heads/lane/{bare}"), format!("refs/heads/{bare}")].iter().any(|branch_ref| {
        let Ok(bytes) = crate::retire::read_small(&common.join("logs").join(branch_ref), 1 << 20, true) else {
            return false;
        };
        reflog_committed_after(&String::from_utf8_lossy(&bytes), since, tip_sha)
    })
}

/// Whether any reflog line commits work onto the branch after `since` — the any-commit form of
/// [`reflog_made_tip`]'s action test, for every line not only the tip's own transition.
pub(crate) fn reflog_committed_after(text: &str, since: f64, tip: &str) -> bool {
    text.lines().any(|line| {
        let Some((head, said)) = line.split_once('\t') else { return false };
        // `<old> <new> <ident> <epoch> <tz>`: the epoch is the head's penultimate word.
        let epoch = head.split_whitespace().rev().nth(1).and_then(|w| w.parse::<f64>().ok());
        epoch.is_some_and(|t| t.is_finite() && t > since) && reflog_action_committed(said, tip)
    })
}

/// Whether a reflog action word commits work onto the branch — the set [`reflog_made_tip`] credits.
pub(crate) fn reflog_action_committed(said: &str, tip: &str) -> bool {
    let said = said.to_ascii_lowercase();
    let tip_lower = tip.to_ascii_lowercase();
    !said.contains("fast-forward")
        && (["commit:", "commit (", "cherry-pick:", "revert:"].iter().any(|w| said.starts_with(w))
            || (said.starts_with("merge ") && said.contains("merge made by"))
            || ["rebase (pick)", "rebase (reword)", "rebase (squash)", "rebase (fixup)", "rebase (continue)"].iter().any(|w| said.starts_with(w))
            || (said.starts_with("rebase (finish):") && !said.ends_with(&tip_lower)))
}

pub(crate) enum GrantStatus {
    Released(String),
    Settling { sha: String, until_s: i64 },
    Blocked,
}

/// Evaluate one live lane grant `(lane, holder, repo)` for `task_id` at `now`: returns `Released(landed_sha)` only
/// when no helper of `holder` is alive on `task_id`, the lane's work is proven landed on main, its worktree room is
/// readable and clean (`Unread room = holds`), AND both its last commit and landing are at least
/// `runnext.move_settle_s` old; returns `Settling { sha, until_s }` when held ONLY by the settle clock; otherwise
/// `Blocked`.
#[allow(clippy::too_many_arguments)]
pub(crate) fn grant_landed_status(
    global: &Path,
    now: f64,
    task_id: &str,
    lane: &str,
    holder: &str,
    repo: Option<&str>,
    explicit_room: Option<&str>,
    helpers: Option<&Helpers>,
    lane_state: Option<&LaneState>,
    grant_ts: Option<f64>,
    cache: &mut StandingLaneCache,
) -> GrantStatus {
    let Some(repo) = repo.filter(|r| !r.is_empty()) else {
        return GrantStatus::Blocked;
    };
    if !holder.is_empty() {
        let Ok(living) = cache.living(global, holder, now, helpers) else {
            return GrantStatus::Blocked;
        };
        if living.contains(task_id) {
            return GrantStatus::Blocked;
        }
    }
    let Ok(Some(tip)) = cache.tip(global, repo, lane, lane_state) else {
        return GrantStatus::Blocked;
    };
    let tip = tip.clone();
    if !tip.on_main {
        return GrantStatus::Blocked;
    }
    let doc = cache.land_doc(global);
    let Some(proof) = landed_sha_for_tip(lane, &tip, &doc, repo, grant_ts, explicit_room) else {
        return GrantStatus::Blocked;
    };
    if !matches!(cache.room_clean(repo, lane, explicit_room), Ok(true)) {
        return GrantStatus::Blocked;
    }
    let settle_s = cache.settle_s(global);
    if settle_s > 0.0 {
        let (Some(commit_ts), Some(land_ts)) = (
            tip.commit_ts.filter(|t| t.is_finite()),
            proof.land_ts.filter(|t| t.is_finite()),
        ) else {
            return GrantStatus::Blocked;
        };
        let latest = commit_ts.max(land_ts);
        if now - latest < settle_s {
            return GrantStatus::Settling { sha: proof.sha, until_s: (latest + settle_s).ceil() as i64 };
        }
    }
    GrantStatus::Released(proof.sha)
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn grant_landed_sha(
    global: &Path,
    now: f64,
    task_id: &str,
    lane: &str,
    holder: &str,
    repo: Option<&str>,
    explicit_room: Option<&str>,
    helpers: Option<&Helpers>,
    lane_state: Option<&LaneState>,
    grant_ts: Option<f64>,
    cache: &mut StandingLaneCache,
) -> Option<String> {
    match grant_landed_status(global, now, task_id, lane, holder, repo, explicit_room, helpers, lane_state, grant_ts, cache) {
        GrantStatus::Released(sha) => Some(sha),
        GrantStatus::Settling { .. } | GrantStatus::Blocked => None,
    }
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn left_lane(
    global: &Path,
    now: f64,
    task_id: &str,
    lane: &str,
    seat: &str,
    grant: &Map<String, Value>,
    helpers: Option<&Helpers>,
    lane_state: Option<&LaneState>,
    cache: &mut StandingLaneCache,
) -> Option<LeftLane> {
    let grant_ts = grant.get("ts").and_then(fleetd_bones::seat_passes::parse_ts_epoch);
    let repo = grant.get("repo").and_then(Value::as_str);
    left_lane_of(global, now, task_id, lane, seat, repo, grant_room(grant), grant_ts, helpers, lane_state, cache)
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn left_lane_of(
    global: &Path,
    now: f64,
    task_id: &str,
    lane: &str,
    seat: &str,
    repo: Option<&str>,
    explicit_room: Option<&str>,
    grant_ts: Option<f64>,
    helpers: Option<&Helpers>,
    lane_state: Option<&LaneState>,
    cache: &mut StandingLaneCache,
) -> Option<LeftLane> {
    let mut quiet_s = LEFT_START_DEFAULT_S;
    if quiet_s <= 0.0 || fleetd_seats::duty::helper_lane(seat, task_id).as_deref() != Some(fleetd_infra::taskid::first_try(lane)) {
        return None;
    }
    let mut last = grant_ts?;
    let repo = repo?;
    if now - last < quiet_s || cache.living(global, seat, now, helpers).ok()?.contains(task_id) {
        return None;
    }
    let tip = cache.tip(global, repo, lane, lane_state).ok()??.clone();
    let doc = cache.land_doc(global);
    if doc.unreadable || doc.waits.contains(&tip.sha) || doc.out.contains(&tip.sha) {
        return None;
    }
    let landed = landed_sha_for_tip(lane, &tip, &doc, repo, grant_ts, explicit_room);
    if let Some(proof) = &landed {
        quiet_s = quiet_s.max(cache.settle_s(global));
        last = last.max(proof.land_ts?);
    }
    // The room `fab work claim` makes for the lane, where the next helper is started.
    let room = PathBuf::from(format!("{}-wt/{lane}", repo.trim_end_matches('/').strip_suffix("/.git")?));
    if explicit_room.is_some_and(|named| Path::new(named) != room) {
        return None;
    }
    let log = std::fs::metadata(crate::vcs::gitdir_of(&room)?.join("logs/HEAD")).and_then(|m| m.modified()).ok()?;
    last = last.max(secs(log));
    if now - last < quiet_s {
        return None;
    }
    let changed = fleetd_seats::duty::room_changed_at_kept(&room).ok()?;
    // Landed and clean is the settled lane's own question ([`grant_landed_status`]).
    if changed.is_some_and(|at| now - at < quiet_s) || (landed.is_some() && changed.is_none()) {
        return None;
    }
    if crate::retire::occupants(&room).ok()?.is_some() {
        return None;
    }
    Some(LeftLane { lane: lane.to_owned(), sha: (tip.ahead > 0 || tip.own_commit).then_some(tip.sha), dirty: changed.is_some() })
}

/// What the next helper on `row` is told of the work before it: what is on main (`on_main`, else the landed lanes,
/// [`landed_lane_note`]), and the lane it goes on in.
pub(crate) fn before_note(row: &str, standing: &StandingLanes, on_main: Option<String>) -> Option<String> {
    let left = standing.left.get(row).map(|l| {
        format!("A helper before you left this lane ({}) at {}, {}: go on from there; if the work is done, say so and propose the close.",
            l.lane, l.sha.as_deref().unwrap_or("no commit"), if l.dirty { "dirty" } else { "clean" })
    });
    let landed = on_main.or_else(|| landed_lane_note(row, standing.landed.get(row).map(Vec::as_slice).unwrap_or(&[])));
    match (landed, left) {
        (Some(landed), Some(left)) => Some(format!("{landed} {left}")),
        (landed, left) => landed.or(left),
    }
}

/// Format an explicit settle-clock wait reason when every blocking lane for `id` is held ONLY by `runnext.move_settle_s`.
pub(crate) fn settle_hold_reason(standing: &StandingLanes, id: &str) -> Option<String> {
    let lanes = standing.blocking.get(id)?;
    let settling = standing.settling.get(id)?;
    if lanes.is_empty() || settling.len() != lanes.len() {
        return None;
    }
    let latest = settling.iter().max_by(|a, b| {
        a.until_s.cmp(&b.until_s).then_with(|| a.lane.cmp(&b.lane)).then_with(|| a.sha.cmp(&b.sha))
    })?;
    let iso = crate::clock::iso(latest.until_s as f64);
    let hhmm = iso.get(11..16).unwrap_or("??:??");
    let short_sha = &latest.sha[..latest.sha.len().min(12)];
    Some(format!("held till {hhmm}Z (settle), landed as {short_sha}"))
}
