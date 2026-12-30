//! What a lane's branch stands against the trunk: the tip, the trunk's name and how far ahead the lane is.

use super::*;
use fleetd_bones::lanecap_sample;


use std::collections::{BTreeMap, HashMap, HashSet};

pub fn lane_tip(repo: &str, lane: &str, global: Option<&Path>) -> Result<Option<LaneTip>, String> {
    let checkout = repo.strip_suffix("/.git").unwrap_or(repo);
    let at = Path::new(checkout);
    let git = crate::git::Git { timeout: std::time::Duration::from_secs(60) };
    let rev = |name: &str| git.run(at, &["rev-parse", "--verify", "-q", "--end-of-options", name]);
    // Lane-fill asks this of every held lane on every pass, so no program is started for what has not moved: a full
    // ref name is read from the repository's files, and what git says about two commits is kept by their ids.
    // A missing ref answers empty handed; a repo or ref git could not read answers with its fatal line.
    let resolve = |names: &[String]| -> Result<Option<(String, String)>, String> {
        for name in names {
            let got = rev(name);
            if got.ok() && !got.out.is_empty() {
                return Ok(Some((name.clone(), got.out)));
            }
            if !got.err.is_empty() {
                return Err(format!("git rev-parse {name}: {}", got.err));
            }
        }
        Ok(None)
    };
    let branches = [format!("refs/heads/lane/{lane}"), format!("refs/heads/{lane}")];
    let Some((branch_ref, tip)) = resolve(&branches)? else { return Ok(None) };
    let trunk_name = trunk_name(at, global);
    let trunks = [format!("refs/remotes/origin/{trunk_name}"), format!("refs/heads/{trunk_name}")];
    let Some((_, trunk)) = resolve(&trunks)? else {
        eprintln!("lane-fill: lane {lane} of {checkout} is unknown: no trunk (origin/{trunk_name} or {trunk_name}) resolved");
        return Ok(None);
    };
    let ahead = match ahead_in_one_walk(&git, at, &tip, &trunk) {
        Some(ahead) => ahead,
        None => ahead_asked_alone(&git, at, &tip, &trunk)?,
    };
    let on_main = ahead == 0;
    let own_commit = branch_made_tip(repo, at, &branch_ref, &tip);
    let commit_ts = fleetd_infra::revlist_cache::commit_time(at, &tip, || {
        let how = crate::git::How { read: true, ..Default::default() };
        let ct = git.call(at, &["show", "-s", "--format=%ct", "--end-of-options", &tip], how);
        ct.ok().then(|| ct.out.trim().parse::<i64>().ok()).flatten().ok_or(())
    })
    .ok()
    .map(|t| t as f64);
    Ok(Some(LaneTip { sha: tip, on_main, ahead, own_commit, commit_ts }))
}

pub fn trunk_name(at: &Path, global: Option<&Path>) -> String {
    let default_branch = || {
        let git = crate::git::Git { timeout: std::time::Duration::from_secs(60) };
        let head = git.run(at, &["symbolic-ref", "-q", "refs/remotes/origin/HEAD"]);
        head.out.trim().strip_prefix("refs/remotes/origin/").filter(|_| head.ok()).map(str::to_owned)
    };
    global.and_then(|g| catalog_trunk(at, g)).or_else(default_branch).unwrap_or_else(|| "main".to_owned())
}

fn catalog_trunk(at: &Path, global: &Path) -> Option<String> {
    let vals = super::values_arc(global);
    let rows = vals.get("land.next.projects")?.as_array()?;
    let here = fleetd_infra::routeread::project_identity(at);
    for row in rows.iter().filter_map(Value::as_str) {
        let Some((_, spec)) = row.split_once('=') else { continue };
        let Ok(doc) = serde_json::from_str::<Value>(spec.trim()) else { continue };
        let (Some(url), Some(trunk)) = (
            doc.get("url").and_then(Value::as_str),
            doc.get("trunk").and_then(Value::as_str),
        ) else { continue };
        if !url.is_empty() && !trunk.is_empty() && fleetd_infra::routeread::normalize_remote(url) == here {
            return Some(trunk.to_owned());
        }
    }
    None
}

/// One walk's answer for every tip it was given: each commit a tip has that the trunk lacks, with its parents.
#[derive(Default)]
struct Walked {
    /// Every tip ever asked of this checkout: the next walk answers them all.
    asked: HashSet<String>,
    trunk: String,
    covered: HashSet<String>,
    lacked: HashMap<String, Vec<String>>,
}

