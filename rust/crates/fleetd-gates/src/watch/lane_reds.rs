//! `fab job list --failed` names each job's red tests, its commit and its lane; the landing log, as the watch holds it, names
//! main's reds. A lane that landed between the green before a red and the green after it is left out, for it may have made the
//! red or cured it: so the number is a trend.
//!
//! Why a reader and a file of its own: the watch holds no lane job, and fabd's list reaches back some hours only.
//! So every ten minutes the newest page or two are read (0.3 s each), the day is kept in the file, and all of it is
//! judged again, for main's own answer often comes after the job's. One look costs about 1.5 s of a core.

use super::{fab_cli, fab_cli_name, stand::git_in_store};
use crate::land::own_red::{named, of_main, red_on_main, Test};
use fleetd_land::heads::{OpenRed, OverRed};
use fleetd_land::kinds::TestId;
use fleetd_land::lands::Land;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::path::Path;
use std::sync::Arc;

/// One file a project: its day of failed lane jobs.
const FILES: &str = "_global/.state/main-red-jobs";
const EVERY_MS: u64 = 600_000;
const HOUR_MS: u64 = 3_600_000;
const DAY_MS: u64 = 24 * HOUR_MS;
/// Pages of one look at most.
const PAGES: usize = 5;
/// Of a hundred failed lane jobs, so many may fail for main's red alone; formerly `main_watch.bars_lane_reds`.
const BAR: f64 = 1.0;

pub(super) fn bar(_fab_home: &Path, _project: &str) -> f64 {
    BAR
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct Job {
    done_ms: u64,
    tip: String,
    lane: String,
    /// Empty: its log named no test.
    reds: Vec<Test>,
}

/// The file: every failed lane job that ended from `from_ms` on, a day at most, as read at `read_ms`.
#[derive(Debug, Default, Serialize, Deserialize)]
struct Kept {
    from_ms: u64,
    read_ms: u64,
    jobs: BTreeMap<String, Job>,
}

#[derive(Debug, Clone, Copy)]
pub(super) struct Count {
    at_ms: u64,
    from_ms: u64,
    failed: usize,
    only: usize,
    unnamed: usize,
    /// Every red of theirs was once main's, and this checkout lacks their commit.
    unplaced: usize,
}

/// What is said of a day: the numbers, or why there are none.
pub(super) type Said = Result<Count, String>;

/// One project's answer and the bar it is measured against.
pub(super) type Of = (Said, f64);

#[derive(Debug, Default)]
pub(super) struct LaneReds {
    kept: Option<Kept>,
    next_ms: u64,
}

impl LaneReds {
    pub(super) fn due(&self, now_ms: u64) -> bool {
        now_ms >= self.next_ms
    }

    pub(super) fn looked(&mut self, now_ms: u64) {
        self.next_ms = now_ms + EVERY_MS;
    }

    pub(super) fn look(&mut self, fleet_home: &Path, project: &str, repo: &Path, now_ms: u64, over: &[Arc<OverRed>], open: &[OpenRed], landed: &[Arc<Land>]) -> Said {
        let file = fleet_home.join(FILES).join(format!("{project}.json"));
        // fail-open-allow: a file that is not there or does not read is filled anew, from as far back as fab's list reaches
        let kept = self.kept.get_or_insert_with(|| std::fs::read(&file).ok().and_then(|b| serde_json::from_slice(&b).ok()).unwrap_or_default());
        // A page goes by when jobs began: one that ran for long ends far down in it.
        let since = kept.read_ms.max(now_ms.saturating_sub(DAY_MS)).saturating_sub(HOUR_MS);
        let (mut reached, mut row) = (now_ms, String::new());
        let name = fab_cli_name(&fleet_home.join("_global"));
        for _ in 0..PAGES {
            let words = ["job", "list", "--failed", "--json", "--before", &row];
            let page = fab_cli(&name, repo, &words[..if row.is_empty() { 4 } else { 6 }]).and_then(|t| serde_json::from_str::<Value>(&t).ok()).unwrap_or_default();
            let jobs = page["jobs"].as_array().ok_or("fab's list of failed jobs did not answer")?;
            kept.jobs.extend(jobs.iter().filter_map(job_of));
            reached = jobs.iter().filter_map(|j| j["created_ms"].as_u64()).fold(reached, u64::min);
            let Some(next) = page["next_before"].as_u64() else {
                // The list ends where fabd's memory does, some hours back.
                reached = page["held_since"].as_f64().map_or(0, |s| (s * 1000.0) as u64);
                break;
            };
            if reached <= since {
                break;
            }
            row = next.to_string();
        }
        if reached > kept.read_ms || kept.from_ms == 0 {
            kept.from_ms = reached;
        }
        kept.from_ms = kept.from_ms.max(now_ms.saturating_sub(DAY_MS));
        kept.read_ms = now_ms;
        kept.jobs.retain(|_, j| j.done_ms >= kept.from_ms);
        let bytes = serde_json::to_vec(kept).unwrap_or_default();
        let folder = file.parent().map(fleetd_infra::fs::create_private_dirs);
        if let Err(why) = folder.unwrap_or(Ok(())) {
            eprintln!("{}: folder not made: {why}", file.display());
        }
        if let Err(why) = fleetd_infra::fs::replace_atomic(&file, &bytes, fleetd_infra::fs::ReplaceOptions { mode: 0o600 }) {
            eprintln!("{}: not kept, the next start begins anew: {why}", file.display());
        }
        let walk = |asked: &[u8]| git_in_store(&repo.join(".git"), &["rev-list", "--parents", "--ignore-missing", "--stdin"], Some(asked));
        judge(kept, &walk, over, open, landed).ok_or_else(|| "git did not answer".into())
    }
}

/// A failed job of a seat, by its id.
fn job_of(job: &Value) -> Option<(String, Job)> {
    let text = |v: &Value| v.as_str().unwrap_or("").to_owned();
    if text(&job["serves"]["seat"]).is_empty() {
        return None;
    }
    let reds = job["red_tests"].as_array().into_iter().flatten().map(named).collect();
    let lane = text(&job["serves"]["lane"]).split('~').next().unwrap_or("").to_owned();
    Some((job["job_id"].as_str()?.to_owned(), Job { done_ms: job["finished_ms"].as_u64()?, tip: text(&job["tip"]), lane, reds }))
}

/// One red of main: where it was, and the lanes that may have made or cured it.
struct Red<'a> {
    red: &'a str,
    green: Option<&'a str>,
    lanes: Vec<&'a str>,
}

