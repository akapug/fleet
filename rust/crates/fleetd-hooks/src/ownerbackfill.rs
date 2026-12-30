//! For each config home `door.hook_homes` names, each main-session transcript under its `projects` dir (a home whose
//! `projects` is a link to a shared dir is walked once) is read from its own byte cursor in [`CHUNK`] blocks: a line is
//! parsed only when it carries the human turn-origin stamp's or a queued command's bytes. The session-bound provenance
//! reader classifies it, and a confirmed row with a new id is appended as one sorted, non-ASCII-literal JSON line. An
//! unconfirmed candidate aborts the pass without advancing its checkpoints so a later pass can retry it. The timer
//! needs only record ids for deduplication, not the resident's refreshed search index.
//!
//! AGY keeps its own list of what was typed into its box, `<home>/.gemini/antigravity-cli/history.jsonl` beside the fleet
//! home, read by the same cursor after the transcripts; a row takes the seat fleet's carry files bind its conversation to.

use std::collections::{BTreeMap, BTreeSet};
use std::fs::{self, File};
use std::io::{BufRead, BufReader, Read, Seek, SeekFrom};
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};

use fleetd_infra::fs::{create_private_dirs, read_regular, replace_atomic, ReplaceOptions};
use fleetd_infra::pyjson;
use fleetd_infra::transcript::{is_packed, plain_name};
use serde_json::Value;

use crate::settle::{
    expand_dir,
    owner_provenance::{Ledgers, ScratchSkipReason},
    ownerwords::{candidate_identity, candidate_twin_key, unknown_path, unknown_row_for_record},
};

const CHUNK: usize = 1 << 22;
const HUMAN: &[u8] = b"\"turnOrigin\":\"human\"";
const QUEUED: &[u8] = b"\"queued_command\"";

const K_RECORD: &str = "quote_check.record_file";
/// Backfill byte-offset cursor file under `{global}` (formerly `quote_check.backfill_cursor_file`).
const BACKFILL_CURSOR_REL: &str = ".state/owner-words.cursor.json";
/// Days of transcript mtime scanned by owner-words backfill (formerly `quote_check.backfill_days`).
const BACKFILL_DAYS: f64 = 14.0;
/// Maximum MiB read from the end of a first-seen transcript on backfill (formerly `quote_check.backfill_first_mb`).
const BACKFILL_FIRST_MB: i64 = 128;
const K_HOMES: &str = "door.hook_homes";

pub const USAGE: &str = "usage: ownerwords backfill --state-root DIR [--days N] [--first-mb N] [--transcript PATH --offset N]\nusage: ownerwords audit --state-root DIR [--days N] [--first-mb N]";

