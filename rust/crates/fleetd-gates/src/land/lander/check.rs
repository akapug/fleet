//! Duty 4: `fleet land check` served by the resident land service (gen3 land/landcheck.py).
//!
//! Every land guard this lane's tip would trip, said in seconds, each in that guard's own words with its cure, and nothing
//! written: no ref moves (it never fetches; the trunk is the remote-tracking ref as last fetched), no record, no lock, no
//! message. The one thing git keeps is the prospective merge's content-addressed objects, as gen3's check keeps them. It
//! never refuses: exit 0 whatever it found, 2 for a usage error.
//!
//! The guards run through the land's own steps (`Lander`'s clean lane, trunk, merge base, prospective merge, composed
//! tree), in the land's order. A guard gen5's land service has not ported yet is never said as passed: it is named under
//! NOT RUN with the ledger row that owns it, and a check that reached one reads UNKNOWN, never PASS (ledger/divergences.jsonl
//! land-check-unported-guards). What a user sees otherwise is gen3's (DECISIONS 12-03 8:40am PT, GEN3 RUN IS THE SPEC):
//! the contract scenarios check and check_json replay gen3's own answers.

use super::{checkout_root, current_branch, dead_destination, declared, git, no_test_rung, on_trunk_branch, short, trunk_of, Lander, Stop, QUEUE_DOOR_KEY, RC_OK, RC_REFUSED};
use super::check_guards::{self, LeaseOutcome, PreflightOutcome};
use serde_json::{json, Map, Value};
use std::collections::HashSet;
use std::path::Path;
use std::time::Instant;

/// gen3 landcheck.py COMPOSE_ENV: the identity the prospective merge commit carries. It is never on a ref.
const COMPOSE_ENV: [(&str, &str); 6] = [
    ("GIT_AUTHOR_NAME", "fleet land check"),
    ("GIT_AUTHOR_EMAIL", "land-check@invalid"),
    ("GIT_COMMITTER_NAME", "fleet land check"),
    ("GIT_COMMITTER_EMAIL", "land-check@invalid"),
    ("GIT_AUTHOR_DATE", "@0 +0000"),
    ("GIT_COMMITTER_DATE", "@0 +0000"),
];
/// gen3 landcheck.py EXPORT, EXPORT_MANIFEST: the pre-push export leg asks only a tree holding both, on a push to main.
const EXPORT: &str = "scripts/export.py";
const EXPORT_MANIFEST: &str = "export/manifest.json";
/// gen3 land/checks/select.py SCALE_BAR: the pins the land's pin step reads.
const SCALE_BAR: &str = "staging/scale-bar.json";
/// gen3 landcheck.py RECEIPT_ENV: with none set, the land's receipt step asks nothing.
const RECEIPT_ENV: [&str; 7] = [
    "FLEET_JUDGE_RECEIPT_FILE",
    "FLEET_REVIEW_RECEIPT_FILE",
    "FLEET_REVIEW_BUNDLE_FILE",
    "FLEET_JUDGE_PUBLIC_KEY",
    "FLEET_JUDGE_KEY_ID",
    "FLEET_REVIEW_PUBLIC_KEY",
    "FLEET_REVIEW_KEY_ID",
];
/// gen3 landcheck.py GUARDS: every guard the check can ask, in the land's order.
pub const GUARDS: [&str; 20] = [
    "lane: clean worktree",
    "remote: the trunk and its push destination",
    "lane: not the trunk branch",
    "lane-base: nothing the trunk landed is deleted",
    "lane: carries commits of its own",
    "compose: one merge base",
    "pin: scale-bar digests",
    "lease",
    "held",
    "lane: the push hook runs the test rung",
    "compose: the prospective merge",
    "compose: the composed tree",
    "revert memory: the prospective tree",
    "revert memory: convicting tests",
    "receipts",
    "push-land",
    "push-tests declared gate",
    "push-tests catalog preflight",
    "push-tests selection",
    "pre-push export check",
];
/// gen3 landcheck.py NOT_RUN: the land-time guards no check can run, each with what it needs. Said every run.
const NOT_RUN: [(&str, &str); 11] = [
    ("fetch of the push destination", "the land fetches the trunk fresh; this check reads the remote-tracking ref as last fetched (named above) and never fetches, so what main gained since is not seen (`git fetch` refreshes it)"),
    ("duplicate land, earlier unknown push, effect cell, land train", "they read live records of other land runs at land time (land/inflight.py, the land ledger, land/pushtrain.py)"),
    ("red cap", "it reads main's red minutes over the last 24 h at land time (land.red_minutes_cap_per_day), and the step may post a question to the lead, which a read-only check must not"),
    ("freeze", "it reads the live task rows at land time for a land.run.freeze_labels label (`fab task list`)"),
    ("fix door", "it applies to a --fix land alone, against the trunk keeper's live red episodes"),
    ("trunk race and push outcome", "they are the remote's answer at push time"),
    ("pre-push shared-history and hostpath scans", "shared-history reads the remote's history over the network, and hostpath asks whether the destination is private"),
    ("pre-push export push scan (--pushed)", "it scans what the remote lacks, which only the remote knows"),
    ("push-tests tests, tree audits and the pre-rung guard job", "they need a test run on a fab node; the selected modules are named above when the selection ran"),
    ("push-tests NEEDS NOT LIVE, re-pin proof, kept verdicts", "they read the live release's catalog, the merge's re-pin and earlier runs' receipts at push time"),
    ("fabd land door checks (agreement, promote)", "they need a second seat's agreement and fabd's job record, and run only when fabd.route says land"),
];

