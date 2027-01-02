//! Such a row is in no count of waiting work: not the capacity board's held/waiting words or IDLE
//! LANES, not lane-fill's queued or "wait on another party" counts, not the mover's ready rows, and
//! not `fleet plan`'s picks. Each surface reports it as its own "N finished, wait for the lead"
//! count instead, and the lead's half-hour row names the class (a) rows, their count and oldest age once enough stand.
//!
//! THE TWO CLASSES:
//! - (a) a held row whose owner proposed its close and nobody answered —
//!   [`fleetd_bones::seat_passes::awaiting_close_confirmation`], the same hold the board's
//!   startable count and the lead's close asks already read;
//! - (b) a cure on main — the land meter's `measured` `observed.commit` names a commit that
//!   reached the trunk but is not yet inside the live release ([`version_waits`], the `[on main]`
//!   vs `[live]` read verbs.rs `landed_marks` prints) — that no other hold keeps working
//!   ([`crate::resident::offer::Rules::why_not_offer`] reads clear: no claim, dispatch, lane,
//!   blocker, stand-down, date or owner wait). One commit naming a row is evidence, not its done;
//!   the clear read is what says only the version is left.
//!
//! A counting surface builds one [`Finished`] a pass over the rows it read ([`Finished::of`]
//! resolves the version waits with one `git rev-list` per checkout, never a process per row) and
//! asks [`Finished::row`] or [`Finished::since`] of every row — never a git read per row.

use serde_json::{Map, Value};
use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::time::Duration;

/// The checkout and commit sha pairs the rows' land-meter observations name that reached the trunk
/// but are not yet inside the live release — cures waiting only for the version — keyed checkout ->
/// the shas of it that wait.
pub type VersionWaits = BTreeMap<String, BTreeSet<String>>;

/// The trunk commit an open row's own record names (the land meter's `measured` observation) and
/// the checkout holding it — verbs.rs `trunk_commit`, shared so every counter reads the same stage.
pub fn trunk_commit(row: &Map<String, Value>) -> Option<(&str, &str)> {
    let seen = row.get("observed").filter(|o| o.get("rank").and_then(Value::as_str) == Some("measured"))?;
    let commit = seen.get("commit")?.as_object()?;
    let sha = commit.get("sha").and_then(Value::as_str)?;
    fleetd_seats::record::is_release_commit(sha)
        .then(|| (commit.get("repo").and_then(Value::as_str).unwrap_or_default(), sha))
}

/// [`version_waits`] over `rows`: the subset of their measured trunk commits not yet inside the
/// live release the estate serves ([`fleetd_seats::duty::live_release_commit`]). With no live
/// release read, or a checkout git cannot read, nothing of it waits — a commit or release git
/// cannot read is never called waiting (verbs.rs `landed_marks`'s rule).
pub fn version_waits<'a>(
    root: &Path,
    rows: impl Iterator<Item = &'a Map<String, Value>>,
    timeout: Duration,
) -> VersionWaits {
    let Some(live) = fleetd_seats::duty::live_release_commit(root) else {
        return VersionWaits::new();
    };
    let mut by_repo: BTreeMap<&str, BTreeSet<&str>> = BTreeMap::new();
    for row in rows {
        if let Some((repo, sha)) = trunk_commit(row) {
            by_repo.entry(repo).or_default().insert(sha);
        }
    }
    let git = crate::git::Git { timeout };
    let mut out = VersionWaits::new();
    for (repo, shas) in by_repo {
        let dir = Path::new(repo);
        // The commits of this checkout the live release lacks — verbs.rs `landed_marks`'s one
        // `rev-list <shas> ^<live>` per checkout, routed through `revlist_cache::is_ancestor` so
        // warm prompts, boards, and width reads reuse immutable DAG ancestry with zero git spawns.
        let lacked = std::cell::OnceCell::new();
        let mut waiting = BTreeSet::new();
        for &sha in &shas {
            let on_live = fleetd_infra::revlist_cache::is_ancestor(dir, sha, &live, || {
                lacked
                    .get_or_init(|| {
                        let not_live = format!("^{live}");
                        let args: Vec<&str> = ["rev-list"].into_iter().chain(shas.iter().copied()).chain([not_live.as_str(), "--"]).collect();
                        let ran = git.run(dir, &args);
                        ran.ok()
                            .then(|| ran.out.lines().map(str::to_owned).collect::<std::collections::HashSet<_>>())
                            .ok_or(ran.err)
                    })
                    .as_ref()
                    .map(|lacked| !lacked.contains(sha))
                    .map_err(Clone::clone)
            });
            if on_live == Ok(false) {
                waiting.insert(sha.to_string());
            }
        }
        if !waiting.is_empty() {
            out.insert(repo.to_owned(), waiting);
        }
    }
    out
}

