//! Pure land door settings, reversibility derivation, speculative depth derivation,
//! selection input digesting, delta planning with unmodelled-input widening, and
//! attribution-first suspect/bisect planning.

use fleetd_infra::crypto::sha256_hex;
use serde_json::{Map, Value};
use std::collections::{BTreeMap, BTreeSet};
use std::fmt;

/// Runtime settings for the land door (never hand-set train width, speculative depth,
/// or a per-batch door-closing lease).
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct DoorSettings {
    pub engine_enabled: bool,
    pub max_speculative_fab_cores: u32,
    pub cores_per_compose: u32,
    pub p0_priority: String,
    pub compiler_use: String,
    pub cas_retries: u32,
    pub unanswered_retries: u32,
    pub wait_p50_target_s: u64,
    pub wait_p90_target_s: u64,
    pub irreversible_globs: Vec<String>,
    pub halted_reason: Option<String>,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum SettingsError {
    InvalidJson(String),
    NotObject,
}

impl fmt::Display for SettingsError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InvalidJson(msg) => write!(f, "invalid settings json: {msg}"),
            Self::NotObject => f.write_str("settings json root must be an object"),
        }
    }
}

impl std::error::Error for SettingsError {}

impl Default for DoorSettings {
    fn default() -> Self {
        Self {
            engine_enabled: true,
            max_speculative_fab_cores: 48,
            cores_per_compose: 12,
            p0_priority: "p0".to_owned(),
            compiler_use: "rust".to_owned(),
            cas_retries: 5,
            unanswered_retries: 3,
            wait_p50_target_s: 300,
            wait_p90_target_s: 900,
            irreversible_globs: vec![
                "*/migrations/*".to_owned(),
                "migrations/*".to_owned(),
                "*.sql".to_owned(),
                "checks/settings.json".to_owned(),
                "*shipped_*.json".to_owned(),
                "*defaults*.json".to_owned(),
                "ledger/manifest.json".to_owned(),
            ],
            halted_reason: None,
        }
    }
}

impl DoorSettings {
    /// Parse door settings from JSON at a specific unix epoch timestamp (`_settings_until` aware).
    pub fn from_settings_json_at(raw: &str, now_s: f64) -> Result<Self, SettingsError> {
        let value: Value =
            serde_json::from_str(raw).map_err(|e| SettingsError::InvalidJson(e.to_string()))?;
        let obj = value.as_object().ok_or(SettingsError::NotObject)?;
        let mut s = Self::default();
        if let Some(enabled) = lookup_at(obj, "engine_enabled", now_s).and_then(Value::as_bool) {
            s.engine_enabled = enabled;
        }
        if let Some(n) = lookup_u64_at(obj, "max_speculative_fab_cores", now_s) {
            s.max_speculative_fab_cores = n.clamp(1, 1024) as u32;
        }
        if let Some(n) = lookup_u64_at(obj, "cores_per_compose", now_s) {
            s.cores_per_compose = n.clamp(1, 256) as u32;
        }
        if let Some(v) = lookup_nonempty_str_at(obj, "p0_priority", now_s) {
            s.p0_priority = v;
        }
        if let Some(v) = lookup_nonempty_str_at(obj, "compiler_use", now_s) {
            s.compiler_use = v;
        }
        if let Some(n) = lookup_u64_at(obj, "cas_retries", now_s) {
            s.cas_retries = n.clamp(1, 32) as u32;
        }
        if let Some(n) = lookup_u64_at(obj, "unanswered_retries", now_s) {
            s.unanswered_retries = n.clamp(0, 16) as u32;
        }
        if let Some(n) = lookup_u64_at(obj, "wait_p50_target_s", now_s) {
            s.wait_p50_target_s = n.clamp(10, 86_400);
        }
        if let Some(n) = lookup_u64_at(obj, "wait_p90_target_s", now_s) {
            s.wait_p90_target_s = n.clamp(10, 172_800);
        }
        s.wait_p90_target_s = s.wait_p90_target_s.max(s.wait_p50_target_s);
        if let Some(Value::Array(items)) = lookup_at(obj, "irreversible_globs", now_s) {
            let globs: Vec<String> = items
                .iter()
                .filter_map(Value::as_str)
                .map(str::trim)
                .filter(|g| !g.is_empty())
                .map(str::to_owned)
                .collect();
            if !globs.is_empty() {
                s.irreversible_globs = globs;
            }
        }
        if let Some(v) = lookup_at(obj, "halted_reason", now_s) {
            s.halted_reason = v
                .as_str()
                .map(str::trim)
                .filter(|r| !r.is_empty())
                .map(str::to_owned);
        }
        Ok(s)
    }