/// One would-refuse line: the stage that refused, the guard, its own words, its cure.
struct Refused {
    stage: String,
    guard: String,
    said: String,
    cure: Option<String>,
}

/// gen3 landcheck.py's report dict.
#[derive(Default)]
struct Report {
    refusals: Vec<Refused>,
    passed: Vec<String>,
    not_run: Vec<(String, String)>,
    /// The guards that ran but could not read all they judge exactly: said as not run, and the verdict is UNKNOWN.
    unread: Vec<String>,
    notes: Vec<String>,
    skipped_why: Option<String>,
    facts: Map<String, Value>,
    selected: Option<Value>,
    no_trunk: bool,
}

impl Report {
    fn refuse(&mut self, guard: &str, stop: Stop) {
        let cure = stop.witness.get("repair_command").and_then(Value::as_str).map(str::to_owned);
        self.refusals.push(Refused { stage: stop.stage.to_owned(), guard: guard.to_owned(), said: stop.why, cure });
    }

    /// gen3 landcheck.py _ask: one land step, its Stop its refusal; the step's answer, or None when it refused.
    fn ask<T>(&mut self, guard: &str, got: Result<T, Stop>) -> Option<T> {
        match got {
            Ok(v) => {
                self.passed.push(guard.to_owned());
                Some(v)
            }
            Err(stop) => {
                self.refuse(guard, stop);
                None
            }
        }
    }

    fn not_run(&mut self, guard: &str, why: impl Into<String>) {
        self.not_run.push((guard.to_owned(), why.into()));
    }

    /// gen3 landcheck.py _ended: the check stops here, and the guards after it are said as skipped, with why.
    fn ended(&mut self, why: impl Into<String>) {
        self.skipped_why = Some(why.into());
    }

    fn seen(&self, guard: &str) -> bool {
        self.passed.iter().any(|g| g == guard) || self.refusals.iter().any(|r| r.guard == guard) || self.not_run.iter().any(|(g, _)| g == guard)
    }

    fn skipped(&self) -> Vec<&'static str> {
        GUARDS.iter().copied().filter(|g| !self.seen(g)).collect()
    }

    fn fact(&self, key: &str) -> Option<&str> {
        self.facts.get(key).and_then(Value::as_str)
    }
}

impl Lander {
    /// `fleet land check [--all] [--json]` at `where_` (gen3 landcheck.py main): the report, as text or one JSON line on stdout.
    pub fn check(&self, where_: &Path, as_json: bool, show_all: bool) -> super::Answer {
        git::with_env(&self.git_env, || {
            let began = Instant::now();
            let mut report = Report::default();
            self.check_body(&mut report, where_);
            let skipped = report.skipped();
            let verdict = if !report.refusals.is_empty() {
                "REFUSE"
            } else if !skipped.is_empty() || !report.unread.is_empty() {
                "UNKNOWN"
            } else {
                "PASS"
            };
            let wall = super::round(began.elapsed().as_secs_f64(), 2);
            let line = if as_json { json_report(&report, &skipped, verdict, wall) } else { render(&report, &skipped, wall, show_all) };
            // gen3 6acda07f97ed: a check with no trunk judged nothing: refuse with exit 1 so it never reads as a check that ran.
            super::Answer { lines: vec![line], notes: Vec::new(), rc: if report.no_trunk { RC_REFUSED } else { RC_OK } }
        })
    }