/// `project_matches` for [`finished_since`] over `row`: the close proposal's `project` is the
/// row's own — the raw label equal, or both canonicalized through `custodyserve::project_key`
/// (the read `planlead::close_asks` makes). Called at most once per row, so nothing is cached.
pub fn project_matcher<'a>(root: &'a Path, row: &Map<String, Value>) -> impl FnMut(&str) -> bool + 'a {
    let raw = row.get("project").and_then(Value::as_str).map(str::trim).filter(|p| !p.is_empty()).map(str::to_owned);
    // The row's canonical project resolves on the first proposal judged, never for a row without one.
    let mut want: Option<Option<String>> = None;
    move |p: &str| {
        let p = p.trim();
        if Some(p) == raw.as_deref() {
            return true;
        }
        let want = want.get_or_insert_with(|| raw.as_deref().and_then(|r| crate::custodyserve::project_key(root, Some(r))));
        want.as_ref().is_some_and(|w| crate::custodyserve::project_key(root, Some(p)).as_ref() == Some(w))
    }
}

/// When `row` became finished — its close proposal's `at`, or the trunk observation's `ts` — or
/// None when it is not finished (the clock a caller reads for "oldest").
#[allow(clippy::too_many_arguments)]
pub fn finished_since(
    row: &Map<String, Value>,
    rules: &crate::resident::offer::Rules,
    waits: &VersionWaits,
    seat_aliases: &BTreeMap<String, String>,
    mut project_matches: impl FnMut(&str) -> bool,
    now: f64,
) -> Option<f64> {
    let root = rules.global_root();
    let owner = crate::record::owner_of(row);
    if !owner.is_empty() {
        let proj = crate::verbs::tagged_project(row)
            .or_else(|| row.get("close_proposal").and_then(|p| p.get("project")).and_then(Value::as_str));
        if fleetd_bones::seat_passes::awaiting_close_confirmation(
            row,
            owner,
            seat_aliases,
            &mut project_matches,
            |by| root.is_some_and(|r| crate::actuator::is_project_lead_with_aliases(r, proj, by, seat_aliases)),
        ) {
            // A held proposal with no readable `at` still waits for the lead; its age reads as now's.
            return Some(row["close_proposal"]["at"].as_f64().filter(|at| at.is_finite()).unwrap_or(now));
        }
    }
    if cured_waiting_version(row, rules, waits, now) {
        return Some(row["observed"]["ts"].as_f64().filter(|ts| ts.is_finite()).unwrap_or(now));
    }
    if let Some(at) = root.and_then(|r| crate::verbs::selfclose::live_cure_ready_to_end_at(r, row, Duration::from_secs(30))) {
        return Some(at);
    }
    None
}

/// (b): the row's measured trunk commit waits for the version and nothing else holds it.
fn cured_waiting_version(row: &Map<String, Value>, rules: &crate::resident::offer::Rules, waits: &VersionWaits, now: f64) -> bool {
    if !matches!(crate::record::status_word(row), Some("open" | "in_progress")) {
        return false;
    }
    let Some((repo, sha)) = trunk_commit(row) else { return false };
    if !waits.get(repo).is_some_and(|shas| shas.contains(sha)) {
        return false;
    }
    // Only the version is left: no claim, dispatch, lane, blocker, stand-down, date or owner wait.
    rules.why_not_offer(&Value::Object(row.clone()), now).is_none()
}

/// The per-pass finished-row judge a counting surface holds once: the offer rules (the "otherwise
/// clear" read), the resolved [`VersionWaits`], the seat rename lineage, the fleet root its project
/// labels canonicalize against, and the pass clock. [`Finished::of`] builds it over the rows a pass
/// read; [`Finished::empty`] judges close proposals only, for a pass whose rows did not read.
pub struct Finished {
    rules: crate::resident::offer::Rules,
    waits: VersionWaits,
    seat_aliases: BTreeMap<String, String>,
    root: PathBuf,
    now: f64,
}