/// How many commits of `tip` the trunk lacks (0: on the trunk).
fn ahead_in_one_walk(git: &crate::git::Git, at: &Path, tip: &str, trunk: &str) -> Option<u64> {
    static WALKS: std::sync::LazyLock<Mutex<HashMap<PathBuf, Walked>>> = std::sync::LazyLock::new(Default::default);
    if !crate::gitread::oid(tip) || !crate::gitread::oid(trunk) {
        return None;
    }
    let mut walks = WALKS.lock().unwrap_or_else(|e| e.into_inner());
    let walked = walks.entry(at.to_path_buf()).or_default();
    if walked.trunk != trunk || !walked.covered.contains(tip) {
        // Tips of lanes long gone are dropped with the rest; a live one is asked again on the next pass.
        if walked.asked.len() >= 4096 {
            walked.asked.clear();
        }
        let added = walked.asked.insert(tip.to_owned());
        let tips: String = walked.asked.iter().map(|t| format!("{t}\n")).collect();
        let how = crate::git::How { read: true, stdin: Some(tips.as_bytes()), ..Default::default() };
        let ran = git.call(at, &["rev-list", "--parents", "--stdin", &format!("^{trunk}")], how);
        if !ran.ok() {
            // One unreadable commit fails the whole walk: leave it out, or, when it is not the new one, start over.
            if added {
                walked.asked.remove(tip);
            } else {
                walked.asked.clear();
            }
            return None;
        }
        walked.lacked = ran.out.lines().filter_map(|line| {
            let mut ids = line.split(' ').map(str::to_owned);
            Some((ids.next()?, ids.collect()))
        }).collect();
        walked.covered = walked.asked.clone();
        walked.trunk = trunk.to_owned();
    }
    let (mut seen, mut next, mut ahead) = (HashSet::new(), vec![tip], 0);
    while let Some(id) = next.pop() {
        if let Some(parents) = walked.lacked.get(id) {
            ahead += 1;
            next.extend(parents.iter().map(String::as_str).filter(|p| seen.insert(*p)));
        }
    }
    Some(ahead)
}

/// The two questions about one tip, for the one the walk did not answer: its refusal names what git could not read.
fn ahead_asked_alone(git: &crate::git::Git, at: &Path, tip: &str, trunk: &str) -> Result<u64, String> {
    let on_main = fleetd_infra::revlist_cache::is_ancestor(at, tip, trunk, || {
        let ran = git.run(at, &["merge-base", "--is-ancestor", "--end-of-options", tip, trunk]);
        match ran.code {
            0 => Ok(true),
            1 => Ok(false),
            _ => Err(format!("git merge-base --is-ancestor: {}", ran.err)),
        }
    })?;
    let ahead = if on_main {
        0
    } else {
        fleetd_infra::revlist_cache::count_one_way(at, trunk, tip, || {
            let got = git.run(at, &["rev-list", "--count", "--end-of-options", &format!("{trunk}..{tip}")]);
            if !got.ok() {
                return Err(format!("git rev-list: {}", got.err));
            }
            got.out.trim().parse::<u64>().map_err(|_| format!("git rev-list printed no count: {}", got.out))
        })?
    };
    Ok(ahead)
}

/// Whether `branch_ref`'s reflog in the repository common git dir proves `tip` was made as a commit on this branch
/// (not branched off trunk with 0 commits, reset, or fast-forwarded). No reflog reads as `false`.
fn branch_made_tip(repo: &str, checkout: &Path, branch_ref: &str, tip: &str) -> bool {
    let common = {
        let p = Path::new(repo);
        if p.is_dir() && p.join("HEAD").is_file() {
            Some(p.to_path_buf())
        } else {
            crate::vcs::common_of(checkout).map(|(_, c)| c)
        }
    };
    let Some(common) = common else { return false };
    let log_path = common.join("logs").join(branch_ref);
    let Ok(bytes) = crate::retire::read_small(&log_path, 1 << 20, true) else { return false };
    reflog_made_tip(&String::from_utf8_lossy(&bytes), tip)
}

/// Whether the most recent transition into `tip` in a branch reflog (`logs/refs/heads/...`) created a commit on the
/// branch rather than branching off trunk, resetting, or fast-forwarding.
fn reflog_made_tip(text: &str, tip: &str) -> bool {
    let Some(line) = text.lines().rev().find(|line| {
        let Some((head, _)) = line.split_once('\t') else { return false };
        let mut parts = head.split(' ');
        let (old, new) = (parts.next(), parts.next());
        new == Some(tip) && old != Some(tip)
    }) else {
        return false;
    };
    let Some((_, said)) = line.split_once('\t') else { return false };
    reflog_action_committed(said, tip)
}