    /// gen3 landcheck.py _body, in the land's order.
    fn check_body(&self, report: &mut Report, where_: &Path) {
        let s = self.settings();
        report.ask("lane: clean worktree", self.clean_lane(where_));
        // gen3 6acda07f97ed _undeclared: with no declared trunk, infer from origin/HEAD when it matches trunk_of;
        // otherwise refuse with no_trunk = true and exit 1.
        if declared(where_) == Some(false) {
            let sym = git::run(where_, &["symbolic-ref", "-q", "refs/remotes/origin/HEAD"], s.git_timeout, &[]);
            let named = if sym.ok() {
                sym.out.trim().strip_prefix("refs/remotes/origin/").unwrap_or("").to_owned()
            } else {
                String::new()
            };
            let land = trunk_of(where_).ok();
            if !named.is_empty() && land.as_ref().is_some_and(|(r, b)| r == "origin" && b == &named) {
                report.notes.push(format!(
                    "the trunk origin/{named} is inferred from origin/HEAD: this repository declares none (git config fab.trunkRef / fab.trunkRemote); declare it from the checkout: fab trunk declare --ref refs/heads/{named} --apply"
                ));
            } else {
                let why = if named.is_empty() {
                    "origin/HEAD names no branch here".to_owned()
                } else {
                    let target = land.as_ref().map(|(r, b)| format!("{r}/{b}")).unwrap_or_else(|| "no trunk".to_owned());
                    format!("origin/HEAD names origin/{named}, but the land would push to {target}")
                };
                report.refusals.push(Refused {
                    stage: "remote".into(),
                    guard: "remote: the trunk and its push destination".into(),
                    said: format!(
                        "this repository declares no trunk (git config fab.trunkRef / fab.trunkRemote) and {why}, so the check can judge nothing against one; declare it from the checkout (a clone made by `fab work clone` carries its source's)"
                    ),
                    cure: Some("fab trunk declare --ref refs/heads/<branch> --apply".into()),
                });
                report.no_trunk = true;
                return report.ended("the repository declares no trunk and none could be inferred, so nothing could be judged");
            }
        }
        let trunk = trunk_of(where_).map_err(|why| Stop::new("remote", why)).and_then(|(remote, branch)| match dead_destination(where_, &remote, &branch, s.git_timeout) {
            Some(dead) => Err(Stop::new("remote", dead)),
            None => Ok((remote, branch)),
        });
        let Some((remote, branch)) = report.ask("remote: the trunk and its push destination", trunk) else {
            return report.ended("the trunk or its push destination did not resolve, so nothing could be judged against it");
        };
        let repo = self.repo(&checkout_root(where_).unwrap_or_else(|| where_.to_owned()));
        let tip = match repo.resolve_commit("HEAD") {
            Ok(Some(tip)) => tip,
            Ok(None) => return report.ended("git rev-parse HEAD failed: HEAD names no commit"),
            Err(e) => return report.ended(format!("git rev-parse HEAD failed: {e}")),
        };
        let lane = current_branch(where_).unwrap_or_else(|| short(&tip).to_owned());
        let tracking = format!("refs/remotes/{remote}/{branch}");
        let base = repo.resolve_commit(&tracking).ok().flatten();
        report.facts.insert("lane".into(), json!(lane));
        report.facts.insert("tip".into(), json!(tip));
        report.facts.insert("trunk".into(), json!(format!("{remote}/{branch}")));
        report.facts.insert("base".into(), json!(base));
        let on_trunk = on_trunk_branch(&lane, &branch, &tip).map_or(Ok(()), Err);
        if report.ask("lane: not the trunk branch", on_trunk).is_none() {
            return report.ended("HEAD is the trunk branch itself, so there is no lane to judge");
        }
        let Some(base) = base else {
            return report.ended(format!("{tracking} does not resolve here; `git fetch {remote} {branch}` first"));
        };
        match self.on_main(&repo, &tip, &base) {
            Ok(true) => {
                if !repo.ahead(&base, &tip, s.walk_max).map(|n| n > 0).unwrap_or(true) {
                    report.ask::<()>("lane: carries commits of its own", Err(super::empty_lane(&tip, &base, &lane)));
                    return report.ended("the lane carries no commits of its own, so there is no change to judge");
                }
                report.notes.push(format!(
                    "ALREADY ON MAIN: {tracking} holds this lane's change, so a land would exit 0 and push nothing"
                ));
                return report.ended("the trunk already holds this lane's change, so a land pushes nothing");
            }
            Ok(false) => {}
            Err(stop) => {
                report.refuse("lane: carries commits of its own", stop);
                return report.ended("the lane carries no commits of its own, so there is no change to judge");
            }
        }
        report.passed.push("lane: carries commits of its own".into());
        let Some(mb) = report.ask("compose: one merge base", self.sole_base(&repo, &base, &tip)) else {
            return report.ended("the lane and the trunk have no single merge base to judge the change from");
        };
        let guard = "lane-base: nothing the trunk landed is deleted";
        match self.deletes_landed(&repo, where_, &base, &tip, &mb) {
            Ok(None) => report.passed.push(guard.into()),
            Ok(Some(why)) => {
                report.unread.push(guard.into());
                report.not_run(guard, why);
            }
            Err(stop) => report.refuse(guard, stop),
        }
        let top = checkout_root(where_).unwrap_or_else(|| where_.to_owned());
        if top.join(SCALE_BAR).is_file() {
            match self.diff_names(where_, &mb, &tip, "compose") {
                Ok(names) => {
                    let changed: HashSet<String> = names.into_iter().collect();
                    report.ask("pin: scale-bar digests", check_guards::check_pin_stale(&top, &changed));
                }
                Err(stop) => {
                    // An unread diff is not an empty one: the pin is named unread, never passed on no changed paths.
                    report.unread.push("pin: scale-bar digests".into());
                    report.not_run("pin: scale-bar digests", format!("the lane's changed paths did not read ({}), so the pin was not judged", stop.why));
                }
            }
        } else {
            report.not_run("pin: scale-bar digests", format!("this tree has no {SCALE_BAR}, so no pin is asked"));
        }
        match check_guards::check_lease(where_, &top, &lane, &mb, &tip, self.claims_file(), s.git_timeout) {
            LeaseOutcome::Pass => report.passed.push("lease".into()),
            LeaseOutcome::Unknown(why) => {
                report.unread.push("lease".into());
                report.not_run("lease", format!("the lease record did not read ({why}); the land says so and does not refuse on it"));
            }
            LeaseOutcome::Refuse(stop) => report.refuse("lease", stop),
        }
        let (refused, notes) = self.held(&repo, &tip, &base, &remote);
        if let Some(why) = refused {
            report.refuse("held", Stop::new("held", why));
        } else if !notes.is_empty() {
            report.not_run(
                "held",
                format!("NOT CHECKED against every held ref; the land says so and does not refuse on it: {}", notes.join(" | ")),
            );
        } else {
            report.passed.push("held".into());
        }
        // The hook's rung is this service's push's test, and a checkout that carries its own land queue door is never
        // pushed by this service: `fleet land --apply` there runs the door (duty.rs door_exec), whose gate tests the
        // composed merge before its driver pushes main. Judging its hook named a cure that changes nothing (12-14,
        // seat-a #fab c71666b7: the leak profile's pre-push carries no trunk rung by design, hooks.rs).
        let hook_guard = "lane: the push hook runs the test rung";
        if let Some((_, door)) = self.queue_door_of(where_) {
            report.not_run(
                hook_guard,
                format!("this checkout lands through its own queue door {door} ({QUEUE_DOOR_KEY}): `fleet land --apply` here runs `{door} --queue HEAD`, whose gate tests the composed merge before its driver pushes main, so no push of this service's, and no hook rung, is the land's test"),
            );
        } else {
            // A project whose proof is its trusted `land.gate_cmd` runs that gate before its push (lander.rs), so the
            // pre-push hook rung is neither owed nor asked: the dry run and the apply refuse no missing hook there.
            match super::repogate::policy(&top, &self.fleet_home, &self.fab_home) {
                Ok(Some(pol)) => report.not_run(
                    hook_guard,
                    format!("this project's proof is its trusted land.gate_cmd (project {}), which the land runs before its push, so no pre-push hook rung is owed", pol.project),
                ),
                _ => match super::runs_tests(where_) {
                    Some(missing) => report.refuse(hook_guard, no_test_rung(&missing, &super::project_root(where_))),
                    None => report.passed.push(hook_guard.into()),
                },
            }
        }
        let Some(expected) = report.ask("compose: the prospective merge", self.prospective_tree(&repo, where_, &base, &tip)) else {
            report.notes.push("the push hook's rungs were asked of the lane tip over its merge base, since the merge does not compose".into());
            report.ended("the merge does not compose, so there is no composed tree to judge");
            return self.judge_push(report, &repo, where_, &top, &remote, &branch, &mb, &tip);
        };
        let mut head = tip.clone();
        if !repo.is_ancestor(&base, &tip, s.walk_max, s.clock_skew).unwrap_or(false) {
            let ran = git::run(
                where_,
                &["commit-tree", &expected, "-p", &tip, "-p", &base, "-m", "fleet land check: prospective merge"],
                s.git_timeout,
                &COMPOSE_ENV,
            );
            head = git::py_strip(&ran.out).to_owned();
            if !ran.ok() || head.is_empty() {
                return report.ended(format!("the prospective merge commit did not build ({})", ran.said(s.said_chars)));
            }
        }
        report.facts.insert("head".into(), json!(head));
        let mut row = Map::new();
        report.ask("compose: the composed tree", self.verify_composed(&repo, &base, &head, &mut row, Some(&expected), where_));
        let mem_path = self.state_dir(&super::project_root(where_)).join("revert-memory.json");
        if std::env::var_os("FLEET_JUDGE_PUBLIC_KEY").is_some_and(|v| !v.is_empty()) {
            report.ask("revert memory: the prospective tree", check_guards::check_reverted_tree(&repo, &mem_path, &expected));
        } else {
            report.not_run(
                "revert memory: the prospective tree",
                "no Judge key is configured (FLEET_JUDGE_PUBLIC_KEY), so the land does not ask it either",
            );
        }
        if let Some(convicting) = report.ask(
            "revert memory: convicting tests",
            check_guards::check_convicting_tests(where_, &mem_path, &base, &head, s.git_timeout),
        ) {
            if !convicting.is_empty() {
                report.not_run(
                    &format!("revert memory: convicting tests {}", convicting.join(" ")),
                    "they need a test run on a fab node; the land runs them on the composed tree before the push",
                );
            }
        }
        if RECEIPT_ENV.iter().any(|k| std::env::var_os(k).is_some_and(|v| !v.is_empty())) {
            let merge_tree = row.get("merge_tree").and_then(Value::as_str).unwrap_or(&expected);
            report.ask("receipts", check_guards::check_receipts(where_, &base, &head, merge_tree, s.git_timeout));
        } else {
            report.not_run(
                "receipts",
                format!("no Judge or review receipt or key is configured ({}), so the land asks none either", RECEIPT_ENV.join(", ")),
            );
        }
        self.judge_push(report, &repo, where_, &top, &remote, &branch, &base, &head);
    }

