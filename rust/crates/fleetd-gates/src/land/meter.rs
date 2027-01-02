//! The land pass: `pass:landmeter`, every `land.meter.every_s`, and `fleet land meter [--json] [--repo DIR]`. It
//! counts no landing: `fleet q lands` reads those from the landing engine's log. Its jobs: a commit that names a
//! task is said on the task's row (`trunk_cites`), rows of gone seats go to their lead (`dead_seat_sweep`), the
//! release lag against its own band files its row (`band_step`), and the published report's time is what `fleet
//! landproj --status` reads.

use super::git::{self, is_oid, Repo};
use super::ports::{Filing, RoomPost, TaskDoor};
use super::proof_check::{self, ProofOutcome};
use super::shared::{
    announce_exit, cached_override_doc, checkout_root, now, over, project_identity, project_root, shell_quote,
    stat_no_follow, state_dir_path, trunk_of, Answer, RC_USAGE,
};
use serde_json::{json, Map, Value};
use std::collections::{BTreeMap, HashMap};
use fleetd_infra::filecache::FileStamp;
use fleetd_infra::release_estate::expand;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;

type ReleaseFollowCache = (Option<FileStamp>, Option<FileStamp>, PathBuf, PathBuf);

/// The resident land meter: folds trunk task citations, dead-seat sweeps, and the release-lag band,
/// keeping its state (`land-meter.json`) and published report (`land-meter-report.json`) under the project's state dir.
pub struct Meter {
    fleet_home: PathBuf,
    fab_home: PathBuf,
    tasks: Option<Arc<dyn TaskDoor>>,
    room_post: Option<Arc<dyn RoomPost>>,
    repos: Mutex<HashMap<PathBuf, Arc<Repo>>>,
    /// One land meter pass at a time: its state file has one writer, this service.
    meter_turn: Mutex<()>,
    /// Last successful dead-seat sweep epoch on the resident clock pass (`meter_pass_clock`), so the 2-minute meter tick
    /// does not walk `/proc` + full seat verdicts every 120 s while CLI `fleet land meter` still sweeps on demand.
    last_dead_sweep: Mutex<Option<f64>>,
    /// Stat-keyed memo of the two `release.follow.*` paths (`follow`, `followed`) so `release_records`
    /// avoids cloning `Catalog::shipped_fleet()` and re-reading both `settings.json` files every pass.
    release_follow: Mutex<Option<ReleaseFollowCache>>,
    /// Pluggable executor for post-land store proof checks (tests inject a deterministic closure).
    proof_runner: Option<Arc<dyn Fn(&[String], &Path) -> ProofOutcome + Send + Sync>>,
}

impl Meter {
    pub fn new(fleet_home: &Path, fab_home: &Path) -> Meter {
        Meter {
            fleet_home: fleet_home.to_owned(),
            fab_home: fab_home.to_owned(),
            tasks: None,
            room_post: None,
            repos: Mutex::new(HashMap::new()),
            meter_turn: Mutex::new(()),
            last_dead_sweep: Mutex::new(None),
            release_follow: Mutex::new(None),
            proof_runner: None,
        }
    }

    pub(crate) fn set_tasks(&mut self, tasks: Arc<dyn TaskDoor>) {
        self.tasks = Some(tasks);
    }

    pub(crate) fn set_room_post(&mut self, room_post: Arc<dyn RoomPost>) {
        self.room_post = Some(room_post);
    }

    #[cfg(test)]
    pub(crate) fn set_proof_runner(&mut self, runner: Arc<dyn Fn(&[String], &Path) -> ProofOutcome + Send + Sync>) {
        self.proof_runner = Some(runner);
    }

    fn run_proof(&self, argv: &[String], repo_dir: &Path) -> ProofOutcome {
        match &self.proof_runner {
            Some(runner) => runner(argv, repo_dir),
            None => proof_check::run_proof_argv(argv, repo_dir, proof_check::PROOF_TIMEOUT),
        }
    }

    fn tasks(&self) -> Option<&Arc<dyn TaskDoor>> {
        self.tasks.as_ref()
    }

    fn state_dir(&self, root: &Path) -> PathBuf {
        state_dir_path(&self.fab_home, &self.fleet_home, root)
    }

    fn repo(&self, dir: &Path) -> Arc<Repo> {
        let mut held = self.repos.lock().unwrap_or_else(|p| p.into_inner());
        Arc::clone(held.entry(dir.to_owned()).or_insert_with(|| Arc::new(Repo::new(dir))))
    }
}

/// Commits one pass reads past the trunk cursor; a longer run is read newest first up to this many and the rest is said.
const CITES_MAX_COMMITS: usize = 500;
/// The most a landing's observation takes of its commit's subject.
const SUBJECT_MAX_CHARS: usize = 120;
/// The meter's own state key for the trunk cursor (`land-meter.json`).
const CITES_KEY: &str = "trunk_cites";
/// The meter's own state key for the post-land proof-check cursor (`land-meter.json`).
const PROOF_CURSOR_KEY: &str = "proof_check_cursor";
/// The meter's own state key for bounded pending/retrying post-land proof checks (`land-meter.json`).
const PROOF_PENDING_KEY: &str = "proof_check_pending";
/// Maximum pending proof checks kept in `land-meter.json`.
const MAX_PROOF_PENDING: usize = 64;
/// Maximum attempts for a transiently skipped proof check before dropping it loudly.
const MAX_PROOF_RETRIES: u64 = 3;
/// How long after a proof's first red it is asked once more, on the newest main, before its rule goes. A red on
/// main is as a rule the landing's fault, and the engine takes that landing out: nine of ten within 20 minutes, the
/// slowest in 46. The rule was right then.
const PROOF_SETTLE_S: u64 = 3600;
/// Maximum touched paths collected from one trunk diff for store proof checks.
const MAX_TOUCHED_PATHS: usize = 2000;

#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
struct PendingProof {
    #[serde(rename = "type")]
    entry_type: String,
    id: String,
    path: String,
    /// The landing that touched the path. It names the proof; the proof itself runs on the newest main.
    head: String,
    attempts: u64,
    /// When the proof first failed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    failed_at: Option<u64>,
}
/// Minimum spacing between automatic dead-seat sweeps on the 2-minute resident clock pass (`meter_pass_clock`):
/// the sweep walks `/proc` and reads seat verdicts for every open-task owner, and is documented as the daily sweep.
/// Explicit `fleet land meter` CLI calls still sweep on demand, and so does the first clock pass after any seat's rest
/// record is written (`TaskDoor::rests_changed_since`), so an ordered rest's rows move within one `land.meter.every_s`.
const DEAD_SEAT_SWEEP_CLOCK_INTERVAL_S: f64 = 1800.0;
/// Seconds per minute for converting release-lag seconds to minutes.
const SECS_PER_MIN: f64 = 60.0;

/// Every whole `task/N` token in a commit's SUBJECT line, each once, in the order written.
pub(crate) fn task_tokens(message: &str) -> Vec<String> {
    let subject = message.lines().next().unwrap_or_default();
    let mut out: Vec<String> = Vec::new();
    for tok in subject.split(|c: char| !(c.is_alphanumeric() || c == '/' || c == '_' || c == '-')) {
        let exact = tok.strip_prefix("task/").is_some_and(|n| !n.is_empty() && n.bytes().all(|b| b.is_ascii_digit()));
        if exact && !out.iter().any(|t| t == tok) {
            out.push(tok.to_owned());
        }
    }
    out
}

/// Whether a commit message is a real revert (git's own `Revert "..."` or the landing door's `take out`),
/// never a bring-back (`Reapply "..."`, `Revert "Revert ..."`, or a squashed/landed change that carries
/// `This reverts commit` only to undo an earlier take-out).
fn is_revert(message: &str) -> bool {
    let subject = message.lines().next().unwrap_or_default();
    if subject.starts_with("Reapply ") || subject.starts_with("Revert \"Revert ") {
        return false;
    }
    if let Some(row) = message.lines().rev().find_map(|l| l.strip_prefix("Land-Record: ")) {
        if let Ok(Value::Object(rec)) = serde_json::from_str::<Value>(row) {
            return rec.get("undoes").is_some_and(|v| !v.is_null());
        }
    }
    let revert_subject = subject.starts_with("Revert ")
        || subject.starts_with("take out ")
        || subject.starts_with("take out:");
    revert_subject && message.lines().any(|l| l.starts_with("This reverts commit "))
}

fn lane_bound_rows(where_: &Path, lane: &str) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    // The checkout's own git config bindings: `[branch "lane/<name>"] fabTask = task/N`.
    if let Some(common) = super::shared::common_gitdir(where_) {
        for (bound_lane, task) in fleetd_tasks::paused::lane_bindings(&common).iter() {
            if bound_lane == lane && task.starts_with("task/") {
                out.push(task.clone());
            }
        }
    }
    // A helper lane named for this exact row: `helper-<seat>-task-<N>` with exact numeric `<N>`.
    let row_num = fleetd_infra::taskid::first_try(lane).rsplit_once("-task-").and_then(|(_, n)| n.parse::<u64>().ok());
    if let Some(num) = row_num {
        let candidate = format!("task/{num}");
        if lane.starts_with("helper-") && !out.contains(&candidate) {
            out.push(candidate);
        }
    }
    out
}

fn row_in_read_repo(door: &Arc<dyn TaskDoor>, id: &str, where_: &Path, fleet_home: &Path) -> bool {
    let Some(project) = door.row_project(id) else { return true };
    let checkouts = fleetd_tasks::commitproof::project_checkouts(fleet_home, &project, "");
    checkouts.iter().any(|c| same_checkout(c, where_))
}

/// Whether two paths are the same checkout: the same real path, or the same shared git common dir (a lane worktree and its main share one).
fn same_checkout(a: &Path, b: &Path) -> bool {
    if super::shared::realpath(a) == super::shared::realpath(b) {
        return true;
    }
    match (fleetd_tasks::vcs::common_of(a), fleetd_tasks::vcs::common_of(b)) {
        (Some((_, ca)), Some((_, cb))) => ca == cb,
        _ => false,
    }
}

