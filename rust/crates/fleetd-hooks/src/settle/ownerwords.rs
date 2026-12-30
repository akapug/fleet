//! On an allowed `UserPromptSubmit`, when `quote_check.record_prompts` is enabled:
//! - If the prompt's transcript record is already present in `transcript_path`, verify strict owner provenance,
//!   attach `seat` and `place`, deduplicate by `id`, and append one sorted UTF-8 JSONL line to
//!   `quote_check.record_file` (default `{global}/.state/owner-words.jsonl`).
//! - If the harness has not yet flushed the prompt record to `transcript_path`, defer to a single shared
//!   background waiter thread (`ownerwords-wait`, bounded to `RECORD_WAITS_MAX` entries and `RECORD_WAIT` deadline)
//!   that re-reads only when the transcript grows.

use std::collections::BTreeMap;
use std::fs::{self, OpenOptions};
use std::io::{Read as _, Seek as _, SeekFrom};
use std::os::unix::fs::MetadataExt as _;
use std::path::{Path, PathBuf};
use std::sync::{Condvar, Mutex, OnceLock};
use std::time::{Duration, Instant};

use fleetd_infra::fs::{create_private_dirs, open_no_follow, LockGuard};
use serde_json::{json, Map, Value};

use super::owner_provenance::Ledgers;
use super::{record::Env, truthy, Settlement, LOCK_STEP, LOCK_WAIT};

const K_RECORD_PROMPTS: &str = "quote_check.record_prompts";
const DEFAULT_TAIL_BYTES: u64 = 8 * 1024 * 1024;

/// How long a fresh prompt waits for the harness to flush its own record (or absorb a mid-turn `queued_command`
/// attachment, observed up to ~40 s while a tool call runs) to the transcript.
const RECORD_WAIT: Duration = Duration::from_secs(90);
/// Initial poll interval for waiting prompts; backs off progressively while a transcript is only re-read on growth.
const RECORD_POLL_FAST: Duration = Duration::from_millis(25);
const RECORD_POLL_MID: Duration = Duration::from_millis(200);
const RECORD_POLL_SLOW: Duration = Duration::from_secs(1);
/// Upper bound on concurrent deferred prompt waits.
const RECORD_WAITS_MAX: usize = 256;
/// Byte needle identifying mid-turn `queued_command` attachment lines in a Claude Code transcript.
const QUEUED_NEEDLE: &str = "\"queued_command\"";
/// Bounded tail read used when `find_prompt_in_tail` reports `NotFound` to inspect an already-flushed
/// mid-turn `queued_command` attachment without cold-reading 8 MiB.
const QUEUED_TAIL_BYTES: u64 = 256 * 1024;
/// Allowed clock skew between `UserPromptSubmit`'s arrival clock (`s.at`) and a `queued_command`
/// attachment's own enqueue timestamp when matching a mid-turn message that carries no `promptId`.
const QUEUED_CLOCK_SLOP_S: f64 = 120.0;

/// A machine envelope or fleet's poster mark (`[from <seat>]`, `[ghost tip]`), read by the one list every owner reader
/// shares (`owner_provenance`).
fn opens_a_machine_envelope(text: &str) -> bool {
    super::owner_provenance::opens_a_machine_envelope(text) || super::owner_provenance::poster_mark(text)
}

fn record_prompts_enabled(settings: &BTreeMap<String, Value>) -> bool {
    settings
        .get(K_RECORD_PROMPTS)
        .or_else(|| crate::facts::catalog_default(K_RECORD_PROMPTS))
        .and_then(Value::as_bool)
        .unwrap_or(false)
}

fn tail_limit(_settings: &BTreeMap<String, Value>) -> u64 {
    DEFAULT_TAIL_BYTES
}

/// Extract the required prompt fields after fast non-owner pre-filters.
struct PromptFields<'a> {
    session_id: &'a str,
    prompt_id: Option<&'a str>,
    prompt_text: &'a str,
    transcript_path: &'a str,
    cwd: Option<&'a str>,
}

fn extract_fields(payload: &Map<String, Value>) -> Option<PromptFields<'_>> {
    for k in ["isSynthetic", "isSidechain", "isCompactSummary", "agentId", "agent_id"] {
        if payload.get(k).is_some_and(truthy) {
            return None;
        }
    }
    if let Some(origin) = payload.get("turnOrigin") {
        if !origin.is_null() && origin.as_str() != Some("human") {
            return None;
        }
    }
    let field = |k: &str| payload.get(k).and_then(Value::as_str).filter(|s| !s.is_empty());
    let session_id = field("session_id")?;
    let prompt_id = field("prompt_id");
    let prompt_text = field("prompt").filter(|s| !s.trim().is_empty())?;
    if opens_a_machine_envelope(prompt_text) {
        return None;
    }
    let transcript_path = field("transcript_path")?;
    let want_base = format!("{session_id}.jsonl");
    if Path::new(transcript_path).file_name().and_then(|s| s.to_str()) != Some(want_base.as_str()) {
        return None;
    }
    let cwd = field("cwd");
    Some(PromptFields { session_id, prompt_id, prompt_text, transcript_path, cwd })
}

type FoundPrompt = (Map<String, Value>, u64);

struct TailScan {
    found: Option<FoundPrompt>,
    dev: u64,
    ino: u64,
    file_len: u64,
    scanned_end: u64,
}

