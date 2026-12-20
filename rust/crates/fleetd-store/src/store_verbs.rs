//! Typed store read, lifecycle, standing, and report verbs:
//! `list`, `get`, `counts`, `pinned`, `resolve`, `add`, `confirm`, `revise`, `evidence`,
//! `supersede`, `retire`, `retract`, `lint`, `doctor`, `backup`.

use crate::store_act;
use crate::store_cmd_read::merge_csv;
use crate::store_jit;
use crate::store_model::{
    act_route, cells, expired, gate_ids, host_generic_words, load_all_rows, lock_dir, parse_entry,
    publish_entry, read_host_generic_words, routes, scoped_roots, scoped_walk, slug, split_gate,
    unfuse_keywords, valid_type, write_entry_cas, Fence, Generic, StoreEntry, WriteError,
    STATUS_DELETE_ELIGIBLE, STATUS_LIVE, STATUS_PROVISIONAL, STATUS_RETIRED, STATUS_RETRACTED,
    STATUS_SUPERSEDED, TYPE_ORDER,
};
use crate::store_resolve::{self, Census, Lane};
use crate::time;
use fleetd_infra::crypto;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::collections::{BTreeMap, BTreeSet, HashSet};
use std::io;
use std::path::Path;
use std::time::{Duration, Instant};

fn read_regular_utf8(path: &Path) -> io::Result<String> {
    String::from_utf8(fleetd_infra::fs::read_regular(path)?)
        .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))
}

/// Filter parameters for `list`.
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct ListFilter {
    pub entry_type: Option<String>,
    pub status: Option<String>,
    pub project: Option<String>,
    pub include_expired: bool,
    pub include_dormant: bool,
}

/// Summary counts by type and status.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct StoreCounts {
    pub total: usize,
    pub by_type: BTreeMap<String, usize>,
    pub by_status: BTreeMap<String, usize>,
}

/// Output of `pinned`.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct PinnedReport {
    pub entries: Vec<StoreEntry>,
    pub count: usize,
    pub total_bytes: usize,
}

/// Request to add a new store entry.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct AddRequest {
    pub entry_type: String,
    pub id: String,
    pub statement: String,
    pub keywords: String,
    pub gloss: String,
    pub gates: String,
    pub load_class: String,
    pub status: String,
    pub confidence: f64,
    pub pin: bool,
    pub project: Option<String>,
    pub valid_until: String,
    pub body: String,
}

/// Request to revise an existing store entry.
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct ReviseRequest {
    pub statement: Option<String>,
    pub keywords: Option<String>,
    pub gloss: Option<String>,
    pub gates: Option<String>,
    pub load_class: Option<String>,
    pub valid_until: Option<String>,
    pub body: Option<String>,
    pub expected_sha256: Option<String>,
}

/// Lint issue discovered in a store entry.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct LintIssue {
    pub id: String,
    pub entry_type: String,
    pub code: String,
    pub message: String,
}

/// Doctor diagnostic report. A scan cut at its deadline is partial: `unscanned` files carry no verdict, so `ok` is false.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct DoctorReport {
    pub roots_checked: usize,
    /// Entry files the roots hold; `files_scanned + unscanned`.
    pub files_total: usize,
    pub files_scanned: usize,
    /// Files left unread when `store.doctor_deadline_ms` ran out: no verdict covers them.
    pub unscanned: usize,
    /// The deadline this scan ran under (`store.doctor_deadline_ms`).
    pub deadline_ms: u64,
    pub unreadable_files: Vec<String>,
    pub unparseable_files: Vec<String>,
    pub ok: bool,
}

/// `store.doctor_deadline_ms`'s shipped default (settings/shipped_fleet.json; parity-pinned by
/// `doctor_deadline_default_matches_the_shipped_catalog`). A raw `<state>/settings.json` override wins.
pub const DEFAULT_DOCTOR_DEADLINE_MS: u64 = 10_000;

/// How long one `store doctor` may scan before it answers with what it found: `store.doctor_deadline_ms`, else
/// [`DEFAULT_DOCTOR_DEADLINE_MS`]. Read per call.
pub fn doctor_deadline_ms(state_root: &Path) -> u64 {
    crate::settings_ops::raw_setting_value(state_root, "store.doctor_deadline_ms")
        .and_then(|v| v.as_u64())
        .filter(|&ms| ms > 0)
        .unwrap_or(DEFAULT_DOCTOR_DEADLINE_MS)
}

/// Read-only backup freshness status (`store backup` never runs restore).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum BackupFreshness {
    Fresh,
    Stale,
    Unknown,
}

/// Backup verification report.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct BackupReport {
    pub status: BackupFreshness,
    pub backup_day: Option<String>,
    pub age_hours: Option<u64>,
    pub reason: String,
}

/// Verb error type.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum VerbError {
    NotFound(String),
    InvalidArg(String),
    /// A check refused the write before anything was written (the capture replay).
    Refused(String),
    Write(WriteError),
}

impl std::fmt::Display for VerbError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::NotFound(m) => write!(f, "not found: {m}"),
            Self::InvalidArg(m) => write!(f, "invalid argument: {m}"),
            Self::Refused(m) => write!(f, "refused: {m}"),
            Self::Write(e) => write!(f, "{e}"),
        }
    }
}

impl std::error::Error for VerbError {}

impl From<WriteError> for VerbError {
    fn from(value: WriteError) -> Self {
        Self::Write(value)
    }
}

/// `store list`: list merged entries with optional filters.
/// When filtering to active statuses (`live`/`provisional`), superseded rows are excluded to match
/// injection and `fleet store list`.
pub fn list(state_root: &Path, filter: &ListFilter, now: f64) -> Vec<StoreEntry> {
    let rows = load_all_rows(state_root, filter.project.as_deref(), now);
    let active_only = filter
        .status
        .as_deref()
        .is_some_and(|s| matches!(s, STATUS_LIVE | STATUS_PROVISIONAL));
    let superseded = if active_only {
        store_resolve::superseded_row_indices(&rows, filter.project.as_deref(), now)
    } else {
        HashSet::new()
    };
    rows.into_iter()
        .enumerate()
        .filter(|(i, e)| {
            (!active_only || !superseded.contains(i))
                && filter.entry_type.as_deref().is_none_or(|t| e.entry_type == t)
                && filter.status.as_deref().is_none_or(|s| e.status == s)
                && (filter.include_expired || !expired(e, now))
                && (filter.include_dormant || e.load_class != "dormant")
        })
        .map(|(_, e)| e)
        .collect()
}

