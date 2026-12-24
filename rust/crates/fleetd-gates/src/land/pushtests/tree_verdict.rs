//! MAC-signed tree-keyed verdict store (`<verdict_store>/trees/<tree_oid>.json`).

use super::super::git;
use super::super::lander::repogate;
use super::retry;
use crate::gate_reuse::PINNED_GIT;
use fleetd_infra::fs::{
    open_no_follow, read_no_follow, replace_atomic, LockGuard, ReplaceOptions,
};
use fleetd_infra::notary_receipt;
use fleetd_infra::pyjson::{self, PyJson};
use serde::{Deserialize, Serialize};
use serde_json::json;
use std::collections::{BTreeMap, BTreeSet};
use std::fs::OpenOptions;
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

pub const TREES_DIR: &str = "trees";
pub const READS_LOG: &str = "reads.jsonl";
/// The reader log turns over to its one older generation (`reads.jsonl.1`) at this size, as
/// stop_guard.reads_ledger_mb does for the Stop reads ledger: it holds at most twice this.
pub const READS_LOG_MAX_BYTES: u64 = 16 << 20;
pub const MAX_ENTRIES: usize = 16;
pub const TREE_VERDICT_BYTES: u64 = 1 << 20;

const FILE_VERSION: u32 = 1;
const LOCK_WAIT: Duration = Duration::from_secs(5);
const LOCK_POLL: Duration = Duration::from_millis(5);
const GIT_BOUND: Duration = Duration::from_secs(10);
const PRIVATE: ReplaceOptions = ReplaceOptions { mode: 0o600 };

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum VerdictStatus {
    Pass,
    Fail,
    NoAnswer,
}

impl VerdictStatus {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Pass => "pass",
            Self::Fail => "fail",
            Self::NoAnswer => "no_answer",
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum VerdictKind {
    Baseline,
    Pregate,
    Train,
    Receipt,
    Builder,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FailureClass {
    Clean,
    Change,
    Trunk,
    Flake,
    Load,
    Node,
    Infra,
    CouldNotMeasure,
    Unanswered,
}

impl FailureClass {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Clean => "clean",
            Self::Change => "change",
            Self::Trunk => "trunk",
            Self::Flake => "flake",
            Self::Load => "load",
            Self::Node => "node",
            Self::Infra => "infra",
            Self::CouldNotMeasure => "could_not_measure",
            Self::Unanswered => "unanswered",
        }
    }

    pub fn is_could_not_measure(self) -> bool {
        matches!(self, Self::CouldNotMeasure | Self::Unanswered)
    }
}