struct DeltaScan {
    found: Option<FoundPrompt>,
    next_end: u64,
    observed_len: u64,
}

/// Whether `doc` is a mid-turn `queued_command` attachment for this `UserPromptSubmit` (`session_id`, exact `prompt_text`, and either an id match against `prompt_id` or an enqueue timestamp within `QUEUED_CLOCK_SLOP_S` of `hook_at`).
fn matches_queued_command(
    doc: &Map<String, Value>,
    session_id: &str,
    prompt_id: Option<&str>,
    prompt_text: &str,
    hook_at: f64,
) -> bool {
    let Some(att) = super::owner_provenance::queued_command_prompt(doc)
        .filter(|_| doc.get("sessionId").and_then(Value::as_str) == Some(session_id))
        .map(|(att, _)| att)
    else {
        return false;
    };
    if super::owner_provenance::prompt_words(att.get("prompt")).as_deref() != Some(prompt_text) {
        return false;
    }
    if let Some(pid) = prompt_id {
        let same_id = att.get("delivery_id").and_then(Value::as_str) == Some(pid)
            || att.get("source_uuid").and_then(Value::as_str) == Some(pid)
            || doc.get("uuid").and_then(Value::as_str) == Some(pid);
        if same_id {
            return true;
        }
    }
    let stamp = att
        .get("timestamp")
        .filter(|v| truthy(v))
        .or_else(|| doc.get("timestamp"))
        .and_then(Value::as_str);
    stamp
        .and_then(fleetd_infra::time::UtcTimestamp::parse_iso_utc)
        .map(fleetd_infra::time::UtcTimestamp::as_unix_f64)
        .is_some_and(|epoch| (epoch - hook_at).abs() <= QUEUED_CLOCK_SLOP_S)
}

/// Scan complete `\n`-terminated lines in `raw` (starting at `file_start`) for a matching `queued_command`
/// attachment, newest first.
fn scan_lines_for_queued(
    raw: &[u8],
    file_start: u64,
    truncated: bool,
    session_id: &str,
    prompt_id: Option<&str>,
    prompt_text: &str,
    hook_at: f64,
) -> (Option<FoundPrompt>, u64) {
    let (begin, end) = crate::transcript_tail::complete_line_bounds(raw, truncated);
    let scanned_end = if end > begin {
        file_start.saturating_add(end as u64)
    } else {
        0
    };
    let Ok(lines) = std::str::from_utf8(&raw[begin..end]) else {
        return (None, scanned_end);
    };
    let mut last_lo = None;
    for (at, _) in lines.rmatch_indices(QUEUED_NEEDLE) {
        let lo = lines[..at].rfind('\n').map_or(0, |p| p + 1);
        if last_lo == Some(lo) {
            continue;
        }
        last_lo = Some(lo);
        let hi = lines[at..].find('\n').map_or(lines.len(), |p| at + p);
        let line_str = &lines[lo..hi];
        let Ok(Value::Object(doc)) = serde_json::from_str::<Value>(line_str) else {
            continue;
        };
        if matches_queued_command(&doc, session_id, prompt_id, prompt_text, hook_at) {
            let offset = file_start + (begin + lo) as u64;
            return (Some((doc, offset)), scanned_end);
        }
    }
    (None, scanned_end)
}

/// Whether `doc` is the `user` transcript record for this `UserPromptSubmit` (`session_id` and exact
/// `prompt_text`). A mid-turn queued `UserPromptSubmit` reuses the running turn's `prompt_id`
/// (`settle::prompt_call_key`), which already belongs to the turn-opening `user` record and its `tool_result`
/// lines; verifying the text keeps a reused `prompt_id` from matching the wrong record and aborting before
/// scanning or waiting for the `queued_command` attachment.
fn user_record_matches_prompt(doc: &Map<String, Value>, session_id: &str, prompt_text: &str) -> bool {
    if doc.get("type").and_then(Value::as_str) != Some("user")
        || doc.get("sessionId").and_then(Value::as_str) != Some(session_id)
    {
        return false;
    }
    if prompt_text.is_empty() {
        return true;
    }
    let content = doc.get("message").and_then(Value::as_object).and_then(|m| m.get("content"));
    super::owner_provenance::prompt_words(content).as_deref() == Some(prompt_text)
}

/// Scan complete `\n`-terminated lines in `raw` (starting at `file_start`) for `prompt_id` + `session_id`,
/// or a mid-turn `queued_command` attachment matching this `UserPromptSubmit`.
/// Returns `(found_record_and_offset, new_complete_line_end_offset)`.
fn scan_lines_for_prompt(
    raw: &[u8],
    file_start: u64,
    truncated: bool,
    session_id: &str,
    prompt_id: Option<&str>,
    prompt_text: &str,
    hook_at: f64,
) -> (Option<FoundPrompt>, u64) {
    let (begin, end) = crate::transcript_tail::complete_line_bounds(raw, truncated);
    let scanned_end = if end > begin {
        file_start.saturating_add(end as u64)
    } else {
        0
    };
    let Ok(lines) = std::str::from_utf8(&raw[begin..end]) else {
        return (None, scanned_end);
    };
    if let Some(pid) = prompt_id {
        let mut last_lo = None;
        for (at, _) in lines.match_indices(pid) {
            let lo = lines[..at].rfind('\n').map_or(0, |p| p + 1);
            if last_lo == Some(lo) {
                continue;
            }
            last_lo = Some(lo);
            let hi = lines[at..].find('\n').map_or(lines.len(), |p| at + p);
            let line_str = &lines[lo..hi];
            let Ok(Value::Object(doc)) = serde_json::from_str::<Value>(line_str) else {
                continue;
            };
            if doc.get("promptId").and_then(Value::as_str) == Some(pid)
                && user_record_matches_prompt(&doc, session_id, prompt_text)
            {
                let offset = file_start + (begin + lo) as u64;
                return (Some((doc, offset)), scanned_end);
            }
        }
    }
    scan_lines_for_queued(raw, file_start, truncated, session_id, prompt_id, prompt_text, hook_at)
}