/// `ownerwords {backfill,audit} ...` -> `(rc, stdout, stderr)`. `default_global` is the estate `tick` resolves
/// when the words name no `--state-root`; `now` is the clock `backfill_days` is measured back from.
// writes: fleet's own
pub fn tick_main(args: &[String], default_global: Option<PathBuf>, now: f64) -> (i32, String, String) {
    let (verb, root, days, first_mb, reread) = match parse(args) {
        Ok(parsed) => parsed,
        Err(why) => return (2, String::new(), why),
    };
    let Some(global) = root.or(default_global) else {
        return (2, String::new(), format!("ownerwords {verb}: no state root: set FLEET_HOME or pass --state-root\n"));
    };
    if !global.is_dir() {
        return (2, String::new(), format!("ownerwords {verb}: state root {} does not exist\n", global.display()));
    }
    let settings = crate::facts::load_effective_settings(&global);
    let cursor = global.join(BACKFILL_CURSOR_REL);
    let default_days = if verb == "audit" { 1.0 } else { BACKFILL_DAYS };
    let days = days.unwrap_or(default_days);
    let first_mb = first_mb.unwrap_or(BACKFILL_FIRST_MB);
    let since = if days > 0.0 { now - days * 86_400.0 } else { 0.0 };
    let (homes, record, projects, missing, mut files, agy_typed) = discover_inputs(&global, &settings);
    if verb == "audit" {
        return audit_main(&global, &settings, &homes, &projects, &missing, &files, agy_typed.as_ref(), &record, since, first_mb);
    }
    // A RE-READ: one transcript the census walks, read again from a byte offset already behind its cursor, through the
    // same reader and the same append (ids deduplicated, so a prompt already recorded is not written twice), the
    // cursor left as it was. The writer's way to record words a reader cure now accepts in a prompt the timer already
    // passed. A transcript a cold-file cleaner packed is read as the plain file it was, by either name.
    if let Some((path, _)) = &reread {
        let real = |p: &Path| fs::canonicalize(p.parent()?).ok().map(|dir| dir.join(p.file_name().unwrap_or_default()));
        let want = real(&plain_name(&fs::canonicalize(path).unwrap_or_else(|_| path.clone())));
        files.retain(|f| want.is_some() && real(&plain_name(f)) == want);
        files.truncate(1);
        if files.is_empty() {
            return (2, String::new(), format!("ownerwords backfill: --transcript {} is no transcript under a config home door.hook_homes names\n", path.display()));
        }
    }
    if files.is_empty() {
        let mut said = format!("ownerwords backfill: NOT MEASURED — {}; nothing added\n", no_transcript(&settings, &homes, &projects));
        for home in &missing {
            said.push_str(&format!("  no projects dir: {}\n", home.display()));
        }
        return (0, said, String::new());
    }

    let reader = Ledgers::new(&global, &settings);
    let chat_dir = fleetd_chat::store::resolve_store_paths(&global, None).0;
    let unknown_file = unknown_path(&record);
    let (mut seen, mut twins) = recorded_ids(&record);
    let (mut seen_unknown, _) = recorded_ids(&unknown_file);
    let mut cursors = read_cursors(&cursor);
    let (mut read, mut added, mut unknown_added) = (0usize, 0usize, 0usize);
    let mut notes = String::new();

    for path in &files {
        let key = path.to_string_lossy().to_string();
        let (held_ino, held_offset) = cursors.get(&key).copied().unwrap_or((None, 0));
        let mut unread_row = false;
        let mut fresh: Vec<Value> = Vec::new();
        let mut fresh_unknown: Vec<Value> = Vec::new();
        let mut unpack_failed: Option<String> = None;
        let mut provenance_unavailable = false;
        let agy = agy_typed.as_ref() == Some(path);
        let walk_path = path.clone();
        let (offset, opened, walked_ino) = walk_transcript(
            path,
            since,
            agy,
            reread.is_some(),
            false,
            &global,
            &chat_dir,
            &reader,
            &mut |path, meta| {
                // A reread walks a transcript older than the window (the writer asked for it by name); otherwise the
                // mtime window holds, and a packed transcript the cursor already read to its end is skipped.
                reread.is_some()
                    || !((meta.mtime() as f64) < since || (is_packed(path) && held_ino == Some(meta.ino())))
            },
            &mut |_path, meta| match &reread {
                Some((_, from)) => (*from).min(meta.len()),
                None if held_ino == Some(meta.ino()) && held_offset <= meta.len() => held_offset,
                None => initial_offset(meta.len(), first_mb),
            },
            &mut |path, err| {
                if err.step == "unpack failed" {
                    unpack_failed = Some(format!("ownerwords backfill: {} did not read: {err}\n", path.display()));
                }
            },
            // The row handler owns the per-line decisions: what a confirmed row becomes (deduplicated against the
            // record), what a blind send is written down as unknown, and what an unreadable row holds.
            &mut |line| {
                match line.verdict {
                    RowVerdict::Confirmed { mut row, seat } => {
                        // A re-written copy of a prompt the record already holds (a new uuid, the same stamp and words) is the same directive, never a second row.
                        if !row.get("id").and_then(Value::as_str).is_some_and(|id| !id.is_empty() && seen.insert(id.to_owned())) { return RowAction::Continue }
                        if twin_of(&row).is_some_and(|k| !twins.insert(k)) { return RowAction::Continue }
                        let uuid = line.record.get("uuid").and_then(Value::as_str).unwrap_or("");
                        if let Some(seat) = seat { row.insert("seat".into(), Value::String(seat)); }
                        let file = plain_name(&fs::canonicalize(&walk_path).unwrap_or_else(|_| walk_path.clone()));
                        row.insert("place".into(), serde_json::json!({"file": file.to_string_lossy(), "offset": line.offset, "record": uuid}));
                        fresh.push(Value::Object(row));
                    }
                    RowVerdict::Skipped { blind } => {
                        if let Some((via, to)) = blind {
                            let file = plain_name(&fs::canonicalize(&walk_path).unwrap_or_else(|_| walk_path.clone()));
                            if let Some(u) = unknown_row_for_record(&line.record, &file, line.offset, via.as_deref(), to.as_deref()) {
                                if u.get("id").and_then(Value::as_str).is_some_and(|id| seen_unknown.insert(id.to_owned())) { fresh_unknown.push(u) }
                            }
                        }
                    }
                    // A list row that cannot be classified yet holds that list's checkpoint alone.
                    RowVerdict::Unreadable if agy => { unread_row = true }
                    RowVerdict::Unreadable => { provenance_unavailable = true; return RowAction::Stop }
                }
                RowAction::Continue
            },
        );
        if opened {
            read += 1;
        }
        if let Some(said) = unpack_failed {
            notes.push_str(&said);
            if reread.is_some() {
                return (1, String::new(), notes);
            }
            // nobody writes a packed one again, so its words are lost unless someone is told
            continue;
        }
        if provenance_unavailable {
            notes.push_str("ownerwords backfill: owner provenance unavailable; checkpoint not advanced\n");
            return (1, said_so_far(homes.len(), &record, read, added, unknown_added, &reader.skip_counts()), notes);
        }
        if !opened {
            // The walk was vetoed, refused, or had nothing past its cursor: keep the checkpoint as it was.
            continue;
        }
        match fleetd_infra::ownerwords::append_rows(&record, &fresh).inspect(|_| fresh.iter().filter_map(Value::as_object).for_each(|row| crate::settle::ownerwords::tell_lead(&global, row))) {
            Ok(n) => added += n,
            Err(e) => {
                notes.push_str(&format!("ownerwords backfill: {e}\n"));
                return (1, said_so_far(homes.len(), &record, read, added, unknown_added, &reader.skip_counts()), notes);
            }
        }
        if !fresh_unknown.is_empty() {
            match fleetd_infra::ownerwords::append_rows(&unknown_file, &fresh_unknown) {
                Ok(n) => unknown_added += n,
                Err(e) => {
                    notes.push_str(&format!("ownerwords backfill: {e}\n"));
                    return (1, said_so_far(homes.len(), &record, read, added, unknown_added, &reader.skip_counts()), notes);
                }
            }
        }
        if unread_row {
            notes.push_str(&format!("ownerwords backfill: {}: owner provenance unavailable; checkpoint not advanced\n", path.display()));
        }
        if reread.is_none() && !unread_row {
            if let Some(ino) = walked_ino {
                cursors.insert(key, (Some(ino), offset));
            }
        }
    }
    let skipped = reader.skip_counts();
    if reread.is_some() {
        return (0, said_so_far(homes.len(), &record, read, added, unknown_added, &skipped), notes);
    }

    // Keep prior checkpoints for listed transcripts; bound the map to this census.
    let listed: BTreeSet<_> = files.iter().map(|path| path.to_string_lossy()).collect();
    cursors.retain(|path, _| listed.contains(path.as_str()));
    let doc = cursor_doc(&cursors);
    let written = cursor
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
        .map_or(Ok(()), create_private_dirs)
        .map_err(fleetd_infra::fs::ReplaceError::NotPublished)
        .and_then(|()| replace_atomic(&cursor, doc.as_bytes(), ReplaceOptions { mode: 0o644 }));
    if let Err(e) = written {
        notes.push_str(&format!("ownerwords backfill: the cursor {} did not write: {e}\n", cursor.display()));
        return (1, said_so_far(homes.len(), &record, read, added, unknown_added, &skipped), notes);
    }
    (0, said_so_far(homes.len(), &record, read, added, unknown_added, &skipped), notes)
}