    /// gen3 landcheck.py _judge_push: the pre-push export leg's applicability check, then the push hook's decidable rungs
    /// asked of `head` over `base`, then the export check's verdict when applicable.
    #[allow(clippy::too_many_arguments)]
    fn judge_push(&self, report: &mut Report, repo: &git::Repo, where_: &Path, top: &Path, remote: &str, branch: &str, base: &str, head: &str) {
        let s = self.settings();
        let export_guard = "pre-push export check";
        let run_export = if branch != "main" || !(top.join(EXPORT).is_file() && top.join(EXPORT_MANIFEST).is_file()) {
            report.not_run(export_guard, format!("the pre-push leg asks it only of a push to main from a tree holding {EXPORT} and {EXPORT_MANIFEST}"));
            false
        } else {
            true
        };
        report.ask(
            "push-land",
            check_guards::check_push_land(self, repo, where_, head, base, remote, s.walk_max, s.range_merges_max, s.clock_skew, s.git_timeout),
        );
        match check_guards::check_declared_gate(repo, head, s.git_timeout) {
            Ok(note) => {
                report.passed.push("push-tests declared gate".into());
                if let Some(n) = note {
                    report.notes.push(n);
                }
            }
            Err(stop) => report.refuse("push-tests declared gate", stop),
        }
        match check_guards::check_catalog_preflight(repo, where_, base, head, &self.fab_home, s.git_timeout) {
            PreflightOutcome::Pass => report.passed.push("push-tests catalog preflight".into()),
            PreflightOutcome::NotRun(why) => report.not_run("push-tests catalog preflight", why),
            PreflightOutcome::Refuse(stop) => report.refuse("push-tests catalog preflight", stop),
        }
        if let Some(sel) = report.ask("push-tests selection", check_guards::check_selection(top, base, head, &self.fleet_home, &self.fab_home, s.git_timeout)) {
            report.selected = Some(json!({"guards": sel.guards, "modules": sel.modules, "touched": sel.touched}));
            if sel.modules.is_empty() {
                report.not_run("push-tests tests", "the selection named no module for this diff, so the rung runs none");
            } else {
                let guard_list = if sel.guards.is_empty() { "none".to_owned() } else { sel.guards.join(" ") };
                report.not_run(
                    &format!("push-tests: {} selected module(s), {} of them guards or tree audits ({guard_list})", sel.modules.len(), sel.guards.len()),
                    format!("they need a test run on a fab node, where the land runs them; to run them first: fab test --repo {}", where_.display()),
                );
            }
        }
        if run_export {
            match check_guards::check_export(top, base, head, &self.fleet_home, &self.fab_home, s.git_timeout) {
                Ok(None) => report.passed.push(export_guard.into()),
                Ok(Some(why)) => report.not_run(export_guard, why),
                Err(stop) => report.refuse(export_guard, stop),
            }
        }
    }