/// Bounded tail scan of `transcript_path` returning the match plus `(dev, ino, file_len, scanned_end)`
/// so `Deferred::look` can advance incrementally without re-reading the full 8 MiB tail window on every growth.
fn scan_prompt_in_tail(
    settings: &BTreeMap<String, Value>,
    transcript_path: &str,
    session_id: &str,
    prompt_id: Option<&str>,
    prompt_text: &str,
    hook_at: f64,
) -> Option<TailScan> {
    let limit = tail_limit(settings);
    if limit == 0 {
        return None;
    }
    if let Some(pid) = prompt_id {
        match crate::transcript_tail::find_prompt_in_tail(Path::new(transcript_path), limit, pid, settings) {
            crate::transcript_tail::PromptLookup::Found { doc, dev, ino, size, line_start, scanned_end, .. }
                if user_record_matches_prompt(&doc, session_id, prompt_text) =>
            {
                return Some(TailScan { found: Some((doc, line_start)), dev, ino, file_len: size, scanned_end });
            }
            crate::transcript_tail::PromptLookup::Found { dev, ino, size, scanned_end, .. }
            | crate::transcript_tail::PromptLookup::NotFound { dev, ino, size, scanned_end, .. } => {
                // Mid-turn `queued_command` attachments carry no `promptId` (and their `UserPromptSubmit` may
                // reuse the running turn's `prompt_id`, which `find_prompt_in_tail` resolves to the older
                // turn-opening `user` record). Check a bounded trailing slice (reusing warm TailCache) before
                // deferring to incremental delta reads.
                let found = crate::transcript_tail::read_tail(Path::new(transcript_path), limit.min(QUEUED_TAIL_BYTES), settings)
                    .ok()
                    .and_then(|tail| {
                        scan_lines_for_prompt(
                            tail.as_slice(),
                            tail.file_start,
                            tail.truncated,
                            session_id,
                            Some(pid),
                            prompt_text,
                            hook_at,
                        )
                        .0
                    });
                return Some(TailScan { found, dev, ino, file_len: size, scanned_end });
            }
            crate::transcript_tail::PromptLookup::Fallback => {}
        }
    }
    let window = if prompt_id.is_some() { limit } else { limit.min(QUEUED_TAIL_BYTES) };
    let tail = crate::transcript_tail::read_tail(Path::new(transcript_path), window, settings).ok()?;
    let (found, scanned_end) = scan_lines_for_prompt(
        tail.as_slice(),
        tail.file_start,
        tail.truncated,
        session_id,
        prompt_id,
        prompt_text,
        hook_at,
    );
    Some(TailScan {
        found,
        dev: tail.dev,
        ino: tail.ino,
        file_len: tail.size,
        scanned_end,
    })
}

/// Incremental delta read from `from_offset` (guaranteed line boundary) for an append-only growing transcript.
/// Rejects symlinks and non-regular files via `open_no_follow` + `is_file()`.
#[allow(clippy::too_many_arguments)]
fn scan_prompt_delta(
    transcript_path: &str,
    expected_dev: u64,
    expected_ino: u64,
    from_offset: u64,
    limit: u64,
    session_id: &str,
    prompt_id: Option<&str>,
    prompt_text: &str,
    hook_at: f64,
) -> Option<DeltaScan> {
    // fail-open-allow: incremental delta read returns None on open/stat error so Deferred::look falls back to bounded tail scan
    let mut fh = open_no_follow(Path::new(transcript_path), OpenOptions::new().read(true), true).ok()?;
    let meta = fh.metadata().ok()?;
    if !meta.is_file() || meta.dev() != expected_dev || meta.ino() != expected_ino || meta.len() < from_offset {
        return None;
    }
    let delta_len = meta.len().saturating_sub(from_offset);
    if delta_len == 0 {
        return Some(DeltaScan { found: None, next_end: from_offset, observed_len: meta.len() });
    }
    if delta_len > limit {
        return None;
    }
    fh.seek(SeekFrom::Start(from_offset)).ok()?;
    let mut buf = Vec::with_capacity(delta_len.min(64 * 1024) as usize);
    fh.take(limit).read_to_end(&mut buf).ok()?;
    let (found, next_end) = scan_lines_for_prompt(&buf, from_offset, false, session_id, prompt_id, prompt_text, hook_at);
    let advanced = if next_end > from_offset { next_end } else { from_offset };
    Some(DeltaScan { found, next_end: advanced, observed_len: meta.len() })
}

