//! `fleetd tick owner_words backfill --state-root DIR [--days N] [--first-mb N]`: one pass of the owner-words record's
//! backfill (gen3 fleetd/hooks/ownerwords.py `backfill` at :852, `transcripts` at :830, `lines` at :600, `placed` at :611,
//! `_append` at :495, and the pass's print in gen3's `main`).
//!
//! For each config home `door.hook_homes` names, each main-session transcript under its `projects` dir (a home whose
//! `projects` is a link to a shared dir is walked once) is read from its own byte cursor in [`CHUNK`] blocks: a line is
//! parsed only when it carries the human turn-origin stamp's or a queued command's bytes. The session-bound provenance
//! reader classifies it, and a confirmed row with a new id is appended as one sorted, non-ASCII-literal JSON line. An
//! unconfirmed candidate aborts the pass without advancing its checkpoints so a later pass can retry it. The timer
//! needs only record ids for deduplication, not the resident's refreshed search index.
//!
//! An empty census is a successful no-op (gen3 ownerwords.py:1034–1040). Report missing inputs as `NOT MEASURED`,
//! without counts or writes, so the success status does not imply that the pass saw a transcript.

use std::collections::{BTreeMap, BTreeSet};
use std::fs::{self, File, OpenOptions};
use std::io::{Read, Seek, SeekFrom, Write};
use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
use std::path::{Path, PathBuf};

use fleetd_infra::fs::{create_private_dirs, open_no_follow, read_regular, replace_atomic, ReplaceOptions};
use fleetd_infra::pyjson::{self, PyJson};
use serde_json::Value;

use crate::settle::{expand_dir, owner_provenance::Ledgers};

/// gen3 `backfill`'s chunk (1 << 22): one block read from a transcript at a time.
const CHUNK: usize = 1 << 22;
/// gen3 `HUMAN` (ownerwords.py:799) and `QUEUED` (:800): the bytes that make a line a candidate before it is parsed.
const HUMAN: &[u8] = b"\"turnOrigin\":\"human\"";
const QUEUED: &[u8] = b"\"queued_command\"";

const K_RECORD: &str = "quote_check.record_file";
const K_CURSOR: &str = "quote_check.backfill_cursor_file";
const K_DAYS: &str = "quote_check.backfill_days";
const K_FIRST_MB: &str = "quote_check.backfill_first_mb";
const K_HOMES: &str = "door.hook_homes";

pub const USAGE: &str = "usage: ownerwords backfill --state-root DIR [--days N] [--first-mb N] [--transcript PATH --offset N]";