/// `walk` is `git rev-list --parents` over the commits it is fed.
fn judge(kept: &Kept, walk: &dyn Fn(&[u8]) -> Option<Vec<u8>>, over: &[Arc<OverRed>], open: &[OpenRed], landed: &[Arc<Land>]) -> Option<Count> {
    let id = |t: &TestId| BTreeSet::from([of_main(t)]);
    let reds: Vec<_> = over.iter().map(|o| (id(&o.test), Red { red: o.red.as_str(), green: Some(o.green.as_str()), lanes: o.lanes.iter().map(String::as_str).collect() }))
        .chain(open.iter().map(|o| (id(&o.test), Red { red: o.first_red.as_str(), green: None, lanes: o.suspects.iter().map(fleetd_land::desk::branch_of).collect() })))
        .collect();
    let mut of: HashMap<&Test, Vec<&Red>> = HashMap::new();
    for test in kept.jobs.values().flat_map(|j| &j.reds) {
        of.entry(test).or_insert_with(|| reds.iter().filter(|(main, _)| red_on_main(test, main)).map(|(_, r)| r).collect());
    }
    let mut count = Count { at_ms: kept.read_ms, from_ms: kept.from_ms, failed: kept.jobs.len(), only: 0, unnamed: kept.jobs.values().filter(|j| j.reds.is_empty()).count(), unplaced: 0 };
    let maybe: Vec<&Job> = kept.jobs.values().filter(|j| !j.reds.is_empty() && j.reds.iter().all(|t| !of[t].is_empty())).collect();
    if maybe.is_empty() {
        return Some(count);
    }
    // One walk for all of them, from their tips down to a commit of main before the first of these reds.
    let first = over.iter().map(|o| o.since_ms).chain(open.iter().map(|o| o.since_ms)).min().unwrap_or(kept.from_ms).saturating_sub(3 * HOUR_MS);
    let mut asked: String = maybe.iter().filter(|j| j.tip.len() == 40).map(|j| format!("{}\n", j.tip)).collect();
    if let Some(old) = landed.iter().rev().find(|l| l.at_ms < first) {
        asked.push_str(&format!("^{}\n", old.commit.as_str()));
    }
    let out = walk(asked.as_bytes())?;
    let out = String::from_utf8_lossy(&out);
    let parents: HashMap<&str, Vec<&str>> = out.lines().filter_map(|l| {
        let mut words = l.split(' ');
        Some((words.next()?, words.collect()))
    }).collect();
    // Of each tip only the reds' own commits are kept: a whole tree apiece is thousands of commits.
    let marks: HashSet<&str> = reds.iter().flat_map(|(_, r)| [Some(r.red), r.green]).flatten().collect();
    let mut trees: HashMap<&str, HashSet<&str>> = HashMap::new();
    for job in maybe {
        let tree = trees.entry(&job.tip).or_insert_with(|| {
            let (mut seen, mut left) = (HashSet::new(), vec![job.tip.as_str()]);
            while let Some(next) = left.pop() {
                // A parent the walk was told to stop before has no line: the others still go on.
                if let Some((commit, up)) = parents.get_key_value(next) {
                    if seen.insert(*commit) {
                        left.extend(up);
                    }
                }
            }
            // Collect afresh: retain would cache the whole walk's allocation for each tip.
            seen.intersection(&marks).copied().collect()
        });
        let had = |r: &&Red| tree.contains(r.red) && r.green.is_none_or(|g| !tree.contains(g)) && !r.lanes.contains(&job.lane.as_str());
        count.unplaced += usize::from(!parents.contains_key(job.tip.as_str()));
        count.only += usize::from(job.reds.iter().all(|t| of[t].iter().any(had)));
    }
    Some(count)
}