/// `store get <id|type:id>`: resolve a single entry by exact id, slug, or `type:id`.
pub fn get(state_root: &Path, query: &str, project: Option<&str>, now: f64) -> Option<StoreEntry> {
    let (want_type, want_slug) = split_gate(query);
    load_all_rows(state_root, project, now)
        .into_iter()
        .filter(|e| e.slug == want_slug && want_type.is_none_or(|t| e.entry_type == t))
        .min_by_key(|e| TYPE_ORDER.iter().position(|t| *t == e.entry_type).unwrap_or(TYPE_ORDER.len()))
}

/// `store counts`: tally entries by type and status.
pub fn counts(state_root: &Path, project: Option<&str>, now: f64) -> StoreCounts {
    let rows = load_all_rows(state_root, project, now);
    let mut out = StoreCounts { total: rows.len(), ..Default::default() };
    for e in rows {
        *out.by_type.entry(e.entry_type).or_insert(0) += 1;
        *out.by_status.entry(e.status).or_insert(0) += 1;
    }
    out
}

/// `store pinned`: return pinned or `load_class: always` live entries with byte stats.
pub fn pinned(state_root: &Path, project: Option<&str>, now: f64) -> PinnedReport {
    let rows = load_all_rows(state_root, project, now);
    let superseded = store_resolve::superseded_row_indices(&rows, project, now);
    let entries: Vec<StoreEntry> = rows
        .into_iter()
        .enumerate()
        .filter(|(i, e)| {
            !superseded.contains(i)
                && matches!(e.status.as_str(), STATUS_LIVE | STATUS_PROVISIONAL)
                && !expired(e, now)
                && (e.pin || e.load_class == "always")
        })
        .map(|(_, e)| e)
        .collect();
    let total_bytes = entries.iter().map(|e| e.whisper_line().len()).sum();
    let count = entries.len();
    PinnedReport { entries, count, total_bytes }
}

/// `store resolve`: prompt probe resolution through the stat-keyed JIT lane.
pub fn resolve(state_root: &Path, prompt: &str, project: Option<&str>, cap: usize, now: f64) -> Vec<(StoreEntry, f64)> {
    store_jit::resolve_prompt_scored_at(state_root, prompt, project, now, cap)
}

/// `store add`: create a new entry with CAS (must not already exist) and oracle re-parse.
pub fn add(state_root: &Path, req: AddRequest, now: f64) -> Result<(StoreEntry, String), VerbError> {
    add_captured(state_root, req, &Capture::default(), now).map(|(e, sha, _)| (e, sha))
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct Capture {
    pub fires: Vec<String>,
    pub quiet: Vec<String>,
}

/// What a passed capture replay proved.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct CaptureReceipt {
    pub fires: usize,
    pub quiet: usize,
}

enum CaptureCase<'a> {
    Text(&'a str),
    Act(bool),
}

fn bad_act(why: &str) -> VerbError {
    VerbError::InvalidArg(format!("the capture replay: {why}"))
}

fn capture_case<'a>(
    raw: &'a str,
    own: &BTreeSet<String>,
    settings: &mut Option<crate::settings_ops::SettingsEngine>,
    state_root: &Path,
    now: f64,
) -> Result<CaptureCase<'a>, VerbError> {
    let case = raw.trim();
    if case.is_empty() {
        return Err(bad_act("a capture case needs incident text or tool-act JSON"));
    }
    if !case.starts_with('{') {
        return Ok(CaptureCase::Text(raw));
    }
    let payload: serde_json::Map<String, Value> = serde_json::from_str(case)
        .map_err(|_| bad_act("case starts with `{` but is not valid tool-act JSON"))?;
    let tool = payload
        .get("tool_name")
        .and_then(Value::as_str)
        .filter(|s| !s.trim().is_empty())
        .ok_or_else(|| bad_act("act case needs a nonempty tool_name string"))?;
    if payload.contains_key("tool_response") {
        return Ok(CaptureCase::Act(false));
    }
    let input_val = payload
        .get("tool_input")
        .filter(|v| v.is_object())
        .ok_or_else(|| bad_act(&format!("{tool} act needs a tool_input object")))?;
    let req_field = match tool {
        "Edit" | "Write" | "MultiEdit" => Some("file_path"),
        "NotebookEdit" => Some("notebook_path"),
        "Bash" | "Monitor" => Some("command"),
        "SendMessage" => Some("message"),
        _ => None,
    };
    if let Some(name) = req_field {
        input_val
            .get(name)
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty() && !s.contains('\0'))
            .ok_or_else(|| bad_act(&format!("{tool} act needs a tool_input.{name} string")))?;
    } else {
        for key in ["description", "prompt", "message"] {
            if let Some(val) = input_val.get(key) {
                if !val.is_null() && !val.is_string() {
                    return Err(bad_act(&format!("{tool} act tool_input.{key} must be a string")));
                }
            }
        }
    }
    let engine = settings.get_or_insert_with(|| store_act::settings_for(state_root));
    let detected = store_act::stands(Some(tool), input_val, "", own, engine, now)
        .map_err(|_| bad_act("invalid act route setting"))?
        .ok_or_else(|| bad_act("shell syntax is unresolved; no route judgment was made"))?;
    Ok(CaptureCase::Act(detected.iter().any(|(route, _)| own.contains(&act_route(route)))))
}