impl Meter {
    fn trunk_cites(
        &self,
        where_: &Path,
        state: &mut Map<String, Value>,
        resolved_head: Option<(&str, &str, &str)>,
        conf: &MeterSettings,
    ) -> Map<String, Value> {
        let mut said = Map::new();
        let Some(door) = self.tasks() else {
            said.insert("why".into(), json!("no task door is bound to this land meter"));
            return said;
        };
        let (remote, branch, head) = match resolved_head {
            Some((r, b, h)) if is_oid(h) => (r.to_owned(), b.to_owned(), h.to_owned()),
            _ => {
                let (remote, branch) = match trunk_of(where_) {
                    Ok(t) => t,
                    Err(why) => {
                        said.insert("why".into(), json!(why));
                        return said;
                    }
                };
                let trunk = format!("refs/remotes/{remote}/{branch}");
                let r = git::run(where_, &["rev-parse", "--verify", "-q", &trunk], Duration::from_secs(conf.git_probe_s), &[]);
                let head = git::py_strip(&r.out).to_owned();
                if !r.ok() || !is_oid(&head) {
                    said.insert("why".into(), json!(format!("{trunk} does not read in {}", where_.display())));
                    return said;
                }
                (remote, branch, head)
            }
        };
        let trunk = format!("refs/remotes/{remote}/{branch}");
        let kept = state.get(CITES_KEY).and_then(|c| c.get("cursor")).and_then(Value::as_str).filter(|c| is_oid(c));
        let cursor = match kept {
            None => {
                said.insert("why".into(), json!("first pass: the cursor is set at the trunk head; nothing before it is read"));
                None
            }
            Some(c) if c == head => None,
            Some(c) => match git::ancestor(where_, c, &head, Duration::from_secs(conf.git_probe_s), &[]) {
                Ok(true) => Some(c.to_owned()),
                Ok(false) => {
                    said.insert("why".into(), json!(format!("the cursor {} is not under {trunk}; restarted at its head", &c[..12])));
                    None
                }
                Err(ran) => {
                    said.insert("cursor".into(), json!(c));
                    said.insert("why".into(), json!(format!("ancestry of {trunk} did not read: {}", git::py_strip(&ran.err))));
                    return said;
                }
            },
        };
        state.insert(CITES_KEY.into(), json!({"cursor": head}));
        said.insert("cursor".into(), json!(head));
        let Some(cursor) = cursor else { return said };
        let range = format!("{cursor}..{head}");
        let max = format!("--max-count={}", CITES_MAX_COMMITS + 1);
        let log = git::run(where_, &["log", &max, "--format=%H%x1f%B%x1e", &range], Duration::from_secs(conf.git_read_s), &[]);
        if !log.ok() {
            said.insert("why".into(), json!(format!("git log {range} does not read: {}", git::py_strip(&log.err))));
            return said;
        }
        let mut commits: Vec<(&str, &str)> = log
            .out
            .split('\x1e')
            .filter_map(|c| c.trim_start_matches('\n').split_once('\x1f'))
            .filter(|(sha, _)| is_oid(sha))
            .collect();
        if commits.len() > CITES_MAX_COMMITS {
            commits.truncate(CITES_MAX_COMMITS);
            said.insert("skipped".into(), json!(format!("more than {CITES_MAX_COMMITS} commits past the cursor; the oldest were not read")));
        }
        let mut named: Vec<(String, &str, bool)> = Vec::new();
        for (sha, message) in &commits {
            let revert = is_revert(message);
            let lane = fleetd_tasks::commitproof::commit_lane(message);
            let mut ids = task_tokens(message);
            if let Some(lane) = lane {
                for id in lane_bound_rows(where_, &lane) {
                    if !ids.contains(&id) {
                        ids.push(id);
                    }
                }
            }
            for id in ids {
                match named.iter_mut().find(|(seen, ..)| *seen == id) {
                    None => named.push((id, sha, revert)),
                    Some(kept) if revert && !kept.2 => *kept = (id, sha, true),
                    Some(_) => {}
                }
            }
        }
        let (mut observed, mut passed, mut refused) = (Vec::new(), Vec::new(), Vec::new());
        for (id, sha, revert) in named.into_iter().rev() {
            match door.state(&id).as_deref() {
                Some("open" | "active" | "late" | "met" | "orphaned") => {}
                other => {
                    passed.push(json!({"task": id, "sha": sha, "state": other}));
                    continue;
                }
            }
            if !row_in_read_repo(door, &id, where_, &self.fleet_home.join("_global")) {
                passed.push(json!({"task": id, "sha": sha, "state": "another repository"}));
                continue;
            }
            let words = if revert { fleetd_tasks::REVERT_WORDS } else { " and its message names " };
            // What landed, in the words of its author: the landing's own merge commit says only the name of the lane.
            let said_by = |own: bool| commits.iter().find(|(at, m)| if own { *at == sha } else { !m.starts_with("land lane/") && task_tokens(m).contains(&id) });
            let subject = said_by(revert).or_else(|| said_by(true)).and_then(|(_, m)| m.lines().next()).unwrap_or_default();
            let subject: String = subject.chars().take(SUBJECT_MAX_CHARS).collect();
            let evidence = format!("trunk: commit {sha} reached {remote}/{branch}{words}{id}: {subject}");
            match door.observed(&id, &evidence, false, Some(where_)) {
                Ok(()) => observed.push(json!({"task": id, "sha": sha})),
                Err(why) => refused.push(json!({"task": id, "sha": sha, "why": why})),
            }
        }
        said.insert("observed".into(), json!(observed));
        said.insert("passed".into(), json!(passed));
        said.insert("refused".into(), json!(refused));
        said
    }

    fn notify_proof_notice(&self, root: &Path, project: Option<&str>, key: &str, text: &str) {
        let Some(door) = self.room_post.as_ref() else { return };
        let room = super::lead::room_of(&self.fleet_home, &self.fab_home, root)
            .ok()
            .or_else(|| project.map(str::to_owned));
        if let Some(room) = room {
            let _ = door.post(&room, text, key);
        }
    }

    /// Post-land proof catcher: when a landed commit touches a file cited in a live store rule's `about:` field,
    /// queue matching rules in `land-meter.json`, re-run up to `MAX_PROOFS_PER_PASS` allowlisted `proof:` commands
    /// per pass, retry transient skips up to `MAX_PROOF_RETRIES`, and retire non-owner rules whose proof fails twice,
    /// `PROOF_SETTLE_S` apart.
    fn proof_checks(
        &self,
        where_: &Path,
        root: &Path,
        state: &mut Map<String, Value>,
        resolved_head: Option<(&str, &str, &str)>,
        conf: &MeterSettings,
        at: f64,
    ) -> Map<String, Value> {
        let mut said = Map::new();
        let (remote, branch, head) = match resolved_head {
            Some((r, b, h)) if is_oid(h) => (r.to_owned(), b.to_owned(), h.to_owned()),
            _ => {
                let (remote, branch) = match trunk_of(where_) {
                    Ok(t) => t,
                    Err(why) => {
                        said.insert("why".into(), json!(why));
                        return said;
                    }
                };
                let trunk = format!("refs/remotes/{remote}/{branch}");
                let r = git::run(where_, &["rev-parse", "--verify", "-q", &trunk], Duration::from_secs(conf.git_probe_s), &[]);
                let head = git::py_strip(&r.out).to_owned();
                if !r.ok() || !is_oid(&head) {
                    said.insert("why".into(), json!(format!("{trunk} does not read in {}", where_.display())));
                    return said;
                }
                (remote, branch, head)
            }
        };
        let trunk = format!("refs/remotes/{remote}/{branch}");
        let mut pending: Vec<PendingProof> = state
            .get(PROOF_PENDING_KEY)
            .and_then(|v| serde_json::from_value::<Vec<PendingProof>>(v.clone()).ok())
            .unwrap_or_default()
            .into_iter()
            .filter(|p| is_oid(&p.head) && !p.entry_type.is_empty() && !p.id.is_empty())
            .take(MAX_PROOF_PENDING)
            .collect();
        let kept = state.get(PROOF_CURSOR_KEY).and_then(Value::as_str).filter(|c| is_oid(c)).map(str::to_owned);
        let fill_empty = |said: &mut Map<String, Value>, cursor: &str, pending_len: usize| {
            said.insert("cursor".into(), json!(cursor));
            said.insert("checked".into(), json!(0));
            said.insert("pending".into(), json!(pending_len));
            said.insert("passed".into(), json!([]));
            said.insert("retired".into(), json!([]));
            said.insert("flagged_owner".into(), json!([]));
            said.insert("skipped".into(), json!([]));
        };
        let Some(cursor) = kept else {
            state.insert(PROOF_CURSOR_KEY.into(), json!(head));
            fill_empty(&mut said, &head, pending.len());
            return said;
        };
        let repo_dir = checkout_root(where_).unwrap_or_else(|| where_.to_owned());
        let state_root = self.fleet_home.join("_global");
        let project = fleetd_store::ProjectLens::new(&state_root).project_for_cwd(&root.to_string_lossy());
        let (mut passed, mut retired, mut flagged_owner, mut skipped) = (Vec::new(), Vec::new(), Vec::new(), Vec::new());
        let mut known_rules: HashMap<(String, String), fleetd_store::TouchedPathRule> = HashMap::new();
        if cursor != head {
            match git::ancestor(where_, &cursor, &head, Duration::from_secs(conf.git_probe_s), &[]) {
                Ok(true) => {}
                Ok(false) => {
                    state.insert(PROOF_CURSOR_KEY.into(), json!(head));
                    fill_empty(&mut said, &head, pending.len());
                    said.insert("why".into(), json!(format!("cursor {} is not under {trunk}; restarted at head", &cursor[..12])));
                    return said;
                }
                Err(ran) => {
                    fill_empty(&mut said, &cursor, pending.len());
                    said.insert("why".into(), json!(format!("ancestry of {trunk} did not read: {}", git::py_strip(&ran.err))));
                    return said;
                }
            }
            let range = format!("{cursor}..{head}");
            let diff = git::run(&repo_dir, &["diff", "--name-only", "--no-renames", &range], Duration::from_secs(conf.git_read_s), &[]);
            if !diff.ok() {
                fill_empty(&mut said, &cursor, pending.len());
                said.insert("why".into(), json!(format!("git diff --name-only {range} failed: {}", git::py_strip(&diff.err))));
                return said;
            }
            let touched: Vec<String> = diff
                .out
                .lines()
                .map(str::trim)
                .filter(|l| !l.is_empty())
                .take(MAX_TOUCHED_PATHS)
                .map(str::to_owned)
                .collect();
            let rules = fleetd_store::rules_for_touched_paths(&state_root, project.as_deref(), &touched, at);
            for rule in rules {
                if let Some(existing) = pending.iter_mut().find(|p| p.entry_type == rule.entry_type && p.id == rule.id) {
                    existing.head = head.clone();
                    existing.path = rule.matched_path.clone();
                    existing.attempts = 0;
                } else if pending.len() < MAX_PROOF_PENDING {
                    pending.push(PendingProof {
                        entry_type: rule.entry_type.clone(),
                        id: rule.id.clone(),
                        path: rule.matched_path.clone(),
                        head: head.clone(),
                        attempts: 0,
                        failed_at: None,
                    });
                } else {
                    skipped.push(json!({"id": rule.id, "type": rule.entry_type, "why": "pending proof queue full"}));
                }
                known_rules.insert((rule.entry_type.clone(), rule.id.clone()), rule);
            }
            state.insert(PROOF_CURSOR_KEY.into(), json!(head));
        }
        if pending.is_empty() {
            state.remove(PROOF_PENDING_KEY);
            fill_empty(&mut said, &head, 0);
            if !skipped.is_empty() {
                said.insert("skipped".into(), json!(skipped));
            }
            return said;
        }
        let missing_ids: Vec<(&str, &str)> = pending
            .iter()
            .filter(|p| !known_rules.contains_key(&(p.entry_type.clone(), p.id.clone())))
            .map(|p| (p.entry_type.as_str(), p.id.as_str()))
            .collect();
        for rule in fleetd_store::proof_rules_by_ids(&state_root, project.as_deref(), &missing_ids, at) {
            known_rules.insert((rule.entry_type.clone(), rule.id.clone()), rule);
        }
        let mut checked = 0usize;
        let mut deferred: Vec<PendingProof> = Vec::new();
        while checked < proof_check::MAX_PROOFS_PER_PASS && !pending.is_empty() {
            let mut item = pending.remove(0);
            if item.failed_at.is_some_and(|first| (at as u64) < first + PROOF_SETTLE_S) {
                deferred.push(item);
                continue;
            }
            let Some(rule) = known_rules.get(&(item.entry_type.clone(), item.id.clone())) else {
                continue;
            };
            let argv = match proof_check::parse_safe_proof_argv(&rule.proof, &repo_dir, &head) {
                Ok(argv) => argv,
                Err(why) => {
                    skipped.push(json!({"id": rule.id, "type": rule.entry_type, "why": why}));
                    continue;
                }
            };
            checked += 1;
            let item_short = &item.head[..item.head.len().min(12)];
            match self.run_proof(&argv, &repo_dir) {
                ProofOutcome::Passed => {
                    passed.push(json!({"id": rule.id, "type": rule.entry_type, "path": item.path}));
                }
                ProofOutcome::Skipped(why) => {
                    item.attempts += 1;
                    if item.attempts < MAX_PROOF_RETRIES {
                        skipped.push(json!({"id": rule.id, "type": rule.entry_type, "why": why, "attempts": item.attempts, "retrying": true}));
                        deferred.push(item);
                    } else {
                        skipped.push(json!({"id": rule.id, "type": rule.entry_type, "why": format!("dropped after {} attempts: {why}", item.attempts), "attempts": item.attempts}));
                    }
                }
                ProofOutcome::Failed(summary) if item.failed_at.is_none() => {
                    item.failed_at = Some(at as u64);
                    skipped.push(json!({"id": rule.id, "type": rule.entry_type, "why": format!("failed on {}, asked once more on the newest main in {} min: {summary}", &head[..12], PROOF_SETTLE_S / 60), "retrying": true}));
                    deferred.push(item);
                }
                ProofOutcome::Failed(summary) => {
                    let clean: String = summary.split_whitespace().collect::<Vec<_>>().join(" ");
                    let flag_owner = |flagged: &mut Vec<Value>| {
                        flagged.push(json!({"id": rule.id, "type": rule.entry_type, "path": item.path, "why": summary}));
                        let key = format!("proof-owner-flag/{}/{}/{}", rule.entry_type, rule.id, item_short);
                        let text = format!(
                            "proof check flagged owner rule {}:{} after landing {} ({}): {} (not auto-retired)",
                            rule.entry_type, rule.id, item_short, item.path, clean
                        );
                        self.notify_proof_notice(root, project.as_deref(), &key, &text);
                    };
                    if rule.owner_sourced {
                        flag_owner(&mut flagged_owner);
                    } else {
                        match fleetd_store::retire_failed_proof(
                            &state_root,
                            &rule.entry_type,
                            &rule.id,
                            project.as_deref(),
                            "land-meter",
                            item_short,
                            &summary,
                            at,
                        ) {
                            Ok(Some(way_back)) => {
                                retired.push(json!({"id": rule.id, "type": rule.entry_type, "path": item.path, "why": summary, "way_back": way_back}));
                                let key = format!("proof-retire/{}/{}/{}", rule.entry_type, rule.id, item_short);
                                let text = format!(
                                    "proof check retired {}:{} after landing {} ({}): {}; restore: {}",
                                    rule.entry_type, rule.id, item_short, item.path, clean, way_back
                                );
                                self.notify_proof_notice(root, project.as_deref(), &key, &text);
                            }
                            Ok(None) => flag_owner(&mut flagged_owner),
                            Err(why) => {
                                item.attempts += 1;
                                if item.attempts < MAX_PROOF_RETRIES {
                                    skipped.push(json!({"id": rule.id, "type": rule.entry_type, "why": format!("retire failed: {why}"), "attempts": item.attempts, "retrying": true}));
                                    deferred.push(item);
                                } else {
                                    skipped.push(json!({"id": rule.id, "type": rule.entry_type, "why": format!("retire failed after {} attempts: {why}", item.attempts), "attempts": item.attempts}));
                                }
                            }
                        }
                    }
                }
            }
        }
        pending.extend(deferred);
        if pending.is_empty() {
            state.remove(PROOF_PENDING_KEY);
        } else {
            state.insert(PROOF_PENDING_KEY.into(), json!(pending));
        }
        said.insert("cursor".into(), json!(head));
        said.insert("checked".into(), json!(checked));
        said.insert("pending".into(), json!(pending.len()));
        said.insert("passed".into(), json!(passed));
        said.insert("retired".into(), json!(retired));
        said.insert("flagged_owner".into(), json!(flagged_owner));
        said.insert("skipped".into(), json!(skipped));
        said
    }
}