    /// gen3 lander.py sole_base: the single merge base of the trunk and the tip, else the compose step's refusal.
    pub(super) fn sole_base(&self, repo: &git::Repo, base: &str, tip: &str) -> Result<String, Stop> {
        let bases = repo.merge_bases(base, tip, self.settings().walk_max).map_err(|e| Stop::new("compose", e))?;
        match bases.as_slice() {
            [one] => Ok(one.clone()),
            [] => Err(Stop::new(
                "compose",
                format!("git merge-base {} {} failed: git exited 1 and printed nothing", short(base), short(tip)),
            )),
            many => Err(Stop::new(
                "compose",
                format!(
                    "the lane {} and {} have {} merge-bases ({}); merge the trunk into the lane first so its delta has one unambiguous base",
                    short(tip),
                    short(base),
                    many.len(),
                    many.iter().take(4).map(|b| short(b)).collect::<Vec<_>>().join(", ")
                ),
            )),
        }
    }

    /// gen3 landcheck.py _deletes_landed: refuse when merging the lane would revert a change the trunk made since the merge
    /// base, on a path the lane's own commits touched and set back to the base's blob while the trunk's differs.
    /// Ok(Some(why)) when a path it would have to read cannot be named exactly: the guard is then not run, never passed.
    fn deletes_landed(&self, repo: &git::Repo, where_: &Path, trunk: &str, tip: &str, mb: &str) -> Result<Option<String>, Stop> {
        let s = self.settings();
        // Raw (-z) names: a path git would quote in its display form (a non-ASCII or control byte) is looked up as it is,
        // so the blob read below names the real path, never git's quoted spelling.
        let names = |args: &[&str], what: &str| -> Result<Vec<String>, Stop> {
            let ran = git::run(where_, args, s.git_timeout, &[]);
            if !ran.ok() {
                return Err(Stop::new("lane-base", format!("git {what} failed: {}", ran.said(s.said_chars))));
            }
            Ok(ran.out.split('\0').filter(|p| !p.is_empty()).map(str::to_owned).collect())
        };
        let mut lane_touched = names(&["diff", "-z", "--name-only", "--no-renames", mb, tip], "diff --name-only")?;
        for name in names(&["log", "-z", "--name-only", "--no-renames", "--format=", &format!("{mb}..{tip}")], "log --name-only")? {
            if !lane_touched.contains(&name) {
                lane_touched.push(name);
            }
        }
        let trunk_changed = names(&["diff", "-z", "--name-only", "--no-renames", mb, trunk], "diff --name-only")?;
        // A path this scan cannot name exactly is never read as clean: git's output reaches it decoded (bytes that are not
        // UTF-8 come back replaced), and the helper's line protocol cannot carry a newline or carriage return.
        let (unread, both): (Vec<&String>, Vec<&String>) = trunk_changed
            .iter()
            .filter(|p| lane_touched.contains(p))
            .partition(|p| p.contains(['\n', '\r', '\u{FFFD}']));
        let unread = (!unread.is_empty()).then(|| {
            format!(
                "NOT CHECKED: {} path(s) the lane and the trunk both changed cannot be read exactly here (a newline or carriage return in the name, or bytes that are not UTF-8), so whether merging this lane reverts the trunk's change to them is UNKNOWN: {}",
                unread.len(),
                unread.iter().take(6).map(|p| format!("{p:?}")).collect::<Vec<_>>().join(", ")
            )
        });
        let blob = |commit: &str, path: &str| repo.info(&format!("{commit}:{path}")).ok().flatten().map(|(oid, _)| oid);
        let reverted: Vec<&String> = both
            .into_iter()
            .filter(|p| match (blob(tip, p), blob(mb, p), blob(trunk, p)) {
                (Some(lane), Some(base), Some(trunk)) => lane == base && trunk != base,
                _ => false,
            })
            .collect();
        // A readable revert refuses whatever else could not be read; only a scan that found none is UNKNOWN for the rest.
        if reverted.is_empty() {
            return Ok(unread);
        }
        let n = reverted.len();
        let mut named = reverted.iter().take(6).map(|p| p.as_str()).collect::<Vec<_>>().join(", ");
        if n > 6 {
            named.push_str(&format!(" and {} more", n - 6));
        }
        Err(Stop::new(
            "lane-base",
            format!(
                "merging this lane would REVERT {n} file{} the trunk changed since the merge base ({named}): the lane's tree holds the old content. Rebase or re-merge the lane onto {trunk} so the trunk's changes survive, then land again",
                if n == 1 { "" } else { "s" }
            ),
        ))
    }

