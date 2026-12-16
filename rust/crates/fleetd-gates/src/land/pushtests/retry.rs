//! Gen3 fd5dd442d7f7: a refused run is never a pass. Only its clean individual units
//! may stand, on this same change, with the audit and all reds running again.

use super::super::lander::{common_gitdir, realpath, train_root};
use super::{git, homes, job, repogate, select, Push, RungSettings, Said, Unit};
use crate::gate_reuse::PINNED_GIT;
use fleetd_infra::crypto::{random_bytes, sha256_hex};
use fleetd_infra::fs::{read_no_follow, replace_atomic, LockGuard, ReplaceOptions};
use serde_json::{json, Map, Value};
use std::collections::BTreeSet;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

const CANDIDATES: usize = 8; // Gen3 PARTIAL_CANDIDATES, newest first
const MAX_BYTES: u64 = 1 << 20;
const BOUND: Duration = Duration::from_secs(10);
const PRIVATE: ReplaceOptions = ReplaceOptions { mode: 0o600 };

/// gen3 `72da20ceeb6b` `VERDICTS`: directory inside the project's canonical git common dir holding MAC'd verdicts.
pub const VERDICTS_DIR: &str = "fleet-push-verdicts";
/// gen3 `VERDICT_BYTES`: max byte size of one stored verdict JSON file.
pub const VERDICT_BYTES: u64 = 1 << 20;
/// gen3 `72da20ceeb6b` `CARRY_TIMEOUT_S`: bound for a local object fetch between a clone and the project's verdict store.
pub const CARRY_TIMEOUT_S: u64 = 120;

/// gen3 `land/reads.py::project_gitdir` (`72da20ceeb6b`): the git common dir of `root`'s registered project checkout
/// (`lander::train_root`), or `None` when none reads.
pub fn project_gitdir(root: &Path, fleet_home: &Path) -> Option<PathBuf> {
    let common = common_gitdir(&train_root(root, fleet_home))?;
    common.is_absolute().then(|| realpath(&common))
}

/// gen3 `72da20ceeb6b` (`pushtests.py::_verdict_store` + `_verdict_dir`): resolve the single per-project verdict
/// store directory `<common_gitdir(train_root(root, fleet_home))>/fleet-push-verdicts`, falling back to `root`'s
/// own common gitdir when no registered project matches.
pub fn verdict_store(root: &Path, fleet_home: &Path) -> Option<PathBuf> {
    let store = project_gitdir(root, fleet_home)
        .or_else(|| common_gitdir(root).filter(|p| p.is_absolute()).map(|p| realpath(&p)))?;
    Some(store.join(VERDICTS_DIR))
}

/// gen3 `72da20ceeb6b` (`pushtests.py::_carry`): carry exact commit `shas` (no refs, no `FETCH_HEAD`) between
/// `root`'s own object store and the project's canonical verdict store repository (`into_store=true` on keep,
/// `into_store=false` when reading a verdict kept by another clone). Returns true when nothing was needed or
/// the local fetch succeeded.
pub fn carry_commits(root: &Path, fleet_home: &Path, shas: &[&str], into_store: bool) -> bool {
    let Some(own) = common_gitdir(root).filter(|p| p.is_absolute()).map(|p| realpath(&p)) else {
        return false;
    };
    let store = project_gitdir(root, fleet_home).unwrap_or_else(|| own.clone());
    if store == own {
        return true;
    }
    let valid: Vec<&str> = shas.iter().copied().filter(|s| git::is_oid(s)).collect();
    if valid.is_empty() {
        return true;
    }
    let (dst, src) = if into_store { (&store, &own) } else { (&own, &store) };
    let src_str = src.to_string_lossy().into_owned();
    let mut args: Vec<&str> = vec![
        "-c",
        "protocol.allow=never",
        "-c",
        "protocol.file.allow=always",
        "fetch",
        "-q",
        "--no-write-fetch-head",
        "--no-tags",
        "--no-recurse-submodules",
        "--no-auto-maintenance",
        "--refmap=",
        "--",
        &src_str,
    ];
    args.extend(valid);
    git::run(dst, &args, Duration::from_secs(CARRY_TIMEOUT_S), &PINNED_GIT).ok()
}