impl Meter {
    /// LEDGER FOLLOW-ON ITEM (2): the dead-seat sweep the meter's pass runs. Through duty 8's task door,
    /// `fleetd_tasks::handoff::dead_seat_sweep`: every open task row whose owner seat reads Gone or Archived, or rests on
    /// a person's order, is handed to its project lead through the bulk handoff, one notice per lead naming the reason;
    /// when that rest ends, the rows the lead still holds from it go back to the seat. No latch and no cursor:
    /// the sweep is idempotent (a row already with its lead is not a dead seat's row), so the clock's `pass:landmeter`
    /// runs it on every pass (at start, on each land record row, every `land.meter.every_s`); a production front's land
    /// record turns over daily, so this reads as the daily sweep. Activation: the pass is duty 5's clock with NO land
    /// binding, so the sweep runs on this front's clock whether or not any land is bound here; `fleet land meter`
    /// itself is refused until the registry-bindings fix lands, and the sweep does not wait on it.
    ///
    /// A pass with no task door, or a door serving no sweep, says so and reports nothing. A pass that moved rows says
    /// what it moved; a pass that moved none reads `{"swept": true}`, with `lines` naming each row it left and why when
    /// there are any, else nothing more (the meter's report is read every day). The key is `swept`, not the keeper
    /// `ran` span's name: prior_hotfix_05c5688a945c's tooth bans any non-comment `"ran"` line in this crate until the
    /// span is ported for real, and this report is unrelated to it. A fault (the record did not read, a write refused)
    /// is `why`, which the pass reports as errors.dead_seat_sweep.
    fn dead_seat_sweep(&self, at: f64, clock_pass: bool) -> Map<String, Value> {
        let mut said = Map::new();
        let Some(door) = self.tasks() else {
            said.insert("why".into(), json!("no task door is bound to this land meter"));
            return said;
        };
        if clock_pass {
            let last = *self.last_dead_sweep.lock().unwrap_or_else(|p| p.into_inner());
            if let Some(prev) = last {
                // A rest written since the last sweep sweeps now: an ordered rest hands its rows over on this pass.
                if at >= prev && (at - prev) < DEAD_SEAT_SWEEP_CLOCK_INTERVAL_S && !door.rests_changed_since(prev) {
                    said.insert("swept".into(), json!(true));
                    return said;
                }
            }
        }
        match door.sweep_dead_seats() {
            Err(why) => {
                said.insert("why".into(), json!(why));
            }
            Ok((0, lines)) => {
                if clock_pass {
                    *self.last_dead_sweep.lock().unwrap_or_else(|p| p.into_inner()) = Some(at);
                }
                said.insert("swept".into(), json!(true));
                // Why each row stayed (and what the door refused) reaches the report even when nothing moved.
                if !lines.is_empty() {
                    said.insert("lines".into(), json!(lines));
                }
            }
            Ok((moved, lines)) => {
                if clock_pass {
                    *self.last_dead_sweep.lock().unwrap_or_else(|p| p.into_inner()) = Some(at);
                }
                said.insert("moved".into(), json!(moved));
                said.insert("lines".into(), json!(lines));
            }
        }
        said
    }
}

pub(crate) const STATE_NAME: &str = "land-meter.json";
pub const REPORT_NAME: &str = "land-meter-report.json";
const STATE_VERSION: i64 = 1;
const DAY: f64 = 86400.0;
pub(crate) const USAGE: &str = "usage: fleet land meter [--json] [--repo DIR]\n  Landings are counted by `fleet q lands`. This runs the land pass: task rows named by new commits on main, rows of gone seats, and the median time from landing to accepting traffic against its own band (land.meter.history_*). What its records cannot give reads UNKNOWN with why.";
/// Separate stage so a median never closes or adopts an old `release_lag_min` mean episode.
const RELEASE_LAG: &str = "landed_to_live_p50_min";
/// The follower's state file in its estate (fleetd-release release_follower.rs `follow-state.json`).
const FOLLOW_STATE: &str = "follow-state.json";
const FOLLOW_ROOT_KEY: &str = "release.follow.estate_root";
const FOLLOW_REPO_KEY: &str = "release.follow.repo";
const RELEASE_LABEL: &str = "median time from landing to accepting traffic";

#[derive(Clone, Debug)]
pub(crate) struct MeterSettings {
    pub retain_days: i64,
    pub history_days: i64,
    pub history_rise_pct: f64,
    pub history_min_days: usize,
    pub history_min_samples: usize,
    pub auto_revert_keys: Vec<String>,
    pub fix_due_h: i64,
    pub fix_priority: String,
    pub fix_project: String,
    pub seat: String,
    pub heal_recheck_s: f64,
    pub band_rows_kept: usize,
    pub git_probe_s: u64,
    pub git_read_s: u64,
}

/// Days of landing meter records retained for band comparisons.
const METER_RETAIN_DAYS: i64 = 7;
/// Daily values over which a stage's band median is computed.
const METER_HISTORY_DAYS: i64 = 7;
/// Percent rise over the median that marks a stage regressed.
const METER_HISTORY_RISE_PCT: f64 = 50.0;
/// Minimum days of history before a stage band stops reading UNKNOWN.
const METER_HISTORY_MIN_DAYS: usize = 3;
/// Priority assigned to land-meter regression fix rows.
const METER_FIX_PRIORITY: &str = "P1";
/// Seconds a refused land-meter filing or close is retried before moving on.
const LATE_HEAL_RECHECK_S: f64 = 600.0;

impl Default for MeterSettings {
    fn default() -> Self {
        MeterSettings {
            retain_days: METER_RETAIN_DAYS,
            history_days: METER_HISTORY_DAYS,
            history_rise_pct: METER_HISTORY_RISE_PCT,
            history_min_days: METER_HISTORY_MIN_DAYS,
            history_min_samples: 3,
            auto_revert_keys: Vec::new(),
            fix_due_h: 4,
            fix_priority: METER_FIX_PRIORITY.into(),
            fix_project: "fleet".into(),
            seat: String::new(),
            heal_recheck_s: LATE_HEAL_RECHECK_S,
            band_rows_kept: 8,
            git_probe_s: 10,
            git_read_s: 30,
        }
    }
}

impl MeterSettings {
    /// The host overrides at `at`, each key within its law, else its default (the land settings' own read,
    /// lander.rs Settings::load). Every `land.meter.*`/`land.late.*`/`land.target.*`
    /// key is fleet-cataloged, so its override lives in the fleet home's settings.json and is read first; the fab
    /// home's doc answers what the fleet doc does not name. Only
    /// `land.read.deadline_s` is fab-cataloged and reads the fab doc alone.
    pub(crate) fn read(fleet_home: &Path, fab_home: &Path, at: f64) -> MeterSettings {
        let mut s = MeterSettings::default();
        let fleet_doc = cached_override_doc(fleet_home).unwrap_or_default();
        let fab_doc = cached_override_doc(fab_home).unwrap_or_default();
        let pick = |key: &str| over(&fleet_doc, key, at).or_else(|| over(&fab_doc, key, at));
        let int = |key: &str, min: i64, max: i64| pick(key).and_then(Value::as_i64).filter(|n| (min..=max).contains(n));
        let text = |key: &str| pick(key).and_then(Value::as_str).filter(|t| !t.trim().is_empty()).map(str::to_owned);
        if let Some(n) = int("land.meter.history_min_samples", 1, 10000) {
            s.history_min_samples = n as usize;
        }
        const REVERT: &str = "land.meter.auto_revert_keys";
        if let Some(keys) = pick(REVERT) {
            let over = [(REVERT.to_owned(), keys.clone())].into_iter().collect();
            s.auto_revert_keys = fleetd_infra::settings_read::ShippedSettings::with(over).words(REVERT);
        }
        if let Some(t) = text("land.meter.seat") {
            s.seat = t.trim().to_owned();
        }
        if let Some(n) = int("land.meter.band_rows_kept", 1, 1000) {
            s.band_rows_kept = n as usize;
        }
        s
    }
}

/// Keep one project's meter state and its cached reading.
fn keep_state(dir: &Path, path: &Path, state: &Map<String, Value>) -> Result<(), String> {
    let forget = || {
        STATE_CACHE.lock().unwrap_or_else(|p| p.into_inner()).remove(path);
    };
    let bytes = fleetd_infra::pyjson::dumps_value(&Value::Object(state.clone()), None, true);
    let kept = std::fs::create_dir_all(dir).map_err(|e| e.to_string()).and_then(|()| {
        fleetd_infra::fs::replace_atomic(path, bytes.as_bytes(), fleetd_infra::fs::ReplaceOptions { mode: 0o600 }).map_err(|e| e.to_string())
    });
    match kept {
        Ok(()) => match stat_no_follow(path) {
            Ok(Some(key)) => cache_state(path, key, state.clone()),
            Ok(None) | Err(_) => forget(),
        },
        Err(e) => {
            forget();
            return Err(format!("{}: {e}", path.display()));
        }
    }
    Ok(())
}

/// Records followed at once; past it the oldest-named is dropped and read afresh when next asked.
const FOLLOWED_MAX: usize = 64;

/// Parsed meter state (`land-meter.json`) cached by `(path, FileStamp)` so unchanged passes read 0 bytes from disk.
type StateCacheEntry = (FileStamp, Map<String, Value>);
static STATE_CACHE: Mutex<BTreeMap<PathBuf, StateCacheEntry>> = Mutex::new(BTreeMap::new());
/// Parsed release-lag reading from `follow-state.json` cached by `(path, FileStamp)` so unchanged passes read 0 bytes.
type FollowLagCacheEntry = (FileStamp, Result<Arc<FollowLag>, String>);
static FOLLOW_STATE_CACHE: Mutex<BTreeMap<PathBuf, FollowLagCacheEntry>> = Mutex::new(BTreeMap::new());

#[derive(Default)]
struct FollowLag {
    /// Landing epoch seconds and elapsed minutes, once per commit.
    samples: Vec<(f64, f64)>,
    missing: Option<u64>,
    as_of: Option<f64>,
    pending: Option<u64>,
    pending_unknown: Option<u64>,
    /// Known pending intervals occupy the first part of samples.
    pending_len: usize,
    incomplete: bool,
    fault: Option<String>,
}

fn median(xs: &[f64]) -> Option<f64> {
    let mut xs: Vec<f64> = xs.iter().copied().filter(|x| x.is_finite()).collect();
    if xs.is_empty() {
        return None;
    }
    xs.sort_by(|a, b| a.total_cmp(b));
    let mid = xs.len() / 2;
    Some(if xs.len() % 2 == 1 { xs[mid] } else { (xs[mid - 1] + xs[mid]) / 2.0 })
}

fn day_of(at: f64) -> i64 {
    (at / DAY).floor() as i64
}

use fleetd_infra::time::clock_day_hm;

fn value_said(value: Option<f64>, unit: &str) -> String {
    match value {
        None => "?".into(),
        Some(v) if v.abs() < 10.0 => format!("{v:.1} {unit}"),
        Some(v) => format!("{v:.0} {unit}"),
    }
}