/// The strict reader's verdict on one candidate line, plus the seat agy's rule bound a confirmed row to.
enum RowVerdict {
    Confirmed { row: serde_json::Map<String, Value>, seat: Option<String> },
    Skipped { blind: Option<(Option<String>, Option<String>)> },
    Unreadable,
}

/// One candidate line as the shared walk judged it: `record` the parsed raw line, `offset` its absolute byte start.
struct WalkedLine {
    record: Value,
    verdict: RowVerdict,
    offset: u64,
}

enum RowAction {
    Continue,
    Stop,
}

/// One way a transcript refused to be read on the way into the walk: the step that stopped it and the error.
struct WalkError {
    step: &'static str,
    source: std::io::Error,
}

impl std::fmt::Display for WalkError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}: {}", self.step, self.source)
    }
}

/// Walk one transcript, judging every candidate line through `on_row`.
#[allow(clippy::too_many_arguments)]
fn walk_transcript(
    path: &Path,
    since: f64,
    agy: bool,
    force_unpack: bool,
    drop_old_rows: bool,
    global: &Path,
    chat_dir: &Path,
    reader: &Ledgers<'_>,
    // `false` skips the file (backfill: mtime window, already-read packed). Runs before the unpack.
    veto: &mut dyn FnMut(&Path, &std::fs::Metadata) -> bool,
    // The caller's start offset against the (possibly unpacked) metadata. Runs after the unpack.
    resolve_start: &mut dyn FnMut(&Path, &std::fs::Metadata) -> u64,
    on_error: &mut dyn FnMut(&Path, WalkError),
    on_row: &mut dyn FnMut(WalkedLine) -> RowAction,
) -> (u64, bool, Option<u64>) {
    let meta = match fs::metadata(path) {
        Ok(m) => m,
        Err(e) => {
            on_error(path, WalkError { step: "metadata failed", source: e });
            return (0, false, None);
        }
    };
    let path_ino = Some(meta.ino());
    if !veto(path, &meta) {
        return (0, false, None);
    }
    let mut meta = meta;
    // A packed transcript is read as the plain bytes it was; a reread forces the same reader even for a plain file.
    let mut unpacked = None;
    if force_unpack || is_packed(path) {
        match fleetd_infra::transcript::open(path).and_then(|fh| Ok((fh.metadata()?, fh))) {
            Ok((of, fh)) => {
                meta = of;
                unpacked = Some(fh);
            }
            Err(e) => {
                on_error(path, WalkError { step: "unpack failed", source: e });
                return (0, false, path_ino);
            }
        }
    }
    let mut offset = resolve_start(path, &meta);
    if offset == meta.len() {
        return (offset, false, path_ino);
    }
    let Some(mut fh) = unpacked.or_else(|| File::open(path).ok()) else {
        on_error(path, WalkError { step: "open failed", source: std::io::Error::last_os_error() });
        return (offset, false, path_ino);
    };
    if let Err(e) = fh.seek(SeekFrom::Start(offset)) {
        on_error(path, WalkError { step: "seek failed", source: e });
        return (offset, true, path_ino);
    }
    let (agy_no_cid_keys, agy_program_sessions) = if agy {
        agy_program_index(path)
    } else {
        (BTreeSet::new(), BTreeSet::new())
    };
    let mut tail: Vec<u8> = Vec::new();
    let mut advised = offset;
    const ADVISE_STRIDE: u64 = 16 << 20;
    'blocks: loop {
        let mut block = vec![0u8; CHUNK];
        let n = match fh.read(&mut block) {
            Ok(n) => n,
            Err(e) => {
                on_error(path, WalkError { step: "read failed", source: e });
                break;
            }
        };
        if n == 0 {
            break;
        }
        block.truncate(n);
        if !tail.is_empty() {
            tail.extend_from_slice(&block);
            block = std::mem::take(&mut tail);
        }
        let end = block.iter().rposition(|b| *b == b'\n').map_or(0, |p| p + 1);
        tail = block[end..].to_vec();
        for (at, raw) in whole_lines(&block[..end]) {
            if !agy && !contains(raw, HUMAN) && !contains(raw, QUEUED) {
                continue;
            }
            let Ok(record_row) = serde_json::from_slice::<Value>(raw) else { continue };
            // One list holds every conversation, so its age is each row's own.
            if agy && record_row.get("timestamp").and_then(Value::as_f64).is_some_and(|ms| ms / 1000.0 < since) {
                continue;
            }
            if agy && agy_prompt_key(&record_row).is_some_and(|k| agy_no_cid_keys.contains(&k)) {
                continue;
            }
            if drop_old_rows && !agy && since > 0.0 && candidate_identity(&record_row).is_some_and(|(_, at_str, _, _)| older_than(&at_str, since)) { continue }
            let read_row = if agy {
                reader.agy_typed_row_at(&record_row, Some(path))
            } else {
                reader.backfill_row_at(&record_row, Some(path))
            };
            let verdict = match read_row {
                Ok(Some(row)) => {
                    let seat = if agy {
                        let session = row.get("session").and_then(Value::as_str).unwrap_or("");
                        let seat = crate::powercompact::bound_seat(global, session)
                            .or_else(|| crate::facts::seat::roster_seat(chat_dir, session));
                        if seat.is_none() && agy_program_sessions.contains(session) {
                            continue;
                        }
                        seat
                    } else {
                        None
                    };
                    RowVerdict::Confirmed { row, seat }
                }
                Ok(None) => RowVerdict::Skipped {
                    blind: if agy { None } else { reader.last_blind_send() },
                },
                Err(()) => RowVerdict::Unreadable,
            };
            if matches!(on_row(WalkedLine { record: record_row.clone(), verdict, offset: offset + at as u64 }), RowAction::Stop) {
                break 'blocks;
            }
        }
        offset += end as u64;
        if meta.len() >= fleetd_infra::fs::COLD_FADVISE_BYTES && offset.saturating_sub(advised) >= ADVISE_STRIDE {
            fleetd_infra::fs::fadvise_dontneed_range(&fh, advised, offset - advised);
            advised = offset;
        }
    }
    if meta.len() >= fleetd_infra::fs::COLD_FADVISE_BYTES && offset > advised {
        fleetd_infra::fs::fadvise_dontneed_range(&fh, advised, offset - advised);
    }
    drop(fh);
    (offset, true, path_ino)
}