    /// gen3 land/pushhook/landmerge.py `main`, for one push that moves the trunk from `base` to `head`: held history first
    /// (`held`), then the trunk work the push drops (check_guards.rs `push_land_losses`, the question `fleet land check`
    /// asks). (the refusal's detail, the NOT CHECKED notes); a read that fails is a refusal, never a pass.
    pub fn push_land_verdict(&self, where_: &Path, head: &str, base: &str, remote: &str) -> (Option<String>, Vec<String>) {
        let s = self.settings();
        let repo = git::Repo::new(where_);
        let (held, notes) = self.held(&repo, head, base, remote);
        if held.is_some() {
            return (held, notes);
        }
        let losses = check_guards::push_land_losses(&repo, where_, head, base, s.walk_max, s.range_merges_max, s.clock_skew, s.git_timeout);
        let detail = losses.err().map(|stop| stop.why.strip_prefix("[fab push-land] REFUSED: ").unwrap_or(&stop.why).to_owned());
        (detail, notes)
    }

    /// gen3 land/pushhook/heldrefs.py held: (refusal, NOT CHECKED notes) for `tip` against the `land.held_refs` refs `trunk`
    /// does not hold. Read through the repository's helpers: no git process per held ref.
    pub(super) fn held(&self, repo: &git::Repo, tip: &str, trunk: &str, remote: &str) -> (Option<String>, Vec<String>) {
        let s = self.settings();
        let mut notes = Vec::new();
        for name in &s.held_refs {
            let candidates = if name.starts_with("refs/") || remote.is_empty() || remote.contains(['/', ':']) {
                vec![name.clone()]
            } else {
                vec![format!("refs/remotes/{remote}/{name}"), name.clone()]
            };
            let mut found = None;
            let mut said = String::new();
            for candidate in &candidates {
                match repo.resolve_commit(candidate) {
                    Ok(Some(oid)) => {
                        found = Some(oid);
                        break;
                    }
                    Ok(None) => {}
                    Err(e) => said = e,
                }
            }
            let Some(held) = found else {
                notes.push(format!(
                    "held ref {name} not found here ({}), so whether this tip carries its history is NOT CHECKED; a held ref that does not resolve never blocks (setting land.held_refs)",
                    if said.is_empty() { "no such ref" } else { &said }
                ));
                continue;
            };
            let base = match repo.merge_bases(tip, &held, s.walk_max) {
                Ok(bases) => match bases.into_iter().next() {
                    Some(b) => b,
                    None => continue,
                },
                Err(e) => {
                    notes.push(format!(
                        "held ref {name} not found here ({e}), so whether this tip carries its history is NOT CHECKED; a held ref that does not resolve never blocks (setting land.held_refs)"
                    ));
                    continue;
                }
            };
            match repo.is_ancestor(&base, trunk, s.walk_max, s.clock_skew) {
                Ok(true) => continue,
                Ok(false) => {}
                Err(e) => {
                    notes.push(format!(
                        "held ref {name}: whether {} is on main did not read ({e}), so this tip is NOT CHECKED against it; a read that fails never blocks (setting land.held_refs)",
                        short(&base)
                    ));
                    continue;
                }
            }
            let why = self.held_because();
            return (
                Some(format!(
                    "this tip {} shares history with held ref {name} (commit {} is on it and not on main), and land.held_refs holds that history{}: this history enters main only through its pull; push your lane tip and hand it to the branch's owner. The owner lifts the hold with `fab settings revert land.held_refs --because TEXT`, or drops one ref with `fab settings set land.held_refs REFS... --because TEXT`",
                    short(tip),
                    short(&base),
                    if why.is_empty() { " (the settings ledger gives no reason)".to_owned() } else { format!(" because: {why}") }
                )),
                notes,
            );
        }
        (None, notes)
    }