/// Bounded tail scan of `transcript_path` for `prompt_id` + `session_id`, returning
/// `(parsed_record, byte_offset_of_line)`.
#[cfg_attr(not(test), allow(dead_code))]
fn find_prompt_in_tail(
    settings: &BTreeMap<String, Value>,
    transcript_path: &str,
    session_id: &str,
    prompt_id: &str,
) -> Option<(Map<String, Value>, u64)> {
    scan_prompt_in_tail(settings, transcript_path, session_id, Some(prompt_id), "", 0.0).and_then(|s| s.found)
}

fn write_if_owner(
    env: &Env<'_>,
    transcript_path: &str,
    extra_cwd: Option<&str>,
    seat: Option<&str>,
    prompt_text: &str,
    record: Map<String, Value>,
    offset: u64,
) {
    let uuid = record
        .get("uuid")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string();
    let reader = Ledgers::new(env.global_dir, env.settings);
    let tp = Path::new(transcript_path);
    if let Some(reason) = reader.scratch_skip_reason(Some(&record), extra_cwd, Some(tp)) {
        reader.record_skip(reason);
        return;
    }
    let Ok(maybe_row) = reader.backfill_row_at(&Value::Object(record.clone()), Some(tp)) else {
        return;
    };
    let Some(mut row) = maybe_row else {
        if let Some((via, to)) = reader.last_blind_send() {
            let path = fleetd_infra::ownerwords::record_path(
                env.global_dir,
                env.settings.get(fleetd_infra::ownerwords::RECORD_KEY).and_then(Value::as_str),
                env.home,
            );
            let real_tp = fs::canonicalize(transcript_path)
                .map(|p| p.to_string_lossy().into_owned())
                .unwrap_or_else(|_| transcript_path.to_owned());
            if let Some(unknown_row) = unknown_row_for_record(
                &Value::Object(record),
                Path::new(&real_tp),
                offset,
                via.as_deref(),
                to.as_deref(),
            ) {
                append_unknown_row(&path, unknown_row);
            }
        }
        return;
    };
    if row.get("text").and_then(Value::as_str) != Some(prompt_text) {
        return;
    }
    let Some(row_id) = row.get("id").and_then(Value::as_str).filter(|s| !s.is_empty()).map(str::to_owned) else {
        return;
    };
    row.insert(
        "seat".into(),
        seat.filter(|s| !s.is_empty())
            .map_or(Value::Null, |s| Value::String(s.to_owned())),
    );
    let real_tp = fs::canonicalize(transcript_path)
        .map(|p| p.to_string_lossy().into_owned())
        .unwrap_or_else(|_| transcript_path.to_owned());
    row.insert(
        "place".into(),
        json!({"file": real_tp, "offset": offset, "record": uuid}),
    );

    let path = fleetd_infra::ownerwords::record_path(env.global_dir, env.settings.get(fleetd_infra::ownerwords::RECORD_KEY).and_then(Value::as_str), env.home);
    let Some(parent) = path.parent() else {
        return;
    };
    if create_private_dirs(parent).is_err() {
        return;
    }
    let Ok(guard) = LockGuard::dir_until(parent, Instant::now() + LOCK_WAIT, LOCK_STEP) else {
        return;
    };
    match crate::facts::ownerwords::recorded(&path, env.settings, &row_id) {
        Ok(false) => {}
        Ok(true) | Err(()) => return,
    }
    if let Err(e) = fleetd_infra::ownerwords::append_rows(&path, &[Value::Object(row.clone())]) {
        eprintln!("owner words: a prompt was not recorded: {e}");
        return;
    }
    drop(guard);
    tell_lead(env.global_dir, &row);
}

pub(crate) fn unknown_path(record: &Path) -> PathBuf {
    let s = record.to_string_lossy();
    PathBuf::from(format!("{}.unknown.jsonl", s.strip_suffix(".jsonl").unwrap_or(&s)))
}

/// Extract metadata-only identity `(id, at, session, record_uuid)` from a Claude transcript prompt or
/// mid-turn `queued_command` attachment (zero prompt text).
pub(crate) fn candidate_identity(record: &Value) -> Option<(String, String, String, String)> {
    let d = record.as_object()?;
    let str_field = |obj: &Map<String, Value>, k: &str| {
        obj.get(k).and_then(Value::as_str).filter(|s| !s.is_empty()).map(str::to_owned)
    };
    let uuid = str_field(d, "uuid").unwrap_or_default();
    let session = str_field(d, "sessionId").unwrap_or_default();
    if d.get("type").and_then(Value::as_str) == Some("attachment") {
        let att = d.get("attachment").and_then(Value::as_object)?;
        let id = str_field(att, "delivery_id").or_else(|| (!uuid.is_empty()).then(|| uuid.clone()))?;
        let at = str_field(att, "timestamp").or_else(|| str_field(d, "timestamp")).unwrap_or_default();
        return Some((id, at, session, uuid));
    }
    let id = (!uuid.is_empty()).then(|| uuid.clone()).or_else(|| str_field(d, "promptId"))?;
    let at = str_field(d, "timestamp").unwrap_or_default();
    Some((id, at, session, uuid))
}