/// Replay `capture` against the lens the entry will be read in, with the rehearsed entry in place of any row
/// of the same type and slug. Refuses on the first case that misses (fires) or reaches it (quiet).
fn capture_replay(
    state_root: &Path,
    entry: &StoreEntry,
    project: Option<&str>,
    capture: &Capture,
    now: f64,
) -> Result<CaptureReceipt, VerbError> {
    if capture.fires.is_empty() && capture.quiet.is_empty() {
        return Ok(CaptureReceipt::default());
    }
    let own = routes(&entry.keywords);
    let mut settings = None;
    let parsed: Vec<_> = capture
        .fires
        .iter()
        .map(|s| (s, true))
        .chain(capture.quiet.iter().map(|s| (s, false)))
        .map(|(raw, want)| Ok((raw, want, capture_case(raw, &own, &mut settings, state_root, now)?)))
        .collect::<Result<_, VerbError>>()?;
    let needs_lane = parsed.iter().any(|(_, _, c)| matches!(c, CaptureCase::Text(_)));
    let lane_ctx = needs_lane.then(|| {
        let mut rows = load_all_rows(state_root, project, now);
        rows.retain(|e| !(e.entry_type == entry.entry_type && e.slug == entry.slug));
        rows.push(entry.clone());
        store_resolve::link_gates(&mut rows, now);
        let generic = Generic::new(&host_generic_words(state_root));
        (Lane::new(&rows, project, &generic, now), Census::load(state_root), store_resolve::rank_multi(state_root))
    });
    for (raw, want, case) in parsed {
        let fired = match case {
            CaptureCase::Text(text) => {
                let (lane, census, multi) = lane_ctx.as_ref().expect("lane built for text cases");
                lane.resolve(text, census, *multi, store_jit::DEFAULT_RESOLVE_CAP)
                    .iter()
                    .any(|(e, _)| e.entry_type == entry.entry_type && e.slug == entry.slug)
            }
            CaptureCase::Act(hit) => hit,
        };
        if fired != want {
            let why = if want { "--fires case did not reach" } else { "--quiet case reached" };
            return Err(VerbError::Refused(format!("the capture replay: {why} '{}', so nothing was written: {raw}", entry.id)));
        }
    }
    Ok(CaptureReceipt { fires: capture.fires.len(), quiet: capture.quiet.len() })
}

/// `store add` with its capture replay: nothing is written unless every case holds.
pub fn add_captured(
    state_root: &Path,
    req: AddRequest,
    capture: &Capture,
    now: f64,
) -> Result<(StoreEntry, String, CaptureReceipt), VerbError> {
    add_captured_with_supersedes(state_root, req, capture, &[], now)
}

/// `store add` with capture replay and optional write-time supersession links: validates every
/// `supersedes` target before writing, records `supersedes` on the new entry, runs capture replay
/// with superseded rows already excluded, writes the new entry, and (when entering force as live
/// or provisional) atomically tombstones every superseded target (`delete_eligible` + `replaced_by`).
pub fn add_captured_with_supersedes(
    state_root: &Path,
    req: AddRequest,
    capture: &Capture,
    supersedes: &[String],
    now: f64,
) -> Result<(StoreEntry, String, CaptureReceipt), VerbError> {
    add_captured_with_options(state_root, req, capture, supersedes, false, now)
}

/// `store add` with capture replay, write-time supersession links, and explicit `force_new` opt-out
/// for the versioned-sibling conflict guard (`<base>-vN` while `<base>`/`<base>-vM` is live).
pub fn add_captured_with_options(
    state_root: &Path,
    req: AddRequest,
    capture: &Capture,
    supersedes: &[String],
    force_new: bool,
    now: f64,
) -> Result<(StoreEntry, String, CaptureReceipt), VerbError> {
    let mut etype = req.entry_type.trim().to_ascii_lowercase();
    if etype == "premise" {
        etype = "prior".to_string();
    }
    if !valid_type(&etype) {
        return Err(VerbError::InvalidArg(format!("unknown entry type: {}", req.entry_type)));
    }
    let id_slug = slug(&req.id);
    if id_slug.is_empty() {
        return Err(VerbError::InvalidArg("id must not be empty".into()));
    }
    if req.statement.trim().is_empty() {
        return Err(VerbError::InvalidArg("statement must not be empty".into()));
    }
    if !req.valid_until.trim().is_empty() && time::iso_epoch(&req.valid_until).is_none() {
        return Err(VerbError::InvalidArg(format!("invalid valid_until: {}", req.valid_until)));
    }
    let status = if req.status.trim().is_empty() {
        STATUS_PROVISIONAL.to_string()
    } else {
        req.status.trim().to_ascii_lowercase()
    };
    let load_class = if matches!(req.load_class.as_str(), "always" | "jit" | "dormant") {
        req.load_class
    } else {
        "jit".to_string()
    };
    let dir = match req.project.as_deref().filter(|p| !p.trim().is_empty()) {
        Some(proj) => {
            if !crate::store_scope::valid_project(proj) {
                return Err(VerbError::InvalidArg(format!("invalid project name {proj:?}")));
            }
            state_root
                .parent()
                .ok_or_else(|| VerbError::InvalidArg("state_root has no parent fleet_home".into()))?
                .join(proj)
        }
        None => state_root.to_path_buf(),
    };
    let mut resolved_targets: Vec<StoreEntry> = Vec::new();
    let mut seen_targets: HashSet<(String, String)> = HashSet::new();
    for raw in supersedes {
        for tok in raw.split(',') {
            let trimmed = tok.trim();
            if trimmed.is_empty() {
                continue;
            }
            let Some(found) = crate::store_cmd_read::find_typed(
                state_root,
                trimmed,
                req.project.as_deref(),
                None,
                now,
            ) else {
                return Err(VerbError::NotFound(format!("supersedes target '{trimmed}' not found")));
            };
            if found.entry_type == etype && found.slug == id_slug {
                return Err(VerbError::InvalidArg(format!(
                    "entry '{}' cannot supersede itself",
                    req.id.trim()
                )));
            }
            if seen_targets.insert((found.entry_type.clone(), found.slug.clone())) {
                resolved_targets.push(found);
            }
        }
    }
    let supersedes_csv = resolved_targets
        .iter()
        .map(|e| e.id.as_str())
        .collect::<Vec<_>>()
        .join(", ");
    if !force_new
        && matches!(status.as_str(), STATUS_LIVE | STATUS_PROVISIONAL)
        && matches!(etype.as_str(), "prior" | "heuristic" | "reference")
    {
        let rows = load_all_rows(state_root, req.project.as_deref(), now);
        if let Some(old) = store_resolve::find_versioned_conflict(
            &rows,
            &etype,
            &id_slug,
            &seen_targets,
            req.project.as_deref(),
            now,
        ) {
            return Err(VerbError::Refused(format!(
                "'{}' conflicts with active versioned sibling '{}' [{} {}] — pass supersedes or force_new=true",
                req.id.trim(),
                old.id,
                etype,
                old.source_root
            )));
        }
    }
    let ts = time::iso_utc(now).unwrap_or_default();
    let scope = req.project.as_deref().filter(|p| !p.is_empty()).map_or_else(|| "global".to_string(), |p| format!("project:{p}"));
    let statement = req.statement.trim().to_string();
    let moves = if etype == "heuristic" { statement.clone() } else { String::new() };
    let host_words = read_host_generic_words(state_root)?;
    let keywords = unfuse_keywords(&req.keywords, Generic::new(&host_words).of(etype == "heuristic"))
        .unwrap_or_else(|| req.keywords.trim().to_string());
    let mut entry = StoreEntry {
        entry_type: etype,
        id: req.id.trim().to_string(),
        slug: id_slug,
        legacy: false,
        term_scope: scope.clone(),
        status,
        statement,
        moves,
        gloss: req.gloss.trim().to_string(),
        keywords,
        alias_triggers: String::new(),
        canonical: String::new(),
        gates: req.gates.trim().to_string(),
        gate_probes: String::new(),
        confidence: req.confidence.clamp(0.0, 1.0),
        load_class,
        pin: req.pin,
        project: req.project.clone().unwrap_or_default(),
        scope,
        source_root: if req.project.is_some() { "project" } else { "fleet-global" }.to_string(),
        path: dir.clone(),
        valid_until: req.valid_until.trim().to_string(),
        stated_ts: ts.clone(),
        last_updated: ts,
        evidence: Vec::new(),
        superseded_by: String::new(),
        retracted_reason: String::new(),
        owner_said: String::new(),
        body: req.body,
        display: Default::default(),
    };
    entry.display.supersedes = supersedes_csv;
    let receipt = capture_replay(state_root, &entry, req.project.as_deref(), capture, now)?;
    // Empty expected_sha256 enforces create-only CAS (fails if file already exists).
    let (path, digest) = write_entry_cas(&dir, &entry, Some(""))?;
    entry.path = path;
    if matches!(entry.status.as_str(), STATUS_LIVE | STATUS_PROVISIONAL) {
        for old in &resolved_targets {
            if !store_resolve::should_tombstone_target(&entry, old) {
                continue;
            }
            let typed = format!("{}:{}", old.entry_type, old.id);
            mutate_entry(state_root, &typed, req.project.as_deref(), None, now, |e| {
                e.status = STATUS_DELETE_ELIGIBLE.to_string();
                e.superseded_by = entry.id.clone();
                e.display.replaced_by = entry.id.clone();
                Ok(())
            })?;
        }
    }
    Ok((entry, digest, receipt))
}