fn band_words(got: &Map<String, Value>) -> String {
    let unit = got.get("unit").and_then(Value::as_str).unwrap_or("");
    let num = |k: &str| got.get(k).and_then(Value::as_f64);
    format!(
        "the {} regressed over its own band: {} over the last 24 h against its {}-day median {} (limit {})",
        got.get("label").and_then(Value::as_str).unwrap_or(""),
        value_said(num("current"), unit),
        got.get("days").and_then(Value::as_u64).unwrap_or(0),
        value_said(num("base"), unit),
        value_said(num("limit"), unit)
    )
}

/// Parsed `fleet land meter` arguments before any repository or filesystem effects.
pub(crate) enum MeterArgs {
    Help,
    Run { where_: PathBuf, json_out: bool },
}

pub(crate) fn parse_args(args: &[String], cwd: &Path, spelling: &str) -> Result<MeterArgs, Answer> {
    let (mut json_out, mut repo) = (false, None::<String>);
    let mut i = 0;
    while i < args.len() {
        let a = args[i].as_str();
        match (a, args.get(i + 1)) {
            ("--json", _) => json_out = true,
            ("--repo", Some(r)) => {
                repo = Some(r.clone());
                i += 1;
            }
            ("-h" | "--help", _) => return Ok(MeterArgs::Help),
            _ => {
                let mut out = Answer::default();
                out.notes.push(format!("{spelling} meter: unknown or incomplete argument {}\n{USAGE}", shell_quote(a)));
                out.notes.push(announce_exit(RC_USAGE, spelling));
                out.rc = RC_USAGE;
                return Err(out);
            }
        }
        i += 1;
    }
    let where_ = match repo {
        Some(r) if Path::new(&r).is_absolute() => PathBuf::from(r),
        Some(r) => cwd.join(r),
        None => cwd.to_owned(),
    };
    Ok(MeterArgs::Run { where_, json_out })
}

impl Meter {
    /// One `fleet land meter` call's words after `meter`, answered: the pass (`meter_pass`), then its report.
    pub fn meter(&self, args: &[String], cwd: &Path, spelling: &str) -> Answer {
        match parse_args(args, cwd, spelling) {
            Err(out) => out,
            Ok(MeterArgs::Help) => Answer { lines: vec![USAGE.into()], ..Answer::default() },
            Ok(MeterArgs::Run { where_, json_out }) => {
                let mut out = Answer::default();
                let at = now();
                let report = self.meter_pass(&where_, at);
                if json_out {
                    out.lines.push(fleetd_infra::pyjson::dumps_value(&Value::Object(report), None, true));
                } else {
                    out.lines.extend(report_lines(&report));
                }
                out
            }
        }
    }

    /// `fleet land meter` for a served caller with no land binding (duty.rs): the clock's last published pass over the
    /// measured checkout (`pass:landmeter`, `published`), read and never run again, since a pass keeps the meter's state and
    /// steps band rows through duty 8. The answer names its source: the report file and how old its pass is.
    pub fn meter_kept(&self, measured: &Path, json_out: bool) -> Answer {
        let dir = self.state_dir(&project_root(measured));
        let path = dir.join(REPORT_NAME);
        let mut out = Answer::default();
        let mut unknown = |why: String| {
            out.notes.push(format!("fleet land meter: UNKNOWN: {why}"));
            out.rc = 1;
        };
        let doc = match published(&dir) {
            Ok(Some(doc)) => doc,
            Ok(None) => {
                unknown(format!("no kept land meter report at {} yet: the clock's pass:landmeter has published none", path.display()));
                return out;
            }
            Err(why) => {
                unknown(why);
                return out;
            }
        };
        let mut report = doc.get("report").and_then(Value::as_object).cloned().unwrap_or_default();
        let at = doc.get("at").and_then(Value::as_f64);
        let age = at.map_or_else(|| "UNKNOWN".to_owned(), |at| format!("{:.0} s", (now() - at).max(0.0)));
        if json_out {
            let why = "this caller has no land project/repository binding, so the clock's last pass answers and none runs";
            report.insert("source".into(), json!({"kind": "kept-report", "path": path.to_string_lossy(), "at": at, "why": why}));
            out.lines.push(fleetd_infra::pyjson::dumps_value(&Value::Object(report), None, true));
        } else {
            out.lines.push(format!(
                "source: the kept report {} (its pass {age} old); this caller has no land binding, so no pass ran",
                path.display()
            ));
            out.lines.extend(report_lines(&report));
        }
        out
    }

    /// The clock's last published report for the measured checkout (`pass:landmeter`, `published`): its path, and the
    /// document, None when the clock has published none yet. Read, never run (`fleet landproj`, duty.rs).
    pub fn kept_report(&self, measured: &Path) -> (PathBuf, Result<Option<Map<String, Value>>, String>) {
        let dir = self.state_dir(&project_root(measured));
        (dir.join(REPORT_NAME), published(&dir))
    }

    pub(crate) fn meter_pass(&self, where_: &Path, at: f64) -> Map<String, Value> {
        self.meter_pass_inner(where_, at, false)
    }

    /// Resident clock pass (`timer:pass:landmeter`): identical to `meter_pass`, except the daily dead-seat sweep runs
    /// on its bounded `DEAD_SEAT_SWEEP_CLOCK_INTERVAL_S` cadence instead of walking `/proc` every 2 minutes.
    pub(crate) fn meter_pass_clock(&self, where_: &Path, at: f64) -> Map<String, Value> {
        self.meter_pass_inner(where_, at, true)
    }

    fn meter_pass_inner(&self, where_: &Path, at: f64, clock_pass: bool) -> Map<String, Value> {
        let _one = self.meter_turn.lock().unwrap_or_else(|p| p.into_inner());
        let root = project_root(where_);
        let conf = MeterSettings::read(&self.fleet_home, &self.fab_home, at);
        let today = day_of(at);
        let dir = self.state_dir(&root);
        let state_path = dir.join(STATE_NAME);
        let (mut state, state_fault) = load_state(&state_path);
        let before = state.clone();
        // Retire the pending-age mean without closing its task or claiming a recovery.
        if let Some(old) = state.get_mut("latches").and_then(Value::as_object_mut).and_then(|l| l.remove("release_lag_min")) {
            if let Some(archive) = state.entry("archived_latches").or_insert_with(|| json!({})).as_object_mut() {
                archive.insert("release_lag_min".into(), old);
            } else {
                state.insert("archived_latches".into(), json!({"release_lag_min": old}));
            }
        }
        // Resolve trunk declaration and head OID ONCE via the persistent Repo helper (zero redundant .git/config or
        // `git rev-parse` subprocess spawns across a pass).
        let trunk_resolved: Option<(String, String, String)> = trunk_of(where_).ok().and_then(|(remote, branch)| {
            let repo_dir = checkout_root(where_).unwrap_or_else(|| where_.to_owned());
            let reference = format!("refs/remotes/{remote}/{branch}");
            let head = self.repo(&repo_dir).resolve_commit(&reference).ok().flatten()?;
            is_oid(&head).then_some((remote, branch, head))
        });
        let resolved_ref = trunk_resolved.as_ref().map(|(r, b, h)| (r.as_str(), b.as_str(), h.as_str()));
        let band = self.release_band(where_, &conf, at);
        let mut steps = Vec::new();
        for (stage, got) in &band {
            if let Some(said) = self.band_step(&mut state, stage, got, &conf, &root, at) {
                steps.push(said);
            }
        }
        let cites = self.trunk_cites(where_, &mut state, resolved_ref, &conf);
        let proof_checks = self.proof_checks(where_, &root, &mut state, resolved_ref, &conf, at);
        let others = if clock_pass { self.cites_of_the_others(where_, &conf) } else { Map::new() };
        // ledger follow-on (2): the daily dead-seat sweep, run through the task door after the cites (it reads the
        // record; the cites read git).
        let sweep = self.dead_seat_sweep(at, clock_pass);
        // ledger follow-on (3): a daily count of trunk observations as a board number. trunk_cites records the
        // pass's trunk observations; tally them per whole UTC day in the meter state so a board reads one number
        // a day. The clock pass (pass:landmeter) reads no land binding, so the count starts on the first pass
        // after this lands. trunk_cites is cursor- and latch-idempotent (one observation per commit per pass),
        // so the tally never double-counts.
        let obs_now = cites.get("observed").and_then(Value::as_array).map_or(0, |a| a.len());
        let mut obs_daily: Map<String, Value> = state.get("trunk_obs_daily").and_then(Value::as_object).cloned().unwrap_or_default();
        if obs_now > 0 {
            let key = today.to_string();
            let n = obs_daily.get(&key).and_then(Value::as_i64).unwrap_or(0);
            obs_daily.insert(key, json!(n + obs_now as i64));
            let keep_from = today - conf.history_days;
            obs_daily.retain(|k, _| k.parse::<i64>().map_or(true, |d| d >= keep_from));
            state.insert("trunk_obs_daily".into(), Value::Object(obs_daily.clone()));
        }
        let mut errors = Map::new();
        if let Some(Value::String(fault)) = sweep.get("why") {
            errors.insert("dead_seat_sweep".into(), json!(fault.clone()));
        }
        if let Some(fault) = state_fault {
            errors.insert("state".into(), json!(fault));
        }
        if state != before {
            if let Err(why) = keep_state(&dir, &state_path, &state) {
                errors.insert("state".into(), json!(why));
            }
        }
        let mut out = Map::new();
        out.insert("now".into(), json!(at));
        out.insert("repo".into(), json!(root.to_string_lossy()));
        out.insert("errors".into(), Value::Object(errors));
        out.insert("band".into(), Value::Object(band.into_iter().map(|(k, v)| (k, Value::Object(v))).collect()));
        out.insert("band_steps".into(), json!(steps));
        out.insert("trunk_cites".into(), Value::Object(cites));
        out.insert("proof_checks".into(), Value::Object(proof_checks));
        if clock_pass {
            out.insert("trunk_cites_by_project".into(), Value::Object(others));
        }
        out.insert("dead_seat_sweep".into(), Value::Object(sweep));
        out.insert("trunk_obs_daily".into(), Value::Object(obs_daily));
        if let Err(why) = publish(&dir, &out, at) {
            if let Some(errors) = out.get_mut("errors").and_then(Value::as_object_mut) {
                errors.insert("published".into(), json!(why));
            }
        }
        out
    }

    /// [`Meter::trunk_cites`] for every other project that lands through the door, each with a cursor kept beside its own
    /// land state. One that cannot be read says why under its name.
    fn cites_of_the_others(&self, measured: &Path, conf: &MeterSettings) -> Map<String, Value> {
        let mut said = Map::new();
        let projects = match crate::projects::all(&self.fleet_home.join("_global")) {
            Ok(projects) => projects,
            Err(why) => {
                said.insert("why".into(), json!(why));
                return said;
            }
        };
        for project in projects.into_iter().filter(|p| p.lands && !same_checkout(&p.checkout, measured)) {
            let dir = self.state_dir(&project_root(&project.checkout));
            let path = dir.join(STATE_NAME);
            let (mut state, fault) = load_state(&path);
            let before = state.clone();
            let mut got = self.trunk_cites(&project.checkout, &mut state, None, conf);
            if let Some(fault) = fault {
                got.insert("state".into(), json!(fault));
            }
            if state != before {
                if let Err(why) = keep_state(&dir, &path, &state) {
                    got.insert("state".into(), json!(why));
                }
            }
            said.insert(project.name, Value::Object(got));
        }
        said
    }

    /// The follower's state file and the repository it follows, as the fleet catalog's `release.follow.*` keys name them.
    fn release_follow_paths(&self) -> (PathBuf, PathBuf) {
        let global = self.fleet_home.join("_global");
        let g_stat = stat_no_follow(&global.join("settings.json")).ok().flatten();
        let f_stat = stat_no_follow(&self.fab_home.join("_global").join("settings.json")).ok().flatten();
        {
            let guard = self.release_follow.lock().unwrap_or_else(|p| p.into_inner());
            if let Some((gs, fs, follow, followed)) = guard.as_ref() {
                if *gs == g_stat && *fs == f_stat {
                    return (follow.clone(), followed.clone());
                }
            }
        }
        use fleetd_store::settings::{catalog::Catalog, products::Product};
        let fleet = Product::fleet(&global, Some(&self.fab_home), Catalog::shipped_fleet_arc());
        let path = |key: &str| expand(&fleet.lookup(key, None).and_then(|(v, _)| v.as_str().map(str::to_owned)).unwrap_or_default(), &global);
        let follow = path(FOLLOW_ROOT_KEY).join(FOLLOW_STATE);
        let followed = path(FOLLOW_REPO_KEY);
        *self.release_follow.lock().unwrap_or_else(|p| p.into_inner()) =
            Some((g_stat, f_stat, follow.clone(), followed.clone()));
        (follow, followed)
    }