/// The helpers started since `row` was sampled: its running count holds those that ran then, and must not be spent twice.
pub(crate) fn since_sample(row: &LaneFillRow, helpers: &[Started]) -> i64 {
    (helpers.len() as i64 - row.helpers).max(0)
}

/// What a seat's lead is told when its telling went unanswered; `refused` is why fleet could start no helper for it either.
pub(crate) fn unanswered_line(seat: &str, row: &LaneFillRow, told_at: f64, now: f64, refused: Option<&str>) -> String {
    let count = |n: Option<i64>| n.map_or_else(|| "?".to_owned(), |n| n.to_string());
    let why = refused.map_or_else(String::new, |why| format!(" Fleet could start none for it: {why}."));
    format!("{seat} was told {} min ago to start helpers and runs none more ({}/{} lanes; {} rows queued, first: {}).{why} It is paged \
        once until it starts one. Read the seat: its turn may be long or hung, or its rows wait on someone (`fab task comment <id> \
        'BLOCKED: <why>'` takes a row out).", ((now - told_at) / 60.0).round() as i64, count(row.running), count(row.cap), row.queued_n, row.rows.join(", "))
}

/// `fleet q lane-fill --hours N`: each seat's helpers against its width, and ready rows beside a free place by hour,
/// over the ledger's last N hours.
pub(crate) fn use_lines(global: &Path, hours: &str, now: f64) -> Vec<String> {
    let Some(n) = hours.parse::<f64>().ok().filter(|n| n.is_finite() && *n > 0.0) else {
        return vec![format!("lane-fill: --hours wants a number of hours over 0, not {hours:?}")];
    };
    let path = global.join(".state").join(lanecap_sample::LEDGER);
    let text = match fleetd_infra::fs::read_regular(&path) {
        Ok(bytes) => String::from_utf8_lossy(&bytes).into_owned(),
        Err(e) => return vec![format!("lane-fill: UNKNOWN, {} did not read ({e})", path.display())],
    };
    let since = now - n * 3600.0;
    let seats = lanecap_sample::helper_use(&text, since);
    let mut out = vec![format!("lane-fill: {} seat(s), helpers run of the width each may run, over the last {n} h", seats.len())];
    out.extend(seats.iter().map(|(seat, u)| {
        let mean = |sum: i64| sum as f64 / u.samples as f64;
        format!("  {seat:<28} {:.1} of {:.1} helpers; none in {:.0}% of {} samples, all in {}", mean(u.helpers), mean(u.width),
            100.0 * u.at_none as f64 / u.samples as f64, u.samples, u.at_width)
    }));
    let by_hour = lanecap_sample::free_beside_hours(&text, since);
    out.push(format!("lane-fill: ready rows beside a free place by hour, over the last {n} h"));
    let mut grouped: BTreeMap<i64, Vec<&lanecap_sample::ProjectHour>> = BTreeMap::new();
    for ph in &by_hour {
        grouped.entry(ph.at).or_default().push(ph);
    }
    for (hour_at, rows) in grouped {
        let when = fleetd_bones::health_passes::clock_day_hm(hour_at as f64);
        let hits: Vec<&&lanecap_sample::ProjectHour> = rows.iter().filter(|r| r.ready_beside_free_min > 0).collect();
        // A minute that did not read is on neither side of the share; an hour with none read has no share.
        let share = |count: u64, minutes: u64, unknown: u64| {
            let left = if unknown > 0 { format!(" ({unknown} min UNKNOWN, left out)") } else { String::new() };
            match minutes.saturating_sub(unknown) {
                0 => (format!("UNKNOWN, none of {minutes} min read"), String::new()),
                read => (format!("{count}/{read} min ({:.0}%)", 100.0 * count as f64 / read as f64), left),
            }
        };
        if hits.is_empty() {
            let label = if rows.len() == 1 { rows[0].project.as_str() } else { "all projects" };
            let unknown = rows.iter().map(|r| r.unknown).max().unwrap_or(0);
            let (said, left) = share(0, rows[0].minutes, unknown);
            out.push(format!("  {when}  {label:<20} {said}, longest wait 0 min{left}"));
        } else {
            for r in hits {
                let (said, left) = share(r.ready_beside_free_min, r.minutes, r.unknown);
                out.push(format!("  {when}  {:<20} {said}, peak {} ready, longest wait {} min{left}", r.project, r.peak_ready, r.longest_wait_min));
            }
        }
    }
    out
}

/// The chat door's reused-key refusal: the row is already on disk, so it is delivered.
pub(crate) fn reused(err: &str) -> bool {
    err.contains("reused") || err.contains("already used")
}