fn mutate_entry<F>(
    state_root: &Path,
    query: &str,
    project: Option<&str>,
    expected_sha256: Option<&str>,
    now: f64,
    f: F,
) -> Result<(StoreEntry, String), VerbError>
where
    F: FnOnce(&mut StoreEntry) -> Result<(), VerbError>,
{
    let found = get(state_root, query, project, now)
        .ok_or_else(|| VerbError::NotFound(format!("entry {query} not found")))?;
    let path = found.path.clone();
    let root = scoped_roots(state_root, &BTreeMap::new(), project)
        .into_iter()
        .find(|r| r.name == found.source_root)
        .ok_or_else(|| {
            VerbError::NotFound(format!(
                "entry {query}: root {} not in this lens",
                found.source_root
            ))
        })?;
    let dir = path
        .parent()
        .ok_or_else(|| VerbError::InvalidArg(format!("entry {query} has no directory")))?;
    // The fence first, then ONE read: the row that is edited and the hash the CAS judges are the same bytes,
    // and no fenced writer can land between that read and this write.
    let fence = Fence::of(state_root);
    let _lock = lock_dir(dir, fence)?;
    let bytes = fleetd_infra::fs::read_regular(&path).map_err(|e| {
        if e.kind() == io::ErrorKind::NotFound { VerbError::NotFound(format!("entry {query}: {e}")) }
        else { VerbError::Refused(format!("entry {query} unreadable: {e}")) }
    })?;
    let current_sha = crypto::sha256_hex(&bytes);
    if let Some(expected) = expected_sha256 {
        if expected != current_sha {
            return Err(VerbError::Write(WriteError::CasMismatch {
                expected: expected.to_string(),
                actual: current_sha,
            }));
        }
    }
    let text = String::from_utf8(bytes)
        .map_err(|e| VerbError::InvalidArg(format!("entry {query}: {e}")))?;
    let mut entry = parse_entry(&path, &text, &root)
        .ok_or_else(|| VerbError::InvalidArg(format!("entry {query} no longer parses")))?;
    f(&mut entry)?;
    entry.last_updated = time::iso_utc(now).unwrap_or_default();
    // Written back where it was read: a legacy `prem-` file or a flat adopted root keeps its own path.
    let digest = publish_entry(&path, &entry, &root, fence)?;
    Ok((entry, digest))
}

/// `store confirm`: promote provisional -> live and bump confidence, tombstoning any live
/// entries named in `supersedes` so only the newly confirmed rule stays in force.
pub fn confirm(state_root: &Path, query: &str, project: Option<&str>, now: f64) -> Result<(StoreEntry, String), VerbError> {
    let (confirmed, digest) = mutate_entry(state_root, query, project, None, now, |e| {
        if e.status == STATUS_RETRACTED || e.status == STATUS_RETIRED {
            return Err(VerbError::InvalidArg(format!("cannot confirm {} entry", e.status)));
        }
        e.status = STATUS_LIVE.to_string();
        e.confidence = (e.confidence + 0.05).min(1.0);
        Ok(())
    })?;
    for (want_type, target_slug) in store_resolve::parse_supersedes_refs(&confirmed.display.supersedes) {
        let target_query = want_type.map_or_else(|| target_slug.clone(), |t| format!("{t}:{target_slug}"));
        if let Some(old) = get(state_root, &target_query, project, now) {
            if store_resolve::should_tombstone_target(&confirmed, &old)
                && !(old.entry_type == confirmed.entry_type && old.slug == confirmed.slug)
                && matches!(old.status.as_str(), STATUS_LIVE | STATUS_PROVISIONAL)
            {
                let typed = format!("{}:{}", old.entry_type, old.id);
                mutate_entry(state_root, &typed, project, None, now, |e| {
                    e.status = STATUS_DELETE_ELIGIBLE.to_string();
                    e.superseded_by = confirmed.id.clone();
                    e.display.replaced_by = confirmed.id.clone();
                    Ok(())
                })?;
            }
        }
    }
    Ok((confirmed, digest))
}

