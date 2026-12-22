//! MAC-signed tree-keyed verdict store (`<verdict_store>/trees/<tree_oid>.json`)
//! and `fleetd land-door verdict put|get` CLI handlers.

use super::super::git;
use super::super::lander::repogate;
use super::retry;
use crate::gate_reuse::PINNED_GIT;
use fleetd_infra::fs::{
    open_no_follow, read_no_follow, read_regular, replace_atomic, LockGuard, ReplaceOptions,
};
use fleetd_infra::notary_receipt;
use fleetd_infra::pyjson::{self, PyJson};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::collections::{BTreeMap, BTreeSet};
use std::fs::OpenOptions;
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

pub const TREES_DIR: &str = "trees";
pub const READS_LOG: &str = "reads.jsonl";
/// The reader log turns over to its one older generation (`reads.jsonl.1`) at this size, as
/// stop_guard.reads_ledger_mb does for the Stop reads ledger: it holds at most twice this.
pub const READS_LOG_MAX_BYTES: u64 = 16 << 20;
pub const MAX_ENTRIES: usize = 16;
pub const TREE_VERDICT_BYTES: u64 = 1 << 20;
pub const DEFAULT_MAX_AGE_S: u64 = 86_400;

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

impl VerdictKind {
    pub fn parse(raw: &str) -> Result<Self, String> {
        match raw {
            "baseline" => Ok(Self::Baseline),
            "pregate" => Ok(Self::Pregate),
            "train" => Ok(Self::Train),
            "receipt" => Ok(Self::Receipt),
            "builder" => Ok(Self::Builder),
            other => Err(format!(
                "invalid verdict kind {other:?}: expected baseline|pregate|train|receipt|builder"
            )),
        }
    }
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
    pub fn parse(raw: &str) -> Result<Self, String> {
        match raw {
            "clean" => Ok(Self::Clean),
            "change" => Ok(Self::Change),
            "trunk" => Ok(Self::Trunk),
            "flake" => Ok(Self::Flake),
            "load" => Ok(Self::Load),
            "node" => Ok(Self::Node),
            "infra" => Ok(Self::Infra),
            "could_not_measure" => Ok(Self::CouldNotMeasure),
            "unanswered" => Ok(Self::Unanswered),
            other => Err(format!(
                "invalid failure class {other:?}: expected clean|change|trunk|flake|load|node|infra|could_not_measure|unanswered"
            )),
        }
    }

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

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ParsedGateLog {
    pub parts: BTreeMap<String, PartVerdict>,
    pub gate_done: bool,
    pub unanswered_marker: bool,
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

fn parse_part_exit_line(line: &str) -> Option<(&str, i32)> {
    let rest = line.strip_prefix("land-gate: part ")?;
    let (name, exit_str) = rest.split_once(" exit ")?;
    if name.is_empty() || name.contains(char::is_whitespace) {
        return None;
    }
    let code = exit_str.parse::<i32>().ok()?;
    Some((name, code))
}

fn has_unanswered_marker(line: &str) -> bool {
    line.contains("NOT CHECKED")
        || line.contains("SELECT_JOB_UNANSWERED")
        || line.starts_with("UNMEASURED ")
        || (line.starts_with("ERROR ") && line.contains("could not measure"))
}

/// Parse a `land-gate` log extracting `land-gate: part <name> exit <code>`, `land-gate: done`,
/// `NOT CHECKED`, `SELECT_JOB_UNANSWERED`, and `I ` / `U ` item lines.
pub fn parse_land_gate_log(log: &str) -> ParsedGateLog {
    let mut parts: BTreeMap<String, PartVerdict> = BTreeMap::new();
    let mut pending_i: Vec<String> = Vec::new();
    let mut pending_u: Vec<String> = Vec::new();
    let mut pending_unanswered = false;
    let mut global_unanswered = false;
    let mut saw_done = false;
    let mut protocol_invalid = false;

    for raw_line in log.lines() {
        let line = raw_line.strip_suffix('\r').unwrap_or(raw_line);
        if has_unanswered_marker(line) {
            pending_unanswered = true;
            global_unanswered = true;
        }
        if line == "land-gate: done" {
            if saw_done {
                protocol_invalid = true;
            }
            saw_done = true;
            continue;
        }
        if let Some((name, code)) = parse_part_exit_line(line) {
            if saw_done || parts.contains_key(name) {
                protocol_invalid = true;
            }
            let part = if code == 0 {
                if pending_unanswered || !pending_u.is_empty() || !pending_i.is_empty() {
                    let items = if !pending_u.is_empty() {
                        std::mem::take(&mut pending_u)
                    } else {
                        std::mem::take(&mut pending_i)
                    };
                    PartVerdict {
                        status: VerdictStatus::NoAnswer,
                        exit: Some(0),
                        items,
                    }
                } else {
                    PartVerdict {
                        status: VerdictStatus::Pass,
                        exit: Some(0),
                        items: Vec::new(),
                    }
                }
            } else if !pending_i.is_empty() && pending_u.is_empty() && !pending_unanswered {
                PartVerdict {
                    status: VerdictStatus::Fail,
                    exit: Some(code),
                    items: std::mem::take(&mut pending_i),
                }
            } else {
                PartVerdict {
                    status: VerdictStatus::NoAnswer,
                    exit: Some(code),
                    items: std::mem::take(&mut pending_u),
                }
            };
            parts.entry(name.to_owned()).or_insert(part);
            pending_i.clear();
            pending_u.clear();
            pending_unanswered = false;
            continue;
        }
        if let Some(item) = line.strip_prefix("I ").map(str::trim).filter(|s| !s.is_empty()) {
            pending_i.push(item.to_owned());
        } else if let Some(item) = line.strip_prefix("U ").map(str::trim).filter(|s| !s.is_empty()) {
            pending_u.push(item.to_owned());
        }
    }

    // Apply any trailing `U part:<name>` lines appended after the part stream.
    for u in &pending_u {
        if let Some(name) = u.strip_prefix("part:") {
            if let Some(pv) = parts.get_mut(name) {
                pv.status = VerdictStatus::NoAnswer;
                if !pv.items.contains(u) {
                    pv.items.push(u.clone());
                }
            }
        }
    }

    // Apply trailing `I <item>` lines when there is a single un-`U` non-zero part and no unanswered marker.
    if !pending_i.is_empty() && !global_unanswered {
        let candidates: Vec<String> = parts
            .iter()
            .filter(|(_, pv)| {
                pv.exit.is_some_and(|c| c != 0)
                    && pv.status == VerdictStatus::NoAnswer
                    && pv.items.is_empty()
            })
            .map(|(k, _)| k.clone())
            .collect();
        if candidates.len() == 1 {
            if let Some(pv) = parts.get_mut(&candidates[0]) {
                pv.status = VerdictStatus::Fail;
                pv.items = pending_i;
            }
        }
    }

    ParsedGateLog {
        parts,
        gate_done: saw_done && !protocol_invalid && !global_unanswered,
        unanswered_marker: global_unanswered,
    }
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

fn resolve_attribution(
    verdict: VerdictStatus,
    kind: VerdictKind,
    head: &str,
    class: Option<FailureClass>,
    whose: Option<&str>,
) -> (VerdictStatus, FailureClass, String, bool) {
    // A caller that names a failure class for a log whose parts all read pass (receipt_run's red: the job exited
    // non-zero after every part said exit 0 and "land-gate: done") holds two readings that disagree. Neither
    // stands as a pass, and neither charges a tip: it is could_not_measure.
    let contradicts_pass = verdict == VerdictStatus::Pass
        && matches!(
            class,
            Some(
                FailureClass::Change
                    | FailureClass::Trunk
                    | FailureClass::Node
                    | FailureClass::Infra
                    | FailureClass::Unanswered
            )
        );
    let (class, whose) = if contradicts_pass {
        (Some(FailureClass::CouldNotMeasure), Some("could_not_measure"))
    } else {
        (class, whose)
    };
    let explicit_whose = whose.map(str::trim).filter(|s| !s.is_empty());
    let explicit_cnm = class == Some(FailureClass::CouldNotMeasure)
        || explicit_whose == Some("could_not_measure");
    // A could-not-measure outcome is its own kind: rerun once elsewhere, never bisect, never charge a tip.
    let effective_verdict = if explicit_cnm {
        VerdictStatus::NoAnswer
    } else {
        verdict
    };
    let resolved_class = match effective_verdict {
        VerdictStatus::Pass => class.unwrap_or(FailureClass::Clean),
        VerdictStatus::Fail => match class {
            Some(c) if c != FailureClass::Clean => c,
            _ if kind == VerdictKind::Baseline => FailureClass::Trunk,
            _ => FailureClass::Change,
        },
        VerdictStatus::NoAnswer => match class {
            Some(c) if c != FailureClass::Clean => c,
            _ => FailureClass::CouldNotMeasure,
        },
    };
    let resolved_whose = match explicit_whose {
        Some(w) if !(effective_verdict != VerdictStatus::Pass && w == "none") => w.to_owned(),
        _ => match resolved_class {
            FailureClass::Clean => "none".to_owned(),
            FailureClass::Trunk => "trunk".to_owned(),
            FailureClass::Change => {
                if head.is_empty() {
                    "change".to_owned()
                } else {
                    format!("candidate:{}", git::short(head))
                }
            }
            FailureClass::Flake => "flake".to_owned(),
            FailureClass::Load => "load".to_owned(),
            FailureClass::Node => "node".to_owned(),
            FailureClass::CouldNotMeasure => "could_not_measure".to_owned(),
            FailureClass::Infra | FailureClass::Unanswered => "infra".to_owned(),
        },
    };
    let cnm = explicit_cnm || effective_verdict == VerdictStatus::NoAnswer;
    (effective_verdict, resolved_class, resolved_whose, cnm)
}

/// Write a MAC-signed tree-keyed verdict entry into `<verdict_store>/trees/<tree>.json`.
pub fn put_tree_verdict(
    root: &Path,
    fleet_home: &Path,
    fab_home: &Path,
    input: &PutTreeVerdict,
) -> Result<(PathBuf, TreeVerdictEntry), String> {
    put_tree_verdict_attributed(root, fleet_home, fab_home, input, None, None)
}

/// Write a MAC-signed tree-keyed verdict entry with explicit failure attribution (`class`, `whose`).
pub fn put_tree_verdict_attributed(
    root: &Path,
    fleet_home: &Path,
    fab_home: &Path,
    input: &PutTreeVerdict,
    class: Option<FailureClass>,
    whose: Option<&str>,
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
    let (expected_parts, parts, raw_verdict) =
        compute_verdict(&input.expected_parts, &input.parts, input.gate_done);
    let (verdict, resolved_class, resolved_whose, could_not_measure) =
        resolve_attribution(raw_verdict, input.kind, &input.head, class, whose);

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
        class: Some(resolved_class),
        whose: Some(resolved_whose),
        could_not_measure,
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

/// Load and MAC-verify `<verdict_store>/trees/<tree>.json` and return the best verified `Pass`
/// entry for `(tree, base)` (preferring exact `base`, then full cone `"*"`, then newest `at`).
/// Fails closed (`None`) on absent, tampered, `Fail`, `NoAnswer`, or incomplete part verdicts.
pub fn latest_verified_pass_for_tree(
    root: &Path,
    fleet_home: &Path,
    fab_home: &Path,
    tree: &str,
    base: &str,
) -> Option<TreeVerdictEntry> {
    if !git::is_oid(tree) || !git::is_oid(base) {
        return None;
    }
    let dir = tree_verdict_dir(root, fleet_home)?;
    let path = dir.join(format!("{tree}.json"));
    let LoadedFile::Valid(file) = load_and_verify_file(&path, fab_home, tree) else {
        return None;
    };
    let mut best: Option<(bool, bool, f64, TreeVerdictEntry)> = None;
    for entry in file.entries {
        if entry.verdict != VerdictStatus::Pass
            || entry.is_could_not_measure()
            || entry.expected_parts.is_empty()
            || entry.parts.is_empty()
            || !entry.at.is_finite()
        {
            continue;
        }
        let (_, _, recomputed) = compute_verdict(&entry.expected_parts, &entry.parts, true);
        if recomputed != VerdictStatus::Pass {
            continue;
        }
        let exact_base = entry.base == base;
        if !exact_base && !is_ancestor(root, fleet_home, &entry.base, base) {
            continue;
        }
        let full_cone = entry.cone == "*";
        let replace = match &best {
            None => true,
            Some((b_exact, b_full, b_at, _)) => {
                (exact_base, full_cone) > (*b_exact, *b_full)
                    || ((exact_base, full_cone) == (*b_exact, *b_full) && entry.at > *b_at)
            }
        };
        if replace {
            best = Some((exact_base, full_cone, entry.at, entry));
        }
    }
    best.map(|(_, _, _, e)| e)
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

const VERDICT_USAGE: &str = "\
usage: fleetd land-door verdict <put|get> [args...]
  put --tree OID --base OID --cone CONE --gate-id HEX --kind baseline|pregate|train|receipt|builder
      (--log PATH | --parts-json JSON) [--expected-part NAME ...] [--expected-parts CSV]
      [--head OID] [--job-id ID] [--class clean|change|trunk|flake|load|node|infra|unanswered]
      [--whose WHOSE] [--gate-done | --no-gate-done] [--now SECS]
      [--repo PATH] [--fleet-home PATH] [--fab-home PATH]
  get --tree OID --base OID --cone CONE --gate-id HEX [--reader NAME] [--max-age-s SECS]
      [--ancestor-base] [--now SECS] [--repo PATH] [--fleet-home PATH] [--fab-home PATH]";

fn next_val<'a>(args: &'a [String], i: &mut usize, flag: &str) -> Result<&'a str, (i32, String)> {
    *i += 1;
    args.get(*i)
        .map(String::as_str)
        .ok_or_else(|| (2, format!("verdict: missing value for {flag}")))
}

fn req_flag<T>(v: Option<T>, cmd: &str, flag: &str) -> Result<T, (i32, String)> {
    v.ok_or_else(|| (2, format!("verdict {cmd}: {flag} is required")))
}

fn parse_f64_flag(raw: &str, flag: &str) -> Result<f64, (i32, String)> {
    raw.parse::<f64>()
        .ok()
        .filter(|v| v.is_finite())
        .ok_or_else(|| (2, format!("verdict: invalid number for {flag}: {raw:?}")))
}

fn parse_u64_flag(raw: &str, flag: &str) -> Result<u64, (i32, String)> {
    raw.parse::<u64>()
        .map_err(|_| (2, format!("verdict: invalid integer for {flag}: {raw:?}")))
}

fn now_unix_f64() -> f64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs_f64())
        .unwrap_or(0.0)
}

fn default_homes(fleet_home: Option<PathBuf>, fab_home: Option<PathBuf>) -> (PathBuf, PathBuf) {
    let fleet = fleet_home.unwrap_or_else(|| super::env_home("FLEET_HOME", ".fleet"));
    let fab = fab_home
        .or_else(fleetd_infra::fabhome::fab_home)
        .unwrap_or_else(|| super::env_home("FAB_HOME", ".fab"));
    (fleet, fab)
}

fn write_json(out: &mut dyn Write, val: &Value) -> Result<(), (i32, String)> {
    let encoded = serde_json::to_string(val)
        .map_err(|e| (1, format!("verdict: json encode failed: {e}")))?;
    writeln!(out, "{encoded}").map_err(|e| (1, format!("verdict: stdout write failed: {e}")))
}

/// CLI entrypoint for `fleetd land-door verdict <put|get> ...`.
pub fn cli_run(args: &[String], stdout: &mut dyn Write) -> Result<i32, (i32, String)> {
    let Some((sub, rest)) = args.split_first() else {
        return Err((2, VERDICT_USAGE.to_owned()));
    };
    match sub.as_str() {
        "--help" | "-h" => {
            writeln!(stdout, "{VERDICT_USAGE}")
                .map_err(|e| (1, format!("verdict: stdout write failed: {e}")))?;
            Ok(0)
        }
        "put" => cli_put(rest, stdout),
        "get" => cli_get(rest, stdout),
        other => Err((2, format!("verdict: unknown subcommand {other:?}\n{VERDICT_USAGE}"))),
    }
}

fn cli_put(args: &[String], stdout: &mut dyn Write) -> Result<i32, (i32, String)> {
    let mut repo = PathBuf::from(".");
    let mut fleet_home: Option<PathBuf> = None;
    let mut fab_home: Option<PathBuf> = None;
    let mut tree: Option<String> = None;
    let mut base: Option<String> = None;
    let mut cone: Option<String> = None;
    let mut gate_id: Option<String> = None;
    let mut head = String::new();
    let mut job_id = String::new();
    let mut kind: Option<VerdictKind> = None;
    let mut class: Option<FailureClass> = None;
    let mut whose: Option<String> = None;
    let mut expected_parts: Vec<String> = Vec::new();
    let mut log_path: Option<PathBuf> = None;
    let mut parts_json: Option<String> = None;
    let mut gate_done_flag: Option<bool> = None;
    let mut at = now_unix_f64();

    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--repo" => repo = PathBuf::from(next_val(args, &mut i, "--repo")?),
            "--fleet-home" => fleet_home = Some(PathBuf::from(next_val(args, &mut i, "--fleet-home")?)),
            "--fab-home" => fab_home = Some(PathBuf::from(next_val(args, &mut i, "--fab-home")?)),
            "--tree" => tree = Some(next_val(args, &mut i, "--tree")?.to_owned()),
            "--base" => base = Some(next_val(args, &mut i, "--base")?.to_owned()),
            "--cone" => cone = Some(next_val(args, &mut i, "--cone")?.to_owned()),
            "--gate-id" => gate_id = Some(next_val(args, &mut i, "--gate-id")?.to_owned()),
            "--head" => head = next_val(args, &mut i, "--head")?.to_owned(),
            "--job-id" => job_id = next_val(args, &mut i, "--job-id")?.to_owned(),
            "--kind" => {
                let raw = next_val(args, &mut i, "--kind")?;
                kind = Some(VerdictKind::parse(raw).map_err(|e| (2, format!("verdict put: {e}")))?);
            }
            "--class" => {
                let raw = next_val(args, &mut i, "--class")?;
                class =
                    Some(FailureClass::parse(raw).map_err(|e| (2, format!("verdict put: {e}")))?);
            }
            "--whose" => whose = Some(next_val(args, &mut i, "--whose")?.to_owned()),
            "--could-not-measure" => {
                class = Some(FailureClass::CouldNotMeasure);
                whose = Some("could_not_measure".to_owned());
            }
            "--expected-part" => {
                expected_parts.push(next_val(args, &mut i, "--expected-part")?.to_owned());
            }
            "--expected-parts" => {
                let csv = next_val(args, &mut i, "--expected-parts")?;
                for piece in csv.split(',') {
                    let trimmed = piece.trim();
                    if !trimmed.is_empty() {
                        expected_parts.push(trimmed.to_owned());
                    }
                }
            }
            "--log" => log_path = Some(PathBuf::from(next_val(args, &mut i, "--log")?)),
            "--parts-json" => parts_json = Some(next_val(args, &mut i, "--parts-json")?.to_owned()),
            "--gate-done" => gate_done_flag = Some(true),
            "--no-gate-done" => gate_done_flag = Some(false),
            "--now" | "--at" => {
                let flag = args[i].as_str();
                at = parse_f64_flag(next_val(args, &mut i, flag)?, flag)?;
            }
            other => return Err((2, format!("verdict put: unknown arg {other:?}"))),
        }
        i += 1;
    }

    let tree = req_flag(tree, "put", "--tree")?;
    let base = req_flag(base, "put", "--base")?;
    let cone = req_flag(cone, "put", "--cone")?;
    let gate_id = req_flag(gate_id, "put", "--gate-id")?;
    let kind = req_flag(kind, "put", "--kind")?;

    let (parts, gate_done) = match (log_path, parts_json) {
        (Some(_), Some(_)) => {
            return Err((2, "verdict put: --log and --parts-json are mutually exclusive".to_owned()));
        }
        (None, None) => {
            return Err((2, "verdict put: one of --log or --parts-json is required".to_owned()));
        }
        (Some(path), None) => {
            let bytes = read_regular(&path)
                .map_err(|e| (1, format!("verdict put: read {}: {e}", path.display())))?;
            let text = String::from_utf8_lossy(&bytes);
            let parsed = parse_land_gate_log(&text);
            // --gate-done can NEVER override a missing land-gate: done or unanswered marker in --log.
            let done = parsed.gate_done && gate_done_flag != Some(false);
            (parsed.parts, done)
        }
        (None, Some(raw)) => {
            let parsed: BTreeMap<String, PartVerdict> = serde_json::from_str(&raw)
                .map_err(|e| (2, format!("verdict put: invalid --parts-json: {e}")))?;
            (parsed, gate_done_flag.unwrap_or(true))
        }
    };

    let (fleet_home, fab_home) = default_homes(fleet_home, fab_home);
    let input = PutTreeVerdict {
        tree,
        base,
        cone,
        gate_id,
        head,
        job_id,
        kind,
        at,
        expected_parts,
        parts,
        gate_done,
    };
    let (path, entry) =
        put_tree_verdict_attributed(&repo, &fleet_home, &fab_home, &input, class, whose.as_deref())
            .map_err(|e| (1, format!("verdict put: {e}")))?;
    write_json(
        stdout,
        &json!({
            "status": "stored",
            "path": path.to_string_lossy(),
            "tree": entry.tree,
            "verdict": entry.verdict.as_str(),
            "entry": entry,
        }),
    )?;
    Ok(0)
}

