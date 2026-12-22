
use super::super::lander::{common_gitdir, realpath, train_root};
use super::super::traintickets::{self, TicketSettings};
use super::{git, homes, job, repogate, select, Push, RungSettings, Said, Unit};
use crate::gate_reuse::PINNED_GIT;
use fleetd_infra::crypto::{random_bytes, sha256_hex};
use fleetd_infra::fs::{read_no_follow, replace_atomic, LockGuard, ReplaceOptions};
use serde_json::{json, Value};
use std::collections::BTreeSet;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

const CANDIDATES: usize = 8; // partial candidates, newest first
const MAX_BYTES: u64 = 1 << 20;
const BOUND: Duration = Duration::from_secs(10);
const PRIVATE: ReplaceOptions = ReplaceOptions { mode: 0o600 };

pub const VERDICTS_DIR: &str = "fleet-push-verdicts";
pub const VERDICT_BYTES: u64 = 1 << 20;
pub const CARRY_TIMEOUT_S: u64 = 120;

pub fn project_gitdir(root: &Path, fleet_home: &Path) -> Option<PathBuf> {
    let common = common_gitdir(&train_root(root, fleet_home))?;
    common.is_absolute().then(|| realpath(&common))
}

pub fn verdict_store(root: &Path, fleet_home: &Path) -> Option<PathBuf> {
    let store = project_gitdir(root, fleet_home)
        .or_else(|| common_gitdir(root).filter(|p| p.is_absolute()).map(|p| realpath(&p)))?;
    Some(store.join(VERDICTS_DIR))
}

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

/// Write an authenticated v1 NOTARY receipt to the project's shared verdict store and carry its
/// `(base, head)` commits into the project's store repo. Signed with `<fab_home>/_global/push-verdict.key`
/// and the canonical `fleetd_infra::notary_receipt::sign_mac` format so both `check_verdict` and
/// `fleetd_infra::notary_receipt::read` (`fleet notary SHA`, `/landed`, `/signing`) verify the same file.
pub fn keep_verdict(
    root: &Path,
    fleet_home: &Path,
    fab_home: &Path,
    v: &StoredVerdict,
) -> Result<PathBuf, String> {
    keep_verdict_with_parts(root, fleet_home, fab_home, v, None)
}

/// Write an authenticated v1 NOTARY receipt, optionally attaching a MAC-covered additive `"parts"`
/// summary map (from `<verdict_store>/trees/<tree>.json`) while preserving full v1 compatibility
/// with `fleetd_infra::notary_receipt::read`, `check_verdict`, and `sibling_verdicts`.
pub fn keep_verdict_with_parts(
    root: &Path,
    fleet_home: &Path,
    fab_home: &Path,
    v: &StoredVerdict,
    parts: Option<&std::collections::BTreeMap<String, super::tree_verdict::PartVerdict>>,
) -> Result<PathBuf, String> {
    use fleetd_infra::notary_receipt;
    use fleetd_infra::pyjson::{self, PyJson};

    if !git::is_oid(&v.base) || !git::is_oid(&v.head) {
        return Err("verdict base and head must be full object ids".to_owned());
    }
    if !v.at.is_finite() {
        return Err("verdict timestamp must be finite".to_owned());
    }
    let folder = verdict_store(root, fleet_home).ok_or_else(|| "verdict store unavailable".to_owned())?;
    let key = notary_receipt::ensure_secret(fab_home)?;
    let remote = if v.destination.is_empty() { "origin" } else { v.destination.as_str() };
    let executor = format!(
        "fab:{}",
        if v.entry.is_empty() { "push-tests" } else { v.entry.as_str() }
    );
    let str_array = |items: &[String]| PyJson::Array(items.iter().map(|s| PyJson::str(s)).collect());
    let mut pairs = vec![
        ("v".to_owned(), PyJson::int(1)),
        ("remote".into(), PyJson::str(remote)),
        ("ref".into(), PyJson::str(&v.trunk_ref)),
        ("base".into(), PyJson::str(&v.base)),
        ("head".into(), PyJson::str(&v.head)),
        ("base_tree".into(), PyJson::str(&v.base_tree)),
        ("tree".into(), PyJson::str(&v.tree)),
        ("verdict".into(), PyJson::str(&v.verdict)),
        ("reds".into(), str_array(&v.reds)),
        ("moved".into(), PyJson::Bool(v.moved)),
        ("at".into(), PyJson::Float(v.at)),
        ("modules".into(), str_array(&v.modules)),
        ("ran".into(), str_array(&v.ran)),
        ("executor".into(), PyJson::str(&executor)),
        ("destination".into(), PyJson::str(&v.destination)),
        ("trunk_ref".into(), PyJson::str(&v.trunk_ref)),
        ("entry".into(), PyJson::str(&v.entry)),
        ("policy".into(), PyJson::str(&v.policy)),
    ];
    if let Some(parts_map) = parts.filter(|m| !m.is_empty()) {
        let mut part_pairs = Vec::with_capacity(parts_map.len());
        for (name, pv) in parts_map {
            let exit_val = match pv.exit {
                Some(code) => PyJson::int(code as i64),
                None => PyJson::Null,
            };
            part_pairs.push((
                name.clone(),
                PyJson::Object(vec![
                    ("status".to_owned(), PyJson::str(pv.status.as_str())),
                    ("exit".to_owned(), exit_val),
                    ("items".to_owned(), str_array(&pv.items)),
                ]),
            ));
        }
        pairs.push(("parts".into(), PyJson::Object(part_pairs)));
    }
    let body = PyJson::Object(pairs.clone());
    let mac = notary_receipt::sign_mac(&key, &body);
    pairs.push(("mac".into(), PyJson::str(&mac)));
    let text = pyjson::dumps_spaced_utf8(&PyJson::Object(pairs));
    let bytes = text.as_bytes();
    if bytes.len() as u64 > VERDICT_BYTES {
        return Err("verdict exceeds size cap".to_owned());
    }
    std::fs::create_dir_all(&folder).map_err(|e| format!("mkdir {}: {e}", folder.display()))?;
    // Carry the two commits it names to the project's store so another clone's rung can read their trees.
    let _ = carry_commits(root, fleet_home, &[&v.base, &v.head], true);
    let path = folder.join(format!("{}.json", v.head));
    replace_atomic(&path, bytes, PRIVATE).map_err(|e| format!("write {}: {e}", path.display()))?;
    Ok(path)
}