/// `ownerwords backfill ...` -> `(rc, stdout, stderr)`. `default_global` is the estate `tick` resolves when the words name
/// no `--state-root`; `now` is the clock `backfill_days` is measured back from.
pub fn tick_main(args: &[String], default_global: Option<PathBuf>, now: f64) -> (i32, String, String) {
    let (root, days, first_mb, reread) = match parse(args) {
        Ok(parsed) => parsed,
        Err(why) => return (2, String::new(), why),
    };
    let Some(global) = root.or(default_global) else {
        return (2, String::new(), "ownerwords backfill: no state root: set FLEET_HOME or pass --state-root\n".into());
    };
    if !global.is_dir() {
        return (2, String::new(), format!("ownerwords backfill: state root {} does not exist\n", global.display()));
    }
    let settings = crate::facts::load_effective_settings(&global);
    let fleet_home = global.parent().map(Path::to_path_buf).unwrap_or_else(|| global.clone());
    let homes = fleetd_seats::home::config_homes(&words(&settings, K_HOMES), &fleet_home);
    let record = expand_dir(&global, &settings, None, K_RECORD, None);
    let cursor = expand_dir(&global, &settings, None, K_CURSOR, None);
    let days = days.unwrap_or_else(|| settings.get(K_DAYS).and_then(Value::as_f64).filter(|d| d.is_finite()).unwrap_or(14.0));
    let first_mb = first_mb.unwrap_or_else(|| settings.get(K_FIRST_MB).and_then(Value::as_i64).unwrap_or(128));
    let since = if days > 0.0 { now - days * 86_400.0 } else { 0.0 };

    let (projects, missing) = projects_dirs(&homes);
    let mut files = transcripts(&projects);
    // A RE-READ (12-12): one transcript the census walks, read again from a byte offset already behind its cursor, through
    // the same reader and the same append (ids deduplicated, so a prompt already recorded is not written twice), the cursor
    // left as it was. The writer's way to record words a reader cure now accepts in a prompt the timer already passed.
    if let Some((path, _)) = &reread {
        let want = fs::canonicalize(path).ok();
        files.retain(|f| want.is_some() && fs::canonicalize(f).ok() == want);
        if files.is_empty() {
            return (2, String::new(), format!("ownerwords backfill: --transcript {} is no transcript under a config home door.hook_homes names\n", path.display()));
        }
    }
    if files.is_empty() {
        let why = if homes.is_empty() {
            format!("no config home: door.hook_homes names none on this estate ({})", words(&settings, K_HOMES).join(", "))
        } else if projects.is_empty() {
            format!("no projects directory under any of the {} config home(s) door.hook_homes names", homes.len())
        } else {
            format!("no transcript: the {} projects dir(s) hold no .jsonl file", projects.len())
        };
        let mut said = format!("ownerwords backfill: NOT MEASURED — {why}; nothing added\n");
        for home in &missing {
            said.push_str(&format!("  no projects dir: {}\n", home.display()));
        }
        return (0, said, String::new());
    }

    let reader = Ledgers::new(&global, &settings);
    let (mut seen, mut twins) = recorded_ids(&record);
    let mut cursors = read_cursors(&cursor);
    let (mut read, mut added) = (0usize, 0usize);
    let mut notes = String::new();

    for path in &files {
        let Ok(meta) = fs::metadata(path) else { continue };
        if (meta.mtime() as f64) < since && reread.is_none() {
            continue;
        }
        let key = path.to_string_lossy().to_string();
        let (held_ino, held_offset) = cursors.get(&key).copied().unwrap_or((None, 0));
        let mut offset = match &reread {
            Some((_, from)) => (*from).min(meta.len()),
            None if held_ino == Some(meta.ino()) && held_offset <= meta.len() => held_offset,
            None => initial_offset(meta.len(), first_mb),
        };
        if offset == meta.len() {
            continue;
        }
        // fail-open-allow: a transcript is the harness's own file, opened as gen3 opens it (links followed); an unreadable one carries nothing this pass and the next reads it when it can.
        let Ok(mut fh) = File::open(path) else { continue };
        if fh.seek(SeekFrom::Start(offset)).is_err() {
            continue;
        }
        read += 1;
        let mut fresh: Vec<Value> = Vec::new();
        let mut tail: Vec<u8> = Vec::new();
        let mut advised = offset;
        const ADVISE_STRIDE: u64 = 16 << 20;
        loop {
            let mut block = vec![0u8; CHUNK];
            let Ok(n) = fh.read(&mut block) else { break };
            if n == 0 {
                break;
            }
            block.truncate(n);
            if !tail.is_empty() {
                tail.extend_from_slice(&block);
                block = std::mem::take(&mut tail);
            }
            // Only whole lines are consumed; a block's trailing fragment waits for the next read (gen3's `end`, `tail`).
            let end = block.iter().rposition(|b| *b == b'\n').map_or(0, |p| p + 1);
            tail = block[end..].to_vec();
            for (at, raw) in whole_lines(&block[..end]) {
                if !contains(raw, HUMAN) && !contains(raw, QUEUED) {
                    continue;
                }
                let Ok(record_row) = serde_json::from_slice::<Value>(raw) else { continue };
                let mut row = match reader.backfill_row(&record_row) {
                    Ok(Some(row)) => row,
                    Ok(None) => continue,
                    Err(()) => {
                        notes.push_str("ownerwords backfill: owner provenance unavailable; checkpoint not advanced\n");
                        return (1, said_so_far(homes.len(), &record, read, added), notes);
                    }
                };
                if !row.get("id").and_then(Value::as_str).is_some_and(|id| !id.is_empty() && seen.insert(id.to_owned())) {
                    continue;
                }
                // The transcript's re-written copy of a prompt the record already holds (a new uuid, same session, stamp
                // and words) is the same directive, never a second row (fleetd_infra::ownerwords::twin_key).
                if twin_of(&row).is_some_and(|key| !twins.insert(key)) {
                    continue;
                }
                let uuid = record_row.get("uuid").and_then(Value::as_str).unwrap_or("");
                let file = fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf());
                row.insert("place".into(), serde_json::json!({"file": file.to_string_lossy(), "offset": offset + at as u64, "record": uuid}));
                fresh.push(Value::Object(row));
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
        // gen3 raises out of `_append` (ownerwords.py:495, no try) into `backfill`'s caller, so its cursor assignment
        // (:910) and the end-of-pass `os.replace` (:915) never run: a failed write aborts the pass with the cursor
        // untouched. A swallowed error here would advance past rows that were never written, losing them for good.
        match append(&record, &fresh) {
            Ok(n) => added += n,
            Err(e) => {
                notes.push_str(&format!("ownerwords backfill: {e}\n"));
                return (1, said_so_far(homes.len(), &record, read, added), notes);
            }
        }
        if reread.is_none() {
            cursors.insert(key, (Some(meta.ino()), offset));
        }
    }
    if reread.is_some() {
        return (0, said_so_far(homes.len(), &record, read, added), notes);
    }

    // Keep prior checkpoints for listed transcripts even when they had nothing to read. Bound the map to this census;
    // a path that disappears gets the normal first-read window if it returns.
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
        return (1, said_so_far(homes.len(), &record, read, added), notes);
    }
    (0, said_so_far(homes.len(), &record, read, added), notes)
}

