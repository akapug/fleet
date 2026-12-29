//! Typed store write-side verbs the `fleet store` commands drive: `add` (with its capture replay),
//! `resolve`, `lint`, `doctor`, and the entry-mutation core. The read verbs (`list`, `get`, `counts`,
//! `pinned`) and the lifecycle verbs (`confirm`, `revise`, `evidence`, `supersede`, `retire`,
//! `retract`) live in `store_cmd_read`/`store_cmd_write`, which is where the served commands run.

use crate::settings::products::Product;
use crate::store_act;
use crate::store_jit;
use crate::store_model::{
    act_route, cells, expired, gate_ids, host_generic_words, load_all_rows, lock_dir, parse_entry,
    publish_entry, read_host_generic_words, routes, scoped_roots, scoped_walk, slug, split_gate,
    unfuse_keywords, valid_type, write_entry_cas, Fence, Generic, StoreEntry, WriteError,
    STATUS_DELETE_ELIGIBLE, STATUS_LIVE, STATUS_PROVISIONAL,
};
use crate::store_resolve::{self, Census, Lane};
use crate::time;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::{BTreeMap, BTreeSet, HashSet};
use std::io;
use std::path::Path;
use std::time::{Duration, Instant};

fn read_regular_utf8(path: &Path) -> io::Result<String> {
    String::from_utf8(fleetd_infra::fs::read_regular(path)?)
        .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))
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

/// A live store rule whose `seen_on` foreign-program version differs from the version observed now.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProgramVersionRule {
    pub id: String,
    pub entry_type: String,
    pub program: String,
    pub seen_version: String,
    pub statement: String,
}