/// The line, and the same for a page. A count that is an hour old is not known either: never 0 for "could not look".
pub(super) fn said((said, bar): &Of, now_ms: u64) -> (String, Value) {
    match said {
        Ok(c) if now_ms.saturating_sub(c.at_ms) < HOUR_MS => {
            let of_100 = (1000.0 * c.only as f64 / c.failed.max(1) as f64).round() / 10.0;
            let hours = (c.at_ms.saturating_sub(c.from_ms) + HOUR_MS / 2) / HOUR_MS;
            let lost = if c.unplaced > 0 { format!(", {} ran a commit this checkout lacks", c.unplaced) } else { String::new() };
            (format!("lane jobs that failed only on main's red: {} of {} failed in {hours} h, {of_100} in 100 (bar at most {bar}); a trend, {} named no test{lost}", c.only, c.failed, c.unnamed),
                json!({"hours": hours, "failed": c.failed, "only_main": c.only, "unnamed": c.unnamed, "unplaced": c.unplaced, "in_100": of_100, "bar": bar}))
        }
        other => {
            let why = other.as_ref().err().map_or("not read for an hour", String::as_str);
            (format!("lane jobs that failed only on main's red: not known, {why} (bar at most {bar} in 100)"), json!({"why": why}))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use fleetd_land::kinds::Oid;

    #[test]
    fn a_job_counts_only_when_main_s_red_alone_failed_it_and_its_tree_had_that_red() {
        let oid = |c: char| c.to_string().repeat(40);
        let test = |name: &str| ["pkg".to_owned(), "lib".to_owned(), name.to_owned()];
        let [red, green, before, after] = ['a', 'b', 'c', 'd'].map(oid);
        let over = [Arc::new(OverRed {
            test: TestId::try_from(test("main_s")).unwrap(),
            red: Oid::try_from(red.clone()).unwrap(),
            green: Oid::try_from(green.clone()).unwrap(),
            since_ms: 0,
            until_ms: 1,
            lanes: vec!["lane/made-it".into()],
        })];
        let job = |tip: &str, lane: &str, reds: &[&str]| Job { done_ms: 1, tip: tip.into(), lane: lane.into(), reds: reds.iter().map(|n| test(n)).collect() };
        let jobs = [
            ("only", job(&before, "lane/other", &["main_s"])),
            ("own too", job(&before, "lane/other", &["main_s", "its_own"])),
            ("after the cure", job(&after, "lane/other", &["main_s"])),
            ("the maker's", job(&before, "lane/made-it", &["main_s"])),
            ("no test named", job(&before, "lane/other", &[])),
        ];
        let kept = Kept { from_ms: 0, read_ms: 2, jobs: jobs.into_iter().map(|(id, j)| (id.to_owned(), j)).collect() };
        // `outside` is a second parent the walk stopped before.
        let outside = oid('e');
        let walk = |_: &[u8]| Some(format!("{after} {green}\n{green} {before}\n{before} {red} {outside}\n{red}\n").into_bytes());
        let count = judge(&kept, &walk, &over, &[], &[]).unwrap();
        assert_eq!((count.failed, count.only, count.unnamed), (5, 1, 1));
        assert!(judge(&kept, &|_| None, &over, &[], &[]).is_none(), "git that did not answer counts nothing");
    }

    // danger: lost-data: the day of failed lane jobs is kept over a start, and no one made its folder, so every look
    // said "not kept, the next start begins anew" and every start read fab's list of failed jobs from the beginning.
    #[test]
    fn an_empty_home_one_look_and_the_day_is_there() {
        let home = crate::testhome::Home::new("lane-reds");
        // One page of an empty list, named in the settings, so the look waits on no real list of failed jobs.
        let fake = home.write("bin/fab", "#!/bin/sh\nprintf '%s\\n' '{\"jobs\": []}'\n: > \"$0.ran\"\n");
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&fake, std::fs::Permissions::from_mode(0o755)).unwrap();
        home.write("_global/settings.json", &json!({"forge.fab_cli": fake}).to_string());
        let repo = home.join(fleetd_land::desk::DIR);
        std::fs::create_dir_all(&repo).unwrap();
        let mut looker = LaneReds::default();
        let said = looker.look(home.path(), "toy", &repo, 1, &[], &[], &[]);
        let file = home.join(FILES).join("toy.json");
        let kept = std::fs::read(&file).ok().and_then(|b| serde_json::from_slice::<Kept>(&b).ok());
        assert!(home.join("bin/fab.ran").is_file(), "the client the estate's settings name was not run: {said:?}");
        assert!(file.is_file(), "the day is not kept at {}: {said:?}", file.display());
        assert_eq!(kept.map(|k| (k.read_ms, k.from_ms)), Some((1, 0)));
    }
}
