//! Typed store write-side verbs the `fleet store` commands drive: `add` (with its capture replay),
//! `resolve`, `lint`, `doctor`, and the entry-mutation core. The read verbs (`list`, `get`, `counts`,
//! `pinned`) and the lifecycle verbs (`confirm`, `revise`, `evidence`, `supersede`, `retire`,
//! `retract`) live in `store_cmd_read`/`store_cmd_write`, which is where the served commands run.

use crate::settings::products::Product;
use crate::store_act;
use crate::store_jit;
use crate::store_model::{
    act_route, cells, expired, gate_ids, host_generic_words, load_all_rows, lock_dir, parse_entry,
    publish_entry, routes, scoped_roots, scoped_walk, slug, split_gate, write_entry_cas,
    Fence, Generic, StoreEntry, WriteError,
    STATUS_DELETE_ELIGIBLE, STATUS_LIVE, STATUS_PROVISIONAL, STATUS_RETIRED,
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

/// A live store rule whose `about:` field cites a file or directory touched by a landed commit.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct TouchedPathRule {
    pub id: String,
    pub entry_type: String,
    pub matched_path: String,
    pub about: String,
    pub proof: String,
    pub owner_sourced: bool,
    pub statement: String,
}

/// Extract normalized repo-relative paths from `path:<rel>[#sym|:line]` tokens in an `about:` field.
pub fn extract_about_paths(about: &str) -> Vec<String> {
    let mut out = Vec::new();
    for tok in about.split(|c: char| c == ',' || c.is_whitespace()) {
        let Some(raw) = tok.strip_prefix("path:") else { continue };
        let cut = raw.find(['#', ':']).unwrap_or(raw.len());
        let mut norm = &raw[..cut];
        while let Some(s) = norm.strip_prefix("./") {
            norm = s;
        }
        norm = norm.trim_end_matches('/');
        if norm.is_empty()
            || norm == "."
            || norm.starts_with('/')
            || norm.contains(['\\', '\0'])
            || norm.split('/').any(|seg| seg.is_empty() || seg == "." || seg == "..")
        {
            continue;
        }
        let owned = norm.to_string();
        if !out.contains(&owned) {
            out.push(owned);
        }
    }
    out
}

fn is_owner_sourced_with_names(entry: &StoreEntry, extra_names: &[String]) -> bool {
    if !entry.owner_said.trim().is_empty() {
        return true;
    }
    let src = entry.source().to_ascii_lowercase();
    if src.contains("owner") || extra_names.iter().any(|n| !n.is_empty() && src.contains(n.as_str())) {
        return true;
    }
    // A configured name anywhere, as a whole word. Not `warrant_names_owner`: it also takes the bare word "owner", which
    // here would shield every rule that only speaks about an owner.
    [&entry.statement, &entry.body].iter().any(|field| {
        let low = field.to_ascii_lowercase();
        low.contains("owner 20")
            || low.contains("owner:")
            || low.contains("owner's")
            || low.split(|c: char| !c.is_ascii_alphanumeric()).any(|w| extra_names.iter().any(|n| n == w))
    })
}

/// Conservative check for whether a store entry carries owner authority (never auto-retired on proof failure).
pub fn is_owner_sourced_entry(state_root: &Path, entry: &StoreEntry) -> bool {
    let extra = crate::store_settings::owner_names(state_root);
    is_owner_sourced_with_names(entry, &extra)
}