/// `store revise`: update statement, keywords, gloss, gates, load_class, valid_until, or body.
pub fn revise(
    state_root: &Path,
    query: &str,
    project: Option<&str>,
    req: ReviseRequest,
    now: f64,
) -> Result<(StoreEntry, String), VerbError> {
    mutate_entry(state_root, query, project, req.expected_sha256.as_deref(), now, |e| {
        if let Some(stmt) = req.statement {
            let trimmed = stmt.trim();
            if trimmed.is_empty() {
                return Err(VerbError::InvalidArg("statement cannot be empty".into()));
            }
            e.statement = trimmed.to_string();
            if e.entry_type == "heuristic" {
                e.moves = e.statement.clone();
            }
        }
        if let Some(kw) = req.keywords { e.keywords = kw.trim().to_string(); }
        if let Some(gloss) = req.gloss { e.gloss = gloss.trim().to_string(); }
        if let Some(gates) = req.gates { e.gates = gates.trim().to_string(); }
        if let Some(lc) = req.load_class {
            if !matches!(lc.as_str(), "always" | "jit" | "dormant") {
                return Err(VerbError::InvalidArg(format!("invalid load_class: {lc}")));
            }
            e.load_class = lc;
        }
        if let Some(vu) = req.valid_until {
            if !vu.trim().is_empty() && time::iso_epoch(&vu).is_none() {
                return Err(VerbError::InvalidArg(format!("invalid valid_until: {vu}")));
            }
            e.valid_until = vu.trim().to_string();
        }
        if let Some(body) = req.body { e.body = body; }
        Ok(())
    })
}

/// `store evidence`: attach an evidence citation and nudge confidence upward.
pub fn evidence(
    state_root: &Path,
    query: &str,
    project: Option<&str>,
    citation: &str,
    now: f64,
) -> Result<(StoreEntry, String), VerbError> {
    if citation.trim().is_empty() {
        return Err(VerbError::InvalidArg("evidence citation must not be empty".into()));
    }
    let is_routing_cap = crate::store_settings::routing_confidence_cap(state_root);
    mutate_entry(state_root, query, project, None, now, |e| {
        e.evidence.push(citation.trim().to_string());
        let raw_next = (e.confidence + 0.03).min(1.0);
        e.confidence = if e.entry_type == "prior"
            && crate::store_settings::is_routing_prior(state_root, &e.statement, &e.keywords)
        {
            // A routing/capacity prior is never raised above the cap; one already past it keeps its value.
            raw_next.min(e.confidence.max(is_routing_cap))
        } else {
            raw_next
        };
        Ok(())
    })
}

/// `store supersede`: mark `query` as superseded by `replacement_id` and backfill `supersedes`
/// on `replacement_id` when the successor already exists in the store.
pub fn supersede(
    state_root: &Path,
    query: &str,
    replacement_id: &str,
    project: Option<&str>,
    now: f64,
) -> Result<(StoreEntry, String), VerbError> {
    let repl = replacement_id.trim();
    if repl.is_empty() {
        return Err(VerbError::InvalidArg("replacement_id must not be empty".into()));
    }
    let (old, digest) = mutate_entry(state_root, query, project, None, now, |e| {
        e.status = STATUS_SUPERSEDED.to_string();
        e.superseded_by = repl.to_string();
        e.display.replaced_by = repl.to_string();
        Ok(())
    })?;
    if let Some(succ) = get(state_root, repl, project, now) {
        if succ.source_root != "culture"
            && !(succ.entry_type == old.entry_type && succ.slug == old.slug)
        {
            let typed = format!("{}:{}", succ.entry_type, succ.id);
            mutate_entry(state_root, &typed, project, None, now, |e| {
                e.display.supersedes = merge_csv(&e.display.supersedes, Some(&old.id), None, None);
                Ok(())
            })?;
        }
    }
    Ok((old, digest))
}

/// `store retire`: mark an entry retired.
pub fn retire(state_root: &Path, query: &str, project: Option<&str>, now: f64) -> Result<(StoreEntry, String), VerbError> {
    mutate_entry(state_root, query, project, None, now, |e| {
        e.status = STATUS_RETIRED.to_string();
        Ok(())
    })
}

/// `store retract`: mark an entry retracted with reason and optional `--owner-said` citation.
pub fn retract(
    state_root: &Path,
    query: &str,
    reason: &str,
    owner_said: Option<&str>,
    project: Option<&str>,
    now: f64,
) -> Result<(StoreEntry, String), VerbError> {
    if reason.trim().is_empty() {
        return Err(VerbError::InvalidArg("retract reason must not be empty".into()));
    }
    mutate_entry(state_root, query, project, None, now, |e| {
        e.status = STATUS_RETRACTED.to_string();
        e.retracted_reason = reason.trim().to_string();
        if let Some(said) = owner_said.filter(|s| !s.trim().is_empty()) {
            e.owner_said = said.trim().to_string();
        }
        Ok(())
    })
}