/// One typed human prompt present in a transcript that is missing from `owner-words.jsonl`.
/// Holds counts/IDs/timestamps/offsets ONLY — never any prompt body text.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AuditMissing {
    pub id: String,
    pub at: String,
    pub session: String,
    pub offset: u64,
}

/// One typed candidate shadowed by a blind send on its own pane (recorded in unknown sidecar, not `owner-words.jsonl`).
/// Holds counts/IDs/timestamps/offsets/provenance ONLY — never any prompt body text.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AuditUnknown {
    pub id: String,
    pub at: String,
    pub session: String,
    pub offset: u64,
    pub via: String,
    pub to: String,
}

/// Structured result of an owner-words completeness audit. Holds NO prompt body text anywhere.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AuditReport {
    pub not_measured: Option<String>,
    pub missing_dirs: Vec<PathBuf>,
    pub typed: usize,
    pub recorded: usize,
    pub missing: Vec<AuditMissing>,
    pub unknown: Vec<AuditUnknown>,
    pub incomplete: Vec<String>,
    pub provenance_unavailable: bool,
}

impl AuditReport {
    pub fn is_clean(&self) -> bool {
        !self.provenance_unavailable
            && self.missing.is_empty()
            && self.unknown.is_empty()
            && self.incomplete.is_empty()
    }

    pub fn summary_line(&self) -> String {
        if let Some(why) = &self.not_measured {
            return format!("ownerwords audit: NOT MEASURED — {why}");
        }
        format!(
            "ownerwords audit: {} typed in transcripts, {} recorded, {} missing, {} unknown",
            self.typed,
            self.recorded,
            self.missing.len(),
            self.unknown.len(),
        )
    }
}

type DiscoveredInputs = (Vec<PathBuf>, PathBuf, Vec<PathBuf>, Vec<PathBuf>, Vec<PathBuf>, Option<PathBuf>);

fn discover_inputs(global: &Path, settings: &BTreeMap<String, Value>) -> DiscoveredInputs {
    let fleet_home = global.parent().map(Path::to_path_buf).unwrap_or_else(|| global.to_path_buf());
    let homes = fleetd_seats::home::config_homes(&words(settings, K_HOMES), &fleet_home);
    let record = expand_dir(global, settings, None, K_RECORD, None);
    let (projects, missing_dirs) = projects_dirs(&homes);
    let mut files = transcripts(&projects);
    let agy_typed = fleet_home.parent().map(|home| home.join(".gemini/antigravity-cli/history.jsonl")).filter(|p| p.is_file());
    files.extend(agy_typed.clone());
    (homes, record, projects, missing_dirs, files, agy_typed)
}

/// Run the read-only owner-words completeness audit over `days` days back from `now`.
pub fn audit(global: &Path, now: f64, days: f64, first_mb: Option<i64>) -> AuditReport {
    let settings = crate::facts::load_effective_settings(global);
    let first_mb = first_mb.unwrap_or(BACKFILL_FIRST_MB);
    let since = if days > 0.0 { now - days * 86_400.0 } else { 0.0 };
    let (homes, record, projects, missing_dirs, files, agy_typed) = discover_inputs(global, &settings);
    audit_report(global, &settings, &homes, &projects, &missing_dirs, &files, agy_typed.as_ref(), &record, since, first_mb)
}

#[allow(clippy::too_many_arguments)]
fn audit_main(
    global: &Path,
    settings: &BTreeMap<String, Value>,
    homes: &[PathBuf],
    projects: &[PathBuf],
    missing_dirs: &[PathBuf],
    files: &[PathBuf],
    agy_typed: Option<&PathBuf>,
    record: &Path,
    since: f64,
    first_mb: i64,
) -> (i32, String, String) {
    let report = audit_report(global, settings, homes, projects, missing_dirs, files, agy_typed, record, since, first_mb);
    if report.not_measured.is_some() {
        let mut said = format!("{}\n", report.summary_line());
        for home in &report.missing_dirs { said.push_str(&format!("  no projects dir: {}\n", home.display())) }
        return (0, said, String::new());
    }
    let notes = if report.incomplete.is_empty() { String::new() } else { format!("{}\n", report.incomplete.join("\n")) };
    if report.provenance_unavailable { return (1, String::new(), notes) }
    let mut out = format!("{}\n", report.summary_line());
    for item in &report.missing { out.push_str(&format!("  missing id={} at={} session={} offset={}\n", item.id, item.at, item.session, item.offset)) }
    for item in &report.unknown { out.push_str(&format!("  unknown id={} at={} session={} offset={} via={} to={}\n", item.id, item.at, item.session, item.offset, item.via, item.to)) }
    let rc = if report.is_clean() { 0 } else { 1 };
    (rc, out, notes)
}