    /// Only the followed project can use the follower's records: they carry no repository name.
    fn release_band(&self, where_: &Path, conf: &MeterSettings, at: f64) -> BTreeMap<String, Map<String, Value>> {
        let (follow, followed) = self.release_follow_paths();
        let reads = format!("{} landed_to_live plus lag.pending_lands through lag.at (one interval per commit)", follow.display());
        let root = project_root(where_);
        let lag = if project_identity(&project_root(&followed)) != project_identity(&root) {
            Err(format!("the release record follows {}, another project than this meter's {}", followed.display(), root.display()))
        } else {
            read_follow_lag(&follow)
        }.unwrap_or_else(|why| Arc::new(FollowLag { fault: Some(why), ..Default::default() }));
        BTreeMap::from([(RELEASE_LAG.to_owned(), band(&lag, &reads, conf, at))])
    }

    fn band_step(&self, state: &mut Map<String, Value>, stage: &str, got: &Map<String, Value>, conf: &MeterSettings, root: &Path, at: f64) -> Option<String> {
        let regressed = got.get("regressed").and_then(Value::as_bool);
        let latches = state.entry("latches").or_insert_with(|| json!({}));
        let latch = latches.as_object_mut().and_then(|l| l.get(stage).cloned());
        match (regressed, latch) {
            (Some(true), None) => {
                let mut latch = Map::new();
                latch.insert("since".into(), json!(at));
                let band: Map<String, Value> =
                    ["base", "limit", "current", "days"].iter().filter_map(|k| got.get(*k).map(|v| ((*k).to_owned(), v.clone()))).collect();
                latch.insert("band".into(), Value::Object(band));
                if !conf.auto_revert_keys.is_empty() {
                    latch.insert("dose_fault".into(), json!("no settings door is bound to the land service; nothing was reverted"));
                }
                let said = self.band_file(state, stage, got, &mut latch, conf, root, at);
                set_latch(state, stage, latch);
                Some(said)
            }
            (Some(true), Some(Value::Object(mut latch))) if !latch.contains_key("posted") => {
                if let Some(dose) = latch.get("dose").and_then(Value::as_object) {
                    let store = dose.get("store").and_then(Value::as_str).unwrap_or("fleet");
                    let key = dose.get("key").and_then(Value::as_str).unwrap_or("?");
                    let to = dose.get("to").map(|v| v.to_string()).unwrap_or_else(|| "null".into());
                    let since = got.get("current").and_then(Value::as_f64);
                    let prev = latch.get("band").and_then(|b| b.get("current")).and_then(Value::as_f64);
                    let limit = latch.get("band").and_then(|b| b.get("limit")).and_then(Value::as_f64);
                    let label = got.get("label").and_then(Value::as_str).unwrap_or(stage);
                    let unit = unit_of(got);
                    let cure = format!("the timed revert of {store} {key} -> {to}");
                    let what = match since {
                        None => cure,
                        Some(s_val) => format!(
                            "{cure} moved the {label} from {} to {} (band limit {})",
                            value_said(prev, unit),
                            value_said(Some(s_val), unit),
                            value_said(limit, unit)
                        ),
                    };
                    let fc_settings = fleetd_bones::stack_pass::framecard::FrameCardSettings::default();
                    let card = fleetd_bones::stack_pass::framecard::cure_missed(
                        &what,
                        &fc_settings,
                        since.is_some(),
                    );
                    if !card.is_empty() {
                        latch.insert("frame".into(), json!(card));
                    }
                }
                let said = self.band_file(state, stage, got, &mut latch, conf, root, at);
                set_latch(state, stage, latch);
                Some(said)
            }
            (Some(false), Some(Value::Object(mut latch))) => {
                let Some(tid) = latch.get("task").and_then(Value::as_str).map(str::to_owned) else {
                    drop_latch(state, stage);
                    return Some(format!("{stage}: back inside its band"));
                };
                let rule = format!(
                    "the median {} of its last {} days, +{}%",
                    value_said(got.get("base").and_then(Value::as_f64), unit_of(got)),
                    got.get("days").and_then(Value::as_u64).unwrap_or(0),
                    conf.history_rise_pct
                );
                let evidence = format!(
                    "the land meter reads the {} at {}, back inside its band (limit {}: {rule}); the regression of {} that opened this row has cleared",
                    got.get("label").and_then(Value::as_str).unwrap_or(stage),
                    value_said(got.get("current").and_then(Value::as_f64), unit_of(got)),
                    value_said(got.get("limit").and_then(Value::as_f64), unit_of(got)),
                    value_said(latch.get("band").and_then(|b| b.get("current")).and_then(Value::as_f64), unit_of(got))
                );
                let why = match self.tasks() {
                    None => Some("no task door is bound to this land meter".to_owned()),
                    Some(door) => door.observed(&tid, &evidence, true, None).err(),
                };
                match why {
                    None => {
                        drop_latch(state, stage);
                        Some(format!("{stage}: back inside its band; {tid} observed closed"))
                    }
                    Some(why) => {
                        let first = latch.get("close_fault_since").and_then(Value::as_f64).unwrap_or(at);
                        latch.insert("close_fault_since".into(), json!(first));
                        latch.insert("close_fault".into(), json!(why));
                        if self.tasks().is_some() && at - first < conf.heal_recheck_s {
                            set_latch(state, stage, latch);
                            Some(format!("{stage}: back inside its band; closing {tid} was refused ({why}), retried next pass"))
                        } else {
                            drop_latch(state, stage);
                            Some(format!("{stage}: back inside its band, but {tid} could not be closed ({why}); close it by hand"))
                        }
                    }
                }
            }
            _ => None,
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn band_file(&self, state: &mut Map<String, Value>, stage: &str, got: &Map<String, Value>, latch: &mut Map<String, Value>, conf: &MeterSettings, root: &Path, at: f64) -> String {
        let since = latch.get("since").and_then(Value::as_f64).unwrap_or(at);
        let mut words = got.clone();
        if let Some(Value::Object(band)) = latch.get("band") {
            words.extend(band.clone());
        }
        let reading = band_words(&words);
        let Some(door) = self.tasks() else {
            latch.insert("file_fault".into(), json!("no task door is bound to this land meter"));
            latch.insert("posted".into(), json!(at));
            return format!("{stage}: {reading}; no task row could be opened (no task door is bound to this land meter)");
        };
        let rows = band_rows(state, stage);
        if !latch.contains_key("filing") {
            if let Some(open) = rows.iter().rev().find(|tid| matches!(door.state(tid).as_deref(), Some("open" | "active"))) {
                let line = format!("a new episode since {}: {reading}; this row stays the stage's one open row", clock_day_hm(since));
                let said = door.observed(open, &line, false, None).err();
                latch.insert("task".into(), json!(open));
                latch.insert("adopted".into(), said.clone().map_or(json!(true), Value::from));
                latch.insert("posted".into(), json!(at));
                return format!("{stage}: {reading}; a new episode on the open {open}{}", said.map(|w| format!(" (its line was refused: {w})")).unwrap_or_default());
            }
        }
        let frame_lines: Vec<String> = latch
            .get("frame")
            .and_then(Value::as_array)
            .map(|arr| {
                arr.iter()
                    .filter_map(Value::as_str)
                    .map(str::to_owned)
                    .collect()
            })
            .unwrap_or_default();
        let filing = latch.entry("filing").or_insert_with(|| {
            let label = got.get("label").and_then(Value::as_str).unwrap_or(stage);
            let unit = unit_of(got);
            let band = latch_band(got);
            let cause = format!("land-meter-band/{stage}/{}", since as i64);
            let mut note_lines = vec![reading.clone()];
            note_lines.extend(frame_lines.iter().cloned());
            json!({
                "cause": cause, "event_id": cause,
                "title": format!("land meter: the {label} regressed over its own {}-day band", conf.history_days),
                "act": format!(
                    "the {label} regressed from its {}-day median {} (limit {}) to {}; find the cause and fix it",
                    band.1,
                    value_said(band.0, unit),
                    value_said(got.get("limit").and_then(Value::as_f64), unit),
                    value_said(got.get("current").and_then(Value::as_f64), unit),
                ),
                "note": note_lines.join("\n"),
                "priority": conf.fix_priority, "project": conf.fix_project,
                "owner": fleetd_tasks::keeper_of(&self.fleet_home.join("_global"), Some(root), &["rust/crates/fleetd-release"]).unwrap_or_else(|| conf.seat.clone()),
                "due": format!("{}h", conf.fix_due_h),
            })
        });
        let word = |k: &str| filing.get(k).and_then(Value::as_str).unwrap_or("").replace('\0', "");
        let filing = Filing {
            cause: word("cause"),
            event_id: Some(word("event_id")).filter(|e| !e.is_empty()).unwrap_or_else(|| word("cause")),
            title: word("title"),
            act: word("act"),
            note: word("note"),
            priority: word("priority"),
            project: word("project"),
            owner: word("owner"),
            due: word("due"),
        };
        match door.report(&filing) {
            Ok(tid) => {
                latch.insert("task".into(), json!(tid));
                latch.insert("posted".into(), json!(at));
                let mut kept = rows;
                if !kept.contains(&tid) {
                    kept.push(tid.clone());
                }
                let from = kept.len().saturating_sub(conf.band_rows_kept);
                let map = state.entry("band_rows").or_insert_with(|| json!({}));
                if let Some(m) = map.as_object_mut() {
                    m.insert(stage.into(), json!(kept[from..]));
                }
                format!("{stage}: {reading}; opened {tid}")
            }
            Err(why) => {
                let first = latch.get("file_fault_since").and_then(Value::as_f64).unwrap_or(at);
                latch.insert("file_fault_since".into(), json!(first));
                latch.insert("file_fault".into(), json!(why));
                if at - first >= conf.heal_recheck_s {
                    latch.insert("posted".into(), json!(at));
                    format!("{stage}: {reading}; no task row could be opened ({why})")
                } else {
                    format!("{stage}: {reading}; the filing was refused ({why}), retried next pass")
                }
            }
        }
    }
}

fn unit_of(got: &Map<String, Value>) -> &str {
    got.get("unit").and_then(Value::as_str).unwrap_or("")
}

/// (median, days) of a band reading.
fn latch_band(got: &Map<String, Value>) -> (Option<f64>, u64) {
    (got.get("base").and_then(Value::as_f64), got.get("days").and_then(Value::as_u64).unwrap_or(0))
}

fn set_latch(state: &mut Map<String, Value>, stage: &str, latch: Map<String, Value>) {
    if let Some(l) = state.entry("latches").or_insert_with(|| json!({})).as_object_mut() {
        l.insert(stage.into(), Value::Object(latch));
    }
}

fn drop_latch(state: &mut Map<String, Value>, stage: &str) {
    if let Some(l) = state.get_mut("latches").and_then(Value::as_object_mut) {
        l.remove(stage);
    }
}

/// The rows this meter filed for `stage`, oldest first.
fn band_rows(state: &Map<String, Value>, stage: &str) -> Vec<String> {
    state
        .get("band_rows")
        .and_then(|r| r.get(stage))
        .and_then(Value::as_array)
        .map(|a| a.iter().filter_map(Value::as_str).map(str::to_owned).collect())
        .unwrap_or_default()
}

fn cache_state(path: &Path, key: FileStamp, state: Map<String, Value>) {
    let mut cache = STATE_CACHE.lock().unwrap_or_else(|p| p.into_inner());
    if !cache.contains_key(path) {
        while cache.len() >= FOLLOWED_MAX {
            let Some(first) = cache.keys().next().cloned() else { break };
            cache.remove(&first);
        }
    }
    cache.insert(path.to_path_buf(), (key, state));
}

/// The meter's own state, or a fresh one and why the kept one did not read (a state that does not read
/// is started over, never the pass's failure). A latch of a version this meter does not know is dropped with it.
/// Cached in memory by `(path, FileStamp)` so unchanged passes read 0 bytes from disk.
fn load_state(path: &Path) -> (Map<String, Value>, Option<String>) {
    let fresh = || {
        let mut m = Map::new();
        m.insert("v".into(), json!(STATE_VERSION));
        m.insert("band_rows".into(), json!({}));
        m.insert("latches".into(), json!({}));
        m
    };
    let key = match stat_no_follow(path) {
        Ok(Some(k)) => k,
        Ok(None) => {
            STATE_CACHE.lock().unwrap_or_else(|p| p.into_inner()).remove(path);
            return (fresh(), None);
        }
        Err(e) => {
            STATE_CACHE.lock().unwrap_or_else(|p| p.into_inner()).remove(path);
            return (fresh(), Some(format!("{}: {e}", path.display())));
        }
    };
    if let Some((cached_key, cached)) = STATE_CACHE.lock().unwrap_or_else(|p| p.into_inner()).get(path) {
        if *cached_key == key {
            return (cached.clone(), None);
        }
    }
    match fleetd_infra::fs::read_regular(path) {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            STATE_CACHE.lock().unwrap_or_else(|p| p.into_inner()).remove(path);
            (fresh(), None)
        }
        Err(e) => {
            STATE_CACHE.lock().unwrap_or_else(|p| p.into_inner()).remove(path);
            (fresh(), Some(format!("{}: {e}", path.display())))
        }
        Ok(raw) => match serde_json::from_slice::<Value>(&raw) {
            Ok(Value::Object(mut m)) if fleetd_infra::json::py_eq_int(m.get("v"), STATE_VERSION) => {
                m.entry("band_rows").or_insert_with(|| json!({}));
                m.entry("latches").or_insert_with(|| json!({}));
                m.retain(|k, _| matches!(k.as_str(), "v" | "band_rows" | "latches" | "archived_latches" | CITES_KEY | PROOF_CURSOR_KEY | PROOF_PENDING_KEY | "trunk_obs_daily"));
                match stat_no_follow(path) {
                    Ok(Some(after)) if after == key => cache_state(path, key, m.clone()),
                    _ => {
                        STATE_CACHE.lock().unwrap_or_else(|p| p.into_inner()).remove(path);
                    }
                }
                (m, None)
            }
            _ => {
                STATE_CACHE.lock().unwrap_or_else(|p| p.into_inner()).remove(path);
                (fresh(), Some(format!("{} does not read as a version {STATE_VERSION} land meter state; started over", path.display())))
            }
        },
    }
}

fn publish(dir: &Path, report: &Map<String, Value>, at: f64) -> Result<(), String> {
    let path = dir.join(REPORT_NAME);
    let doc = json!({"v": STATE_VERSION, "at": at, "report": report});
    std::fs::create_dir_all(dir).map_err(|e| format!("{}: {e}", dir.display()))?;
    fleetd_infra::fs::replace_atomic(&path, fleetd_infra::pyjson::dumps_value(&doc, None, true).as_bytes(), fleetd_infra::fs::ReplaceOptions { mode: 0o600 })
        .map_err(|e| format!("{}: {e}", path.display()))
}

pub fn published(dir: &Path) -> Result<Option<Map<String, Value>>, String> {
    let path = dir.join(REPORT_NAME);
    let bytes = match fleetd_infra::fs::read_regular(&path) {
        Ok(b) => b,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(format!("{}: {e}", path.display())),
    };
    match serde_json::from_slice::<Value>(&bytes) {
        Ok(Value::Object(doc)) if fleetd_infra::json::py_eq_int(doc.get("v"), STATE_VERSION) && doc.get("report").is_some_and(Value::is_object) => Ok(Some(doc)),
        _ => Err(format!("{} does not read as a version {STATE_VERSION} land meter report", path.display())),
    }
}

fn read_follow_lag(follow: &Path) -> Result<Arc<FollowLag>, String> {
    let key = match stat_no_follow(follow) {
        Ok(Some(k)) => k,
        Ok(None) => {
            FOLLOW_STATE_CACHE.lock().unwrap_or_else(|p| p.into_inner()).remove(follow);
            return Err(format!("{} does not exist: the release follower has kept no reading", follow.display()));
        }
        Err(e) => {
            FOLLOW_STATE_CACHE.lock().unwrap_or_else(|p| p.into_inner()).remove(follow);
            return Err(format!("{}: {e}", follow.display()));
        }
    };
    if let Some((cached_key, cached)) = FOLLOW_STATE_CACHE.lock().unwrap_or_else(|p| p.into_inner()).get(follow) {
        if *cached_key == key {
            return cached.clone();
        }
    }
    let raw = match fleetd_infra::fs::read_regular(follow) {
        Ok(raw) => raw,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            FOLLOW_STATE_CACHE.lock().unwrap_or_else(|p| p.into_inner()).remove(follow);
            return Err(format!("{} does not exist: the release follower has kept no reading", follow.display()));
        }
        Err(e) => {
            FOLLOW_STATE_CACHE.lock().unwrap_or_else(|p| p.into_inner()).remove(follow);
            return Err(format!("{}: {e}", follow.display()));
        }
    };
    let parsed = serde_json::from_slice::<Value>(&raw)
        .map(|doc| Arc::new(follow_lag(&doc)))
        .map_err(|e| format!("{}: {e}", follow.display()));
    match stat_no_follow(follow) {
        Ok(Some(after)) if after == key => {
            let mut cache = FOLLOW_STATE_CACHE.lock().unwrap_or_else(|p| p.into_inner());
            if !cache.contains_key(follow) {
                while cache.len() >= FOLLOWED_MAX {
                    let Some(first) = cache.keys().next().cloned() else { break };
                    cache.remove(&first);
                }
            }
            cache.insert(follow.to_path_buf(), (key, parsed.clone()));
        }
        _ => {
            FOLLOW_STATE_CACHE.lock().unwrap_or_else(|p| p.into_inner()).remove(follow);
        }
    }
    parsed
}