fn initial_offset(file_len: u64, first_mb: i64) -> u64 {
    if first_mb > 0 {
        file_len.saturating_sub((first_mb as u64).saturating_mul(1 << 20))
    } else {
        0
    }
}

/// The pass's one summary line, used by both the normal end and the early abort so the read and added counts are always
/// the same sentence: a reader can never quote one without the other.
fn said_so_far(homes: usize, record: &Path, read: usize, added: usize) -> String {
    format!(
        "ownerwords backfill: {homes} config homes, {read} transcripts read past their cursor, {added} of the owner's prompts added to {}\n",
        record.display()
    )
}

type BackfillOptions = (Option<PathBuf>, Option<f64>, Option<i64>, Option<(PathBuf, u64)>);

/// gen3's argparse grammar for this verb: `backfill --state-root DIR [--days N] [--first-mb N]`.
fn parse(args: &[String]) -> Result<BackfillOptions, String> {
    let mut it = args.iter();
    if it.next().map(String::as_str) != Some("backfill") {
        return Err(format!("{USAGE}\n"));
    }
    let (mut root, mut days, mut first_mb, mut transcript, mut from) = (None, None, None, None, None);
    while let Some(flag) = it.next() {
        if !matches!(flag.as_str(), "--state-root" | "--days" | "--first-mb" | "--transcript" | "--offset") {
            return Err(format!("ownerwords backfill: unrecognized argument: {flag}\n{USAGE}\n"));
        }
        let Some(value) = it.next() else {
            return Err(format!("ownerwords backfill: argument {flag}: expected one argument\n{USAGE}\n"));
        };
        match flag.as_str() {
            "--state-root" if !value.is_empty() => root = Some(PathBuf::from(value)),
            "--state-root" => return Err(format!("ownerwords backfill: argument --state-root: an empty path\n{USAGE}\n")),
            "--transcript" if !value.is_empty() => transcript = Some(PathBuf::from(value)),
            "--transcript" => return Err(format!("ownerwords backfill: argument --transcript: an empty path\n{USAGE}\n")),
            "--offset" => match value.parse::<u64>() {
                Ok(n) => from = Some(n),
                _ => return Err(format!("ownerwords backfill: argument --offset: invalid int value: '{value}'\n{USAGE}\n")),
            },
            "--days" => match value.parse::<f64>() {
                Ok(n) if n.is_finite() && n >= 0.0 => days = Some(n),
                _ => return Err(format!("ownerwords backfill: argument --days: invalid float value: '{value}'\n{USAGE}\n")),
            },
            _ => match value.parse::<i64>() {
                Ok(n) if n >= 0 => first_mb = Some(n),
                _ => return Err(format!("ownerwords backfill: argument --first-mb: invalid int value: '{value}'\n{USAGE}\n")),
            },
        }
    }
    let reread = match (transcript, from) {
        (Some(path), Some(from)) => Some((path, from)),
        (None, None) => None,
        _ => return Err(format!("ownerwords backfill: --transcript and --offset go together\n{USAGE}\n")),
    };
    Ok((root, days, first_mb, reread))
}