fn cli_get(args: &[String], stdout: &mut dyn Write) -> Result<i32, (i32, String)> {
    let mut repo = PathBuf::from(".");
    let mut fleet_home: Option<PathBuf> = None;
    let mut fab_home: Option<PathBuf> = None;
    let mut tree: Option<String> = None;
    let mut base: Option<String> = None;
    let mut cone: Option<String> = None;
    let mut gate_id: Option<String> = None;
    let mut max_age_s = DEFAULT_MAX_AGE_S;
    let mut now = now_unix_f64();
    let mut ancestor_base = false;
    let mut reader = std::env::var("LAND_VERDICT_READER")
        .ok()
        .map(|v| v.trim().to_owned())
        .filter(|v| !v.is_empty())
        .unwrap_or_else(|| "cli".to_owned());

    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--repo" => repo = PathBuf::from(next_val(args, &mut i, "--repo")?),
            "--fleet-home" => fleet_home = Some(PathBuf::from(next_val(args, &mut i, "--fleet-home")?)),
            "--fab-home" => fab_home = Some(PathBuf::from(next_val(args, &mut i, "--fab-home")?)),
            "--tree" => tree = Some(next_val(args, &mut i, "--tree")?.to_owned()),
            "--base" => base = Some(next_val(args, &mut i, "--base")?.to_owned()),
            "--cone" => cone = Some(next_val(args, &mut i, "--cone")?.to_owned()),
            "--gate-id" => gate_id = Some(next_val(args, &mut i, "--gate-id")?.to_owned()),
            "--reader" => reader = next_val(args, &mut i, "--reader")?.to_owned(),
            "--max-age-s" => {
                max_age_s = parse_u64_flag(next_val(args, &mut i, "--max-age-s")?, "--max-age-s")?;
            }
            "--now" => now = parse_f64_flag(next_val(args, &mut i, "--now")?, "--now")?,
            "--ancestor-base" => ancestor_base = true,
            other => return Err((2, format!("verdict get: unknown arg {other:?}"))),
        }
        i += 1;
    }

    let tree = req_flag(tree, "get", "--tree")?;
    let base = req_flag(base, "get", "--base")?;
    let cone = req_flag(cone, "get", "--cone")?;
    let gate_id = req_flag(gate_id, "get", "--gate-id")?;
    let (fleet_home, fab_home) = default_homes(fleet_home, fab_home);

    let query = TreeVerdictQuery {
        tree: &tree,
        base: &base,
        cone: &cone,
        gate_id: &gate_id,
        max_age_s,
        now,
        ancestor_base,
    };
    let res = get_tree_verdict(&repo, &fleet_home, &fab_home, &query);
    log_tree_verdict_read(&repo, &fleet_home, &reader, &query, &res);

    match res {
        TreeVerdictRead::Found(entry) => {
            let code = match entry.verdict {
                VerdictStatus::Pass => 0,
                VerdictStatus::Fail => 4,
                VerdictStatus::NoAnswer => 5,
            };
            write_json(
                stdout,
                &json!({
                    "found": true,
                    "verdict": entry.verdict.as_str(),
                    "could_not_measure": entry.is_could_not_measure(),
                    "entry": entry,
                }),
            )?;
            Ok(code)
        }
        TreeVerdictRead::Absent => {
            write_json(
                stdout,
                &json!({
                    "found": false,
                    "verdict": "absent",
                }),
            )?;
            Ok(3)
        }
        TreeVerdictRead::Rejected(reason) => {
            write_json(
                stdout,
                &json!({
                    "found": false,
                    "rejected": true,
                    "reason": reason,
                }),
            )?;
            Ok(1)
        }
    }
}