/// Active rules citing `program` at a version other than `current_version` (strip leading `v`/`V`).
pub fn rules_for_program_version_change(
    state_root: &Path,
    project: Option<&str>,
    program: &str,
    current_version: &str,
    now: f64,
) -> Vec<ProgramVersionRule> {
    let target_prog = program.trim().to_ascii_lowercase();
    let cur = current_version.trim().trim_start_matches(['v', 'V']);
    if target_prog.is_empty() || cur.is_empty() {
        return Vec::new();
    }
    let rows = load_all_rows(state_root, project, now);
    let superseded = store_resolve::superseded_row_indices(&rows, project, now);
    let mut out = Vec::new();
    for (i, e) in rows.iter().enumerate() {
        if superseded.contains(&i)
            || !matches!(e.status.as_str(), STATUS_LIVE | STATUS_PROVISIONAL)
            || expired(e, now)
        {
            continue;
        }
        for (prog, ver) in e.seen_on_pairs() {
            if prog == target_prog && ver.trim_start_matches(['v', 'V']) != cur {
                out.push(ProgramVersionRule {
                    id: e.id.clone(),
                    entry_type: e.entry_type.clone(),
                    program: prog,
                    seen_version: ver,
                    statement: e.statement.clone(),
                });
                break;
            }
        }
    }
    out.sort_by(|a, b| a.entry_type.cmp(&b.entry_type).then_with(|| a.id.cmp(&b.id)));
    out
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
    crate::settings::products::host_setting(state_root, "store.doctor_deadline_ms")
        .and_then(|v| v.as_u64())
        .filter(|&ms| ms > 0)
        .unwrap_or(DEFAULT_DOCTOR_DEADLINE_MS)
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

/// `store resolve`: prompt probe resolution through the stat-keyed JIT lane.
pub fn resolve(state_root: &Path, prompt: &str, project: Option<&str>, cap: usize, now: f64) -> Vec<(StoreEntry, f64)> {
    store_jit::resolve_prompt_scored_at(state_root, prompt, project, now, cap)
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
    settings: &mut Option<Product>,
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
    let is_reply = own.contains("arrival.reply") && !own.iter().any(|r| r.starts_with("sensor."));
    let mut settings = None;
    let parsed: Vec<_> = capture
        .fires
        .iter()
        .map(|s| (s, true))
        .chain(capture.quiet.iter().map(|s| (s, false)))
        .map(|(raw, want)| Ok((raw, want, capture_case(raw, &own, &mut settings, state_root, now)?)))
        .collect::<Result<_, VerbError>>()?;
    let needs_lane = parsed.iter().any(|(_, _, c)| matches!(c, CaptureCase::Text(_)));
    let text_ctx = needs_lane.then(|| {
        let mut rows = load_all_rows(state_root, project, now);
        rows.retain(|e| !(e.entry_type == entry.entry_type && e.slug == entry.slug));
        rows.push(entry.clone());
        store_resolve::link_gates(&mut rows, now);
        let generic = Generic::new(&host_generic_words(state_root));
        let lane = (!is_reply).then(|| Lane::new(&rows, project, &generic, now));
        (
            rows,
            generic,
            lane,
            Census::load(state_root),
            store_resolve::rank_multi(state_root),
            store_resolve::reply_max_chars(state_root),
        )
    });
    for (raw, want, case) in parsed {
        let fired = match case {
            CaptureCase::Text(text) => {
                let (rows, generic, lane, census, multi, max_chars) =
                    text_ctx.as_ref().expect("context built for text cases");
                if is_reply {
                    store_resolve::resolve_arrival_reply(
                        rows, project, generic, census, *multi, *max_chars, now, text,
                    )
                    .is_some_and(|e| e.entry_type == entry.entry_type && e.slug == entry.slug)
                } else {
                    lane.as_ref()
                        .expect("lane built for non-reply text cases")
                        .resolve(text, census, *multi, store_jit::DEFAULT_RESOLVE_CAP)
                        .iter()
                        .any(|(e, _)| e.entry_type == entry.entry_type && e.slug == entry.slug)
                }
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
            // The tombstone writes through the same fence-and-one-read the add itself uses: the row
            // that is edited and the hash the CAS judges are the same bytes, and no fenced writer can
            // land between that read and this write.
            let root = scoped_roots(state_root, &BTreeMap::new(), req.project.as_deref())
                .into_iter()
                .find(|r| r.name == old.source_root)
                .ok_or_else(|| {
                    VerbError::NotFound(format!(
                        "superseded target {}: root {} not in this lens",
                        old.id, old.source_root
                    ))
                })?;
            let dir = old
                .path
                .parent()
                .ok_or_else(|| VerbError::InvalidArg(format!("superseded target {} has no directory", old.id)))?;
            let fence = Fence::of(state_root);
            let _lock = lock_dir(dir, fence)?;
            let bytes = fleetd_infra::fs::read_regular(&old.path).map_err(|e| {
                if e.kind() == io::ErrorKind::NotFound {
                    VerbError::NotFound(format!("superseded target {}: {e}", old.id))
                } else {
                    VerbError::Refused(format!("superseded target {} unreadable: {e}", old.id))
                }
            })?;
            let text = String::from_utf8(bytes)
                .map_err(|e| VerbError::InvalidArg(format!("superseded target {}: {e}", old.id)))?;
            let mut old_entry = parse_entry(&old.path, &text, &root)
                .ok_or_else(|| VerbError::InvalidArg(format!("superseded target {} no longer parses", old.id)))?;
            old_entry.status = STATUS_DELETE_ELIGIBLE.to_string();
            old_entry.superseded_by = entry.id.clone();
            old_entry.display.replaced_by = entry.id.clone();
            old_entry.last_updated = time::iso_utc(now).unwrap_or_default();
            // Written back where it was read: a legacy `prem-` file or a flat adopted root keeps its own path.
            publish_entry(&old.path, &old_entry, &root, fence)?;
        }
    }
    Ok((entry, digest, receipt))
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
        if !e.display.seen_on.trim().is_empty() {
            if let Err(why) = crate::store_model::parse_seen_on(&e.display.seen_on) {
                push(e, "invalid_seen_on", why);
            }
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
        if is_active && !e.display.pending_revision_statement.trim().is_empty() {
            let age_s = time::iso_epoch(&e.display.pending_revision_ts)
                .map(|t| now - t)
                .unwrap_or(f64::INFINITY);
            if age_s > 86_400.0 {
                push(
                    e,
                    "stale_pending_revision",
                    format!(
                        "pending revision from {} is older than 1 day; confirm it or drop with `fleet store revise {} --drop`",
                        if e.display.pending_revision_ts.is_empty() { "?" } else { &e.display.pending_revision_ts },
                        e.id
                    ),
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
                        "routing/capacity prior confidence {:.2} is over {:.2}, the most a routing or capacity prior may hold",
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
fn doctor_until(state_root: &Path, project: Option<&str>, deadline: Instant, deadline_ms: u64) -> DoctorReport {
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

    /// A scan the deadline cuts names what it read and what it left, and is never ok; the deadline is the setting read at the call.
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
        let set = doctor(&dir, None, false);
        assert_eq!((set.files_total, set.unscanned, set.deadline_ms), (5, 0, 250), "{set:?}");
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn doctor_refuses_symlinks() {
        let dir = std::env::temp_dir().join(format!("g5-verbs-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let entries = dir.join("premises");
        fs::create_dir_all(&entries).unwrap();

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

    // danger: refusal: capture replay for route:arrival.reply must match live stop-reply (answer:<marker>, is_report, cap=1) or --fires/--quiet lie
    #[test]
    fn capture_replay_arrival_reply_honors_answer_marker_and_is_report() {
        let dir = std::env::temp_dir().join(format!("g5-verbs-reply-replay-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(dir.join("premises")).unwrap();
        let req = AddRequest {
            entry_type: "prior".into(),
            id: "no-handback-replay-test".into(),
            statement: "check owner words before handing back".into(),
            keywords: "route:arrival.reply, answer:asked, your call".into(),
            gloss: String::new(),
            gates: String::new(),
            load_class: String::new(),
            status: "live".into(),
            confidence: 0.9,
            pin: false,
            project: None,
            valid_until: String::new(),
            body: String::new(),
        };
        let ok_cap = Capture {
            fires: vec!["Summary line.\nYour call on this.".into()],
            quiet: vec![
                "Summary line.\nASKED: checked owner-words.\nYour call on this.".into(),
                "Your call on this.".into(),
            ],
        };
        let (_, _, receipt) = add_captured_with_options(&dir, req.clone(), &ok_cap, &[], false, 1_800_000_000.0)
            .expect("multi-line without ASKED fires; ASKED and single-line stay quiet");
        assert_eq!((receipt.fires, receipt.quiet), (1, 2));
        let bad_cap = Capture { fires: vec!["Your call on this.".into()], quiet: vec![] };
        let err = add_captured_with_options(
            &dir,
            AddRequest { id: "no-handback-replay-test-2".into(), ..req },
            &bad_cap,
            &[],
            false,
            1_800_000_000.0,
        )
        .expect_err("single-line --fires must fail when answer:asked requires is_report");
        assert!(format!("{err:?}").contains("--fires case did not reach"), "{err:?}");
        let _ = fs::remove_dir_all(&dir);
    }
}