fn follow_lag(doc: &Value) -> FollowLag {
    let reading = &doc["lag"];
    let mut lag = FollowLag {
        as_of: reading["at"].as_f64().filter(|at| *at > 0.0),
        // A rollback can put a previously served commit back in `behind`, not in this cohort.
        pending: reading["pending_count"].as_u64().or_else(|| reading["behind"].as_u64()).filter(|_| reading["state"] != "UNKNOWN"),
        pending_unknown: reading["pending_unknown"].as_u64(),
        missing: doc["landed_to_live_missing"].as_u64().filter(|_| doc["acceptance_unbounded_at"].is_null()),
        ..Default::default()
    };
    if let (Some(at), Some(lands)) = (lag.as_of, reading["pending_lands"].as_array()) {
        for land in lands {
            if let Some(start) = land.as_f64().filter(|t| *t > 0.0 && *t <= at) {
                lag.samples.push((start, (at - start) / SECS_PER_MIN));
            } else {
                lag.pending_unknown = lag.pending_unknown.and_then(|n| n.checked_add(1));
            }
        }
    }
    lag.pending_len = lag.samples.len();
    lag.incomplete = lag.as_of.is_none() || lag.pending_unknown != Some(0) || lag.pending != Some(lag.pending_len as u64);
    let Some(commits) = doc["landed_to_live"].as_object() else {
        lag.fault = Some("the release follower has no landed_to_live record".into());
        return lag;
    };
    for pair in commits.values() {
        if let (Some(landed), Some(accepted)) = (pair[0].as_f64(), pair[1].as_f64()) {
            if landed > 0.0 && accepted >= landed && pair.as_array().is_some_and(|p| p.len() == 2) {
                lag.samples.push((landed, (accepted - landed) / SECS_PER_MIN));
                continue;
            }
        }
        lag.missing = lag.missing.and_then(|n| n.checked_add(1));
    }
    lag
}

fn band(lag: &FollowLag, reads: &str, conf: &MeterSettings, at: f64) -> Map<String, Value> {
    let today = day_of(at);
    let first = (day_of(at - conf.retain_days as f64 * DAY) + 1).max(today - conf.history_days);
    let window = |start, end| fleetd_release::releaselag::landed_to_live_bounds(&lag.samples, start, end, lag.missing.unwrap_or(0));
    let pending = &lag.samples[..lag.pending_len];
    let pending_in = |start: f64, end: f64| pending.iter().filter(|(t, _)| start <= *t && *t < end).count();
    let censored = pending_in(at - DAY, at);
    let past: Vec<_> = (first..today)
        .filter(|&d| pending_in(d as f64 * DAY, (d + 1) as f64 * DAY) == 0)
        .filter_map(|d| window(d as f64 * DAY, (d + 1) as f64 * DAY))
        .filter(|c| c.count >= conf.history_min_samples)
        .collect();
    let day = window(at - DAY, at);
    let samples = day.map_or(0, |c| c.count);
    // Show measured percentiles even below the sample floor, but never judge the band on them.
    let current = day.filter(|_| samples >= conf.history_min_samples);
    let mut got = Map::new();
    let label = if censored > 0 { format!("lower bound on the {RELEASE_LABEL}") } else { RELEASE_LABEL.to_owned() };
    got.insert("label".into(), json!(label));
    got.insert("unit".into(), json!("min"));
    for k in ["base", "limit", "regressed", "why"] {
        got.insert(k.into(), Value::Null);
    }
    got.insert("reads".into(), json!(reads));
    got.insert("days".into(), json!(past.len()));
    got.insert("current".into(), json!(current.map(|c| c.median)));
    got.insert("p50".into(), json!(day.map(|c| c.median)));
    got.insert("p90".into(), json!(day.map(|c| c.p90)));
    got.insert("samples".into(), json!(lag.fault.is_none().then_some(samples)));
    got.insert("missing".into(), json!(lag.missing));
    got.insert("pending".into(), json!(lag.pending));
    got.insert("as_of".into(), json!(lag.as_of));
    got.insert("pending_unknown".into(), json!(lag.pending_unknown));
    got.insert("pending_24h".into(), json!((!lag.incomplete && lag.pending.is_some()).then_some(censored)));
    got.insert("oldest_pending_min".into(), json!(pending.iter().map(|(_, age)| *age).reduce(f64::max)));
    got.insert("lower_bound".into(), json!(day.map(|_| censored > 0)));
    got.insert("incomplete".into(), json!(lag.fault.is_some() || lag.incomplete || lag.missing != Some(0)));
    let why = if let Some(fault) = &lag.fault {
        Some(fault.clone())
    } else if lag.missing.is_none() {
        Some("incomplete follower record: unknown number of missing intervals".into())
    } else if lag.incomplete {
        Some("incomplete pending record: landing dates, count or observation time unknown or inconsistent".into())
    } else if past.len() < conf.history_min_days {
        Some(format!("{} day(s) of history, land.meter.history_min_days is {}", past.len(), conf.history_min_days))
    } else if let Some(current) = current {
        // Missing intervals have no reliable day. Allow the full count in each
        // qualifying day independently, including in the current rolling window.
        let bounds: Option<Vec<_>> = past.iter().map(|c| c.median_bounds).collect();
        if let (Some((low, high)), Some(bounds)) = (current.median_bounds, bounds) {
            let (lows, highs): (Vec<_>, Vec<_>) = bounds.into_iter().unzip();
            let base = median(&past.iter().map(|c| c.median).collect::<Vec<_>>()).unwrap_or(0.0);
            let base_low = median(&lows).unwrap_or(0.0);
            let base_high = median(&highs).unwrap_or(0.0);
            let factor = 1.0 + conf.history_rise_pct / 100.0;
            got.insert("base".into(), json!(base));
            if base_low <= 0.0 {
                Some("its band can be 0: a rise over nothing has no scale".to_owned())
            } else {
                got.insert("limit".into(), json!(base * factor));
                if low > base_high * factor {
                    got.insert("regressed".into(), json!(true));
                    None
                } else if censored > 0 {
                    Some("pending commits can still raise the median above the limit".into())
                } else if high <= base_low * factor {
                    got.insert("regressed".into(), json!(false));
                    None
                } else {
                    Some("missing intervals could change which side of the limit the median is on".into())
                }
            }
        } else {
            Some("at least as many missing intervals as measured commits in a qualifying window".into())
        }
    } else {
        Some(format!("the last 24 h read {samples} sample(s), land.meter.history_min_samples is {}", conf.history_min_samples))
    };
    if let Some(why) = why {
        got.insert("why".into(), json!(format!("{why}; it reads {reads}")));
    }
    got
}

#[cfg(test)]
fn lines(report: &Value) -> Vec<String> {
    report.as_object().map(report_lines).unwrap_or_default()
}