/// Authenticated kept verdict stored in `verdict_store(root, fleet_home)/<head>.json`
/// (gen3 `72da20ceeb6b`, `d2a23fbd3dc3`, `d8b05d71d349`).
#[derive(Clone, Debug, PartialEq)]
pub struct StoredVerdict {
    pub base: String,
    pub head: String,
    pub base_tree: String,
    pub tree: String,
    pub verdict: String,
    pub reds: Vec<String>,
    pub moved: bool,
    pub at: f64,
    pub modules: Vec<String>,
    pub ran: Vec<String>,
    pub destination: String,
    pub trunk_ref: String,
    pub entry: String,
    pub policy: String,
}

/// Write an authenticated MAC'd verdict to the project's shared verdict store and carry its
/// `(base, head)` commits into the project's store repo (gen3 `72da20ceeb6b` `keep_verdict`).
pub fn keep_verdict(
    root: &Path,
    fleet_home: &Path,
    fab_home: &Path,
    v: &StoredVerdict,
) -> Result<PathBuf, String> {
    if !git::is_oid(&v.base) || !git::is_oid(&v.head) {
        return Err("verdict base and head must be full object ids".to_owned());
    }
    let folder = verdict_store(root, fleet_home).ok_or_else(|| "verdict store unavailable".to_owned())?;
    let key = repogate::host_verdict_key(fab_home)?;
    let mut doc = Map::new();
    doc.insert("base".into(), json!(v.base));
    doc.insert("head".into(), json!(v.head));
    doc.insert("base_tree".into(), json!(v.base_tree));
    doc.insert("tree".into(), json!(v.tree));
    doc.insert("verdict".into(), json!(v.verdict));
    doc.insert("reds".into(), json!(v.reds));
    doc.insert("moved".into(), json!(v.moved));
    doc.insert("at".into(), json!(v.at));
    doc.insert("modules".into(), json!(v.modules));
    doc.insert("ran".into(), json!(v.ran));
    doc.insert("destination".into(), json!(v.destination));
    doc.insert("trunk_ref".into(), json!(v.trunk_ref));
    doc.insert("entry".into(), json!(v.entry));
    doc.insert("policy".into(), json!(v.policy));
    let mac = repogate::receipt_mac(&key, &doc);
    doc.insert("mac".into(), json!(mac));
    let bytes = serde_json::to_vec(&Value::Object(doc)).map_err(|e| e.to_string())?;
    if bytes.len() as u64 > VERDICT_BYTES {
        return Err("verdict exceeds size cap".to_owned());
    }
    std::fs::create_dir_all(&folder).map_err(|e| format!("mkdir {}: {e}", folder.display()))?;
    // Carry the two commits it names to the project's store so another clone's rung can read their trees.
    let _ = carry_commits(root, fleet_home, &[&v.base, &v.head], true);
    let path = folder.join(format!("{}.json", v.head));
    replace_atomic(&path, &bytes, PRIVATE).map_err(|e| format!("write {}: {e}", path.display()))?;
    Ok(path)
}