#[allow(clippy::too_many_arguments)]
fn audit_report(
    global: &Path,
    settings: &BTreeMap<String, Value>,
    homes: &[PathBuf],
    projects: &[PathBuf],
    missing_dirs: &[PathBuf],
    files: &[PathBuf],
    agy_typed: Option<&PathBuf>,
    record: &Path,
    since: f64,
    first_mb: i64,
) -> AuditReport {
    if files.is_empty() {
        return AuditReport {
            not_measured: Some(no_transcript(settings, homes, projects)),
            missing_dirs: missing_dirs.to_vec(),
            typed: 0,
            recorded: 0,
            missing: Vec::new(),
            unknown: Vec::new(),
            incomplete: Vec::new(),
            provenance_unavailable: false,
        };
    }

    let reader = Ledgers::new(global, settings);
    let chat_dir = fleetd_chat::store::resolve_store_paths(global, None).0;
    let (seen, twins) = recorded_ids(record);
    let (mut audit_ids, mut audit_twins, mut unknown_ids, mut unknown_twins) =
        (BTreeSet::new(), BTreeSet::new(), BTreeSet::new(), BTreeSet::new());
    let (mut typed, mut recorded) = (0usize, 0usize);
    let mut missing_rows: Vec<AuditMissing> = Vec::new();
    let mut unknown_rows: Vec<AuditUnknown> = Vec::new();
    let mut incomplete: Vec<String> = Vec::new();

    for path in files {
        let agy = agy_typed == Some(path);
        let mut audit_err: Option<String> = None;
        let mut provenance_unavailable = false;
        walk_transcript(
            path,
            since,
            agy,
            false,
            true,
            global,
            &chat_dir,
            &reader,
            &mut |_path, meta| (meta.mtime() as f64) >= since,
            &mut |_path, meta| initial_offset(meta.len(), first_mb),
            &mut |path, err| {
                audit_err = Some(format!("ownerwords audit: audit incomplete: {} {err}", path.display()));
            },
            &mut |line| {
                match line.verdict {
                    RowVerdict::Confirmed { row, .. } => {
                        let Some(id) = row.get("id").and_then(Value::as_str).filter(|s| !s.is_empty()).map(str::to_owned) else { return RowAction::Continue };
                        if !audit_ids.insert(id.clone()) { return RowAction::Continue }
                        let twin = twin_of(&row);
                        if twin.as_ref().is_some_and(|k| !audit_twins.insert(k.clone())) { return RowAction::Continue }
                        typed += 1;
                        if seen.contains(&id) || twin.as_ref().is_some_and(|k| twins.contains(k)) {
                            recorded += 1;
                        } else {
                            let at = row.get("at").and_then(Value::as_str).unwrap_or("").to_owned();
                            let session = row.get("session").and_then(Value::as_str).unwrap_or("").to_owned();
                            missing_rows.push(AuditMissing { id, at, session, offset: line.offset });
                        }
                    }
                    RowVerdict::Skipped { blind } => {
                        if let Some((via, to)) = blind {
                            if let Some((id, at, session, _)) = candidate_identity(&line.record) {
                                let twin = candidate_twin_key(&line.record);
                                let is_new_twin = twin.as_ref().is_none_or(|k| unknown_twins.insert(k.clone()));
                                if unknown_ids.insert(id.clone()) && is_new_twin {
                                    unknown_rows.push(AuditUnknown { id, at, session, offset: line.offset, via: via.unwrap_or_else(|| "null".into()), to: to.unwrap_or_else(|| "null".into()) });
                                }
                            }
                        }
                    }
                    RowVerdict::Unreadable => { provenance_unavailable = true; return RowAction::Stop }
                }
                RowAction::Continue
            },
        );
        if let Some(said) = audit_err {
            incomplete.push(said);
        }
        if provenance_unavailable {
            incomplete.push("ownerwords audit: owner provenance unavailable".into());
            return AuditReport {
                not_measured: None,
                missing_dirs: Vec::new(),
                typed,
                recorded,
                missing: missing_rows,
                unknown: unknown_rows,
                incomplete,
                provenance_unavailable: true,
            };
        }
    }

    AuditReport {
        not_measured: None,
        missing_dirs: Vec::new(),
        typed,
        recorded,
        missing: missing_rows,
        unknown: unknown_rows,
        incomplete,
        provenance_unavailable: false,
    }
}

fn initial_offset(file_len: u64, first_mb: i64) -> u64 {
    if first_mb > 0 { file_len.saturating_sub((first_mb as u64).saturating_mul(1 << 20)) } else { 0 }
}

/// Whether an ISO timestamp is older than the window.
fn older_than(at_str: &str, since: f64) -> bool {
    fleetd_infra::time::UtcTimestamp::parse_iso_utc(at_str)
        .map(fleetd_infra::time::UtcTimestamp::as_unix_f64)
        .is_some_and(|ep| ep < since)
}

/// The pass's one summary line, used by both the normal end and the early abort so the read, added, and
/// skipped-with-reason counts are always the same sentence: a reader can never quote one without the other.
fn said_so_far(
    homes: usize,
    record: &Path,
    read: usize,
    added: usize,
    unknown_added: usize,
    skipped: &BTreeMap<ScratchSkipReason, usize>,
) -> String {
    let total_skipped: usize = skipped.values().sum();
    let skip_tail = if total_skipped == 0 {
        String::new()
    } else {
        let parts: Vec<String> = skipped
            .iter()
            .filter(|(_, n)| **n > 0)
            .map(|(reason, n)| format!("{}={n}", reason.label()))
            .collect();
        format!(" ({total_skipped} skipped: {})", parts.join("; "))
    };
    let unknown_tail = if unknown_added == 0 {
        String::new()
    } else {
        format!(" ({unknown_added} unknown recorded)")
    };
    format!(
        "ownerwords backfill: {homes} config homes, {read} transcripts read past their cursor, {added} of the owner's prompts added to {}{skip_tail}{unknown_tail}\n",
        record.display()
    )
}