/// `store lint`: check entries for structural, temporal, gate, supersession, and keyword-specificity issues.
pub fn lint(state_root: &Path, project: Option<&str>, now: f64) -> Vec<LintIssue> {
    let rows = load_all_rows(state_root, project, now);
    let generic = Generic::new(&host_generic_words(state_root));
    let sup_statuses = crate::store_settings::superseded_statuses(state_root);
    let routing_cap = crate::store_settings::routing_confidence_cap(state_root);
    let known_slugs: HashSet<String> = rows.iter().map(|e| e.slug.clone()).collect();
    let superseded = store_resolve::superseded_row_indices(&rows, project, now);
    let superseded_global = project
        .map(|_| store_resolve::superseded_row_indices(&rows, None, now));
    let mut live_by_type_slug: BTreeMap<(&str, &str), &str> = BTreeMap::new();
    for (i, e) in rows.iter().enumerate() {
        if !superseded.contains(&i)
            && matches!(e.status.as_str(), STATUS_LIVE | STATUS_PROVISIONAL)
            && !expired(e, now)
        {
            live_by_type_slug.insert((e.entry_type.as_str(), e.slug.as_str()), e.id.as_str());
        }
    }
    let mut issues = Vec::new();

    let mut push = |e: &StoreEntry, code: &str, message: String| {
        issues.push(LintIssue {
            id: e.id.clone(),
            entry_type: e.entry_type.clone(),
            code: code.into(),
            message,
        });
    };

    for (i, e) in rows.iter().enumerate() {
        if e.statement.trim().is_empty() && e.moves.trim().is_empty() {
            push(e, "empty_statement", "entry has empty statement".into());
        }
        if !e.valid_until.trim().is_empty() && time::iso_epoch(&e.valid_until).is_none() {
            push(e, "invalid_valid_until", format!("unparseable valid_until: {}", e.valid_until));
        }
        for gid in gate_ids(&e.gates) {
            let (_, target_slug) = split_gate(gid);
            if !known_slugs.contains(&target_slug) {
                push(e, "orphan_gate", format!("gate target not found: {gid}"));
            }
        }
        let is_active = matches!(e.status.as_str(), STATUS_LIVE | STATUS_PROVISIONAL) && !expired(e, now);
        let project_shadowed_global = superseded_global
            .as_ref()
            .is_some_and(|g| e.project_owner() == "*" && !g.contains(&i));
        if is_active && superseded.contains(&i) && e.source_root != "culture" && !project_shadowed_global {
            push(
                e,
                "unresolved_supersession",
                "active entry is superseded on disk; tombstone it with `fleet store supersede` so only the rule in force stays live".into(),
            );
        }
        if is_active && !superseded.contains(&i) {
            if let Some((base, ver)) = store_resolve::versioned_stem(&e.slug) {
                let mut older = Vec::new();
                if let Some(&old_id) = live_by_type_slug.get(&(e.entry_type.as_str(), base)) {
                    older.push(old_id);
                }
                for m in 1..ver {
                    let prev_slug = format!("{base}-v{m}");
                    if let Some(&old_id) = live_by_type_slug.get(&(e.entry_type.as_str(), prev_slug.as_str())) {
                        older.push(old_id);
                    }
                }
                if !older.is_empty() {
                    push(
                        e,
                        "versioned_conflict",
                        format!(
                            "active versioned entry coexists with active older sibling(s) {}; resolve with `fleet store supersede`",
                            older.join(", ")
                        ),
                    );
                }
            }
        }
        if matches!(e.status.as_str(), STATUS_LIVE | STATUS_PROVISIONAL) && e.load_class == "jit" {
            let kw = cells(&e.keywords);
            if !kw.is_empty() && kw.iter().all(|k| generic.of(e.entry_type == "heuristic").contains(k)) {
                push(
                    e,
                    "generic_only_keywords",
                    "all keywords are generic words; entry can only match by exact id".into(),
                );
            }
        }
        let status_low = e.status.trim().to_ascii_lowercase();
        if sup_statuses.iter().any(|s| s == &status_low) {
            let succ = if !e.display.replaced_by.trim().is_empty() {
                e.display.replaced_by.trim()
            } else {
                e.superseded_by.trim()
            };
            if succ.is_empty() {
                push(
                    e,
                    "superseded_missing_successor",
                    "superseded entry must name its successor in replaced_by".into(),
                );
            } else if !known_slugs.contains(&slug(succ)) {
                push(
                    e,
                    "superseded_missing_successor",
                    format!("superseded entry names missing successor '{succ}'"),
                );
            }
        }
        if is_active
            && e.entry_type == "prior"
            && crate::store_settings::is_routing_prior(state_root, &e.statement, &e.keywords)
        {
            if e.confidence > routing_cap + 1e-9 {
                push(
                    e,
                    "routing_confidence_over_cap",
                    format!(
                        "routing/capacity prior confidence {:.2} exceeds store.routing_confidence_cap ({:.2})",
                        e.confidence, routing_cap
                    ),
                );
            }
            if e.valid_until.trim().is_empty() {
                push(
                    e,
                    "routing_undated",
                    "routing/capacity prior must carry valid_until (--until)".into(),
                );
            }
            if e.project_owner() == "*" {
                push(
                    e,
                    "routing_unscoped",
                    "routing/capacity prior must be project-scoped (--project)".into(),
                );
            }
        }
    }
    issues
}

/// `store doctor`: inspect roots for unreadable/unparseable files, within `store.doctor_deadline_ms`. Writers fence a
/// directory inode through fleetd-infra, so there is no lock file to go stale and nothing for `--fix` to remove.
pub fn doctor(state_root: &Path, project: Option<&str>, _fix: bool) -> DoctorReport {
    let ms = doctor_deadline_ms(state_root);
    let deadline = Instant::now() + Duration::from_millis(ms);
    doctor_until(state_root, project, deadline, ms)
}

/// [`doctor`] against an explicit `deadline` (`deadline_ms` is what the report names). Files are read in walk order
/// until the deadline passes; the rest are counted `unscanned` and the report is never `ok`.
pub fn doctor_until(state_root: &Path, project: Option<&str>, deadline: Instant, deadline_ms: u64) -> DoctorReport {
    let roots = scoped_roots(state_root, &BTreeMap::new(), project);
    let (files, unread) = scoped_walk(&roots);
    let mut unreadable_files: Vec<String> = unread.iter().map(|u| u.path.display().to_string()).collect();
    let mut unparseable_files = Vec::new();
    let mut files_scanned = 0usize;

    for sf in &files {
        if Instant::now() >= deadline {
            break;
        }
        files_scanned += 1;
        let p = sf.sig.path();
        match read_regular_utf8(p) {
            Ok(raw) => {
                if crate::store_model::parse_entry(p, &raw, &roots[sf.root_idx]).is_none() {
                    unparseable_files.push(p.display().to_string());
                }
            }
            Err(_) => {
                unreadable_files.push(p.display().to_string());
            }
        }
    }

    let unscanned = files.len() - files_scanned;
    let ok = unscanned == 0 && unreadable_files.is_empty() && unparseable_files.is_empty();
    DoctorReport {
        roots_checked: roots.len(),
        files_total: files.len(),
        files_scanned,
        unscanned,
        deadline_ms,
        unreadable_files,
        unparseable_files,
        ok,
    }
}