/// Authenticate a stored verdict `<sha>.json` from the project's shared verdict store, carrying any
/// missing commits from the canonical store repo ONLY after MAC, policy, and age verify (gen3
/// `72da20ceeb6b` + `d8b05d71d349` `_check_verdict`).
#[allow(clippy::too_many_arguments)]
pub fn check_verdict(
    root: &Path,
    fleet_home: &Path,
    fab_home: &Path,
    destination: &str,
    trunk_ref: &str,
    entry: &str,
    policy: &str,
    max_age_s: u64,
    now: f64,
    sha: &str,
) -> Option<StoredVerdict> {
    if !git::is_oid(sha) {
        return None;
    }
    let folder = verdict_store(root, fleet_home)?;
    let path = folder.join(format!("{sha}.json"));
    // fail-open-allow: a missing, unreadable, or tampered verdict grants no coverage and falls back to running tests.
    let (raw, cut) = read_no_follow(&path, VERDICT_BYTES, false).ok()?;
    if cut {
        return None;
    }
    let Value::Object(doc) = serde_json::from_slice::<Value>(&raw).ok()? else {
        return None;
    };
    let key = repogate::host_verdict_key(fab_home).ok()?;
    let mac = doc.get("mac").and_then(Value::as_str)?;
    let want = repogate::receipt_mac(&key, &doc);
    if !repogate::constant_time_eq(mac.as_bytes(), want.as_bytes()) {
        return None;
    }
    let get_str = |k: &str| doc.get(k).and_then(Value::as_str).map(str::to_owned);
    let get_vec = |k: &str| {
        doc.get(k)
            .and_then(Value::as_array)
            .map(|a| a.iter().filter_map(|v| v.as_str().map(str::to_owned)).collect::<Vec<_>>())
            .unwrap_or_default()
    };
    let base = get_str("base")?;
    let head = get_str("head")?;
    let base_tree = get_str("base_tree")?;
    let tree = get_str("tree")?;
    let verdict = get_str("verdict")?;
    let doc_dest = get_str("destination")?;
    let doc_ref = get_str("trunk_ref")?;
    let doc_entry = get_str("entry")?;
    let doc_policy = get_str("policy")?;
    let at = doc.get("at").and_then(Value::as_f64)?;
    let moved = doc.get("moved").and_then(Value::as_bool).unwrap_or(false);
    if head != sha
        || doc_dest != destination
        || doc_ref != trunk_ref
        || doc_entry != entry
        || doc_policy != policy
        || !at.is_finite()
        || now < at
        || (now - at) > max_age_s as f64
    {
        return None;
    }
    // Carry missing commits out of the project's canonical store only after authentication passed.
    let mut missing = Vec::new();
    for oid in [base.as_str(), head.as_str()] {
        if !git::run(root, &["cat-file", "-e", &format!("{oid}^{{commit}}")], BOUND, &PINNED_GIT).ok() {
            missing.push(oid);
        }
    }
    if !missing.is_empty() {
        let _ = carry_commits(root, fleet_home, &missing, false);
    }
    for (oid, want_tree) in [(&base, &base_tree), (&head, &tree)] {
        let got = git::run(root, &["rev-parse", "--verify", "-q", &format!("{oid}^{{tree}}")], BOUND, &PINNED_GIT);
        if !got.ok() || git::py_strip(&got.out) != want_tree {
            return None;
        }
    }
    Some(StoredVerdict {
        base,
        head,
        base_tree,
        tree,
        verdict,
        reds: get_vec("reds"),
        moved,
        at,
        modules: get_vec("modules"),
        ran: get_vec("ran"),
        destination: doc_dest,
        trunk_ref: doc_ref,
        entry: doc_entry,
        policy: doc_policy,
    })
}

/// True iff `git merge-tree --write-tree <theirs_head> <base>` succeeds cleanly and produces
/// the exact tree of `push_head` (gen3 `pushtests.py::clean_merge`).
pub fn clean_merge(root: &Path, theirs_head: &str, base: &str, push_head: &str) -> bool {
    if !git::is_oid(theirs_head) || !git::is_oid(base) || !git::is_oid(push_head) {
        return false;
    }
    let push_tree = git::run(root, &["rev-parse", "--verify", "-q", &format!("{push_head}^{{tree}}")], BOUND, &PINNED_GIT);
    if !push_tree.ok() {
        return false;
    }
    let merged = git::run(root, &["merge-tree", "--write-tree", theirs_head, base], BOUND, &PINNED_GIT);
    if !merged.ok() {
        return false;
    }
    let first = merged.out.lines().next().map(git::py_strip).unwrap_or("");
    first == git::py_strip(&push_tree.out)
}