/// Twin key `(at, words)` for deduplicating replayed blind-shadowed candidates without storing or printing text.
pub(crate) fn candidate_twin_key(record: &Value) -> Option<String> {
    let d = record.as_object()?;
    let (_, at, _, _) = candidate_identity(record)?;
    let words = if d.get("type").and_then(Value::as_str) == Some("attachment") {
        let att = d.get("attachment").and_then(Value::as_object)?;
        super::owner_provenance::prompt_words(att.get("prompt"))?
    } else {
        let content = d.get("message").and_then(Value::as_object).and_then(|m| m.get("content"));
        super::owner_provenance::prompt_words(content)?
    };
    fleetd_infra::ownerwords::twin_key(&at, &words)
}

/// Build one metadata-only row for `owner-words.unknown.jsonl` (zero prompt text).
pub(crate) fn unknown_row_for_record(
    record: &Value,
    plain_file: &Path,
    offset: u64,
    via: Option<&str>,
    to: Option<&str>,
) -> Option<Value> {
    let (id, at, session, record_uuid) = candidate_identity(record)?;
    Some(json!({
        "at": at,
        "id": id,
        "place": {"file": plain_file.to_string_lossy(), "offset": offset, "record": record_uuid},
        "reason": "blind_send",
        "session": session,
        "to": to,
        "via": via,
    }))
}

/// Deduplicated append of one metadata-only unknown-provenance row beside `record`.
pub(crate) fn append_unknown_row(record: &Path, row: Value) {
    let Some(id) = row.get("id").and_then(Value::as_str).filter(|s| !s.is_empty()) else {
        return;
    };
    let path = unknown_path(record);
    let mut seen = std::collections::BTreeSet::new();
    if let Ok(bytes) = fleetd_infra::fs::read_regular(&path) {
        for line in bytes.split(|b| *b == b'\n') {
            if let Ok(Value::Object(obj)) = serde_json::from_slice::<Value>(line) {
                if let Some(existing) = obj.get("id").and_then(Value::as_str).filter(|s| !s.is_empty()) {
                    seen.insert(existing.to_owned());
                }
            }
        }
    }
    if seen.contains(id) {
        return;
    }
    if let Err(e) = fleetd_infra::ownerwords::append_rows(&path, &[row]) {
        eprintln!("owner words: an unknown-provenance prompt was not recorded: {e}");
    }
}

/// A row this pass or the prompt-time writer put into the record: its project's lead hears that he wrote (fleetd-chat
/// `ownerrelay::tell_lead`), through the store the front keeps.
pub(crate) fn tell_lead(global: &Path, row: &serde_json::Map<String, Value>) {
    let store = fleetd_chat::store::resolve_chat_store(global, None);
    if let Err(why) = fleetd_chat::ownerrelay::tell_lead(&store, row, fleetd_infra::time::now_epoch()) {
        eprintln!("owner words: the lead was not told he wrote to an agent: {why}");
    }
}

/// Prompt-time owner-words recording on an allowed `UserPromptSubmit` (`settle::rung_writes`).
pub(crate) fn record(env: &Env<'_>, s: &Settlement) {
    if !record_prompts_enabled(env.settings) {
        return;
    }
    let Some(fields) = extract_fields(&s.payload) else {
        return;
    };
    let tp = Path::new(fields.transcript_path);
    if let Some(reason) = Ledgers::new(env.global_dir, env.settings)
        .scratch_skip_reason(Some(&s.payload), fields.cwd, Some(tp))
    {
        super::owner_provenance::note_scratch_skip(reason);
        return;
    }
    let initial = scan_prompt_in_tail(
        env.settings,
        fields.transcript_path,
        fields.session_id,
        fields.prompt_id,
        fields.prompt_text,
        s.at,
    );
    if let Some(TailScan { found: Some((rec, offset)), .. }) = initial {
        write_if_owner(env, fields.transcript_path, fields.cwd, s.chat_name.as_deref(), fields.prompt_text, rec, offset);
        return;
    }
    if !tp.exists() && !tp.parent().is_some_and(Path::is_dir) {
        return;
    }
    let (dev, ino, seen_len, scanned_end) = match initial {
        Some(scan) => (Some(scan.dev), Some(scan.ino), Some(scan.file_len), scan.scanned_end),
        None => {
            let meta = fs::symlink_metadata(tp).ok().filter(|m| m.file_type().is_file());
            (meta.as_ref().map(|m| m.dev()), meta.as_ref().map(|m| m.ino()), meta.as_ref().map(|m| m.len()), 0)
        }
    };
    let now = Instant::now();
    waits().add(Deferred {
        global_dir: env.global_dir.to_path_buf(),
        settings: env.settings.clone(),
        home: env.home.map(str::to_owned),
        session_id: fields.session_id.to_owned(),
        prompt_id: fields.prompt_id.map(str::to_owned),
        prompt_text: fields.prompt_text.to_owned(),
        transcript_path: fields.transcript_path.to_owned(),
        cwd: fields.cwd.map(str::to_owned),
        seat: s.chat_name.clone(),
        hook_at: s.at,
        started: now,
        next_check: now + RECORD_POLL_FAST,
        deadline: now + RECORD_WAIT,
        dev,
        ino,
        seen_len,
        scanned_end,
    });
}