fn collect_active_proof_rules<F>(
    state_root: &Path,
    project: Option<&str>,
    now: f64,
    mut match_path: F,
) -> Vec<TouchedPathRule>
where
    F: FnMut(&StoreEntry) -> Option<String>,
{
    let owner_names = crate::store_settings::owner_names(state_root);
    let rows = load_all_rows(state_root, project, now);
    let superseded = store_resolve::superseded_row_indices(&rows, project, now);
    let mut out = Vec::new();
    for (i, e) in rows.iter().enumerate() {
        if superseded.contains(&i)
            || !matches!(e.status.as_str(), STATUS_LIVE | STATUS_PROVISIONAL)
            || expired(e, now)
            || e.proof().trim().is_empty()
        {
            continue;
        }
        if let Some(matched_path) = match_path(e) {
            out.push(TouchedPathRule {
                id: e.id.clone(),
                entry_type: e.entry_type.clone(),
                matched_path,
                about: e.about().to_string(),
                proof: e.proof().to_string(),
                owner_sourced: is_owner_sourced_with_names(e, &owner_names),
                statement: e.statement.clone(),
            });
        }
    }
    out.sort_by(|a, b| a.entry_type.cmp(&b.entry_type).then_with(|| a.id.cmp(&b.id)));
    out
}

/// Active rules whose `about:` cites any of `touched_paths` (exact file or enclosing directory) and that carry a `proof:`.
pub fn rules_for_touched_paths(
    state_root: &Path,
    project: Option<&str>,
    touched_paths: &[String],
    now: f64,
) -> Vec<TouchedPathRule> {
    let touched: Vec<&str> = touched_paths
        .iter()
        .map(|p| {
            let mut s = p.trim();
            while let Some(rest) = s.strip_prefix("./") {
                s = rest;
            }
            s.trim_end_matches('/')
        })
        .filter(|p| !p.is_empty())
        .collect();
    if touched.is_empty() {
        return Vec::new();
    }
    collect_active_proof_rules(state_root, project, now, |e| {
        if e.about().trim().is_empty() {
            return None;
        }
        extract_about_paths(e.about()).iter().find_map(|ap| {
            touched
                .iter()
                .find(|&&tp| tp == ap.as_str() || tp.strip_prefix(ap.as_str()).is_some_and(|r| r.starts_with('/')))
                .map(|p| (*p).to_string())
        })
    })
}

/// Look up currently active rules with a non-empty `proof:` by `(entry_type, id)`.
pub fn proof_rules_by_ids(
    state_root: &Path,
    project: Option<&str>,
    wanted: &[(&str, &str)],
    now: f64,
) -> Vec<TouchedPathRule> {
    if wanted.is_empty() {
        return Vec::new();
    }
    collect_active_proof_rules(state_root, project, now, |e| {
        wanted.iter().any(|&(t, id)| t == e.entry_type && id == e.id).then(String::new)
    })
}