/// gen3 `d2a23fbd3dc3` + `d8b05d71d349` (`pushtests.py::_sibling_verdicts`): discover up to `limit`
/// authenticated sibling proofs from the project's shared verdict store.
/// Resolves candidate parents in `root` first via `git rev-list --no-walk --parents --ignore-missing`,
/// then resolves missing SHAs in the shared verdict store's parent repo (`dirname(folder)`) before
/// authenticating and importing objects via `check_verdict`. Stale cache files whose objects exist in
/// neither repo are ignored without discarding valid siblings.
#[allow(clippy::too_many_arguments)]
pub fn sibling_verdicts(
    root: &Path,
    fleet_home: &Path,
    fab_home: &Path,
    destination: &str,
    trunk_ref: &str,
    base: &str,
    head: &str,
    policy: &str,
    entry: &str,
    max_age_s: u64,
    now: f64,
    limit: usize,
    original: Option<&StoredVerdict>,
) -> Vec<StoredVerdict> {
    if limit == 0 || !git::is_oid(base) || !git::is_oid(head) {
        return Vec::new();
    }
    let rev = git::run(root, &["rev-list", "--parents", "-n", "1", "--end-of-options", head], BOUND, &PINNED_GIT);
    if !rev.ok() {
        return Vec::new();
    }
    let words: Vec<&str> = rev.out.split_whitespace().collect();
    if words.len() < 3 {
        return Vec::new();
    }
    let mut lanes: BTreeSet<String> = words[1..].iter().map(|s| (*s).to_owned()).collect();
    lanes.remove(base);
    if lanes.is_empty() {
        return Vec::new();
    }
    let mut excluded = BTreeSet::new();
    excluded.insert(head.to_owned());
    if let Some(orig) = original {
        excluded.insert(orig.head.clone());
        lanes.remove(&orig.head);
    }
    let Some(folder) = verdict_store(root, fleet_home) else {
        return Vec::new();
    };
    let Ok(entries) = std::fs::read_dir(&folder) else {
        return Vec::new();
    };
    let mut found = Vec::new();
    for entry_res in entries.flatten() {
        let name = entry_res.file_name().to_string_lossy().into_owned();
        let Some(sha) = name.strip_suffix(".json") else { continue };
        if excluded.contains(sha) || !git::is_oid(sha) {
            continue;
        }
        found.push(sha.to_owned());
    }
    if found.is_empty() {
        return Vec::new();
    }
    found.sort();

    // Case 8 (d8b05d71d349): resolve parents in local clone first, then missing SHAs in store repo.
    let mut parent_args: Vec<&str> = vec!["rev-list", "--no-walk", "--parents", "--ignore-missing"];
    parent_args.extend(found.iter().map(String::as_str));
    let local_run = git::run(root, &parent_args, BOUND, &PINNED_GIT);
    let mut rows: Vec<Vec<String>> = if local_run.ok() {
        local_run
            .out
            .lines()
            .filter(|l| !l.trim().is_empty())
            .map(|l| l.split_whitespace().map(str::to_owned).collect())
            .collect()
    } else {
        Vec::new()
    };
    let local_seen: BTreeSet<String> = rows.iter().filter_map(|r| r.first().cloned()).collect();
    let missing: Vec<&str> = found
        .iter()
        .filter(|sha| !local_seen.contains(sha.as_str()))
        .map(String::as_str)
        .collect();
    if !missing.is_empty() {
        if let Some(store_repo) = folder.parent() {
            let mut store_args: Vec<&str> = vec!["rev-list", "--no-walk", "--parents", "--ignore-missing"];
            store_args.extend(missing);
            let store_run = git::run(store_repo, &store_args, BOUND, &PINNED_GIT);
            if store_run.ok() {
                rows.extend(
                    store_run
                        .out
                        .lines()
                        .filter(|l| !l.trim().is_empty())
                        .map(|l| l.split_whitespace().map(str::to_owned).collect()),
                );
            }
        }
    }

    let mut siblings = Vec::new();
    for row in rows {
        let Some(sha) = row.first() else { continue };
        let parents = &row[1..];
        let matches_lane = parents.iter().any(|p| lanes.contains(p));
        let matches_orig_first_parent = original.is_some_and(|orig| {
            parents.len() >= 2 && parents[0] == orig.head
        });
        if matches_lane || matches_orig_first_parent {
            siblings.push(sha.clone());
        }
    }
    if siblings.is_empty() {
        return Vec::new();
    }

    let mut docs = Vec::new();
    for sha in siblings {
        let Some(doc) = check_verdict(
            root,
            fleet_home,
            fab_home,
            destination,
            trunk_ref,
            entry,
            policy,
            max_age_s,
            now,
            &sha,
        ) else {
            continue;
        };
        if doc.base == base {
            continue;
        }
        if let Some(orig) = original {
            if doc.at.partial_cmp(&orig.at).is_none_or(|o| o.is_lt())
                || doc.base == orig.base
                || doc.verdict != "PASS"
                || !doc.reds.is_empty()
                || doc.moved
            {
                continue;
            }
        }
        docs.push(doc);
    }

    let has_orig = original.is_some();
    docs.sort_by(|a, b| {
        b.at.total_cmp(&a.at).then_with(|| {
            if has_orig {
                b.head.cmp(&a.head)
            } else {
                std::cmp::Ordering::Equal
            }
        })
    });

    let mut verified = Vec::new();
    for doc in docs {
        if ancestor(root, &doc.base, base) != Some(true) {
            continue;
        }
        if let Some(orig) = original {
            if ancestor(root, &orig.base, &doc.base) != Some(true) {
                continue;
            }
        }
        if clean_merge(root, &doc.head, base, head) {
            verified.push(doc);
            if verified.len() == limit {
                break;
            }
        }
    }
    verified
}