/// `store backup`: read-only freshness check for `REPO_BACKUP_DAY=entries` (never runs restore!).
/// Reads `<state_root>/.state/backup-stamp.json` or `backup-stamp.txt` containing `REPO_BACKUP_DAY=YYYY-MM-DD`.
pub fn backup_check(state_root: &Path, now: f64, max_age_hours: u64) -> BackupReport {
    let report = |status, backup_day, age_hours, reason: String| BackupReport { status, backup_day, age_hours, reason };
    let mut found_day: Option<String> = None;
    for name in ["backup-stamp.txt", "backup-stamp.json"] {
        let path = state_root.join(".state").join(name);
        let raw = match read_regular_utf8(&path) {
            Ok(s) => s,
            Err(e) if e.kind() == io::ErrorKind::NotFound => continue,
            Err(e) => return report(BackupFreshness::Unknown, None, None, format!("{} unreadable: {e}", path.display())),
        };
        found_day = if name.ends_with(".json") {
            serde_json::from_str::<Value>(&raw)
                .ok()
                .and_then(|d| d.get("REPO_BACKUP_DAY").and_then(Value::as_str).map(|s| s.trim().to_string()))
        } else {
            raw.lines().find_map(|line| {
                let day = line.trim().strip_prefix("REPO_BACKUP_DAY=")?.trim().trim_matches('"');
                (!day.is_empty()).then(|| day.to_string())
            })
        };
        if found_day.is_some() {
            break;
        }
    }
    let Some(day) = found_day else {
        return report(BackupFreshness::Unknown, None, None, "no REPO_BACKUP_DAY stamp found".into());
    };
    let Some(ts) = time::iso_epoch(&day) else {
        return report(BackupFreshness::Unknown, Some(day), None, "unparseable REPO_BACKUP_DAY timestamp".into());
    };
    let age_hours = ((now - ts).max(0.0) / 3600.0).floor() as u64;
    let (status, reason) = if age_hours <= max_age_hours {
        (BackupFreshness::Fresh, format!("backup is {age_hours}h old (limit {max_age_hours}h)"))
    } else {
        (BackupFreshness::Stale, format!("backup is {age_hours}h old (exceeds {max_age_hours}h limit)"))
    };
    report(status, Some(day), Some(age_hours), reason)
}

fn to_json_val<T: Serialize>(v: T) -> Result<Value, VerbError> {
    serde_json::to_value(v).map_err(|e| VerbError::InvalidArg(e.to_string()))
}

/// RPC dispatcher for `store.command`.
pub fn dispatch_store_command(
    state_root: &Path,
    verb: &str,
    args: &Value,
    now: f64,
) -> Result<Value, VerbError> {
    let text = |k: &str| args.get(k).and_then(Value::as_str);
    let opt_str = |k: &str| text(k).map(str::to_string);
    let flag = |k: &str| args.get(k).and_then(Value::as_bool).unwrap_or(false);
    let req_text = |k: &str| text(k).ok_or_else(|| VerbError::InvalidArg(format!("missing {k}")));
    let project = text("project");
    match verb {
        "list" => {
            let filter = ListFilter {
                entry_type: opt_str("type"),
                status: opt_str("status"),
                project: project.map(str::to_string),
                include_expired: flag("include_expired"),
                include_dormant: flag("include_dormant"),
            };
            to_json_val(list(state_root, &filter, now))
        }
        "get" => {
            let id = req_text("id")?;
            let entry = get(state_root, id, project, now)
                .ok_or_else(|| VerbError::NotFound(format!("entry {id} not found")))?;
            to_json_val(entry)
        }
        "counts" => to_json_val(counts(state_root, project, now)),
        "pinned" => to_json_val(pinned(state_root, project, now)),
        "resolve" => {
            let prompt = req_text("prompt")?;
            let cap = args.get("cap").and_then(Value::as_u64).unwrap_or(12) as usize;
            let out: Vec<Value> = resolve(state_root, prompt, project, cap, now)
                .into_iter()
                .map(|(e, score)| json!({ "entry": e, "score": score }))
                .collect();
            Ok(Value::Array(out))
        }
        "lint" => to_json_val(lint(state_root, project, now)),
        "doctor" => to_json_val(doctor(state_root, project, flag("fix"))),
        "backup" => {
            let max_h = args.get("max_age_hours").and_then(Value::as_u64).unwrap_or(36);
            to_json_val(backup_check(state_root, now, max_h))
        }
        "add" => {
            let s = |k: &str| text(k).unwrap_or("").to_string();
            let cases = |k: &str| -> Result<Vec<String>, VerbError> {
                match args.get(k) {
                    None | Some(Value::Null) => Ok(Vec::new()),
                    Some(Value::Array(a)) => a
                        .iter()
                        .map(|v| {
                            v.as_str()
                                .map(str::to_string)
                                .ok_or_else(|| VerbError::InvalidArg(format!("{k} cases must be strings")))
                        })
                        .collect(),
                    Some(_) => Err(VerbError::InvalidArg(format!("{k} must be an array of strings"))),
                }
            };
            let candidate = flag("candidate");
            let status = match text("status") {
                Some(st) => st.to_string(),
                None if candidate => STATUS_PROVISIONAL.to_string(),
                None => STATUS_LIVE.to_string(),
            };
            let req = AddRequest {
                entry_type: s("type"),
                id: s("id"),
                statement: s("statement"),
                keywords: s("keywords"),
                gloss: s("gloss"),
                gates: s("gates"),
                load_class: s("load_class"),
                status,
                confidence: args
                    .get("confidence")
                    .and_then(Value::as_f64)
                    .unwrap_or(crate::store_model::CONFIDENCE_DEFAULT),
                pin: flag("pin"),
                project: project.map(str::to_string),
                valid_until: s("valid_until"),
                body: s("body"),
            };
            let capture = Capture { fires: cases("fires")?, quiet: cases("quiet")? };
            let supersedes = match args.get("supersedes") {
                None | Some(Value::Null) => Vec::new(),
                Some(Value::String(one)) => vec![one.clone()],
                Some(Value::Array(arr)) => arr
                    .iter()
                    .map(|v| {
                        v.as_str()
                            .map(str::to_string)
                            .ok_or_else(|| VerbError::InvalidArg("supersedes items must be strings".into()))
                    })
                    .collect::<Result<Vec<_>, _>>()?,
                Some(_) => {
                    return Err(VerbError::InvalidArg(
                        "supersedes must be a string or array of strings".into(),
                    ));
                }
            };
            let (entry, sha, receipt) = add_captured_with_options(
                state_root,
                req,
                &capture,
                &supersedes,
                flag("force_new"),
                now,
            )?;
            Ok(json!({ "entry": entry, "sha256": sha, "capture": receipt }))
        }
        "confirm" | "revise" | "evidence" | "supersede" | "retire" | "retract" => {
            let id = req_text("id")?;
            let (entry, sha) = match verb {
                "confirm" => confirm(state_root, id, project, now)?,
                "revise" => revise(
                    state_root,
                    id,
                    project,
                    ReviseRequest {
                        statement: opt_str("statement"),
                        keywords: opt_str("keywords"),
                        gloss: opt_str("gloss"),
                        gates: opt_str("gates"),
                        load_class: opt_str("load_class"),
                        valid_until: opt_str("valid_until"),
                        body: opt_str("body"),
                        expected_sha256: opt_str("expected_sha256"),
                    },
                    now,
                )?,
                "evidence" => evidence(state_root, id, project, text("citation").unwrap_or(""), now)?,
                "supersede" => supersede(state_root, id, text("by").unwrap_or(""), project, now)?,
                "retire" => retire(state_root, id, project, now)?,
                _ => retract(state_root, id, text("reason").unwrap_or(""), text("owner_said"), project, now)?,
            };
            Ok(json!({ "entry": entry, "sha256": sha }))
        }
        _ => Err(VerbError::InvalidArg(format!("unsupported store verb: {verb}"))),
    }
}