    /// gen3 heldrefs.py _because: the --because of the write that set land.held_refs, from the fab home's settings ledger.
    fn held_because(&self) -> String {
        // fail-open-allow: gen3 heldrefs._because; a ledger that is absent or does not read gives no reason, and only the refusal's words change (the hold itself is decided before this read)
        let Ok(file) = std::fs::File::open(self.fab_home.join("_global").join("settings-changes.jsonl")) else { return String::new() };
        let mut why = String::new();
        // The ledger a line at a time (fleetd_infra::lines), never whole; a line that does not read gives no reason, as a
        // whole read that did not read gave none.
        for line in fleetd_infra::lines::Lines::new(file, 0).text() {
            let Ok(line) = line else { return String::new() };
            if !line.contains("land.held_refs") {
                continue;
            }
            let line = line.as_str();
            let Ok(row) = serde_json::from_str::<Value>(line) else { continue };
            if row.get("key").and_then(Value::as_str) != Some("land.held_refs") {
                continue;
            }
            why = if row.get("action").and_then(Value::as_str) == Some("set") {
                match row.get("why") {
                    Some(Value::String(w)) => w.trim().to_owned(),
                    Some(Value::Null) | None => String::new(),
                    Some(other) => other.to_string().trim().to_owned(),
                }
            } else {
                String::new()
            };
        }
        why
    }
}