/// gen3 `d2a23fbd3dc3` (`pushtests.py::retry_siblings`): up to `min(limit, 4)` authenticated sibling
/// proofs on strictly later bases in main's history that stand in git's clean merge with `base`.
#[allow(clippy::too_many_arguments)]
pub fn retry_siblings(
    root: &Path,
    fleet_home: &Path,
    fab_home: &Path,
    destination: &str,
    trunk_ref: &str,
    base: &str,
    head: &str,
    policy: &str,
    entry: &str,
    max_age_s: u64,
    now: f64,
    original: &StoredVerdict,
    limit: usize,
) -> Vec<StoredVerdict> {
    if limit == 0 || original.moved {
        return Vec::new();
    }
    sibling_verdicts(
        root,
        fleet_home,
        fab_home,
        destination,
        trunk_ref,
        base,
        head,
        policy,
        entry,
        max_age_s,
        now,
        limit.min(crate::pushhook::select::RETRY_SIBLING_LIMIT_MAX),
        Some(original),
    )
}

// Bind local tools to their actual file generation, not just their spelling. The default runner
// belongs to the pinned tree. Opaque custom commands and external input trees always run in full.
fn tool(path: &Path) -> Option<Value> {
    let path = path.canonicalize().ok()?;
    let m = path.metadata().ok()?;
    m.is_file().then(|| json!([path, m.dev(), m.ino(), m.len(), m.ctime(), m.ctime_nsec()]))
}

fn runtime(s: &RungSettings) -> Option<String> {
    let fab = if Path::new(&s.fab).is_absolute() {
        PathBuf::from(&s.fab)
    } else {
        let path = std::env::var_os("PATH")?;
        let mut dirs = std::env::split_paths(&path);
        let mut dir = dirs.next()?;
        loop {
            if !dir.is_absolute() || s.fab.contains('/') { return None; }
            let candidate = dir.join(&s.fab);
            if candidate.is_file() { break candidate; }
            dir = dirs.next()?;
        }
    };
    let runner = match s.runner.as_slice() {
        [] => Value::Null,
        [file] if Path::new(file).is_absolute() => tool(Path::new(file))?,
        [shell, file] if shell == "bash" && Path::new(file).is_absolute() => tool(Path::new(file))?,
        _ => return None,
    };
    let identity = json!([tool(&std::env::current_exe().ok()?)?, tool(&fab)?, runner, s.runner,
        s.rust_test_threads, s.reruns, s.cores, s.cores_min, s.cores_follow, s.budget_s, s.audits_budget_s, s.answer_s]);
    Some(sha256_hex(identity.to_string().as_bytes()))
}

fn ancestor(root: &Path, old: &str, new: &str) -> Option<bool> {
    match git::run(root, &["merge-base", "--is-ancestor", old, new], BOUND, &PINNED_GIT).code {
        0 => Some(true), 1 => Some(false), _ => None,
    }
}

fn related(root: &Path, base: &str, old: &str, head: &str) -> Option<bool> {
    if ancestor(root, old, base)? { return Some(false); }
    if old == head || ancestor(root, old, head)? { return Some(true); }
    // A recompose need not descend from the failed merge. Require a real multi-member
    // train and a retained non-trunk tip, not a shared parent or an identical tree.
    let tips = lane_tips(root, base, old)?;
    if tips.len() > 1 {
        for tip in tips {
            if ancestor(root, &tip, head)? { return Some(true); }
        }
    }
    Some(false)
}

fn lane_tips(root: &Path, base: &str, head: &str) -> Option<BTreeSet<String>> {
    let got = git::run(root, &["rev-list", "--merges", "--parents", "--max-count=65", head, "--not", base], BOUND, &PINNED_GIT);
    if !got.ok() || got.out.lines().count() > 64 { return None; }
    let mut tips = BTreeSet::new();
    for (i, tip) in got.out.lines().flat_map(|l| l.split_whitespace().skip(2)).enumerate() {
        if i >= 64 || !git::is_oid(tip) { return None; }
        if !ancestor(root, tip, base)? { tips.insert(tip.to_owned()); }
    }
    Some(tips)
}