#[cfg(test)]
mod fail_closed_read_tests {
    use super::*;
    use std::fs;
    use std::os::unix::fs::symlink;

    /// The deadline the doctor falls back to is the shipped catalog's, so the constant can never drift from
    /// `settings/shipped_fleet.json` unnoticed.
    #[test]
    fn doctor_deadline_default_matches_the_shipped_catalog() {
        let cat = crate::settings::catalog::Catalog::shipped_fleet();
        let default = cat
            .entry("store.doctor_deadline_ms")
            .and_then(|v| v.get("default"))
            .and_then(crate::settings::val::as_i64)
            .expect("store.doctor_deadline_ms default");
        assert_eq!(default as u64, DEFAULT_DOCTOR_DEADLINE_MS);
    }

    /// A scan the deadline cuts names what it read and what it left, and is never ok; the RPC answer carries both.
    #[test]
    fn a_doctor_cut_by_its_deadline_is_partial_never_ok() {
        let dir = std::env::temp_dir().join(format!("g5-verbs-doctor-cut-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let entries = dir.join("premises");
        fs::create_dir_all(&entries).unwrap();
        for i in 0..5 {
            fs::write(entries.join(format!("p{i}.md")), format!("---\nid: p{i}\ntype: premise\nstatus: live\nstatement: s{i}\n---\n")).unwrap();
        }
        let whole = doctor(&dir, None, false);
        assert_eq!((whole.files_total, whole.files_scanned, whole.unscanned), (5, 5, 0));
        assert_eq!(whole.deadline_ms, DEFAULT_DOCTOR_DEADLINE_MS);
        assert!(whole.ok, "{whole:?}");

        let cut = doctor_until(&dir, None, Instant::now(), 7);
        assert_eq!((cut.files_total, cut.files_scanned, cut.unscanned, cut.deadline_ms), (5, 0, 5, 7));
        assert!(!cut.ok, "a partial scan must never read ok: {cut:?}");

        fs::write(dir.join("settings.json"), r#"{"store.doctor_deadline_ms": 250}"#).unwrap();
        let rpc = dispatch_store_command(&dir, "doctor", &json!({}), 0.0).unwrap();
        assert_eq!(rpc["files_total"], 5, "{rpc}");
        assert_eq!(rpc["unscanned"], 0, "{rpc}");
        assert_eq!(rpc["deadline_ms"], 250, "{rpc}");
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn doctor_and_backup_check_refuse_symlinks() {
        let dir = std::env::temp_dir().join(format!("g5-verbs-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let state = dir.join(".state");
        let entries = dir.join("premises");
        fs::create_dir_all(&state).unwrap();
        fs::create_dir_all(&entries).unwrap();

        let outside_stamp = dir.join("outside-stamp.txt");
        fs::write(&outside_stamp, "REPO_BACKUP_DAY=2026-12-07\n").unwrap();
        symlink(&outside_stamp, state.join("backup-stamp.txt")).unwrap();
        let rep = backup_check(&dir, time::iso_epoch("2026-12-07").unwrap() + 60.0, 24);
        assert_eq!(rep.status, BackupFreshness::Unknown);
        assert!(
            rep.reason.contains("unreadable"),
            "symlinked stamp must report unreadable, got: {}",
            rep.reason
        );

        let outside_entry = dir.join("outside-entry.md");
        fs::write(
            &outside_entry,
            "---\nid: p1\ntype: premise\nstatus: live\nstatement: hello\n---\n",
        )
        .unwrap();
        symlink(&outside_entry, entries.join("p1.md")).unwrap();
        let doc = doctor(&dir, None, false);
        assert!(!doc.ok, "doctor must flag symlinked entry as unreadable");
        assert_eq!(doc.unreadable_files.len(), 1);
        let _ = fs::remove_dir_all(&dir);
    }
}