type BackfillOptions = (&'static str, Option<PathBuf>, Option<f64>, Option<i64>, Option<(PathBuf, u64)>);

/// Argparse grammar for `owner_words`: `backfill` and `audit`.
fn parse(args: &[String]) -> Result<BackfillOptions, String> {
    let mut it = args.iter();
    let verb = match it.next().map(String::as_str) {
        Some("backfill") => "backfill",
        Some("audit") => "audit",
        _ => return Err(format!("{USAGE}\n")),
    };
    let (mut root, mut days, mut first_mb, mut transcript, mut from) = (None, None, None, None, None);
    while let Some(flag) = it.next() {
        if !matches!(flag.as_str(), "--state-root" | "--days" | "--first-mb" | "--transcript" | "--offset") {
            return Err(format!("ownerwords {verb}: unrecognized argument: {flag}\n{USAGE}\n"));
        }
        let Some(value) = it.next() else {
            return Err(format!("ownerwords {verb}: argument {flag}: expected one argument\n{USAGE}\n"));
        };
        match flag.as_str() {
            "--state-root" if !value.is_empty() => root = Some(PathBuf::from(value)),
            "--state-root" => return Err(format!("ownerwords {verb}: argument --state-root: an empty path\n{USAGE}\n")),
            "--transcript" if !value.is_empty() => transcript = Some(PathBuf::from(value)),
            "--transcript" => return Err(format!("ownerwords {verb}: argument --transcript: an empty path\n{USAGE}\n")),
            "--offset" => match value.parse::<u64>() {
                Ok(n) => from = Some(n),
                _ => return Err(format!("ownerwords {verb}: argument --offset: invalid int value: '{value}'\n{USAGE}\n")),
            },
            "--days" => match value.parse::<f64>() {
                Ok(n) if n.is_finite() && n >= 0.0 => days = Some(n),
                _ => return Err(format!("ownerwords {verb}: argument --days: invalid float value: '{value}'\n{USAGE}\n")),
            },
            _ => match value.parse::<i64>() {
                Ok(n) if n >= 0 => first_mb = Some(n),
                _ => return Err(format!("ownerwords {verb}: argument --first-mb: invalid int value: '{value}'\n{USAGE}\n")),
            },
        }
    }
    let reread = match (transcript, from) {
        (Some(path), Some(from)) if verb == "backfill" => Some((path, from)),
        (None, None) => None,
        (Some(_), _) | (_, Some(_)) if verb != "backfill" => {
            return Err(format!("ownerwords {verb}: --transcript and --offset are only valid with backfill\n{USAGE}\n"));
        }
        _ => return Err(format!("ownerwords backfill: --transcript and --offset go together\n{USAGE}\n")),
    };
    Ok((verb, root, days, first_mb, reread))
}

fn words(settings: &BTreeMap<String, Value>, key: &str) -> Vec<String> {
    settings
        .get(key)
        .and_then(Value::as_array)
        .map(|a| a.iter().filter_map(Value::as_str).map(str::to_string).collect())
        .unwrap_or_default()
}

/// The one "why nothing was measured" sentence, shared by backfill and audit.
fn no_transcript(settings: &BTreeMap<String, Value>, homes: &[PathBuf], projects: &[PathBuf]) -> String {
    if homes.is_empty() {
        format!("no config home: door.hook_homes names none on this estate ({})", words(settings, K_HOMES).join(", "))
    } else if projects.is_empty() {
        format!("no projects directory under any of the {} config home(s) door.hook_homes names", homes.len())
    } else {
        format!("no transcript: the {} projects dir(s) hold no .jsonl file", projects.len())
    }
}

fn projects_dirs(homes: &[PathBuf]) -> (Vec<PathBuf>, Vec<PathBuf>) {
    let (mut out, mut missing) = (Vec::new(), Vec::new());
    for home in homes {
        match fs::canonicalize(home.join("projects")) {
            Ok(real) if real.is_dir() && !out.contains(&real) => out.push(real),
            _ => missing.push(home.clone()),
        }
    }
    (out, missing)
}

fn transcripts(projects: &[PathBuf]) -> Vec<PathBuf> {
    let mut out = Vec::new();
    for top in projects {
        let Ok(entries) = fs::read_dir(top) else { continue };
        let mut dirs: Vec<PathBuf> = entries.flatten().filter(|e| e.file_type().is_ok_and(|t| t.is_dir())).map(|e| e.path()).collect();
        dirs.sort();
        for project in dirs {
            let Ok(items) = fs::read_dir(&project) else { continue };
            let mut files: Vec<PathBuf> = items
                .flatten()
                .filter(|e| e.file_name().to_string_lossy().ends_with(".jsonl") || is_packed(Path::new(&e.file_name())))
                .filter(|e| e.file_type().is_ok_and(|t| t.is_file()))
                .map(|e| project.join(e.file_name()))
                .collect();
            files.sort();
            out.extend(files);
        }
    }
    out
}

fn whole_lines(data: &[u8]) -> Vec<(usize, &[u8])> {
    let mut out = Vec::new();
    let mut start = 0usize;
    for (at, byte) in data.iter().enumerate() {
        if *byte == b'\n' {
            out.push((start, &data[start..at]));
            start = at + 1;
        }
    }
    out
}

fn contains(hay: &[u8], needle: &[u8]) -> bool {
    hay.windows(needle.len()).any(|w| w == needle)
}

fn recorded_ids(path: &Path) -> (BTreeSet<String>, BTreeSet<String>) {
    let (mut ids, mut twins) = (BTreeSet::new(), BTreeSet::new());
    let Ok(bytes) = read_regular(path) else { return (ids, twins) };
    for line in bytes.split(|b| *b == b'\n') {
        if let Ok(Value::Object(row)) = serde_json::from_slice::<Value>(line) {
            if let Some(id) = row.get("id").and_then(Value::as_str).filter(|s| !s.is_empty()) {
                ids.insert(id.to_string());
            }
            twins.extend(twin_of(&row));
        }
    }
    (ids, twins)
}

fn twin_of(row: &serde_json::Map<String, Value>) -> Option<String> {
    let s = |k: &str| row.get(k).and_then(Value::as_str);
    fleetd_infra::ownerwords::twin_key(s("at").unwrap_or(""), s("text").unwrap_or(""))
}

/// Key identifying one prompt entry in agy's `history.jsonl`.
fn agy_prompt_key(row: &Value) -> Option<(u64, String, String)> {
    let ms = row.get("timestamp").and_then(Value::as_u64)?;
    let display = row.get("display").and_then(Value::as_str)?;
    if display.trim().is_empty() {
        return None;
    }
    let workspace = row.get("workspace").and_then(Value::as_str).unwrap_or("");
    Some((ms, workspace.to_owned(), display.to_owned()))
}

/// Programmatic `agy -p` launches log a twin entry without `conversationId` at the exact same `(timestamp, workspace,
/// display)` as the conversation's entry, whereas interactive pane prompts always carry `conversationId` alone.
/// Returns `(programmatic_prompt_keys, program_opened_conversations)` across the whole file so follow-up prompts on
/// seatless program-opened conversations remain excluded across cursor checkpoints.
fn agy_program_index(path: &Path) -> (BTreeSet<(u64, String, String)>, BTreeSet<String>) {
    let mut no_cid_keys = BTreeSet::new();
    let mut with_cid: Vec<((u64, String, String), String)> = Vec::new();
    // fail-open-allow: history.jsonl is the harness's own list; if unreadable here the backfill loop skips it too.
    let Ok(fh) = File::open(path) else {
        return (no_cid_keys, BTreeSet::new());
    };
    for line in BufReader::new(fh).lines().map_while(Result::ok) {
        let Ok(row) = serde_json::from_str::<Value>(&line) else { continue };
        let Some(key) = agy_prompt_key(&row) else { continue };
        match row.get("conversationId").and_then(Value::as_str).filter(|s| !s.is_empty()) {
            None => {
                no_cid_keys.insert(key);
            }
            Some(cid) => {
                with_cid.push((key, cid.to_owned()));
            }
        }
    }
    let program_sessions = with_cid
        .into_iter()
        .filter(|(k, _)| no_cid_keys.contains(k))
        .map(|(_, cid)| cid)
        .collect();
    (no_cid_keys, program_sessions)
}

fn read_cursors(path: &Path) -> BTreeMap<String, (Option<u64>, u64)> {
    let mut out = BTreeMap::new();
    let Ok(bytes) = read_regular(path) else { return out };
    let Ok(Value::Object(doc)) = serde_json::from_slice::<Value>(&bytes) else { return out };
    for (key, value) in doc {
        let Some(pair) = value.as_array() else { continue };
        let ino = pair.first().and_then(Value::as_u64);
        out.insert(key, (ino, pair.get(1).and_then(Value::as_u64).unwrap_or(0)));
    }
    out
}

/// `json.dump(cursors, fh)` shape and separators, sorted by path. Each checkpoint records the last consumed offset,
/// retaining it for a listed file skipped this pass.
fn cursor_doc(cursors: &BTreeMap<String, (Option<u64>, u64)>) -> String {
    let mut doc = String::from("{");
    for (n, (key, (ino, offset))) in cursors.iter().enumerate() {
        if n > 0 {
            doc.push_str(", ");
        }
        doc.push_str(&pyjson::dumps_value(&Value::String(key.clone()), None, true));
        doc.push_str(": [");
        doc.push_str(&ino.map(|i| i.to_string()).unwrap_or_else(|| "null".into()));
        doc.push_str(&format!(", {offset}]"));
    }
    doc.push_str("}\n");
    doc
}

#[cfg(test)]
mod hardening_tests {
    use super::*;

    #[test]
    fn initial_offset_saturates_without_multiplication_overflow() {
        assert_eq!(initial_offset(1024, i64::MAX), 0);
        assert_eq!(initial_offset(10 * (1 << 20), 2), 8 * (1 << 20));
        assert_eq!(initial_offset(1024, 0), 0);
        assert_eq!(initial_offset(1024, -10), 0);
    }

    #[test]
    fn scratch_and_temp_sessions_are_counted_and_excluded_while_real_folders_stay_for_agy_and_claude() {
        use serde_json::json;
        let top = std::env::temp_dir().join(format!("g5-ow-scratch-15496-{}", std::process::id()));
        let _ = fs::remove_dir_all(&top);
        let (home, custom_scratch) = (top.join("u"), top.join("custom-scratch"));
        let (global, claude_home, scratch_home) = (home.join(".fleet/_global"), home.join(".claude"), custom_scratch.join("cfg"));
        for dir in [&global, &claude_home.join("projects"), &scratch_home.join("projects")] {
            fs::create_dir_all(dir).unwrap();
        }
        let now = fleetd_infra::time::UtcTimestamp::now().unwrap().as_unix_f64();
        let now_ms = (now as u64) * 1000;
        let at_iso = fleetd_infra::time::UtcTimestamp::from_unix_parts(now as i64, 0).unwrap().format_utc_seconds();
        let fab_scratch = "/opt/ws/scratch/fab/small/tmpdir";
        fs::write(
            global.join("settings.json"),
            json!({
                "door.hook_homes": [claude_home.to_string_lossy(), scratch_home.to_string_lossy()],
                "launch.workspace_fab_scratch": "/srv/op/scratch",
                "ram.work_tmp": "/work/tmp",
                "disk.class.seat_scratch.paths": [format!("{fab_scratch}/claude-*/*/*")],
                "disk.class.ram_scratch.paths": [format!("{}/*", custom_scratch.display())],
            })
            .to_string(),
        )
        .unwrap();

        let agy_path = home.join(".gemini/antigravity-cli/history.jsonl");
        fs::create_dir_all(agy_path.parent().unwrap()).unwrap();
        let agy_cases = [
            ("agy-scratch-fab", 1u64, format!("{fab_scratch}/agyA.3n7Q/ws"), "Start 5 subagents in parallel"),
            ("agy-scratch-home", 2, "/srv/op/scratch/bench".into(), "Run bench under scratch"),
            ("agy-tmp", 3, "/tmp/scratch-se-agy".into(), "Temp folder speed test"),
            ("agy-vartmp", 4, "/var/tmp/agy-test".into(), "Var tmp speed test"),
            ("agy-real", 5, "/srv/op/dev/org/fleet".into(), "real owner words in fleet"),
            ("agy-boundary-pad", 6, "/srv/op/scratchpad".into(), "real owner words in scratchpad"),
            ("agy-boundary-dash", 7, "/srv/op/scratch-notes".into(), "real owner words in scratch-notes"),
        ];
        let agy_body = agy_cases
            .iter()
            .map(|(c, off, ws, text)| json!({"conversationId": c, "display": text, "timestamp": now_ms + off, "workspace": ws}).to_string())
            .collect::<Vec<_>>()
            .join("\n");
        fs::write(&agy_path, format!("{agy_body}\n")).unwrap();

        let claude_cases = [
            (&claude_home, "-opt-ws-scratch-fab-small-tmpdir-toy-room", "c-scratch-cwd", Some(format!("{fab_scratch}/toy/room")), "Remember: the seam file."),
            (&claude_home, "-work-tmp-fleetrt-live-midrun", "c-worktmp", Some("/work/tmp/fleetrt-live/midrun/cwd".into()), "Reply with only: hi"),
            (&claude_home, "-tmp-probe-1", "c-enc-tmp", None, "tmp encoded dir without cwd"),
            (&claude_home, "-srv-op-scratch-sub", "c-enc-scratch", None, "scratch encoded dir without cwd"),
            (&scratch_home, "-srv-op-dev-org-fleet", "c-tr-scratch", None, "transcript file under scratch"),
            (&claude_home, "-srv-op-dev-org-fleet", "c-real", Some("/srv/op/dev/org/fleet".into()), "real owner claude prompt"),
            (&claude_home, "-srv-op-dev-org-fleet", "c-real-cd-scratch", Some("/srv/op/scratch/tmp-run".into()), "real project prompt while cd in scratch"),
            (&claude_home, "-srv-op-scratchpad", "c-boundary-pad", None, "real owner claude prompt in scratchpad"),
            (&claude_home, "-srv-op-scratch-notes", "c-boundary-dash", Some("/srv/op/scratch-notes".into()), "real owner claude prompt in scratch-notes"),
        ];
        for (root, proj, id, cwd, text) in &claude_cases {
            let mut obj = json!({
                "type": "user", "isSidechain": false, "sessionId": format!("sess-{id}"), "promptId": format!("p-{id}"),
                "uuid": id, "timestamp": at_iso, "origin": {"kind": "human"}, "promptSource": "typed",
                "turnOrigin": "human", "message": {"role": "user", "content": text},
            });
            if let Some(dir) = cwd {
                obj.as_object_mut().unwrap().insert("cwd".into(), json!(dir));
            }
            let p = root.join("projects").join(proj).join(format!("sess-{id}.jsonl"));
            fs::create_dir_all(p.parent().unwrap()).unwrap();
            fs::write(&p, format!("{obj}\n")).unwrap();
        }

        let args = vec!["backfill".into(), "--state-root".into(), global.to_string_lossy().into_owned()];
        let (rc, out, err) = tick_main(&args, None, now);
        assert_eq!((rc, err.as_str()), (0, ""), "out={out}");

        let kept_ids: BTreeSet<String> = fs::read_to_string(global.join(".state/owner-words.jsonl"))
            .unwrap_or_default()
            .lines()
            .filter(|l| !l.trim().is_empty())
            .map(|l| serde_json::from_str::<Value>(l).unwrap()["id"].as_str().unwrap().to_string())
            .collect();
        let expected_ids: BTreeSet<String> = [
            format!("agy-agy-real-{}", now_ms + 5),
            format!("agy-agy-boundary-pad-{}", now_ms + 6),
            format!("agy-agy-boundary-dash-{}", now_ms + 7),
            "c-real".into(),
            "c-real-cd-scratch".into(),
            "c-boundary-pad".into(),
            "c-boundary-dash".into(),
        ]
        .into_iter()
        .collect();
        assert_eq!(kept_ids, expected_ids, "only real-folder prompts may stand; out={out}");
        assert!(
            out.contains("9 skipped:")
                && out.contains("workspace_under_scratch=4")
                && out.contains("encoded_project_under_scratch=4")
                && out.contains("transcript_under_scratch=1"),
            "expected exact per-reason skip counts in summary, got: {out}"
        );
        let _ = fs::remove_dir_all(&top);
    }
}