    /// Parse door settings from JSON (accepts flat keys, `land.door.<key>`, or nested
    /// `{"land":{"door":{...}}}`), validating and clamping numeric bounds.
    pub fn from_settings_json(raw: &str) -> Result<Self, SettingsError> {
        let now_s = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_secs_f64())
            .unwrap_or(0.0);
        Self::from_settings_json_at(raw, now_s)
    }
}

fn over<'a>(obj: &'a Map<String, Value>, key: &str, at: f64) -> Option<&'a Value> {
    fleetd_infra::settings_until::over(obj, key, at)
}

fn lookup_at<'a>(obj: &'a Map<String, Value>, key: &str, at: f64) -> Option<&'a Value> {
    let dotted = format!("land.door.{key}");
    if obj.contains_key(&dotted) {
        return over(obj, &dotted, at);
    }
    if obj.contains_key(key) {
        return over(obj, key, at);
    }
    obj.get("land")
        .and_then(|l| l.get("door"))
        .and_then(|d| d.get(key))
}

fn lookup_u64_at(obj: &Map<String, Value>, key: &str, at: f64) -> Option<u64> {
    lookup_at(obj, key, at).and_then(Value::as_u64)
}

fn lookup_nonempty_str_at(obj: &Map<String, Value>, key: &str, at: f64) -> Option<String> {
    lookup_at(obj, key, at)
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned)
}

/// Derive speculative compose depth from queue demand, recent red rate, and the Fab core ceiling.
pub fn derive_speculative_depth(
    ready_count: usize,
    recent_red_rate: f64,
    settings: &DoorSettings,
) -> usize {
    if ready_count == 0 || settings.halted_reason.is_some() {
        return 0;
    }
    let ceiling = (settings.max_speculative_fab_cores / settings.cores_per_compose.max(1)).max(1)
        as usize;
    if recent_red_rate.is_nan() {
        return 1;
    }
    let rate = recent_red_rate.clamp(0.0, 1.0);
    if rate >= 0.25 {
        return 1;
    }
    if rate < 0.05 {
        return ceiling.min(ready_count);
    }
    let scaled = ((ceiling as f64) * 0.5_f64.powf((rate - 0.05) / 0.10)).round() as usize;
    scaled.clamp(1, ceiling).min(ready_count)
}

/// Derive whether a ticket is reversible. A caller can force `false`, never `true`.
pub fn derive_reversible(
    touched_paths: &[String],
    touches_manifest_pin: bool,
    caller_declared_irreversible: bool,
    settings: &DoorSettings,
) -> bool {
    if caller_declared_irreversible || touches_manifest_pin {
        return false;
    }
    !touched_paths.iter().any(|path| {
        let Some(norm) = normalize_rel_path(path) else {
            return true;
        };
        settings
            .irreversible_globs
            .iter()
            .any(|glob| glob_match(glob, &norm))
    })
}

/// Exact file entry inside a selection closure; `blob_oid: None` records explicit absence.
#[derive(Clone, Debug, Eq, PartialEq, Ord, PartialOrd)]
pub struct TreeEntry {
    pub path: String,
    pub mode: u32,
    pub blob_oid: Option<String>,
}

/// Complete modeled input closure for one verification selection.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct SelectionClosure {
    pub selection_id: String,
    pub entries: Vec<TreeEntry>,
    pub toolchain_inputs: Vec<TreeEntry>,
    pub gate_env_digest: String,
    pub pinned_manifest_commit: Option<String>,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum PlanError {
    EmptySelectionId,
    EmptyGateEnvDigest,
    UnpinnedManifestCommit { selection_id: String },
}