/// gen3 landcheck.py render: the would-refuse lines first, then each guard that passed, each one skipped and why, what this
/// lane did not get run, and the land-time guards no check can run.
fn render(report: &Report, skipped: &[&str], wall: f64, show_all: bool) -> String {
    let mut out = Vec::new();
    let head = report.fact("head");
    let tip = report.fact("tip");
    let synthetic = head.is_some_and(|h| Some(h) != tip);
    let unknown = |n: usize, what: &str| format!("UNKNOWN: {n} of {} guard(s) {what}, so this is no pass", GUARDS.len());
    let mut why_unknown = Vec::new();
    if !skipped.is_empty() {
        why_unknown.push(unknown(skipped.len(), "skipped"));
    }
    if !report.unread.is_empty() {
        why_unknown.push(unknown(report.unread.len(), "could not read all they judge"));
    }
    let verdict = match (report.refusals.len(), why_unknown.is_empty()) {
        (0, true) => "none would refuse".to_owned(),
        (0, false) => why_unknown.join("; "),
        (n, true) => format!("{n} WOULD REFUSE"),
        (n, false) => format!("{n} WOULD REFUSE, and {}", why_unknown.join("; ")),
    };
    out.push(format!(
        "fleet land check: {} {} over {} {}{}, {} guard(s) ran in {:.1} s: {verdict}",
        report.fact("lane").filter(|s| !s.is_empty()).unwrap_or("?"),
        tip.map(short).unwrap_or("?"),
        report.fact("trunk").filter(|s| !s.is_empty()).unwrap_or("the trunk"),
        report.fact("base").map(short).unwrap_or("?"),
        if synthetic { format!(" (as last fetched; synthetic merge {})", short(head.unwrap_or(""))) } else { " (as last fetched)".into() },
        report.passed.len() + report.refusals.len(),
        wall
    ));
    for (n, row) in report.refusals.iter().enumerate() {
        let mut said = row.said.lines();
        out.push(format!("WOULD REFUSE {} ({}): {}", n + 1, row.guard, said.next().unwrap_or("")));
        out.extend(said.map(|l| format!("    {l}")));
        if let Some(cure) = row.cure.as_deref().filter(|c| !c.is_empty()) {
            out.push(format!("    cure: {cure}"));
        }
    }
    out.push(format!(
        "passed ({}): {}",
        report.passed.len(),
        if report.passed.is_empty() { "none".to_owned() } else { report.passed.join("; ") }
    ));
    if !skipped.is_empty() {
        out.push(format!(
            "skipped ({}), {}: {}",
            skipped.len(),
            report.skipped_why.as_deref().unwrap_or("an earlier step ended the check"),
            skipped.join("; ")
        ));
    }
    out.extend(report.notes.iter().map(|n| format!("note: {n}")));
    if !report.not_run.is_empty() {
        out.push("NOT RUN for this lane, so silence on these is not a pass:".into());
        out.extend(report.not_run.iter().map(|(g, w)| format!("  - {g}: {w}")));
    }
    if show_all {
        out.push("NOT RUN at land time, so silence on these is not a pass:".into());
        out.extend(NOT_RUN.iter().map(|(g, w)| format!("  - {g}: {w}")));
    } else {
        out.push(format!(
            "NOT RUN at land time ({}, so silence on these is not a pass; --all says why each): {}",
            NOT_RUN.len(),
            NOT_RUN.iter().map(|(g, _)| *g).collect::<Vec<_>>().join("; ")
        ));
    }
    out.join("\n")
}

/// gen3 landcheck.py main --json: the report as one sorted JSON line, not_run as {guard, needs}.
fn json_report(report: &Report, skipped: &[&str], verdict: &str, wall: f64) -> String {
    let mut doc = report.facts.clone();
    let lane_not_run: Vec<Value> = report.not_run.iter().map(|(g, w)| json!([g, w])).collect();
    let not_run: Vec<Value> = report
        .not_run
        .iter()
        .map(|(g, w)| (g.as_str(), w.as_str()))
        .chain(NOT_RUN.iter().copied())
        .map(|(g, w)| json!({"guard": g, "needs": w}))
        .collect();
    let refusals: Vec<Value> = report
        .refusals
        .iter()
        .map(|r| json!({"stage": r.stage, "guard": r.guard, "said": r.said, "cure": r.cure}))
        .collect();
    for (k, v) in [
        ("refusals", json!(refusals)),
        ("passed", json!(report.passed)),
        ("not_run", json!(not_run)),
        ("lane_not_run", json!(lane_not_run)),
        ("notes", json!(report.notes)),
        ("skipped", json!(skipped)),
        ("skipped_why", json!(report.skipped_why.as_deref().unwrap_or("an earlier step ended the check"))),
        ("verdict", json!(verdict)),
        ("wall_s", json!(wall)),
    ] {
        doc.insert(k.into(), v);
    }
    if !report.unread.is_empty() {
        doc.insert("unread".into(), json!(report.unread));
    }
    if let Some(selected) = &report.selected {
        doc.insert("selected".into(), selected.clone());
    }
    if report.no_trunk {
        doc.insert("no_trunk".into(), json!(true));
    }
    fleetd_infra::pyjson::dumps_value(&Value::Object(doc), None, true)
}

#[cfg(test)]
mod ledger_stream_tooth {
    //! The 12-07 memory tooth: this reader over a 64 MiB ledger whose answer is small holds at most a quarter of the file
    //! at once (the thread's heap high water, crate::teeth::PeakCounting); read whole, it held the file and more.
    use super::*;
    use crate::teeth::{peak, tooth_ledger, TOOTH_PEAK_MAX};

    fn dir() -> std::path::PathBuf {
        let d = std::env::temp_dir().join(format!("fleet-ledger-tooth-gates-held-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        d
    }

    /// One kilobyte that is no JSON row.
    fn line() -> Vec<u8> {
        format!("{}\n", "t".repeat(1023)).into_bytes()
    }

    #[test]
    fn a_64_mib_settings_ledger_reads_a_line_at_a_time() {
        let d = dir();
        let lander = Lander::new(&d.join("fleet"), &d.join("fab"));
        tooth_ledger(&d.join("fab").join("_global").join("settings-changes.jsonl"), &line()).unwrap();
        let (got, held) = peak(|| lander.held_because());
        assert_eq!(got, "");
        assert!(held < TOOTH_PEAK_MAX, "held_because held {held} bytes over a 64 MiB ledger");
        std::fs::remove_dir_all(&d).unwrap();
    }
}