struct Deferred {
    global_dir: PathBuf,
    settings: BTreeMap<String, Value>,
    home: Option<String>,
    session_id: String,
    prompt_id: Option<String>,
    prompt_text: String,
    transcript_path: String,
    cwd: Option<String>,
    seat: Option<String>,
    hook_at: f64,
    started: Instant,
    next_check: Instant,
    deadline: Instant,
    dev: Option<u64>,
    ino: Option<u64>,
    seen_len: Option<u64>,
    scanned_end: u64,
}

enum Look {
    Ready(Map<String, Value>, u64),
    Wait,
    Gone,
}

impl Deferred {
    fn poll_step(&self, now: Instant) -> Duration {
        let elapsed = now.saturating_duration_since(self.started);
        if elapsed < Duration::from_secs(2) {
            RECORD_POLL_FAST
        } else if elapsed < Duration::from_secs(15) {
            RECORD_POLL_MID
        } else {
            RECORD_POLL_SLOW
        }
    }

    fn look(&mut self) -> Look {
        let meta = fs::symlink_metadata(&self.transcript_path).ok().filter(|m| m.file_type().is_file());
        if let Some(m) = meta {
            let (dev, ino, len) = (m.dev(), m.ino(), m.len());
            if Some(len) != self.seen_len || Some(dev) != self.dev || Some(ino) != self.ino {
                let limit = tail_limit(&self.settings);
                if limit > 0 {
                    let can_delta = Some(dev) == self.dev
                        && Some(ino) == self.ino
                        && self.scanned_end > 0
                        && len > self.scanned_end
                        && len - self.scanned_end <= limit;
                    if can_delta {
                        if let Some(DeltaScan { found, next_end, observed_len }) = scan_prompt_delta(
                            &self.transcript_path,
                            dev,
                            ino,
                            self.scanned_end,
                            limit,
                            &self.session_id,
                            self.prompt_id.as_deref(),
                            &self.prompt_text,
                            self.hook_at,
                        ) {
                            if let Some((rec, offset)) = found {
                                return Look::Ready(rec, offset);
                            }
                            self.scanned_end = next_end;
                            self.seen_len = Some(observed_len);
                            if Instant::now() >= self.deadline {
                                return Look::Gone;
                            }
                            return Look::Wait;
                        }
                    }
                    if let Some(scan) = scan_prompt_in_tail(
                        &self.settings,
                        &self.transcript_path,
                        &self.session_id,
                        self.prompt_id.as_deref(),
                        &self.prompt_text,
                        self.hook_at,
                    ) {
                        if let Some((rec, offset)) = scan.found {
                            return Look::Ready(rec, offset);
                        }
                        self.dev = Some(scan.dev);
                        self.ino = Some(scan.ino);
                        self.seen_len = Some(scan.file_len);
                        self.scanned_end = scan.scanned_end;
                    } else {
                        self.dev = Some(dev);
                        self.ino = Some(ino);
                        self.seen_len = Some(len);
                        self.scanned_end = 0;
                    }
                } else {
                    self.dev = Some(dev);
                    self.ino = Some(ino);
                    self.seen_len = Some(len);
                    self.scanned_end = 0;
                }
            }
        }
        if Instant::now() >= self.deadline {
            return Look::Gone;
        }
        Look::Wait
    }

    fn finish(self, rec: Map<String, Value>, offset: u64) {
        let env = Env {
            global_dir: &self.global_dir,
            state_root: &self.global_dir,
            settings: &self.settings,
            home: self.home.as_deref(),
        };
        write_if_owner(&env, &self.transcript_path, self.cwd.as_deref(), self.seat.as_deref(), &self.prompt_text, rec, offset);
    }
}

struct Waits {
    state: Mutex<Vec<Deferred>>,
    changed: Condvar,
}

fn waits() -> &'static Waits {
    static WAITS: OnceLock<Waits> = OnceLock::new();
    WAITS.get_or_init(|| {
        let _ = std::thread::Builder::new()
            .name("ownerwords-wait".into())
            .spawn(|| waits().run());
        Waits { state: Mutex::new(Vec::new()), changed: Condvar::new() }
    })
}

impl Waits {
    fn add(&self, job: Deferred) {
        let mut jobs = self.state.lock().unwrap_or_else(|e| e.into_inner());
        if jobs.len() >= RECORD_WAITS_MAX {
            return;
        }
        jobs.push(job);
        self.changed.notify_all();
    }

    fn run(&self) {
        loop {
            let held = {
                let mut jobs = self.state.lock().unwrap_or_else(|e| e.into_inner());
                while jobs.is_empty() {
                    jobs = self.changed.wait(jobs).unwrap_or_else(|e| e.into_inner());
                }
                std::mem::take(&mut *jobs)
            };
            let now = Instant::now();
            let mut keep = Vec::new();
            for mut job in held {
                if now < job.next_check {
                    keep.push(job);
                    continue;
                }
                fleetd_infra::dutyio::fold("ownerwords-wait", || match job.look() {
                    Look::Ready(rec, offset) => job.finish(rec, offset),
                    Look::Gone => {}
                    Look::Wait => {
                        let after = Instant::now();
                        job.next_check = after + job.poll_step(after);
                        keep.push(job);
                    }
                });
            }
            let mut jobs = self.state.lock().unwrap_or_else(|e| e.into_inner());
            jobs.extend(keep);
            if !jobs.is_empty() {
                let after = Instant::now();
                let wait = jobs
                    .iter()
                    .map(|j| j.next_check.saturating_duration_since(after))
                    .min()
                    .unwrap_or(RECORD_POLL_FAST)
                    .clamp(Duration::from_millis(5), RECORD_POLL_SLOW);
                let _ = self.changed.wait_timeout(jobs, wait);
            }
        }
    }
}