impl fmt::Display for PlanError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::EmptySelectionId => f.write_str("selection_id must not be empty"),
            Self::EmptyGateEnvDigest => f.write_str("gate_env_digest must not be empty"),
            Self::UnpinnedManifestCommit { selection_id } => {
                write!(
                    f,
                    "selection {selection_id} requires a pinned 40-hex lowercase manifest commit"
                )
            }
        }
    }
}

impl std::error::Error for PlanError {}

impl SelectionClosure {
    /// Canonical SHA-256 digest over sorted `(path, mode, presence/blob_oid)`, toolchain inputs,
    /// `gate_env_digest`, and pinned 40-hex lowercase `prior_commit`.
    pub fn input_digest(&self) -> Result<String, PlanError> {
        if self.selection_id.trim().is_empty() {
            return Err(PlanError::EmptySelectionId);
        }
        if self.gate_env_digest.trim().is_empty() {
            return Err(PlanError::EmptyGateEnvDigest);
        }
        let needs_manifest_pin = self.selection_id == "ledger/check.py"
            || self.selection_id.contains("ledger/check.py")
            || self.entries.iter().any(|e| {
                matches!(
                    normalize_rel_path(&e.path).as_deref(),
                    Some("ledger/check.py" | "ledger/manifest.json")
                )
            });
        match self.pinned_manifest_commit.as_deref() {
            Some(pin) if is_sha1_lower_hex(pin) => {}
            Some(_) => {
                return Err(PlanError::UnpinnedManifestCommit {
                    selection_id: self.selection_id.clone(),
                });
            }
            None if needs_manifest_pin => {
                return Err(PlanError::UnpinnedManifestCommit {
                    selection_id: self.selection_id.clone(),
                });
            }
            None => {}
        }

        let mut buf = Vec::with_capacity(256);
        buf.extend_from_slice(b"fleet.land.door.selection.v1\0");
        push_len_bytes(&mut buf, self.selection_id.as_bytes());
        push_len_bytes(&mut buf, self.gate_env_digest.as_bytes());
        match self.pinned_manifest_commit.as_deref() {
            Some(pin) => {
                buf.push(b'P');
                push_len_bytes(&mut buf, pin.as_bytes());
            }
            None => buf.push(b'N'),
        }
        push_sorted_entries(&mut buf, b'E', &self.entries);
        push_sorted_entries(&mut buf, b'T', &self.toolchain_inputs);
        Ok(sha256_hex(&buf))
    }
}

fn is_sha1_lower_hex(s: &str) -> bool {
    s.len() == 40
        && s.bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
        && !s.bytes().all(|b| b == b'0')
}

fn push_len_bytes(buf: &mut Vec<u8>, bytes: &[u8]) {
    buf.extend_from_slice(&(bytes.len() as u64).to_be_bytes());
    buf.extend_from_slice(bytes);
}

fn push_sorted_entries(buf: &mut Vec<u8>, tag: u8, entries: &[TreeEntry]) {
    let mut sorted = entries.to_vec();
    sorted.sort();
    buf.push(tag);
    buf.extend_from_slice(&(sorted.len() as u64).to_be_bytes());
    for entry in &sorted {
        push_len_bytes(buf, entry.path.as_bytes());
        buf.extend_from_slice(&entry.mode.to_be_bytes());
        match entry.blob_oid.as_deref() {
            Some(oid) => {
                buf.push(1);
                push_len_bytes(buf, oid.as_bytes());
            }
            None => buf.push(0),
        }
    }
}