/// Authenticate a stored verdict `<sha>.json` from the project's shared verdict store, carrying any
/// missing commits from the canonical store repo ONLY after MAC, policy, and age verify.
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
    use fleetd_infra::notary_receipt;
    use fleetd_infra::pyjson::{self, PyJson};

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
    let text = std::str::from_utf8(&raw).ok()?;
    let py_doc = pyjson::loads(text)?;
    let key = notary_receipt::secret(fab_home)?;
    let mac = py_doc.get("mac").and_then(PyJson::as_str)?;
    let want = notary_receipt::sign_mac(&key, &py_doc);
    if !repogate::constant_time_eq(mac.as_bytes(), want.as_bytes()) {
        return None;
    }
    let Value::Object(doc) = serde_json::from_str::<Value>(text).ok()? else {
        return None;
    };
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

/// The partials snapshot's lock poll: short enough that a waiter notices the holder's release inside the 1 s bound
/// (push.tests_partials_lock_s), long enough not to spin.
const PARTIALS_LOCK_POLL: Duration = Duration::from_millis(5);

fn lock(path: &Path, wait: Duration) -> Option<LockGuard> {
    LockGuard::exclusive_until(&path.with_extension("lock"), Instant::now() + wait, PARTIALS_LOCK_POLL).ok()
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
    /// The push's FLEET_TEST_QUIET units, its trunk ref and land.ticket.*: a quiet green stands only on a co-signed ticket.
    quiet: BTreeSet<String>,
    trunk_ref: String,
    tickets: TicketSettings,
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
            let _guard = lock(&path, Duration::from_secs(s.tests_partials_lock_s))?;
            let rows = read(&path, home, &scope).unwrap_or_default();
            replace_atomic(&path, &nonce, PRIVATE).ok()?;
            rows
        };
        if !enabled { return None; }
        Some(Self { path, nonce, scope, runtime: runtime(s)?, history, at: job::now() as u64, held: BTreeSet::new(),
            quiet: s.quiet_units.clone(), trunk_ref: push.trunk_ref.to_owned(), tickets: s.tickets.clone() })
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
            let timing = self.timing_runs_again(root, base, old, row, greens, said);
            let mut kept = BTreeSet::new();
            plan.retain(|u| {
                if u.audit || rerun.contains(&u.name) || timing.contains(&u.name) || !greens.contains(&json!(u.name)) { return true; }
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

    fn timing_runs_again(&self, root: &Path, base: &str, old: &str, row: &Value, greens: &[Value], said: &mut Said) -> BTreeSet<String> {
        if !self.tickets.enabled {
            return BTreeSet::new();
        }
        let ran: BTreeSet<String> = greens.iter().filter_map(Value::as_str).filter(|g| self.quiet.contains(*g)).map(str::to_owned).collect();
        if ran.is_empty() {
            return ran;
        }
        let proof = traintickets::Proof { base: base.to_owned(), head: old.to_owned(), modules: ran.clone() };
        let read = |args: &[&str]| {
            let got = git::run(root, args, BOUND, &PINNED_GIT);
            got.ok().then(|| got.out.trim().to_owned())
        };
        let (left, again) = traintickets::timing_left(&self.tickets, &read, &self.trunk_ref, base, &[proof], &ran, traintickets::now());
        let refused = row["ticket_refused"].as_str().map(|w| format!(" (its ticket was not issued: {w})")).unwrap_or_default();
        for (unit, why) in &again {
            said.note(format!("TIMING RUNS AGAIN: {unit}: the refused run {} ran it green, but {why}{refused} ({})", &old[..12], traintickets::ENABLED_KEY));
        }
        ran.difference(&left).cloned().collect()
    }

    #[allow(clippy::too_many_arguments)]
    pub(super) fn keep(mut self, root: &Path, fleet_home: &Path, s: &RungSettings, base: &str, head: &str, tree: &str, ran: &job::Ran, order: &[&Unit]) -> Option<()> {
        if !complete(ran, order) || self.runtime != runtime(s)? { return None; }
        let mut red = Vec::new();
        for unit in order {
            // complete() holds exactly one part per unit; a rung with a quiet part returns its parts part by part.
            let part = ran.parts.iter().find(|p| p.unit == unit.name)?;
            let r = part.receipt();
            if !r.reds().is_empty() { red.push(&unit.name); }
            else if !unit.audit && part.rc == Some(0) && r.passed > 0 && r.skipped == 0 { self.held.insert(unit.name.clone()); }
        }
        let _ = carry_commits(root, fleet_home, &[base, head], true);
        let mut row = json!({"head": head, "base": base, "tree": tree, "runtime": self.runtime,
            "at": self.at, "green": self.held, "red": red});
        if self.tickets.enabled {
            // Its ticket stands only on this same base (narrow reuses no other), so it allows 0 commits behind.
            if let Err(why) = traintickets::attach(&self.tickets, &self.trunk_ref, head, tree, base, 0, traintickets::now()) {
                row["ticket_refused"] = json!(why);
            }
        }
        self.history.insert(0, row);
        self.history.truncate(CANDIDATES);
        let mut doc = json!({"scope": self.scope, "refusals": self.history});
        let key = repogate::host_verdict_key(s.fab_home.as_deref()?).ok()?;
        doc["mac"] = json!(repogate::receipt_mac(&key, doc.as_object()?));
        let bytes = serde_json::to_vec(&doc).ok()?;
        if bytes.len() as u64 > MAX_BYTES { return None; }
        let _guard = lock(&self.path, Duration::from_secs(s.tests_partials_lock_s))?;
        let (marker, cut) = read_no_follow(&self.path, MAX_BYTES, false).ok()?;
        if cut || marker != self.nonce {
            // Overlap: neither refusal can certify the other's chronology.
            let _ = replace_atomic(&self.path, b"null", PRIVATE);
            return None;
        }
        replace_atomic(&self.path, &bytes, PRIVATE).ok()
    }
}

/// A missing, repeated or incomplete part must neither be saved nor pass a narrowed retry. Parts are matched by unit,
/// not by position: a rung that runs its FLEET_TEST_QUIET units in a part of their own returns its parts part by part.
pub(super) fn complete(ran: &job::Ran, order: &[&Unit]) -> bool {
    ran.rc == Some(0) && ran.parts.len() == order.len() && order.iter().all(|u| {
        let mut mine = ran.parts.iter().filter(|p| p.unit == u.name);
        match (mine.next(), mine.next()) {
            (Some(p), None) => {
                let r = p.receipt();
                p.side == "tip" && p.attempt == 0 && r.executed && (r.passed > 0 || !r.reds().is_empty())
            }
            _ => false,
        }
    })
}