#[cfg(test)]
mod hardening_w4_tests {
    use super::*;

    #[test]
    fn a_mid_turn_delivery_the_record_gate_refuses_is_not_this_prompts_queued_command() {
        let stamp = "2026-12-23T03:45:28.000Z";
        let doc = |extra_att: Value, extra_doc: Value| {
            let att = json!({"type": "queued_command", "commandMode": "prompt", "humanTurn": true,
                "origin": {"kind": "human"}, "delivery_id": "did-1", "prompt": "answer the beacons", "timestamp": stamp});
            let mut doc = json!({"type": "attachment", "isSidechain": false, "sessionId": "sess-q", "uuid": "att-1",
                "timestamp": stamp, "attachment": att});
            for (k, v) in extra_att.as_object().into_iter().flatten() {
                doc["attachment"].as_object_mut().unwrap().insert(k.clone(), v.clone());
            }
            for (k, v) in extra_doc.as_object().into_iter().flatten() {
                doc.as_object_mut().unwrap().insert(k.clone(), v.clone());
            }
            doc
        };
        let epoch = fleetd_infra::time::UtcTimestamp::parse_iso_utc(stamp).unwrap().as_unix_f64();
        let base = doc(json!({}), json!({}));
        let matches = |d: &Value| matches_queued_command(d.as_object().unwrap(), "sess-q", Some("did-1"), "answer the beacons", epoch);
        assert!(matches(&base), "a delivery the record's gate takes is this prompt's: {base}");
        let machine = doc(json!({"isMeta": true}), json!({}));
        let agent = doc(json!({}), json!({"agentId": "seat-x"}));
        assert!(!matches(&machine), "a delivery stamped as a machine's rode in as the owner's queued prompt: {machine}");
        assert!(!matches(&agent), "an agent's delivery rode in as the owner's queued prompt: {agent}");
    }

    #[test]
    fn tail_limit_is_capped_and_find_prompt_rejects_non_regular_device() {
        let capped = tail_limit(&BTreeMap::new());
        assert_eq!(capped, DEFAULT_TAIL_BYTES);

        let dev_settings = BTreeMap::new();
        // One call before the count: the first one reads the shipped settings catalogs off the tree (1.4 MiB in a
        // debug build, `fleetd_infra::tree_text!`), which is not a read of /dev/zero.
        let _ = find_prompt_in_tail(&dev_settings, "/dev/zero", "sess-1", "prompt-1");
        let r0 = fleetd_infra::proc::thread_read_bytes().expect("rchar");
        let got = find_prompt_in_tail(&dev_settings, "/dev/zero", "sess-1", "prompt-1");
        let delta = fleetd_infra::proc::thread_read_bytes().expect("rchar").saturating_sub(r0);
        assert!(got.is_none());
        assert!(
            delta < 4096,
            "find_prompt_in_tail read {delta}B from non-regular /dev/zero instead of rejecting !is_file()"
        );
    }