/// Reusable green verdict keyed by `(selection_id, input_digest, gate_env_digest)`.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct KeptVerdict {
    pub selection_id: String,
    pub input_digest: String,
    pub gate_env_digest: String,
    pub job_id: String,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum PlannedSelectionStatus {
    Reused { original_job_id: String },
    Needed,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct PlannedSelection {
    pub selection_id: String,
    pub input_digest: String,
    pub gate_env_digest: String,
    pub status: PlannedSelectionStatus,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct DeltaPlan {
    pub widened_by_unmodelled: Vec<String>,
    pub selections: Vec<PlannedSelection>,
}

/// A ticket's builder gate is a fab job id (`job_` + letters or digits) and nothing else,
/// mirroring the Bash door's `LAND_BUILDER_GATE_JOB` guard (scripts/land:1636).
pub fn valid_builder_gate_job(id: &str) -> bool {
    let Some(rest) = id.strip_prefix("job_") else {
        return false;
    };
    !rest.is_empty() && rest.bytes().all(|b| b.is_ascii_alphanumeric())
}

/// The Bash door's pre-gate skip decision for one ticket (scripts/land:4604-4612): a ticket
/// whose builder gate is a fab job id skips its own pre-gate — the builder's green verdict is
/// carried on the ticket and the door's plan reuses it instead of re-gating. `None` when the
/// ticket names no builder gate (the normal re-gate path); `Some(job_id)` when its builder gate
/// stands and the ticket's verdict rides the door.
pub fn builder_gate_reuse(builder_gate: Option<&str>) -> Option<&str> {
    // No trim: the Bash guard regexes the raw value, so "job_12 " is rejected there too.
    let job = builder_gate?;
    if !valid_builder_gate_job(job) {
        return None;
    }
    Some(job)
}

/// Plan which selections can reuse a kept green verdict and which must run off-lock.
/// Any changed path outside `modeled_paths` widens to rerun every selection.
pub fn plan_delta(
    composed_closures: &[SelectionClosure],
    changed_paths: &[String],
    modeled_paths: &BTreeSet<String>,
    kept_verdicts: &[KeptVerdict],
) -> Result<DeltaPlan, PlanError> {
    let mut digested = Vec::with_capacity(composed_closures.len());
    for closure in composed_closures {
        digested.push((closure, closure.input_digest()?));
    }

    let unmodelled: BTreeSet<String> = changed_paths
        .iter()
        .filter(|p| !modeled_paths.contains(p.as_str()))
        .cloned()
        .collect();
    let widened_by_unmodelled: Vec<String> = unmodelled.into_iter().collect();
    let widened = !widened_by_unmodelled.is_empty();

    let selections = digested
        .into_iter()
        .map(|(closure, input_digest)| {
            let status = if widened {
                PlannedSelectionStatus::Needed
            } else {
                kept_verdicts
                    .iter()
                    .find(|v| {
                        v.selection_id == closure.selection_id
                            && v.input_digest == input_digest
                            && v.gate_env_digest == closure.gate_env_digest
                            && !v.job_id.trim().is_empty()
                    })
                    .map(|v| PlannedSelectionStatus::Reused {
                        original_job_id: v.job_id.clone(),
                    })
                    .unwrap_or(PlannedSelectionStatus::Needed)
            };
            PlannedSelection {
                selection_id: closure.selection_id.clone(),
                input_digest,
                gate_env_digest: closure.gate_env_digest.clone(),
                status,
            }
        })
        .collect();

    Ok(DeltaPlan {
        widened_by_unmodelled,
        selections,
    })
}

/// Attribution-first suspect lookup: tickets in `compose_tickets` whose touched paths intersect
/// the failed selection's closure paths/globs, preserving compose order.
pub fn suspects(
    failed_selection: &str,
    compose_tickets: &[String],
    ticket_touched_paths: &BTreeMap<String, Vec<String>>,
    selection_closure_paths: &BTreeMap<String, Vec<String>>,
) -> Vec<String> {
    let Some(closure_patterns) = selection_closure_paths.get(failed_selection) else {
        return Vec::new();
    };
    let mut seen = BTreeSet::new();
    let mut out = Vec::new();
    for ticket_id in compose_tickets {
        if !seen.insert(ticket_id.as_str()) {
            continue;
        }
        let Some(touched) = ticket_touched_paths.get(ticket_id) else {
            continue;
        };
        let hits = touched.iter().any(|path| {
            let candidate = normalize_rel_path(path);
            let effective = candidate.as_deref().unwrap_or(path.as_str());
            closure_patterns
                .iter()
                .any(|pat| glob_match(pat, effective))
        });
        if hits {
            out.push(ticket_id.clone());
        }
    }
    out
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum BisectSplit {
    Empty,
    EjectSingle(String),
    IsolateSuspects {
        suspects: Vec<String>,
        remainder: Vec<String>,
    },
    BinarySplit {
        left: Vec<String>,
        right: Vec<String>,
    },
}

/// Attribution-first bisect split: isolate suspects from the non-suspect remainder first,
/// falling back to a binary split when an interaction spans all or none of the tickets.
pub fn bisect_split(tickets: &[String], suspects: &[String]) -> BisectSplit {
    if tickets.is_empty() {
        return BisectSplit::Empty;
    }
    if tickets.len() == 1 {
        return BisectSplit::EjectSingle(tickets[0].clone());
    }
    let suspect_set: BTreeSet<&str> = suspects.iter().map(String::as_str).collect();
    let mut isolated = Vec::new();
    let mut remainder = Vec::new();
    for ticket in tickets {
        if suspect_set.contains(ticket.as_str()) {
            isolated.push(ticket.clone());
        } else {
            remainder.push(ticket.clone());
        }
    }
    if !isolated.is_empty() && !remainder.is_empty() {
        return BisectSplit::IsolateSuspects {
            suspects: isolated,
            remainder,
        };
    }
    let mid = tickets.len() / 2;
    BisectSplit::BinarySplit {
        left: tickets[..mid].to_vec(),
        right: tickets[mid..].to_vec(),
    }
}

fn normalize_rel_path(path: &str) -> Option<String> {
    if path.is_empty()
        || path.contains('\0')
        || path.starts_with('/')
        || path.starts_with('\\')
        || (path.len() >= 2 && path.as_bytes()[1] == b':')
    {
        return None;
    }
    let mut parts: Vec<&str> = Vec::new();
    for seg in path.split(['/', '\\']) {
        if seg.is_empty() || seg == "." {
            continue;
        }
        if seg == ".." {
            parts.pop()?;
            continue;
        }
        parts.push(seg);
    }
    if parts.is_empty() {
        return None;
    }
    Some(parts.join("/"))
}

fn glob_match(pattern: &str, path: &str) -> bool {
    let p = pattern.strip_prefix("./").unwrap_or(pattern).as_bytes();
    let t = path.strip_prefix("./").unwrap_or(path).as_bytes();
    let (mut pi, mut ti) = (0usize, 0usize);
    let (mut star_p, mut star_t) = (None, 0usize);
    while ti < t.len() {
        if pi < p.len() && (p[pi] == b'?' || p[pi] == t[ti]) {
            pi += 1;
            ti += 1;
        } else if pi < p.len() && p[pi] == b'*' {
            star_p = Some(pi);
            star_t = ti;
            pi += 1;
        } else if let Some(sp) = star_p {
            pi = sp + 1;
            star_t += 1;
            ti = star_t;
        } else {
            return false;
        }
    }
    while pi < p.len() && p[pi] == b'*' {
        pi += 1;
    }
    pi == p.len()
}

#[cfg(test)]
mod hardening_w4_tests {
    use super::*;

    #[test]
    fn derive_reversible_refuses_non_canonical_and_traversal_paths() {
        let settings = DoorSettings::default();
        for path in [
            "././checks/settings.json",
            "checks/./settings.json",
            "checks//settings.json",
            "foo/../checks/settings.json",
            "checks\\settings.json",
            "../checks/settings.json",
            "/checks/settings.json",
            "././ledger/manifest.json",
            "././migrations/001_init.rs",
        ] {
            assert!(
                !derive_reversible(&[path.to_owned()], false, false, &settings),
                "expected non-canonical/traversal path {path:?} to be irreversible"
            );
        }
        assert!(derive_reversible(
            &["rust/crates/a/src/lib.rs".to_owned()],
            false,
            false,
            &settings
        ));
    }

    #[test]
    fn input_digest_requires_manifest_pin_for_non_canonical_manifest_path() {
        for path in [
            "./ledger/manifest.json",
            "ledger/./manifest.json",
            "sub/../ledger/manifest.json",
            "./ledger/check.py",
        ] {
            let closure = SelectionClosure {
                selection_id: "sel".to_owned(),
                entries: vec![TreeEntry {
                    path: path.to_owned(),
                    mode: 0o100644,
                    blob_oid: Some("a".repeat(40)),
                }],
                toolchain_inputs: Vec::new(),
                gate_env_digest: "env".to_owned(),
                pinned_manifest_commit: None,
            };
            let res = closure.input_digest();
            assert!(
                matches!(res, Err(PlanError::UnpinnedManifestCommit { .. })),
                "expected UnpinnedManifestCommit for {path:?}, got {res:?}"
            );
        }
    }
}