/// d588608ef45b: a clue for which member to isolate first, never a verdict. Name only a
/// reproduced red whose target file a merged tip itself touched. No path proof, no hint.
pub(super) fn culprit_clause(root: &Path, base: &str, head: &str, caused: &[&Unit]) -> Option<String> {
    if caused.is_empty() { return None; }
    let tips = lane_tips(root, base, head)?;
    if tips.len() < 2 { return None; }
    let mut clause = String::new();
    for tip in tips {
        let range = format!("{base}...{tip}");
        let diff = git::run(root, &["diff", "--no-renames", "--name-only", "-z", &range], BOUND, &PINNED_GIT);
        if !diff.ok() { return None; }
        let paths: BTreeSet<_> = diff.out.split_terminator('\0').collect();
        for unit in caused {
            if paths.contains(unit.path.as_str()) {
                clause.push_str(&format!("; CAUSED by tip @ {tip} ({})", unit.name));
            }
        }
    }
    Some(clause)
}

fn lock(path: &Path) -> Option<LockGuard> {
    LockGuard::exclusive_until(&path.with_extension("lock"), Instant::now() + Duration::from_secs(1), Duration::from_millis(5)).ok()
}

fn read(path: &Path, home: &Path, scope: &str) -> Option<Vec<Value>> {
    let (bytes, cut) = read_no_follow(path, MAX_BYTES, false).ok()?;
    if cut { return None; }
    let doc: Value = serde_json::from_slice(&bytes).ok()?;
    if doc["scope"] != scope { return None; }
    let key = repogate::host_verdict_key(home).ok()?;
    let expected = repogate::receipt_mac(&key, doc.as_object()?);
    if !repogate::constant_time_eq(expected.as_bytes(), doc["mac"].as_str()?.as_bytes()) { return None; }
    Some(doc["refusals"].as_array()?.clone())
}

pub(super) struct Retry {
    path: PathBuf,
    nonce: Vec<u8>,
    scope: String,
    runtime: String,
    history: Vec<Value>,
    at: u64,
    held: BTreeSet<String>,
}

impl Retry {
    /// Consume the previous snapshot before dispatch. A failed write, interrupted run or concurrent
    /// replacement cannot expose an older green as the newest result. No lock is held across a job.
    pub(super) fn begin(push: &Push<'_>, s: &RungSettings, memo: Option<&Path>, base: &str) -> Option<Self> {
        let home = s.fab_home.as_deref()?;
        let (fleet_home, _) = homes(s);
        let common = verdict_store(push.root, &fleet_home)
            .and_then(|v| v.parent().map(Path::to_path_buf))
            .or_else(|| memo?.parent()?.canonicalize().ok())?;
        let scope = sha256_hex(json!(["push-partials-v1", common.to_str()?, push.trunk_ref, s.destination, push.land]).to_string().as_bytes());
        let dir = home.join("_global/.state/push-partials");
        let path = dir.join(format!("{scope}.json"));
        let enabled = s.reuse && s.reuse_age_s > 0 && s.input.is_none() && git::is_oid(base);
        if !enabled && !path.exists() { return None; }
        std::fs::create_dir_all(&dir).ok()?;
        let nonce = serde_json::to_vec(&random_bytes::<16>().ok()?).ok()?;
        let history = {
            let _guard = lock(&path)?;
            let rows = read(&path, home, &scope).unwrap_or_default();
            replace_atomic(&path, &nonce, PRIVATE).ok()?;
            rows
        };
        if !enabled { return None; }
        Some(Self { path, nonce, scope, runtime: runtime(s)?, history, at: job::now() as u64, held: BTreeSet::new() })
    }