/// Build the exact single-line `fleet store add ... --force-new` command that restores `entry`
/// (never `fleet store revive`, which does not exist). What `add` has no field for, the body above all, stays in the
/// retired file, and `add` takes it from there for the same id and words.
pub fn restore_command_for(entry: &StoreEntry) -> String {
    let q = fleetd_infra::shell::quote;
    let flat = |s: &str| s.split_whitespace().collect::<Vec<_>>().join(" ");
    let field = |s: &str| {
        let mut esc = flat(s).replace('|', "\\|");
        if esc.starts_with("--") {
            esc.insert(0, ' ');
        }
        q(&esc)
    };
    // A premise is kept as a prior of certainty 1; `add prior` would bring it back at 0.95.
    let etype = match entry.entry_type.trim() {
        "prior" if entry.confidence >= 1.0 => "premise",
        other => other,
    };
    let mut parts = vec![
        "fleet".to_string(),
        "store".into(),
        "add".into(),
        q(etype),
        q(entry.id.trim()),
    ];
    let stmt = if etype == "heuristic" && entry.statement.trim().is_empty() {
        entry.moves.as_str()
    } else {
        entry.statement.as_str()
    };
    parts.push("'|'".into());
    parts.push(field(stmt));
    let kw = entry.keywords.trim();
    let dom = entry.display.domain.trim();
    match etype {
        "prior" => {
            let conf = if entry.confidence.is_finite() {
                entry.confidence.clamp(0.0, 0.95)
            } else {
                0.6
            };
            parts.push("'|'".into());
            parts.push(format!("{conf:.2}"));
            if !kw.is_empty() || !dom.is_empty() {
                parts.push("'|'".into());
                parts.push(field(kw));
            }
            if !dom.is_empty() {
                parts.push("'|'".into());
                parts.push(field(dom));
            }
        }
        "lexicon" => {
            let kind = entry.display.lexicon_kind.trim();
            if !kind.is_empty() || !kw.is_empty() || !dom.is_empty() {
                parts.push("'|'".into());
                parts.push(field(if kind.is_empty() { "phrase" } else { kind }));
            }
            if !kw.is_empty() || !dom.is_empty() {
                parts.push("'|'".into());
                parts.push(field(kw));
            }
            if !dom.is_empty() {
                parts.push("'|'".into());
                parts.push(field(dom));
            }
        }
        "reference" => {
            let url = entry.display.reference_url.trim();
            if !url.is_empty() || !kw.is_empty() || !dom.is_empty() {
                parts.push("'|'".into());
                parts.push(field(url));
            }
            if !kw.is_empty() || !dom.is_empty() {
                parts.push("'|'".into());
                parts.push(field(kw));
            }
            if !dom.is_empty() {
                parts.push("'|'".into());
                parts.push(field(dom));
            }
        }
        _ => {
            if !kw.is_empty() || !dom.is_empty() {
                parts.push("'|'".into());
                parts.push(field(kw));
            }
            if !dom.is_empty() {
                parts.push("'|'".into());
                parts.push(field(dom));
            }
        }
    }
    for (flag, raw) in [
        ("--source", entry.source()),
        ("--about", entry.about()),
        ("--proof", entry.proof()),
        ("--seen-on", entry.seen_on()),
    ] {
        let val = flat(raw);
        if !val.is_empty() && !val.starts_with("--") {
            parts.push(flag.into());
            parts.push(q(&val));
        }
    }
    if entry.pin {
        parts.push("--pin".into());
    }
    let proj = if !entry.project.trim().is_empty() {
        Some(entry.project.trim())
    } else {
        entry.scope.strip_prefix("project:").map(str::trim).filter(|p| !p.is_empty())
    };
    if let Some(p) = proj {
        parts.push("--project".into());
        parts.push(q(p));
    }
    parts.push("--force-new".into());
    parts.join(" ")
}

/// Retire a live/provisional non-owner store rule whose `proof:` failed after landing `commit`.
/// Returns `Ok(Some(way_back))` with the exact single-line restore command if retired,
/// `Ok(None)` if skipped (already non-live, culture root, or owner-sourced).
#[allow(clippy::too_many_arguments)]
pub fn retire_failed_proof(
    state_root: &Path,
    entry_type: &str,
    id: &str,
    project: Option<&str>,
    actor: &str,
    commit: &str,
    summary: &str,
    now: f64,
) -> Result<Option<String>, String> {
    let (path, root) = crate::store_cmd_read::writable(state_root, id, project, Some(&[entry_type]), now)?;
    if root.name == "culture" {
        return Ok(None);
    }
    let dir = path
        .parent()
        .ok_or_else(|| format!("'{id}' has no parent directory"))?;
    let fence = Fence::of(state_root);
    let _lock = lock_dir(dir, fence).map_err(|e| e.to_string())?;
    let raw = read_regular_utf8(&path).map_err(|e| format!("'{id}': {e}"))?;
    let mut entry =
        parse_entry(&path, &raw, &root).ok_or_else(|| format!("'{id}' no longer parses"))?;
    if !matches!(entry.status.as_str(), STATUS_LIVE | STATUS_PROVISIONAL)
        || is_owner_sourced_entry(state_root, &entry)
    {
        return Ok(None);
    }
    let way_back = restore_command_for(&entry);
    let ts = time::iso_utc(now).unwrap_or_default();
    let clean_summary: String = summary.split_whitespace().collect::<Vec<_>>().join(" ");
    let why = format!("proof failed after landing {commit}: {clean_summary}; restore: {way_back}");
    entry.status = STATUS_RETIRED.to_string();
    entry.display.retired_ts = ts.clone();
    entry.display.retired_by = actor.to_string();
    entry.display.retired_why = why.clone();
    entry.evidence.push(format!("{ts}: {why}"));
    entry.last_updated = ts;
    publish_entry(&path, &entry, &root, fence).map_err(|e| e.to_string())?;
    crate::events::receipts::record(
        state_root,
        actor,
        "store.proof_retire",
        &format!("{entry_type}:{id}"),
        &why,
        now,
    );
    Ok(Some(way_back))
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
    /// Files left unread when the scan deadline ran out: no verdict covers them.
    pub unscanned: usize,
    /// The deadline this scan ran under (ms).
    pub deadline_ms: u64,
    pub unreadable_files: Vec<String>,
    pub unparseable_files: Vec<String>,
    pub ok: bool,
}

