//! Push-tests lane receipts read BEFORE selection (gen3 716f72c2d023: land/pushhook/pushtests.py `lane_read`,
//! `lane_plans`, `lane_cover` and land/pushhook/selection.py `rerun_plan(..., tested_modules=...)`).
//!
//! Reading the lane's receipts before selection lets the merge rerun for receipts earned on a lane parent ride as one
//! more plan inside the node selection job, never running `select.rerun` on the hub.

use super::super::git::{self, is_oid};
use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;
use std::time::Duration;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LaneReceipt {
    pub tree: String,
    pub modules: Vec<String>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct LaneRead {
    pub by_commit: BTreeMap<String, Vec<LaneReceipt>>,
    pub bases: BTreeMap<String, String>,
    pub said: Vec<String>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RerunPlanSpec {
    pub tested_base: String,
    pub tested_head: String,
    pub pair: bool,
    pub composed: bool,
    pub tested_modules: Vec<String>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct NodeSelectionRequest {
    pub base: String,
    pub head: String,
    pub extra_plans: BTreeMap<String, RerunPlanSpec>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct NodeSelectionAnswer {
    pub selected: BTreeSet<String>,
    pub plan_reruns: BTreeMap<String, BTreeSet<String>>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PushSelectionOutcome {
    pub to_run: BTreeSet<String>,
    pub covered: BTreeMap<String, String>,
    pub covered_commit: Option<String>,
    pub hub_reruns: usize,
}

fn valid_rev(rev: &str) -> bool {
    !rev.is_empty() && !rev.starts_with('-') && !rev.bytes().any(|b| b <= 0x20 || b == 0x7f)
}

/// Read the land's lane receipts BEFORE selection (gen3 `pushtests.lane_read`).
/// Collects the pushed head's tree and each parent's tree that `base` does not hold (the lane's tip before merging main).
pub fn lane_read<F>(
    repo: &Path,
    base: &str,
    head: &str,
    head_tree: &str,
    mut covers_of: F,
) -> Result<LaneRead, String>
where
    F: FnMut(&BTreeMap<String, String>) -> (Vec<LaneReceipt>, Vec<String>),
{
    if !valid_rev(base) {
        return Err(format!("invalid base revision {base:?}"));
    }
    if !valid_rev(head) {
        return Err(format!("invalid head revision {head:?}"));
    }
    let mut trees: BTreeMap<String, String> = BTreeMap::new();
    trees.insert(head_tree.to_owned(), head.to_owned());

    let parents_ran = git::run(repo, &["rev-list", "--parents", "-n", "1", "--end-of-options", head], Duration::from_secs(60), &[]);
    if parents_ran.ok() {
        for parent in parents_ran.out.split_whitespace().skip(1) {
            if !is_oid(parent) {
                continue;
            }
            let held = git::run(repo, &["merge-base", "--is-ancestor", "--end-of-options", parent, base], Duration::from_secs(60), &[]).ok();
            if held {
                continue;
            }
            let ptree_ran = git::run(repo, &["rev-parse", "--verify", "-q", "--end-of-options", &format!("{parent}^{{tree}}")], Duration::from_secs(60), &[]);
            let ptree = git::py_strip(&ptree_ran.out).to_owned();
            if ptree_ran.ok() && is_oid(&ptree) {
                trees.entry(ptree).or_insert_with(|| parent.to_owned());
            }
        }
    }

    let (covers, said) = covers_of(&trees);
    let mut by_commit: BTreeMap<String, Vec<LaneReceipt>> = BTreeMap::new();
    for cover in covers {
        if let Some(commit) = trees.get(&cover.tree) {
            by_commit.entry(commit.clone()).or_default().push(cover);
        }
    }
    let mut bases = BTreeMap::new();
    for commit in by_commit.keys() {
        if commit != head && valid_rev(commit) {
            let mb_ran = git::run(repo, &["merge-base", "--end-of-options", commit, base], Duration::from_secs(60), &[]);
            let mb = git::py_strip(&mb_ran.out).to_owned();
            if mb_ran.ok() && is_oid(&mb) {
                bases.insert(commit.clone(), mb);
            }
        }
    }
    Ok(LaneRead { by_commit, bases, said })
}

/// Build the extra rerun plans to attach to the node selection job (gen3 `pushtests.lane_plans`).
pub fn lane_plans(got: &LaneRead) -> BTreeMap<String, RerunPlanSpec> {
    let mut plans = BTreeMap::new();
    for (commit, covers) in &got.by_commit {
        let Some(mb) = got.bases.get(commit) else { continue };
        let mods: BTreeSet<String> = covers.iter().flat_map(|c| c.modules.iter().cloned()).collect();
        plans.insert(
            commit.clone(),
            RerunPlanSpec {
                tested_base: mb.clone(),
                tested_head: commit.clone(),
                pair: true,
                composed: true,
                tested_modules: mods.into_iter().collect(),
            },
        );
    }
    plans
}

/// Plan push-tests selection with lane receipts read BEFORE the node job (gen3 716f72c2d023).
/// When the node answers a lane parent's merge rerun plan, the hub executes 0 `select.rerun` fallbacks.
pub fn plan_push_selection<R, N, H>(
    repo: &Path,
    base: &str,
    head: &str,
    read_receipts: R,
    run_node_selection: N,
    mut hub_rerun_fallback: H,
) -> Result<PushSelectionOutcome, String>
where
    R: FnMut(&BTreeMap<String, String>) -> (Vec<LaneReceipt>, Vec<String>),
    N: FnOnce(&NodeSelectionRequest) -> Result<NodeSelectionAnswer, String>,
    H: FnMut(&RerunPlanSpec) -> Result<BTreeSet<String>, String>,
{
    if !valid_rev(base) {
        return Err(format!("invalid base revision {base:?}"));
    }
    if !valid_rev(head) {
        return Err(format!("invalid head revision {head:?}"));
    }
    let tree_ran = git::run(repo, &["rev-parse", "--verify", "-q", "--end-of-options", &format!("{head}^{{tree}}")], Duration::from_secs(60), &[]);
    let head_tree = git::py_strip(&tree_ran.out).to_owned();
    if !tree_ran.ok() || !is_oid(&head_tree) {
        return Err(format!("rev-parse {head}^{{tree}} failed"));
    }

    // Step 1: read lane receipts BEFORE selection.
    let lane_got = lane_read(repo, base, head, &head_tree, read_receipts)?;
    let extra_plans = lane_plans(&lane_got);

    // Step 2: run selection on the node carrying the lane rerun plans.
    let req = NodeSelectionRequest {
        base: base.to_owned(),
        head: head.to_owned(),
        extra_plans: extra_plans.clone(),
    };
    let answer = run_node_selection(&req)?;

    // Step 3: apply lane coverage using the node's answered plans (falling back to hub only if node gave no answer).
    if lane_got.by_commit.is_empty() {
        return Ok(PushSelectionOutcome {
            to_run: answer.selected,
            covered: BTreeMap::new(),
            covered_commit: None,
            hub_reruns: 0,
        });
    }

    let mut hub_reruns = 0usize;
    let mut best_commit: Option<String> = None;
    let mut best_covered: BTreeMap<String, String> = BTreeMap::new();

    // Pushed head's own tree receipts first; otherwise the lane parent covering the most selected modules.
    if let Some(covers) = lane_got.by_commit.get(head) {
        for cover in covers {
            for m in &cover.modules {
                if answer.selected.contains(m) {
                    best_covered.insert(m.clone(), head.to_owned());
                }
            }
        }
        if !best_covered.is_empty() {
            best_commit = Some(head.to_owned());
        }
    }

    if best_commit.is_none() {
        for (commit, plan) in &extra_plans {
            let reruns = if let Some(node_reruns) = answer.plan_reruns.get(commit) {
                node_reruns.clone()
            } else {
                hub_reruns += 1;
                hub_rerun_fallback(plan)?
            };
            let mut candidate = BTreeMap::new();
            for m in &plan.tested_modules {
                if answer.selected.contains(m) && !reruns.contains(m) {
                    candidate.insert(m.clone(), commit.clone());
                }
            }
            if candidate.len() > best_covered.len() {
                best_covered = candidate;
                best_commit = Some(commit.clone());
            }
        }
    }

    let to_run = answer
        .selected
        .into_iter()
        .filter(|m| !best_covered.contains_key(m))
        .collect();

    Ok(PushSelectionOutcome {
        to_run,
        covered: best_covered,
        covered_commit: best_commit,
        hub_reruns,
    })
}

#[cfg(test)]
mod hardening_w3_tests {
    use super::*;
    use std::process::Command;

    #[test]
    fn lane_read_refuses_leading_dash_head_option_injection() {
        let dir = std::env::temp_dir().join(format!(
            "fleetd-gates-selection-optinj-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        let repo = dir.join("repo");
        std::fs::create_dir_all(&repo).expect("create repo dir");
        let git = |args: &[&str]| -> String {
            let out = Command::new("git")
                .env("GIT_CONFIG_GLOBAL", "/dev/null")
                .env("GIT_CONFIG_NOSYSTEM", "1")
                .args(["-c", "user.name=test", "-c", "user.email=test@example.invalid"])
                .arg("-C")
                .arg(&repo)
                .args(args)
                .output()
                .expect("spawn git");
            assert!(out.status.success(), "git {args:?} failed: {}", String::from_utf8_lossy(&out.stderr));
            String::from_utf8_lossy(&out.stdout).trim().to_owned()
        };
        git(&["init", "-q", "-b", "main"]);
        std::fs::write(repo.join("a.txt"), "hello\n").expect("write file");
        git(&["add", "a.txt"]);
        git(&["commit", "-qm", "init"]);
        let head = git(&["rev-parse", "HEAD"]);
        let tree = git(&["rev-parse", "HEAD^{tree}"]);

        let res = lane_read(&repo, &head, "--all", &tree, |_| (Vec::new(), Vec::new()));
        let _ = std::fs::remove_dir_all(&dir);
        assert!(res.is_err(), "lane_read accepted --all option injection as head: {res:?}");
    }
}