    #[allow(clippy::too_many_arguments)]
    pub(super) fn narrow(&mut self, root: &Path, fleet_home: &Path, base: &str, head: &str, age: u64, units: &mut Vec<Unit>, said: &mut Said) -> Option<()> {
        for row in &self.history {
            let old = row["head"].as_str()?;
            if !git::is_oid(old) { return None; }
            if !git::run(root, &["cat-file", "-e", &format!("{old}^{{commit}}")], BOUND, &PINNED_GIT).ok() {
                let _ = carry_commits(root, fleet_home, &[base, old], false);
            }
            if !related(root, base, old, head)? { continue; }
            // This is the newest related refusal. Never search past it for a more convenient one.
            let at = row["at"].as_u64()?;
            if row["base"] != base || row["runtime"] != self.runtime || self.at.checked_sub(at)? > age { return None; }
            let tree = git::run(root, &["rev-parse", &format!("{old}^{{tree}}")], BOUND, &PINNED_GIT);
            if !tree.ok() || row["tree"] != tree.out.trim() { return None; }
            let greens = row["green"].as_array()?;
            let mut rerun = BTreeSet::new();
            if old != head {
                // Keep the selector's readers, including tests reached only by undoing a culprit.
                // Narrow across trees only for explicitly owned test targets. The audit, a generic
                // crate match or one other path having a reader cannot explain an unknown path.
                // The tree audit is never reused (the selection already holds it when this repository runs one).
                let delta = select(root, old, head, None, BOUND).ok()?;
                let diff = git::run(root, &["diff", "--name-only", "--no-renames", "--ignore-submodules=none", "-z", old, head], BOUND, &PINNED_GIT);
                let known = diff.ok() && diff.out.split_terminator('\0').all(|p| {
                    p.starts_with("rust/crates/") && p.contains("/tests/") && p.ends_with(".rs") && delta.iter().any(|u| u.path == p)
                });
                for unit in delta {
                    rerun.insert(unit.name.clone());
                    if !units.iter().any(|u| u.name == unit.name) { units.push(unit); }
                }
                if !known { return None; }
            }
            let mut plan = units.clone();
            let reds = row["red"].as_array()?;
            if reds.is_empty() || !reds.iter().all(|name| plan.iter().any(|u| name.as_str() == Some(u.name.as_str()))) { return None; }
            let mut kept = BTreeSet::new();
            plan.retain(|u| {
                if u.audit || rerun.contains(&u.name) || !greens.contains(&json!(u.name)) { return true; }
                kept.insert(u.name.clone());
                false
            });
            if kept.is_empty() { return None; }
            said.note(format!("REUSED CLEAN from refused {}: {}", &old[..12], kept.iter().cloned().collect::<Vec<_>>().join(" ")));
            self.held = kept;
            self.at = at; // re-pushing does not refresh old evidence
            *units = plan;
            return Some(());
        }
        None
    }

    pub(super) fn kept_count(&self) -> usize { self.held.len() }

    #[allow(clippy::too_many_arguments)]
    pub(super) fn keep(mut self, root: &Path, fleet_home: &Path, s: &RungSettings, base: &str, head: &str, tree: &str, ran: &job::Ran, order: &[&Unit]) -> Option<()> {
        if !complete(ran, order) || self.runtime != runtime(s)? { return None; }
        let mut red = Vec::new();
        for (part, unit) in ran.parts.iter().zip(order) {
            let r = part.receipt();
            if !r.reds().is_empty() { red.push(&unit.name); }
            else if !unit.audit && part.rc == Some(0) && r.passed > 0 && r.skipped == 0 { self.held.insert(unit.name.clone()); }
        }
        let _ = carry_commits(root, fleet_home, &[base, head], true);
        self.history.insert(0, json!({"head": head, "base": base, "tree": tree, "runtime": self.runtime,
            "at": self.at, "green": self.held, "red": red}));
        self.history.truncate(CANDIDATES);
        let mut doc = json!({"scope": self.scope, "refusals": self.history});
        let key = repogate::host_verdict_key(s.fab_home.as_deref()?).ok()?;
        doc["mac"] = json!(repogate::receipt_mac(&key, doc.as_object()?));
        let bytes = serde_json::to_vec(&doc).ok()?;
        if bytes.len() as u64 > MAX_BYTES { return None; }
        let _guard = lock(&self.path)?;
        let (marker, cut) = read_no_follow(&self.path, MAX_BYTES, false).ok()?;
        if cut || marker != self.nonce {
            // Overlap: neither refusal can certify the other's chronology.
            let _ = replace_atomic(&self.path, b"null", PRIVATE);
            return None;
        }
        replace_atomic(&self.path, &bytes, PRIVATE).ok()
    }
}

/// A missing, repeated or incomplete part must neither be saved nor pass a narrowed retry.
pub(super) fn complete(ran: &job::Ran, order: &[&Unit]) -> bool {
    ran.rc == Some(0) && ran.parts.len() == order.len() && ran.parts.iter().zip(order).all(|(p, u)| {
        let r = p.receipt();
        p.side == "tip" && p.attempt == 0 && p.unit == u.name && r.executed && (r.passed > 0 || !r.reds().is_empty())
    })
}