/// How long one `store doctor` may scan before it answers with what it found (ms).
pub const DEFAULT_DOCTOR_DEADLINE_MS: u64 = 10_000;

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
            store_resolve::RANK_MULTI,
            store_resolve::REPLY_MAX_CHARS,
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

/// Replay and persist the exact CLI row, including provenance and evidence. The command has
/// already resolved supersession and put the validated target directory in entry.path.
pub(crate) fn add_prepared(
    state_root: &Path,
    mut entry: StoreEntry,
    project: Option<&str>,
    capture: &Capture,
    resolved_targets: &[StoreEntry],
    now: f64,
) -> Result<(StoreEntry, String, CaptureReceipt), VerbError> {
    if entry.slug.is_empty() {
        return Err(VerbError::InvalidArg("id must not be empty".into()));
    }
    let receipt = capture_replay(state_root, &entry, project, capture, now)?;
    // Empty expected_sha256 enforces create-only CAS (fails if file already exists).
    let (path, digest) = write_entry_cas(&entry.path, &entry, Some(""))?;
    entry.path = path;
    if matches!(entry.status.as_str(), STATUS_LIVE | STATUS_PROVISIONAL) {
        for old in resolved_targets {
            if !store_resolve::should_tombstone_target(&entry, old) {
                continue;
            }
            // The tombstone writes through the same fence-and-one-read the add itself uses: the row
            // that is edited and the hash the CAS judges are the same bytes, and no fenced writer can
            // land between that read and this write.
            let root = scoped_roots(state_root, &BTreeMap::new(), project)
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
    let routing_cap = crate::store_settings::ROUTING_CONFIDENCE_CAP;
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
        if crate::store_settings::SUPERSEDED_STATUSES.contains(&status_low.as_str()) {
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
            && crate::store_settings::is_routing_prior(&e.statement, &e.keywords)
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

/// `store doctor`: inspect roots for unreadable/unparseable files, within an explicit deadline in milliseconds.
/// Writers fence a directory inode through fleetd-infra, so there is no lock file to go stale and nothing for `--fix`
/// to remove.
pub(crate) fn doctor_with_deadline(state_root: &Path, project: Option<&str>, ms: u64) -> DoctorReport {
    let deadline = Instant::now() + Duration::from_millis(ms);
    doctor_until(state_root, project, deadline, ms)
}

/// [`doctor_with_deadline`] against an explicit `deadline` (`deadline_ms` is what the report names). Files are read in walk order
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

    /// A scan the deadline cuts names what it read and what it left, and is never ok.
    #[test]
    fn a_doctor_cut_by_its_deadline_is_partial_never_ok() {
        let dir = std::env::temp_dir().join(format!("g5-verbs-doctor-cut-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let entries = dir.join("premises");
        fs::create_dir_all(&entries).unwrap();
        for i in 0..5 {
            fs::write(entries.join(format!("p{i}.md")), format!("---\nid: p{i}\ntype: premise\nstatus: live\nstatement: s{i}\n---\n")).unwrap();
        }
        let whole = doctor_with_deadline(&dir, None, DEFAULT_DOCTOR_DEADLINE_MS);
        assert_eq!((whole.files_total, whole.files_scanned, whole.unscanned), (5, 5, 0));
        assert_eq!(whole.deadline_ms, DEFAULT_DOCTOR_DEADLINE_MS);
        assert!(whole.ok, "{whole:?}");

        let cut = doctor_until(&dir, None, Instant::now(), 7);
        assert_eq!((cut.files_total, cut.files_scanned, cut.unscanned, cut.deadline_ms), (5, 0, 5, 7));
        assert!(!cut.ok, "a partial scan must never read ok: {cut:?}");

        let set = doctor_with_deadline(&dir, None, 250);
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
        let doc = doctor_with_deadline(&dir, None, DEFAULT_DOCTOR_DEADLINE_MS);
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
        let add = |id: &str, cases: &[&str]| {
            let row = format!("{id} | check owner words before handing back | 0.9 | route:arrival.reply, answer:asked, your call");
            let mut args = vec!["prior", row.as_str()];
            args.extend_from_slice(cases);
            crate::store_cmd_write::cmd_add(&dir, &args, None, "tester", 1_800_000_000.0)
        };
        let (out, err, rc) = add("no-handback-replay-test", &[
            "--fires", "Summary line.\nYour call on this.",
            "--quiet", "Summary line.\nASKED: checked owner-words.\nYour call on this.",
            "--quiet", "Your call on this.",
        ]);
        assert_eq!(rc, 0, "{err}");
        assert!(out.contains("1/1 fires reached it, 2/2 quiet stayed silent"), "{out}");
        let (_, err, rc) = add("no-handback-replay-test-2", &["--fires", "Your call on this."]);
        assert_ne!(rc, 0, "single-line --fires must fail when answer:asked requires is_report");
        assert!(err.contains("--fires case did not reach"), "{err}");
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn touched_path_rules_and_retire_failed_proof() {
        assert_eq!(
            extract_about_paths("path:./rust/src/foo.rs#bar, topic:x path:rust/src/dir/:42 path:../bad path:a/../b"),
            vec!["rust/src/foo.rs", "rust/src/dir"]
        );
        let dir = std::env::temp_dir().join(format!("g5-verbs-touched-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(dir.join("priors")).unwrap();
        let now = 1_800_000_000.0;
        let (_, e1, r1) = crate::store_cmd_write::cmd_add(
            &dir,
            &["prior", "auto-retire-rule | stale zebrafact | 0.8 | zebrafact", "--about", "path:src/foo.rs#fn_a", "--proof", "cargo test -p x"],
            None, "tester", now,
        );
        assert_eq!(r1, 0, "{e1}");
        let (_, e2, r2) = crate::store_cmd_write::cmd_add(
            &dir,
            &["prior", "owner-rule | owner 2026-01-01 keeps zebrafact | 0.9 | zebrafact", "--source", "policy", "--about", "path:src/dir/", "--proof", "cargo test -p y"],
            None, "tester", now,
        );
        assert_eq!(r2, 0, "{e2}");
        let hits = rules_for_touched_paths(&dir, None, &["./src/foo.rs".into(), "src/dir/sub.rs".into()], now);
        assert_eq!(hits.len(), 2, "{hits:?}");
        assert!(!hits.iter().find(|r| r.id == "auto-retire-rule").unwrap().owner_sourced);
        assert!(hits.iter().find(|r| r.id == "owner-rule").unwrap().owner_sourced);
        assert!(resolve(&dir, "zebrafact", None, 10, now).iter().any(|(e, _)| e.id == "auto-retire-rule"));
        let kept = load_all_rows(&dir, None, now).into_iter().find(|e| e.id == "auto-retire-rule").unwrap().path;
        let text = fs::read_to_string(&kept).unwrap();
        fs::write(&kept, format!("{text}\nWhy it is so, in the only place that says it.\n")).unwrap();
        let way_back = retire_failed_proof(&dir, "prior", "auto-retire-rule", None, "land-meter", "abc1234", "exit 1", now + 10.0)
            .unwrap().expect("must retire non-owner rule");
        assert!(way_back.starts_with("fleet store add prior auto-retire-rule ") && way_back.ends_with(" --force-new") && !way_back.contains("revive"), "{way_back}");
        let retired = load_all_rows(&dir, None, now + 10.0).into_iter().find(|e| e.id == "auto-retire-rule").unwrap();
        assert!(retired.display.retired_why.contains(&way_back), "{}", retired.display.retired_why);
        let raw = fs::read_to_string(&retired.path).unwrap();
        assert!(raw.lines().any(|l| l.trim_start().starts_with("evidence:") && l.contains(&way_back)), "{raw}");
        assert!(!resolve(&dir, "zebrafact", None, 10, now + 10.0).iter().any(|(e, _)| e.id == "auto-retire-rule"));
        // Verify the emitted way-back command actually restores the retired rule via cmd_add.
        let words = fleetd_infra::shell::read(&way_back, None, &BTreeMap::new(), 4).commands.remove(0).words;
        let rest: Vec<&str> = words[3..].iter().map(|w| w.text.as_str()).collect();
        let (_, rerr, rrc) = crate::store_cmd_write::cmd_add(&dir, &rest, None, "tester", now + 20.0);
        assert_eq!(rrc, 0, "restore failed ({way_back}): {rerr}");
        assert!(resolve(&dir, "zebrafact", None, 10, now + 20.0).iter().any(|(e, _)| e.id == "auto-retire-rule"));
        let mut restored = load_all_rows(&dir, None, now + 20.0).into_iter().find(|e| e.id == "auto-retire-rule").unwrap();
        assert!(restored.body.contains("the only place that says it"), "the restore wrote over the rule's text: {:?}", restored.body);
        assert!(restored.evidence.iter().any(|e| e.contains("proof failed after landing")), "{:?}", restored.evidence);
        restored.confidence = 1.0;
        assert!(restore_command_for(&restored).starts_with("fleet store add premise "), "a premise comes back as one");
        assert_eq!(retire_failed_proof(&dir, "prior", "owner-rule", None, "land-meter", "abc1234", "exit 1", now + 10.0), Ok(None));
        assert!(resolve(&dir, "zebrafact", None, 10, now + 10.0).iter().any(|(e, _)| e.id == "owner-rule"));
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn proof_rule_naming_the_owner_is_never_retired() {
        let dir = std::env::temp_dir().join(format!("g5-verbs-owner-named-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(dir.join("priors")).unwrap();
        fs::write(dir.join("settings.json"), r#"{"store.owner_names": ["Quokka"]}"#).unwrap();
        let now = 1_800_000_000.0;
        let add = |line: &str, source: &str| {
            let (_, err, rc) = crate::store_cmd_write::cmd_add(
                &dir,
                &["prior", line, "--source", source, "--about", "path:src/foo.rs", "--proof", "cargo test -p x"],
                None, "tester", now,
            );
            assert_eq!(rc, 0, "{err}");
        };
        add("in-statement | Quokka typed to a seat: keep the zebrafact | 0.8 | zebrafact", "agent-inferred");
        add("in-source | keep the zebrafact | 0.8 | zebrafact", "typed by Quokka");
        add("in-body | keep the zebrafact | 0.8 | zebrafact", "agent-inferred");
        add("longer-word | the quokkas eat the zebrafact | 0.8 | zebrafact", "agent-inferred");
        let body = load_all_rows(&dir, None, now).into_iter().find(|e| e.id == "in-body").unwrap().path;
        let text = fs::read_to_string(&body).unwrap();
        fs::write(&body, format!("{text}\nSaid by (Quokka) at noon.\n")).unwrap();
        let owned: Vec<(String, bool)> = rules_for_touched_paths(&dir, None, &["src/foo.rs".into()], now)
            .into_iter()
            .map(|r| (r.id, r.owner_sourced))
            .collect();
        let want = [("in-body", true), ("in-source", true), ("in-statement", true), ("longer-word", false)];
        assert_eq!(owned, want.map(|(id, owner)| (id.to_string(), owner)));
        for (id, owner) in want {
            assert_eq!(retire_failed_proof(&dir, "prior", id, None, "land-meter", "abc1234", "exit 101", now + 10.0).unwrap().is_some(), !owner, "{id}");
        }
        let _ = fs::remove_dir_all(&dir);
    }
}