fn words(settings: &BTreeMap<String, Value>, key: &str) -> Vec<String> {
    settings
        .get(key)
        .and_then(Value::as_array)
        .map(|a| a.iter().filter_map(Value::as_str).map(str::to_string).collect())
        .unwrap_or_default()
}

/// gen3 `transcripts`' roots: each config home's `projects` dir by real path, once. -> (dirs, homes holding none).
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

/// gen3 `transcripts`: each `.jsonl` file directly under a project dir, spelled under the projects root that was walked.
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
                .filter(|e| e.file_name().to_string_lossy().ends_with(".jsonl"))
                .filter(|e| e.file_type().is_ok_and(|t| t.is_file()))
                .map(|e| project.join(e.file_name()))
                .collect();
            files.sort();
            out.extend(files);
        }
    }
    out
}

/// gen3 `lines(data, end)`: (offset from the start of `data`, line) for each whole line.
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

/// gen3 `owner_row(record)` for one transcript line: the strict reader's row (id, at, text) plus the session the row
/// carries. Nothing is accepted the reader refused.
/// gen3 `_append` (ownerwords.py:495): append each accepted row as one JSON line (gen3 `json.dumps(row, ensure_ascii=False,
/// sort_keys=True)`, spelled by [`pyjson::dumps_spaced_utf8`]). Returns the number written, or the error gen3 would have
/// raised out of `_append`; the caller aborts the pass on `Err` rather than advance the cursor.
fn append(path: &Path, rows: &[Value]) -> Result<usize, String> {
    if rows.is_empty() {
        return Ok(0);
    }
    let Some(parent) = path.parent() else { return Ok(0) };
    create_private_dirs(parent).map_err(|e| format!("{}: {e}", parent.display()))?;
    let body: String = rows.iter().map(|row| pyjson::dumps_spaced_utf8(&PyJson::from(row)) + "\n").collect();
    // The record is the pass's own output, appended to as gen3 opens it (`open(path, 'a')`); `open_no_follow` is the
    // fleetd-infra door, and the options make this a write, so the fail-open gate judges the options, not an error path.
    let mut opts = OpenOptions::new();
    opts.append(true).create(true).mode(0o600);
    let mut fh = open_no_follow(path, &mut opts, true).map_err(|e| format!("{}: {e}", path.display()))?;
    fh.write_all(body.as_bytes()).map_err(|e| format!("{}: {e}", path.display()))?;
    Ok(rows.len())
}

/// The ids the record already holds (the one thing the pass needs from gen3's `Index`), so a row is never written twice
/// however often a pass runs or a cursor resets.
/// The record's row ids and the twin keys of the prompts it holds.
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
    fleetd_infra::ownerwords::twin_key(s("session"), s("at").unwrap_or(""), s("text").unwrap_or(""))
}

/// The cursor file gen3 keeps: `{transcript path: [inode, byte offset]}`. Unreadable is no cursor, never a wrong one.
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
}