fn is_false(b: &bool) -> bool {
    !*b
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct PartVerdict {
    pub status: VerdictStatus,
    pub exit: Option<i32>,
    pub items: Vec<String>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct TreeVerdictEntry {
    pub tree: String,
    pub base: String,
    pub cone: String,
    pub gate_id: String,
    pub head: String,
    pub job_id: String,
    pub kind: VerdictKind,
    pub at: f64,
    pub verdict: VerdictStatus,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub class: Option<FailureClass>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub whose: Option<String>,
    #[serde(default, skip_serializing_if = "is_false")]
    pub could_not_measure: bool,
    pub expected_parts: Vec<String>,
    pub parts: BTreeMap<String, PartVerdict>,
}

impl TreeVerdictEntry {
    pub fn is_could_not_measure(&self) -> bool {
        self.could_not_measure
            || self.class.is_some_and(FailureClass::is_could_not_measure)
            || self.whose.as_deref() == Some("could_not_measure")
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct TreeVerdictFile {
    pub v: u32,
    pub tree: String,
    pub entries: Vec<TreeVerdictEntry>,
    pub mac: String,
}

#[derive(Clone, Debug)]
pub struct PutTreeVerdict {
    pub tree: String,
    pub base: String,
    pub cone: String,
    pub gate_id: String,
    pub head: String,
    pub job_id: String,
    pub kind: VerdictKind,
    pub at: f64,
    pub expected_parts: Vec<String>,
    pub parts: BTreeMap<String, PartVerdict>,
    pub gate_done: bool,
}

#[derive(Clone, Debug)]
pub struct TreeVerdictQuery<'a> {
    pub tree: &'a str,
    pub base: &'a str,
    pub cone: &'a str,
    pub gate_id: &'a str,
    pub max_age_s: u64,
    pub now: f64,
    pub ancestor_base: bool,
}

#[derive(Clone, Debug, PartialEq)]
pub enum TreeVerdictRead {
    Absent,
    Found(Box<TreeVerdictEntry>),
    Rejected(String),
}

fn is_hex_digest(s: &str) -> bool {
    !s.is_empty()
        && s.len() <= 128
        && s.bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

/// Canonicalize a cone descriptor: `"*"` for the whole gate, or a sorted, deduplicated
/// comma-joined list of non-empty package names.
pub fn canonicalize_cone(raw: &str) -> Result<String, String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err("cone must be non-empty".to_owned());
    }
    if trimmed == "*" {
        return Ok("*".to_owned());
    }
    let mut pkgs = BTreeSet::new();
    for piece in trimmed.split(',') {
        let pkg = piece.trim();
        if pkg.is_empty() {
            return Err(format!("cone contains empty package segment: {raw:?}"));
        }
        if pkg == "*" {
            return Err(format!("cone cannot mix '*' with package names: {raw:?}"));
        }
        if pkg.bytes().any(|b| b.is_ascii_whitespace() || b.is_ascii_control()) {
            return Err(format!("cone package name contains whitespace/control char: {pkg:?}"));
        }
        pkgs.insert(pkg.to_owned());
    }
    Ok(pkgs.into_iter().collect::<Vec<_>>().join(","))
}

/// True iff canonical cone `have` covers every package required by canonical cone `need`.
/// `"*"` covers everything; a narrowed cone never covers `"*"`.
pub fn cone_covers(have: &str, need: &str) -> bool {
    let (Ok(have_c), Ok(need_c)) = (canonicalize_cone(have), canonicalize_cone(need)) else {
        return false;
    };
    if have_c == "*" {
        return true;
    }
    if need_c == "*" {
        return false;
    }
    let have_set: BTreeSet<&str> = have_c.split(',').collect();
    need_c.split(',').all(|pkg| have_set.contains(pkg))
}

/// Enforce the hard tri-state invariant over `(expected_parts, parts, gate_done)`.
///
/// - `Pass` iff `gate_done && !expected_parts.is_empty()` and every expected (and reported) part is `Pass`.
/// - `Fail` iff at least one part has `status == Fail`.
/// - Otherwise `NoAnswer` (missing expected parts are filled in as `NoAnswer`).
pub fn compute_verdict(
    expected_parts: &[String],
    parts: &BTreeMap<String, PartVerdict>,
    gate_done: bool,
) -> (Vec<String>, BTreeMap<String, PartVerdict>, VerdictStatus) {
    let mut deduped = Vec::new();
    let mut seen = BTreeSet::new();
    for raw in expected_parts {
        let name = raw.trim();
        if !name.is_empty() && seen.insert(name.to_owned()) {
            deduped.push(name.to_owned());
        }
    }

    let mut normalized = parts.clone();
    for part in normalized.values_mut() {
        if part.status == VerdictStatus::Pass && part.exit.is_some_and(|c| c != 0) {
            part.status = VerdictStatus::NoAnswer;
        }
    }
    for name in &deduped {
        normalized.entry(name.clone()).or_insert_with(|| PartVerdict {
            status: VerdictStatus::NoAnswer,
            exit: None,
            items: Vec::new(),
        });
    }

    let verdict = if normalized.values().any(|p| p.status == VerdictStatus::Fail) {
        VerdictStatus::Fail
    } else if gate_done
        && !deduped.is_empty()
        && deduped
            .iter()
            .all(|name| normalized.get(name).is_some_and(|p| p.status == VerdictStatus::Pass))
        && normalized.values().all(|p| p.status == VerdictStatus::Pass)
    {
        VerdictStatus::Pass
    } else {
        VerdictStatus::NoAnswer
    };

    (deduped, normalized, verdict)
}

/// Resolve `<verdict_store(root, fleet_home)>/trees`.
pub fn tree_verdict_dir(root: &Path, fleet_home: &Path) -> Option<PathBuf> {
    retry::verdict_store(root, fleet_home).map(|store| store.join(TREES_DIR))
}

enum LoadedFile {
    Absent,
    Valid(TreeVerdictFile),
    Invalid(String),
}

fn load_and_verify_file(path: &Path, fab_home: &Path, expected_tree: &str) -> LoadedFile {
    let raw = match read_no_follow(path, TREE_VERDICT_BYTES, false) {
        Ok((bytes, false)) => bytes,
        Ok((_, true)) => return LoadedFile::Invalid("tree verdict file exceeds size cap".to_owned()),
        Err(e) if e.kind() == io::ErrorKind::NotFound => return LoadedFile::Absent,
        Err(e) => return LoadedFile::Invalid(format!("read {}: {e}", path.display())),
    };
    let Ok(text) = std::str::from_utf8(&raw) else {
        return LoadedFile::Invalid("tree verdict file is not valid UTF-8".to_owned());
    };
    let Some(py_doc) = pyjson::loads_strict(text) else {
        return LoadedFile::Invalid("tree verdict file is not strict JSON".to_owned());
    };
    let Some(key) = notary_receipt::secret(fab_home) else {
        return LoadedFile::Invalid("push-verdict.key unavailable or failed trust checks".to_owned());
    };
    let Some(stored_mac) = py_doc.get("mac").and_then(PyJson::as_str) else {
        return LoadedFile::Invalid("tree verdict file missing mac".to_owned());
    };
    let want_mac = notary_receipt::sign_mac(&key, &py_doc);
    if !repogate::constant_time_eq(stored_mac.as_bytes(), want_mac.as_bytes()) {
        return LoadedFile::Invalid("tree verdict MAC mismatch".to_owned());
    }
    let file: TreeVerdictFile = match serde_json::from_str(text) {
        Ok(f) => f,
        Err(e) => return LoadedFile::Invalid(format!("tree verdict schema invalid: {e}")),
    };
    if file.v != FILE_VERSION {
        return LoadedFile::Invalid(format!("unsupported tree verdict version {}", file.v));
    }
    if file.tree != expected_tree {
        return LoadedFile::Invalid(format!(
            "tree verdict file tree {} does not match requested {}",
            file.tree, expected_tree
        ));
    }
    if file.entries.iter().any(|e| e.tree != expected_tree) {
        return LoadedFile::Invalid("tree verdict entry tree mismatch".to_owned());
    }
    LoadedFile::Valid(file)
}

fn is_ancestor(root: &Path, fleet_home: &Path, old: &str, new: &str) -> bool {
    if !git::run(
        root,
        &["cat-file", "-e", &format!("{old}^{{commit}}")],
        GIT_BOUND,
        &PINNED_GIT,
    )
    .ok()
    {
        let _ = retry::carry_commits(root, fleet_home, &[old], false);
    }
    git::run(
        root,
        &["merge-base", "--is-ancestor", old, new],
        GIT_BOUND,
        &PINNED_GIT,
    )
    .code
        == 0
}

/// Write a MAC-signed tree-keyed verdict entry into `<verdict_store>/trees/<tree>.json`.
pub fn put_tree_verdict(
    root: &Path,
    fleet_home: &Path,
    fab_home: &Path,
    input: &PutTreeVerdict,
) -> Result<(PathBuf, TreeVerdictEntry), String> {
    if !git::is_oid(&input.tree) {
        return Err(format!("invalid tree OID: {:?}", input.tree));
    }
    if !git::is_oid(&input.base) {
        return Err(format!("invalid base commit OID: {:?}", input.base));
    }
    if !input.head.is_empty() && !git::is_oid(&input.head) {
        return Err(format!("invalid head commit OID: {:?}", input.head));
    }
    if !is_hex_digest(&input.gate_id) {
        return Err(format!("invalid gate_id hex digest: {:?}", input.gate_id));
    }
    if !input.at.is_finite() || input.at < 0.0 {
        return Err("verdict timestamp must be finite and non-negative".to_owned());
    }
    let cone = canonicalize_cone(&input.cone)?;
    let (expected_parts, parts, verdict) =
        compute_verdict(&input.expected_parts, &input.parts, input.gate_done);
    let (class, whose) = match (verdict, input.kind) {
        (VerdictStatus::Pass, _) => (FailureClass::Clean, "none".to_owned()),
        (VerdictStatus::Fail, VerdictKind::Baseline) => (FailureClass::Trunk, "trunk".to_owned()),
        (VerdictStatus::Fail, _) if input.head.is_empty() => (FailureClass::Change, "change".to_owned()),
        (VerdictStatus::Fail, _) => (FailureClass::Change, format!("candidate:{}", git::short(&input.head))),
        // A run that could not measure is its own kind: rerun once elsewhere, never bisect, never charge a tip.
        (VerdictStatus::NoAnswer, _) => (FailureClass::CouldNotMeasure, "could_not_measure".to_owned()),
    };

    let dir = tree_verdict_dir(root, fleet_home)
        .ok_or_else(|| "verdict store unavailable".to_owned())?;
    let key = notary_receipt::ensure_secret(fab_home)?;
    std::fs::create_dir_all(&dir).map_err(|e| format!("mkdir {}: {e}", dir.display()))?;

    let path = dir.join(format!("{}.json", input.tree));
    let _guard = LockGuard::exclusive_until(
        &path.with_extension("lock"),
        Instant::now() + LOCK_WAIT,
        LOCK_POLL,
    )
    .map_err(|e| format!("lock {}: {e}", path.display()))?;

    let mut entries = match load_and_verify_file(&path, fab_home, &input.tree) {
        LoadedFile::Absent => Vec::new(),
        LoadedFile::Valid(file) => file.entries,
        LoadedFile::Invalid(why) => {
            return Err(format!("existing tree verdict refused: {why}"));
        }
    };

    let entry = TreeVerdictEntry {
        tree: input.tree.clone(),
        base: input.base.clone(),
        cone,
        gate_id: input.gate_id.clone(),
        head: input.head.clone(),
        job_id: input.job_id.clone(),
        kind: input.kind,
        at: input.at,
        verdict,
        class: Some(class),
        whose: Some(whose),
        could_not_measure: verdict == VerdictStatus::NoAnswer,
        expected_parts,
        parts,
    };
    entries.insert(0, entry.clone());
    entries.sort_by(|a, b| b.at.total_cmp(&a.at));
    entries.truncate(MAX_ENTRIES);

    let body_val = serde_json::to_value(json!({
        "v": FILE_VERSION,
        "tree": &input.tree,
        "entries": &entries,
    }))
    .map_err(|e| format!("encode tree verdict: {e}"))?;
    let mut py_doc = PyJson::from(&body_val);
    let mac = notary_receipt::sign_mac(&key, &py_doc);
    py_doc.set("mac", PyJson::str(&mac));
    let text = pyjson::dumps_spaced_utf8(&py_doc);
    let bytes = text.as_bytes();
    if bytes.len() as u64 > TREE_VERDICT_BYTES {
        return Err("tree verdict file exceeds size cap".to_owned());
    }

    let mut carry = vec![input.base.as_str()];
    if !input.head.is_empty() {
        carry.push(input.head.as_str());
    }
    let _ = retry::carry_commits(root, fleet_home, &carry, true);

    replace_atomic(&path, bytes, PRIVATE)
        .map_err(|e| format!("write {}: {e}", path.display()))?;
    Ok((path, entry))
}

/// Authenticate and query `<verdict_store>/trees/<tree>.json`, failing closed on tamper/corruption.
pub fn get_tree_verdict(
    root: &Path,
    fleet_home: &Path,
    fab_home: &Path,
    query: &TreeVerdictQuery<'_>,
) -> TreeVerdictRead {
    if !git::is_oid(query.tree) {
        return TreeVerdictRead::Rejected(format!("invalid tree OID: {:?}", query.tree));
    }
    if !git::is_oid(query.base) {
        return TreeVerdictRead::Rejected(format!("invalid base commit OID: {:?}", query.base));
    }
    if !is_hex_digest(query.gate_id) {
        return TreeVerdictRead::Rejected(format!(
            "invalid gate_id hex digest: {:?}",
            query.gate_id
        ));
    }
    if !query.now.is_finite() {
        return TreeVerdictRead::Rejected("query timestamp must be finite".to_owned());
    }
    let cone = match canonicalize_cone(query.cone) {
        Ok(c) => c,
        Err(why) => return TreeVerdictRead::Rejected(why),
    };
    let Some(dir) = tree_verdict_dir(root, fleet_home) else {
        return TreeVerdictRead::Rejected("verdict store unavailable".to_owned());
    };
    let path = dir.join(format!("{}.json", query.tree));
    let file = match load_and_verify_file(&path, fab_home, query.tree) {
        LoadedFile::Absent => return TreeVerdictRead::Absent,
        LoadedFile::Invalid(why) => return TreeVerdictRead::Rejected(why),
        LoadedFile::Valid(f) => f,
    };

    for entry in &file.entries {
        if entry.cone != cone || entry.gate_id != query.gate_id {
            continue;
        }
        let base_ok = entry.base == query.base
            || (query.ancestor_base && is_ancestor(root, fleet_home, &entry.base, query.base));
        if !base_ok {
            continue;
        }
        if !entry.at.is_finite() {
            continue;
        }
        if query.max_age_s > 0
            && (query.now < entry.at || (query.now - entry.at) > query.max_age_s as f64)
        {
            continue;
        }

        // Defense in depth: a could_not_measure verdict can never read as Pass or Fail.
        if entry.is_could_not_measure() && entry.verdict != VerdictStatus::NoAnswer {
            return TreeVerdictRead::Rejected(
                "could_not_measure verdict must be no_answer".to_owned(),
            );
        }
        // Defense in depth: never trust a stored Pass that violates part completeness.
        let (_, _, recomputed) = compute_verdict(&entry.expected_parts, &entry.parts, true);
        if entry.verdict == VerdictStatus::Pass && recomputed != VerdictStatus::Pass {
            return TreeVerdictRead::Rejected(
                "stored pass verdict fails part completeness invariant".to_owned(),
            );
        }
        if entry.verdict == VerdictStatus::Fail
            && !entry.parts.values().any(|p| p.status == VerdictStatus::Fail)
        {
            return TreeVerdictRead::Rejected(
                "stored fail verdict has no failing part".to_owned(),
            );
        }
        return TreeVerdictRead::Found(Box::new(entry.clone()));
    }
    TreeVerdictRead::Absent
}

/// Append one structured JSONL reader log entry to `<verdict_store>/reads.jsonl` (best-effort,
/// non-fatal, regular-file checked, outside `trees/`).
pub fn log_tree_verdict_read(
    root: &Path,
    fleet_home: &Path,
    reader: &str,
    query: &TreeVerdictQuery<'_>,
    res: &TreeVerdictRead,
) {
    let Some(store) = retry::verdict_store(root, fleet_home) else {
        return;
    };
    if std::fs::create_dir_all(&store).is_err() {
        return;
    }
    let path = store.join(READS_LOG);
    if std::fs::symlink_metadata(&path).is_ok_and(|m| m.is_file() && m.len() >= READS_LOG_MAX_BYTES) {
        let _ = std::fs::rename(&path, store.join(format!("{READS_LOG}.1")));
    }
    let mut opts = OpenOptions::new();
    opts.create(true).append(true);
    let Ok(mut file) = open_no_follow(&path, &mut opts, true) else {
        return;
    };
    if !file.metadata().is_ok_and(|m| m.is_file()) {
        return;
    }
    let reader_name = if reader.trim().is_empty() {
        "cli"
    } else {
        reader.trim()
    };
    let row = match res {
        TreeVerdictRead::Found(entry) => json!({
            "at": query.now,
            "reader": reader_name,
            "tree": query.tree,
            "base": query.base,
            "cone": query.cone,
            "gate_id": query.gate_id,
            "outcome": "hit",
            "verdict": entry.verdict.as_str(),
            "kind": entry.kind,
            "job_id": entry.job_id,
            "class": entry.class,
            "whose": entry.whose,
            "could_not_measure": entry.is_could_not_measure(),
        }),
        TreeVerdictRead::Absent => json!({
            "at": query.now,
            "reader": reader_name,
            "tree": query.tree,
            "base": query.base,
            "cone": query.cone,
            "gate_id": query.gate_id,
            "outcome": "miss",
            "verdict": "absent",
        }),
        TreeVerdictRead::Rejected(reason) => json!({
            "at": query.now,
            "reader": reader_name,
            "tree": query.tree,
            "base": query.base,
            "cone": query.cone,
            "gate_id": query.gate_id,
            "outcome": "rejected",
            "verdict": "rejected",
            "reason": reason,
        }),
    };
    // One write per row: writeln! issues the text and its newline as two writes, which two readers appending
    // at once can interleave into a torn line.
    if let Ok(mut line) = serde_json::to_string(&row) {
        line.push('\n');
        let _ = file.write_all(line.as_bytes());
    }
}