fn report_lines(rep: &Map<String, Value>) -> Vec<String> {
    let mut out = vec!["landings: `fleet q lands` counts them, from the landing engine's log".to_owned()];
    if let Some(band) = rep.get("band").and_then(Value::as_object) {
        for (stage, got) in band {
            let Some(got) = got.as_object() else { continue };
            let unit = unit_of(got);
            if stage == RELEASE_LAG {
                let count = |k: &str| got.get(k).and_then(Value::as_u64).map_or_else(|| "?".into(), |n| n.to_string());
                let bound = if got.get("lower_bound") == Some(&Value::Bool(true)) { ">= " } else { "" };
                let incomplete = if got.get("incomplete") == Some(&Value::Bool(true)) { " (incomplete)" } else { "" };
                let as_of = got.get("as_of").and_then(Value::as_f64).map_or_else(|| "?".into(), clock_day_hm);
                out.push(format!(
                    "landing to accepting traffic (24 h){incomplete}: median {bound}{}, p90 {bound}{}, {} commits ({} pending); missing {} (follower record); all pending as of {as_of}: {}, oldest known {}, unknown dates {}",
                    value_said(got.get("p50").and_then(Value::as_f64), unit),
                    value_said(got.get("p90").and_then(Value::as_f64), unit),
                    count("samples"), count("pending_24h"), count("missing"), count("pending"),
                    value_said(got.get("oldest_pending_min").and_then(Value::as_f64), unit), count("pending_unknown")
                ));
            }
            out.push(match got.get("regressed").and_then(Value::as_bool) {
                Some(true) => format!("band {stage}: REGRESSED: {}", band_words(got)),
                Some(false) => format!(
                    "band {stage}: inside: {} against its {}-day median {} (limit {})",
                    value_said(got.get("current").and_then(Value::as_f64), unit),
                    got.get("days").and_then(Value::as_u64).unwrap_or(0),
                    value_said(got.get("base").and_then(Value::as_f64), unit),
                    value_said(got.get("limit").and_then(Value::as_f64), unit)
                ),
                None => format!("band {stage}: UNKNOWN: {}", got.get("why").and_then(Value::as_str).unwrap_or("")),
            });
        }
    }
    for said in rep.get("band_steps").and_then(Value::as_array).into_iter().flatten().filter_map(Value::as_str) {
        out.push(format!("band step: {said}"));
    }
    if let Some(errors) = rep.get("errors").and_then(Value::as_object).filter(|e| !e.is_empty()) {
        for (k, v) in errors {
            out.push(format!("UNKNOWN {k}: {}", v.as_str().unwrap_or("")));
        }
    }
    out
}

const REUSE_COUNTER: &str = "fleet-push-reuse.jsonl";
/// Poll interval for the append lock: well under the shortest wait bound any caller passes.
const LATCH_POLL: Duration = Duration::from_millis(10);

/// Exclusive flock on `<path>.lock` with a bounded wait.
fn latch_lock(path: &Path, bound: Duration) -> Result<fleetd_infra::fs::LockGuard, String> {
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir).map_err(|e| format!("{}: {e}", dir.display()))?;
    }
    let lock = PathBuf::from(format!("{}.lock", path.display()));
    fleetd_infra::fs::LockGuard::exclusive_until(&lock, std::time::Instant::now() + bound, LATCH_POLL)
        .map_err(|e| format!("{}: {e}", lock.display()))
}

/// One complete JSON line onto `path`, its lock already held. A torn tail is truncated before appending.
fn append_locked(path: &Path, row: &Value) -> Result<(), String> {
    use std::io::{Read, Seek, SeekFrom, Write};
    use std::os::unix::fs::OpenOptionsExt;
    let line = fleetd_infra::pyjson::dumps_value(row, None, true);
    fleetd_infra::fs::open_no_follow(path, std::fs::OpenOptions::new().create(true).read(true).append(true).mode(0o600), true)
        .and_then(|mut f| {
            let meta = f.metadata()?;
            if !meta.is_file() {
                return Err(std::io::Error::new(std::io::ErrorKind::InvalidInput, "not a regular file"));
            }
            if meta.len() != 0 {
                let mut last = [0];
                f.seek(SeekFrom::End(-1))?;
                f.read_exact(&mut last)?;
                if last != *b"\n" {
                    let mut raw = Vec::new();
                    f.rewind()?;
                    f.read_to_end(&mut raw)?;
                    let complete = raw.iter().rposition(|b| *b == b'\n').map_or(0, |i| i + 1);
                    f.set_len(complete as u64)?;
                }
            }
            f.write_all(format!("{line}\n").as_bytes())?;
            f.sync_data()
        })
        .map_err(|e| format!("{}: {e}", path.display()))
}