impl Finished {
    /// The judge over `rows` at `now`: the offer rules and seat lineage read once, the version waits
    /// resolved by [`version_waits`] (`timeout` bounds each checkout's one `git rev-list`) — or taken
    /// as given when `waits` is `Some` (a test's fixture, a shared pass's read; `rows` then goes unread).
    pub fn of<'a>(root: &Path, rows: impl Iterator<Item = &'a Map<String, Value>>, now: f64, timeout: Duration, waits: Option<VersionWaits>) -> Finished {
        let rules = crate::resident::offer::Rules::of_values(&crate::resident::values_arc(root), None).with_global(root);
        let waits = waits.unwrap_or_else(|| version_waits(root, rows, timeout));
        let seat_aliases = (*fleetd_seats::record::current_names(root)).clone();
        Finished { rules, waits, seat_aliases, root: root.to_path_buf(), now }
    }

    /// The judge with no version waits resolved: kind (b) never fires, kind (a) still does. For a
    /// pass whose rows did not read.
    pub fn empty(root: &Path, now: f64) -> Finished {
        let rules = crate::resident::offer::Rules::of_values(&crate::resident::values_arc(root), None).with_global(root);
        let seat_aliases = (*fleetd_seats::record::current_names(root)).clone();
        Finished { rules, waits: VersionWaits::new(), seat_aliases, root: root.to_path_buf(), now }
    }

    /// The clock instant this pass's judge was built at.
    pub fn now(&self) -> f64 {
        self.now
    }

    pub fn held(&self, row: &Map<String, Value>) -> bool {
        self.rules.held_apart_why(row, self.now).is_some()
            || crate::close_proposal::proposal_unanswered(row, Some(&self.root), &self.seat_aliases)
    }

    pub fn row(&self, row: &Map<String, Value>) -> bool {
        self.since(row).is_some()
    }

    /// When `row` became finished, or None when it is not ([`finished_since`]).
    pub fn since(&self, row: &Map<String, Value>) -> Option<f64> {
        finished_since(row, &self.rules, &self.waits, &self.seat_aliases, project_matcher(&self.root, row), self.now)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn root(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("finished-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn judge(root: &Path) -> Finished {
        Finished::empty(root, 200.0)
    }

    fn open_row(extra: Value) -> Map<String, Value> {
        let mut row = json!({"id": "task/9", "kind": "task", "state": "open", "owner": "seat-a",
                             "project": "proj", "refs": [], "comments": []});
        for (k, v) in extra.as_object().cloned().unwrap_or_default() {
            row[k] = v;
        }
        row.as_object().unwrap().clone()
    }

    #[test]
    fn a_held_close_proposal_is_finished() {
        let root = root("close");
        let row = open_row(json!({
            "ev": "close_proposal", "by": "seat-a", "at": 100.0,
            "close_proposal": {"by": "seat-a", "project": "proj", "at": 100.0, "reason": "met", "hold_until": 1e15},
        }));
        assert_eq!(judge(&root).since(&row), Some(100.0));
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn a_cure_on_main_not_live_and_clear_is_finished() {
        let root = root("cure");
        let sha = "c".repeat(40);
        let row = open_row(json!({
            "observed": {"by": "trunk-meter", "rank": "measured", "ts": 150.0,
                         "commit": {"repo": "/repo", "sha": sha, "trunk": "origin/main"}},
        }));
        let mut waits = VersionWaits::new();
        waits.insert("/repo".to_owned(), [sha.clone()].into_iter().collect());
        let f = Finished::of(&root, std::iter::empty(), 200.0, Duration::from_secs(1), Some(waits));
        assert_eq!(f.since(&row), Some(150.0), "a measured trunk commit not on the live release, clear, waits for the version");
        // Already inside the live release: no version wait.
        assert_eq!(judge(&root).since(&row), None);
        // A claim keeps it working: not finished.
        let mut claimed = row.clone();
        claimed.insert("refs".into(), json!(["claimed:seat-b"]));
        assert_eq!(f.since(&claimed), None);
        let _ = std::fs::remove_dir_all(&root);
    }

    // danger: revert: version_waits spawns uncached `git rev-list` on every prompt/board/width call across 9 callers (width-note 66.5 MiB)
    #[test]
    fn version_waits_reuses_revlist_cache_across_warm_calls_and_invalidates_on_live_advance() {
        use std::os::unix::fs::symlink;
        use std::process::Command;

        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos();
        let root = std::env::temp_dir().join(format!("finished-cache-{}-{nanos}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let repo = root.join("repo");
        std::fs::create_dir_all(&repo).unwrap();

        let git = |args: &[&str]| -> String {
            let out = Command::new("git")
                .current_dir(&repo)
                .env("GIT_AUTHOR_NAME", "t")
                .env("GIT_AUTHOR_EMAIL", "t@t")
                .env("GIT_COMMITTER_NAME", "t")
                .env("GIT_COMMITTER_EMAIL", "t@t")
                .args(args)
                .output()
                .expect("git runs");
            assert!(out.status.success(), "git {:?} failed: {}", args, String::from_utf8_lossy(&out.stderr));
            String::from_utf8_lossy(&out.stdout).trim().to_owned()
        };

        git(&["init", "-q"]);
        std::fs::write(repo.join("a.txt"), "base\n").unwrap();
        git(&["add", "a.txt"]);
        git(&["commit", "-q", "-m", "base"]);
        let live_sha = git(&["rev-parse", "HEAD"]);

        std::fs::write(repo.join("a.txt"), "ahead\n").unwrap();
        git(&["add", "a.txt"]);
        git(&["commit", "-q", "-m", "ahead"]);
        let ahead_sha = git(&["rev-parse", "HEAD"]);

        let estate = root.join("estate");
        let rel_live = estate.join("releases").join(&live_sha);
        let rel_ahead = estate.join("releases").join(&ahead_sha);
        std::fs::create_dir_all(&rel_live).unwrap();
        std::fs::create_dir_all(&rel_ahead).unwrap();
        let live_link = estate.join("live");
        symlink(&rel_live, &live_link).unwrap();
        std::fs::write(
            root.join("settings.json"),
            serde_json::to_vec(&json!({ fleetd_seats::seathooks::ESTATE_ROOT_KEY: estate.to_string_lossy() })).unwrap(),
        )
        .unwrap();

        let repo_str = repo.to_string_lossy().into_owned();
        let row_live = open_row(json!({
            "id": "task/10",
            "observed": {"by": "trunk-meter", "rank": "measured", "ts": 100.0,
                         "commit": {"repo": repo_str, "sha": live_sha, "trunk": "origin/main"}},
        }));
        let row_ahead = open_row(json!({
            "id": "task/11",
            "observed": {"by": "trunk-meter", "rank": "measured", "ts": 150.0,
                         "commit": {"repo": repo_str, "sha": ahead_sha, "trunk": "origin/main"}},
        }));
        let rows = [row_live, row_ahead];

        let before_cold = crate::git::thread_git_execs();
        let cold = version_waits(&root, rows.iter(), Duration::from_secs(10));
        let cold_execs = crate::git::thread_git_execs() - before_cold;
        assert_eq!(cold_execs, 1, "cold version_waits should invoke git once");
        assert!(cold.get(&repo_str).is_some_and(|s| s.contains(&ahead_sha) && !s.contains(&live_sha)), "cold={cold:?}");

        // 5 warm calls with the same (repo, live_sha, shas) must hit revlist_cache with ZERO git spawns.
        let before_warm = crate::git::thread_git_execs();
        for _ in 0..5 {
            let warm = version_waits(&root, rows.iter(), Duration::from_secs(10));
            assert_eq!(warm, cold);
        }
        let warm_execs = crate::git::thread_git_execs() - before_warm;
        assert_eq!(warm_execs, 0, "5 warm version_waits calls spawned git {warm_execs} times (expected 0)");

        // Advancing the live release symlink to ahead_sha must immediately clear the wait.
        std::fs::remove_file(&live_link).unwrap();
        symlink(&rel_ahead, &live_link).unwrap();
        let after = version_waits(&root, rows.iter(), Duration::from_secs(10));
        assert!(after.is_empty(), "after live advances to ahead_sha, nothing waits: {after:?}");

        let _ = std::fs::remove_dir_all(&root);
    }
}