    /// P3 `ownerwords-wait` A/B benchmark & regression tooth:
    /// When a 4 MiB transcript appends 10 unrelated lines (even with `punt.tail_hold_bytes = 0`, simulating
    /// cache eviction under 30+ active seats), `Deferred::look` advances incrementally from `scanned_end`
    /// in O(delta) instead of re-reading 4 MiB on every growth, and still catches the matching prompt
    /// (including one split across a partial line write and a rotated file).
    #[test]
    fn p3_deferred_look_reads_only_appended_delta_not_full_tail() {
        use std::io::Write as _;
        let root = std::env::temp_dir().join(format!("g5-ownerwords-rr-p3-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(&root).unwrap();
        let tp = root.join("sess-p3.jsonl");
        let pad = "p".repeat(4000);
        {
            let mut f = fs::File::create(&tp).unwrap();
            for i in 0..1024 {
                writeln!(f, "{}", json!({"type": "assistant", "seq": i, "pad": pad})).unwrap();
            }
        }
        // Disable transcript_tail cache (punt.tail_hold_bytes = 0) to mirror LRU eviction across 30+ seats.
        let mut settings = BTreeMap::new();
        settings.insert(crate::transcript_tail::K_TAIL_HOLD_BYTES.into(), json!(0));

        let tp_s = tp.to_string_lossy().into_owned();
        let init = scan_prompt_in_tail(&settings, &tp_s, "sess-p3", Some("prompt-target"), "hello owner", 0.0)
            .expect("initial tail scan");
        assert!(init.found.is_none());
        let now = Instant::now();
        let mut job = Deferred {
            global_dir: root.clone(),
            settings: settings.clone(),
            home: None,
            session_id: "sess-p3".into(),
            prompt_id: Some("prompt-target".into()),
            prompt_text: "hello owner".into(),
            transcript_path: tp_s.clone(),
            cwd: None,
            seat: Some("seat-p3".into()),
            hook_at: 0.0,
            started: now,
            next_check: now,
            deadline: now + Duration::from_secs(30),
            dev: Some(init.dev),
            ino: Some(init.ino),
            seen_len: Some(init.file_len),
            scanned_end: init.scanned_end,
        };

        // Append 10 unrelated ~200 B lines, calling `job.look()` after each growth.
        // Without incremental delta scan, this re-reads 10 * 4 MiB = ~40 MiB!
        let r0 = fleetd_infra::proc::thread_read_bytes().expect("rchar");
        for i in 0..10 {
            let mut f = OpenOptions::new().append(true).open(&tp).unwrap();
            writeln!(f, "{}", json!({"type": "progress", "n": i, "msg": "streaming tool output"})).unwrap();
            drop(f);
            assert!(matches!(job.look(), Look::Wait));
        }
        // Append target prompt split across two writes (partial line, then completing '\n').
        let expected_offset = fs::metadata(&tp).unwrap().len();
        let target_line = "{\"type\":\"user\",\"sessionId\":\"sess-p3\",\"promptId\":\"prompt-target\",\"uuid\":\"u1\",\"message\":{\"content\":\"hello owner\"}}";
        let (half1, half2) = target_line.split_at(target_line.len() / 2);
        {
            let mut f = OpenOptions::new().append(true).open(&tp).unwrap();
            f.write_all(half1.as_bytes()).unwrap();
        }
        assert!(matches!(job.look(), Look::Wait), "partial line without newline must keep waiting");
        {
            let mut f = OpenOptions::new().append(true).open(&tp).unwrap();
            writeln!(f, "{half2}").unwrap();
        }
        let found = job.look();
        let total_rchar = fleetd_infra::proc::thread_read_bytes().expect("rchar").saturating_sub(r0);
        eprintln!("P3_BENCH ownerwords_wait: 12_growths_rchar={total_rchar} B (uncached_12x~{} B)", init.file_len * 12);
        match found {
            Look::Ready(rec, offset) => {
                assert_eq!(rec.get("uuid").and_then(Value::as_str), Some("u1"));
                assert_eq!(offset, expected_offset, "exact byte offset of target line must be preserved");
            }
            _ => panic!("expected Look::Ready after target prompt flushed"),
        }
        assert!(
            total_rchar < 64 << 10,
            "12 incremental Deferred::look growths on 4 MiB transcript must read < 64 KiB (got {total_rchar} B)"
        );
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn g2_recorded_caches_at_rest_and_reads_append_delta() {
        use crate::facts::ownerwords::recorded;
        use std::io::Write as _;
        crate::facts::ownerwords::own_index_for_this_test();
        let none = BTreeMap::new();
        let root = std::env::temp_dir().join(format!("g5-g2-ow-ids-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(&root).unwrap();
        let path = root.join("owner-words.jsonl");
        let pad = "w".repeat(450);
        {
            let mut f = fs::File::create(&path).unwrap();
            for i in 0..2000 {
                writeln!(f, "{}", json!({"id": format!("id-{i:04}"), "text": pad})).unwrap();
            }
        }
        let file_len = fs::metadata(&path).unwrap().len();
        assert!(file_len > 900_000, "fixture should be ~1 MiB, got {file_len}");

        assert_eq!(recorded(&path, &none, "id-0001"), Ok(true));
        assert_eq!(recorded(&path, &none, "id-missing"), Ok(false));

        // At rest: 5 repeat lookups must read 0 bytes.
        let r0 = fleetd_infra::proc::thread_read_bytes().expect("rchar");
        for _ in 0..5 {
            assert_eq!(recorded(&path, &none, "id-1999"), Ok(true));
            assert_eq!(recorded(&path, &none, "id-nope"), Ok(false));
        }
        let rest_rchar = fleetd_infra::proc::thread_read_bytes().expect("rchar").saturating_sub(r0);
        assert!(rest_rchar < 1024, "at-rest recorded must read 0 file bytes, got {rest_rchar}");

        // Append 1 new row: must read only O(delta), never the whole ~1 MiB file.
        {
            let mut f = OpenOptions::new().append(true).open(&path).unwrap();
            writeln!(f, "{}", json!({"id": "id-appended-1", "text": "fresh owner line"})).unwrap();
        }
        let r1 = fleetd_infra::proc::thread_read_bytes().expect("rchar");
        assert_eq!(recorded(&path, &none, "id-appended-1"), Ok(true));
        assert_eq!(recorded(&path, &none, "id-0001"), Ok(true));
        let append_rchar = fleetd_infra::proc::thread_read_bytes().expect("rchar").saturating_sub(r1);
        assert!(
            append_rchar < 16 << 10,
            "incremental append must read < 16 KiB (not full {file_len} B), got {append_rchar}"
        );

        // Truncate / inode replace: must reset and re-read cleanly.
        let replacement = root.join("owner-words.tmp");
        fs::write(&replacement, format!("{}\n", json!({"id": "id-replaced", "text": "fresh"}))).unwrap();
        fs::rename(&replacement, &path).unwrap();
        assert_eq!(recorded(&path, &none, "id-0001"), Ok(false));
        assert_eq!(recorded(&path, &none, "id-replaced"), Ok(true));

        // Symlink must fail closed (Err(())).
        let link = root.join("owner-words-link.jsonl");
        std::os::unix::fs::symlink(&path, &link).unwrap();
        assert_eq!(recorded(&link, &none, "id-replaced"), Err(()));

        let _ = fs::remove_dir_all(&root);
    }
}