/// Append one rung's measurements, not a custody claim (`prior` belongs to lost pushes).
pub(crate) fn record_rung(common: &Path, row: &Value, wait: Duration) -> Result<(), String> {
    let path = common.join(REUSE_COUNTER);
    let _guard = latch_lock(&path, wait)?;
    append_locked(&path, row)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// danger: lost-data: advancing on a failed ancestry read skips the intervening task citations forever.
    #[test]
    fn unreadable_ancestry_keeps_the_trunk_cursor() {
        struct NoRows;
        impl TaskDoor for NoRows {
            fn state(&self, _: &str) -> Option<String> { None }
            fn report(&self, _: &Filing) -> Result<String, String> { unreachable!() }
            fn observed(&self, _: &str, _: &str, _: bool, _: Option<&Path>) -> Result<(), String> { unreachable!() }
        }
        let missing = Path::new("/dev/null/not-a-repo");
        let mut meter = Meter::new(missing, missing);
        meter.set_tasks(Arc::new(NoRows));
        let mut state = Map::new();
        let cursor = "a".repeat(40);
        state.insert(CITES_KEY.into(), json!({"cursor": cursor}));
        let said = meter.trunk_cites(missing, &mut state, Some(("origin", "main", &"b".repeat(40))), &MeterSettings::default());
        assert_eq!(state[CITES_KEY]["cursor"], cursor);
        assert_eq!(said["cursor"], cursor);
    }

    #[test]
    fn git_bounds_use_the_fleet_catalog_home_with_fab_fallback() {
        let root = std::env::temp_dir().join(format!("meter-git-bounds-{}", std::process::id()));
        let fleet = root.join("fleet");
        let fab = root.join("fab");
        for home in [&fleet, &fab] { std::fs::create_dir_all(home.join("_global")).unwrap(); }
        std::fs::write(fab.join("_global/settings.json"), r#"{"land.meter.history_min_samples":11,"land.meter.band_rows_kept":41}"#).unwrap();
        std::fs::write(fleet.join("_global/settings.json"), r#"{"land.meter.history_min_samples":20}"#).unwrap();
        let conf = MeterSettings::read(&fleet, &fab, 100.0);
        assert_eq!((conf.history_min_samples, conf.band_rows_kept), (20, 41));
        assert_eq!((conf.git_probe_s, conf.git_read_s), (10, 30));
        std::fs::write(fleet.join("_global/settings.json"), r#"{"land.meter.auto_revert_keys":{"add":["land.x"]}}"#).unwrap();
        assert_eq!(MeterSettings::read(&fleet, &fab, 200.0).auto_revert_keys, ["land.x"]);
        let _ = std::fs::remove_dir_all(root);
    }

    /// landmeter.py: `doc.get("v") == STATE_VERSION`, Python's equality, so 1.0 and true are the version.
    #[test]
    fn a_state_whose_version_is_a_float_one_is_kept() {
        let dir = std::env::temp_dir().join(format!("g5meterv1-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("state.json");
        for v in [json!(1.0), json!(true)] {
            std::fs::write(&path, json!({"v": v, "band_rows": {"r": 1}, "latches": {}}).to_string()).unwrap();
            let (m, fault) = load_state(&path);
            assert!(fault.is_none() && m["band_rows"]["r"] == 1, "v {v}: {fault:?}");
        }
        std::fs::write(&path, json!({"v": "1", "band_rows": {"r": 1}}).to_string()).unwrap();
        assert!(load_state(&path).1.is_some());
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Never mix the old pending-age ring into the per-commit series.
    #[test]
    fn a_kept_state_drops_the_lag_ring_and_keeps_the_daily_tally() {
        let dir = std::env::temp_dir().join(format!("g5meter-keep-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("state.json");
        let doc = json!({"v": 1, "release_lag": [[100.0, 5.0]], "trunk_obs_daily": {"20434": 3}, "stray": 1});
        std::fs::write(&path, doc.to_string()).unwrap();
        let (m, fault) = load_state(&path);
        assert!(fault.is_none(), "{fault:?}");
        assert!(!m.contains_key("release_lag"));
        assert_eq!(m["trunk_obs_daily"]["20434"], 3);
        assert!(!m.contains_key("stray"));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn published_report_with_v_float_or_bool_is_kept() {
        let dir = std::env::temp_dir().join(format!("g5meter-pub-v1-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join(REPORT_NAME);
        for v in [json!(1), json!(1.0), json!(true)] {
            std::fs::write(&path, json!({"v": v, "at": 100.0, "report": {"ok": true}}).to_string()).unwrap();
            let got = published(&dir).unwrap_or_else(|e| panic!("v {v}: {e}"));
            assert!(got.is_some(), "v {v}");
        }
        for v in [json!("1"), json!(false), json!(2)] {
            std::fs::write(&path, json!({"v": v, "at": 100.0, "report": {"ok": true}}).to_string()).unwrap();
            assert!(published(&dir).is_err(), "v {v} must fail");
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn median_and_clock_say_their_known_values() {
        assert_eq!(median(&[100.0, 100.0, 100.0, 60.0]), Some(100.0));
        assert_eq!(median(&[300.0, 60.0]), Some(180.0));
        assert_eq!(median(&[]), None);
        assert_eq!(clock_day_hm(0.0), "01-01 00:00Z");
        assert_eq!(value_said(Some(2.44), "min"), "2.4 min");
        assert_eq!(value_said(Some(300.0), "s"), "300 s");
    }

    #[test]
    fn timed_revert_that_missed_carries_cure_and_frame_while_revert_that_held_carries_none() {
        use super::super::ports::TaskDoor;
        use std::sync::{Arc, Mutex};

        struct RecordingDoor {
            filings: Mutex<Vec<Filing>>,
            closed: Mutex<Vec<(String, String)>>,
        }
        impl TaskDoor for RecordingDoor {
            fn report(&self, f: &Filing) -> Result<String, String> {
                self.filings.lock().unwrap().push(f.clone());
                Ok("task/900".into())
            }
            fn observed(&self, id: &str, text: &str, _close: bool, _repo: Option<&Path>) -> Result<(), String> {
                self.closed.lock().unwrap().push((id.into(), text.into()));
                Ok(())
            }
            fn state(&self, _id: &str) -> Option<String> {
                None
            }
        }

        let dir = std::env::temp_dir().join(format!("g5meter-framecard-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let door = Arc::new(RecordingDoor {
            filings: Mutex::new(Vec::new()),
            closed: Mutex::new(Vec::new()),
        });
        let mut meter = Meter::new(&dir, &dir);
        meter.set_tasks(door.clone());
        let conf = MeterSettings::default();

        // 1. Timed revert that did NOT bring the stage back inside its band -> files row carrying CURE: + FRAME:.
        let mut state = Map::new();
        let mut latches = Map::new();
        latches.insert(
            RELEASE_LAG.into(),
            json!({
                "since": 1_765_000_000.0,
                "band": {"base": 2.0, "limit": 3.0, "current": 5.0, "days": 7},
                "dose": {"store": "fleet", "key": "release.follow.quiet_s", "to": 2}
            }),
        );
        state.insert("latches".into(), Value::Object(latches));
        let mut got_missed = Map::new();
        got_missed.insert("label".into(), json!(RELEASE_LABEL));
        got_missed.insert("unit".into(), json!("min"));
        got_missed.insert("base".into(), json!(2.0));
        got_missed.insert("limit".into(), json!(3.0));
        got_missed.insert("current".into(), json!(4.6));
        got_missed.insert("days".into(), json!(7));
        got_missed.insert("regressed".into(), json!(true));

        let step_missed = meter.band_step(&mut state, RELEASE_LAG, &got_missed, &conf, &dir, 1_765_000_900.0);
        assert!(step_missed.is_some());
        let filings = door.filings.lock().unwrap();
        assert_eq!(filings.len(), 1);
        assert!(
            filings[0].note.contains("CURE: the timed revert of fleet release.follow.quiet_s -> 2 moved the median time from landing to accepting traffic from 5.0 min to 4.6 min (band limit 3.0 min): this cure moved the number less than its band: before a second cure, question the frame"),
            "missed revert note missing CURE line:\n{}",
            filings[0].note
        );
        assert!(
            filings[0].note.contains("\nFRAME: "),
            "missed revert note missing FRAME line:\n{}",
            filings[0].note
        );
        drop(filings);

        // 2. Timed revert that HELD (stage back inside band) -> drops latch, files NO CURE/FRAME row.
        let mut state_ok = Map::new();
        let mut latches_ok = Map::new();
        latches_ok.insert(
            RELEASE_LAG.into(),
            json!({
                "since": 1_765_000_000.0,
                "band": {"base": 2.0, "limit": 3.0, "current": 5.0, "days": 7},
                "dose": {"store": "fleet", "key": "release.follow.quiet_s", "to": 2}
            }),
        );
        state_ok.insert("latches".into(), Value::Object(latches_ok));
        let mut got_held = got_missed.clone();
        got_held.insert("current".into(), json!(2.2));
        got_held.insert("regressed".into(), json!(false));
        let step_held = meter.band_step(&mut state_ok, RELEASE_LAG, &got_held, &conf, &dir, 1_765_000_900.0);
        assert!(step_held.as_deref().is_some_and(|s| s.contains("back inside its band")));
        assert_eq!(door.filings.lock().unwrap().len(), 1, "revert that held must file no framecard row");
        assert!(
            state_ok["latches"].get(RELEASE_LAG).is_none(),
            "revert that held must clear latch without frame"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_band_row_is_owned_by_the_releases_keeper_not_the_configured_seat() {
        use super::super::ports::TaskDoor;
        use std::sync::{Arc, Mutex};

        struct OneDoor(Mutex<Vec<Filing>>);
        impl TaskDoor for OneDoor {
            fn report(&self, f: &Filing) -> Result<String, String> {
                self.0.lock().unwrap().push(f.clone());
                Ok("task/901".into())
            }
            fn observed(&self, _id: &str, _text: &str, _close: bool, _repo: Option<&Path>) -> Result<(), String> {
                Ok(())
            }
            fn state(&self, _id: &str) -> Option<String> {
                None
            }
        }

        let dir = std::env::temp_dir().join(format!("g5meter-keeper-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        // The measured checkout the pass runs over, its .git a plain dir (top_of reads the folder, never git).
        let repo = dir.join("repo");
        std::fs::create_dir_all(repo.join(".git")).unwrap();
        std::fs::create_dir_all(repo.join("rust/crates/fleetd-release")).unwrap();
        // The keeper's record under the fleet home's _global, its claim the ABSOLUTE folder of the release crate —
        // the shape a relative ask with no checkout never met.
        let seats = dir.join("_global/fleetd-front/seats");
        std::fs::create_dir_all(&seats).unwrap();
        let claim = repo.join("rust/crates/fleetd-release").display().to_string();
        std::fs::write(
            seats.join("keeper-seat.json"),
            json!({"v": 2, "seat": "keeper-seat", "area": format!("{claim} | the release crate"), "worktree": repo.display().to_string()}).to_string(),
        )
        .unwrap();

        let door = Arc::new(OneDoor(Mutex::new(Vec::new())));
        let mut meter = Meter::new(&dir, &dir);
        meter.set_tasks(door.clone());
        let conf = MeterSettings { seat: "configured-seat".into(), ..MeterSettings::default() };
        let mut state = Map::new();
        let mut got = Map::new();
        got.insert("label".into(), json!(RELEASE_LABEL));
        got.insert("unit".into(), json!("min"));
        got.insert("base".into(), json!(2.0));
        got.insert("limit".into(), json!(3.0));
        got.insert("current".into(), json!(4.6));
        got.insert("days".into(), json!(7));
        got.insert("regressed".into(), json!(true));
        let mut latch = Map::new();
        latch.insert("since".into(), json!(1_765_000_000.0));
        latch.insert("band".into(), json!({"base": 2.0, "limit": 3.0, "current": 5.0, "days": 7}));

        let said = meter.band_file(&mut state, RELEASE_LAG, &got, &mut latch, &conf, &repo, 1_765_000_900.0);
        assert!(said.contains("opened task/901"), "{said}");
        let filings = door.0.lock().unwrap();
        assert_eq!(filings.len(), 1);
        assert_eq!(filings[0].owner, "keeper-seat", "the release crate's keeper owns the row: {filings:?}");
        drop(filings);

        // The same filing with the lookup naming nobody — no seat record — stands on the configured seat.
        std::fs::remove_file(seats.join("keeper-seat.json")).unwrap();
        let mut state2 = Map::new();
        let mut latch2 = Map::new();
        latch2.insert("since".into(), json!(1_765_000_000.0));
        latch2.insert("band".into(), json!({"base": 2.0, "limit": 3.0, "current": 5.0, "days": 7}));
        // band_rows of the first filing would adopt task/901, so ask a second stage's worth of state instead:
        // a fresh latch still files once because state2 holds no band_rows for the stage.
        meter.band_file(&mut state2, RELEASE_LAG, &got, &mut latch2, &conf, &repo, 1_765_000_900.0);
        let filings = door.0.lock().unwrap();
        assert_eq!(filings.len(), 2);
        assert_eq!(filings[1].owner, "configured-seat", "nobody claims it: the configured seat stands: {filings:?}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn load_state_caches_unchanged_file_and_invalidates_on_change_or_replacement() {
        /// Upper bound on thread read bytes for a cached hit (only stat syscalls run; file bytes stay unread).
        const CACHE_HIT_READ_BOUND_BYTES: u64 = 16 * 1024;
        /// Row count large enough that an uncached re-read clearly exceeds `CACHE_HIT_READ_BOUND_BYTES`.
        const SEED_ROWS: usize = 6_000;

        let dir = std::env::temp_dir().join(format!("meter-state-cache-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("land-meter.json");
        let rows: Vec<_> = (0..SEED_ROWS).map(|i| format!("task/{i}")).collect();
        std::fs::write(&path, json!({"v": 1, "band_rows": {"r": rows}, "latches": {}}).to_string())
        .unwrap();

        let (first, err) = load_state(&path);
        assert!(err.is_none(), "{err:?}");
        assert_eq!(first["band_rows"]["r"].as_array().unwrap().len(), SEED_ROWS);

        let b0 = fleetd_infra::proc::thread_read_bytes().unwrap_or(0);
        let (second, err) = load_state(&path);
        let b1 = fleetd_infra::proc::thread_read_bytes().unwrap_or(0);
        assert!(err.is_none(), "{err:?}");
        assert_eq!(second, first);
        assert!(
            b1.saturating_sub(b0) < CACHE_HIT_READ_BOUND_BYTES,
            "second pass on unchanged state must hit cache with 0 file bytes read: delta={}",
            b1.saturating_sub(b0)
        );

        // Overwrite with a new record: cache invalidates and reads updated content.
        std::fs::write(
            &path,
            json!({"v": 1, "band_rows": {"r": ["task/2"]}, "latches": {}}).to_string(),
        )
        .unwrap();
        let (updated, err) = load_state(&path);
        assert!(err.is_none(), "{err:?}");
        assert_eq!(updated["band_rows"]["r"], json!(["task/2"]));

        // Atomic replacement (new inode): cache invalidates and reads the new file.
        let tmp = dir.join("land-meter.json.tmp");
        std::fs::write(
            &tmp,
            json!({"v": 1, "band_rows": {"r": ["task/3"]}, "latches": {}}).to_string(),
        )
        .unwrap();
        std::fs::rename(&tmp, &path).unwrap();
        let (replaced, err) = load_state(&path);
        assert!(err.is_none(), "{err:?}");
        assert_eq!(replaced["band_rows"]["r"], json!(["task/3"]));

        // Removal clears cached state and returns fresh defaults.
        std::fs::remove_file(&path).unwrap();
        let (absent, err) = load_state(&path);
        assert!(err.is_none(), "{err:?}");
        assert_eq!(absent["band_rows"], json!({}));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn pending_landings_are_floors_at_observation_and_never_clear_a_band() {
        let at = 20.0 * DAY;
        let mut doc = json!({"landed_to_live": {"a": [at - 2.0 * DAY, at - 2.0 * DAY + 600.0]},
            "landed_to_live_missing": 0, "lag": {"at": at - 600.0, "behind": 1,
                "pending_lands": [at - 720.0], "pending_unknown": 0}});
        let mut conf = MeterSettings::default();
        let read = |doc: &Value, conf: &MeterSettings| band(&follow_lag(doc), "test", conf, at);
        let first = read(&doc, &conf);
        assert_eq!(first["p50"], 2.0);
        assert_eq!(first["p90"], 2.0);
        assert!(first["regressed"].is_null());
        let report = json!({"band": {(RELEASE_LAG): first}});
        assert!(lines(&report).join(" ").contains("median >= 2.0 min, p90 >= 2.0 min"));
        conf.history_min_samples = 1;
        conf.history_min_days = 1;
        let held = read(&doc, &conf);
        assert_eq!(held["limit"], 15.0);
        assert!(held["regressed"].is_null());
        doc["lag"]["pending_lands"] = json!([at - 3600.0]);
        assert_eq!(read(&doc, &conf)["regressed"], true);
        doc["lag"]["behind"] = json!(2);
        doc["lag"]["pending_unknown"] = json!(1);
        let incomplete = read(&doc, &conf);
        assert_eq!(incomplete["incomplete"], true);
        assert!(incomplete["regressed"].is_null());
        doc["lag"]["pending_unknown"] = json!(0);
        doc["lag"]["pending_lands"] = json!([at - 3600.0, at - 2.0 * DAY + 10.0]);
        assert_eq!(read(&doc, &conf)["days"], 0, "a censored day cannot set the baseline");

        // One unknown can move either the current median or a historical day's median.
        let at = at + DAY / 2.0;
        let check = |history: [i32; 3], now: [i32; 3], missing: u64| {
            let mut doc = json!({"landed_to_live": {}, "landed_to_live_missing": missing,
                "lag": {"at": at, "behind": 0, "pending_lands": [], "pending_unknown": 0}});
            for (i, minutes) in history.into_iter().chain(now).enumerate() {
                let land = at - if i < 3 { 2.0 * DAY } else { 7200.0 };
                doc["landed_to_live"][i.to_string()] = json!([land, land + f64::from(minutes) * 60.0]);
            }
            band(&follow_lag(&doc), "test", &conf, at)
        };
        let robust = check([10; 3], [20; 3], 1);
        assert_eq!(robust["regressed"], true);
        assert_eq!(robust["incomplete"], true);
        assert_eq!(robust["p50"], 20.0);
        assert_eq!(robust["p90"], 20.0);
        assert_eq!(check([10; 3], [15; 3], 1)["regressed"], false);
        assert!(check([10; 3], [1, 20, 20], 1)["regressed"].is_null());
        assert!(check([10, 10, 30], [20; 3], 1)["regressed"].is_null());
        assert!(check([10; 3], [20; 3], 3)["regressed"].is_null());
        assert!(check([10; 3], [20; 3], u64::MAX)["regressed"].is_null());
    }

    #[test]
    fn read_follow_lag_caches_unchanged_follow_state_and_refreshes_on_update() {
        /// Upper bound on thread read bytes for a cached follow-state hit.
        const CACHE_HIT_READ_BOUND_BYTES: u64 = 16 * 1024;
        /// Padding size large enough that an uncached re-read clearly exceeds `CACHE_HIT_READ_BOUND_BYTES`.
        const PAD_LEN: usize = 128 * 1024;

        let dir = std::env::temp_dir().join(format!("meter-follow-cache-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let follow = dir.join("follow-state.json");
        let pad = "x".repeat(PAD_LEN);
        std::fs::write(
            &follow,
            json!({"landed_to_live": {"a": [1700000100, 1700000220]}, "pad": pad}).to_string(),
        )
        .unwrap();

        let first = read_follow_lag(&follow).unwrap();
        assert_eq!(first.samples, vec![(1_700_000_100.0, 2.0)]);
        let b0 = fleetd_infra::proc::thread_read_bytes().unwrap_or(0);
        assert!(Arc::ptr_eq(&first, &read_follow_lag(&follow).unwrap()));
        let b1 = fleetd_infra::proc::thread_read_bytes().unwrap_or(0);
        assert!(
            b1.saturating_sub(b0) < CACHE_HIT_READ_BOUND_BYTES,
            "unchanged follow-state must hit cache: delta={}",
            b1.saturating_sub(b0)
        );

        // Replacement invalidates the cache; the old reading must not survive.
        let tmp = dir.join("follow-state.json.tmp");
        std::fs::write(&tmp, json!({"lag": {"at": 1700000200, "age_s": 300, "behind": 3}}).to_string()).unwrap();
        std::fs::rename(&tmp, &follow).unwrap();
        let lag = read_follow_lag(&follow).unwrap();
        let got = band(&lag, "follow-state.json", &MeterSettings::default(), 1_700_000_500.0);
        assert_eq!(got["pending"], 3);
        for key in ["current", "p50", "p90", "samples", "missing", "regressed"] {
            assert!(got[key].is_null(), "{got:#?}");
        }
        assert!(got["why"].as_str().unwrap().contains("no landed_to_live"));
        let _ = std::fs::remove_dir_all(&dir);
    }
}
