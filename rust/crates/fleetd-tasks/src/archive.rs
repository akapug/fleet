
use crate::clock;
use crate::ledger::Row;
use crate::settings::Settings;
use crate::union::Paths;
use fleetd_infra::fs::{open_no_follow, replace_atomic, ReplaceOptions};
use serde_json::{json, Map, Value};
use std::fs::{DirBuilder, OpenOptions};
use std::io::{ErrorKind, Read};
use std::os::unix::fs::DirBuilderExt;
use std::path::{Path, PathBuf};
use fleetd_infra::json::truthy;

pub const DIR: &str = "dispatch-briefs";
pub const KIND: &str = "task-comments";
pub const INDEX_KIND: &str = "task-comment-index";
const INDEX_FANOUT: usize = 32;

/// Where a write archives and when.
pub struct Archive {
    pub dir: Option<PathBuf>,
    /// The line size, in bytes and with its newline, past which the oldest comments move.
    pub trigger: usize,
    /// `ledger.max_row_bytes`: a row whose newest comment alone overflows it is left to the cap refusal.
    pub cap: usize,
}

impl Archive {
    pub fn of(st: &Settings) -> Archive {
        let cap = st.ledger.max_row_bytes;
        Archive {
            dir: Paths::of(st).ok().map(|p| p.fab_home.join("_global").join(DIR)),
            trigger: ((cap as u128 * st.archive_trigger_pct as u128) / 100).clamp(1, usize::MAX as u128) as usize,
            cap,
        }
    }

    pub fn fit(&self, row: &mut Row) -> Result<usize, String> {
        let Some(dir) = self.dir.as_deref() else {
            return Ok(0);
        };
        if line(row)? <= self.trigger {
            return Ok(0);
        }
        let id = row.get("id").cloned().unwrap_or(Value::Null);
        compact(dir, row, self.trigger, &id)?;
        let newest = comments(row).last().cloned();
        if let Some(newest) = newest {
            let mut alone = row.clone();
            alone.insert("comments".into(), json!([newest]));
            alone.insert("comment_archives".into(), json!([]));
            if line(&alone)? > self.cap {
                return Ok(0);
            }
        }
        let mut moved = 0;
        while row.get("comments").is_some_and(truthy) && line(row)? > self.trigger {
            let all = comments(row);
            if all.is_empty() {
                break;
            }
            // HOW MANY: enough that the line fits, at least one, never more than the row holds. The reference's own
            // bytes are not known until its file is written, so the loop measures again and takes another bite if it must.
            let mut need = line(row)? as i64 - self.trigger as i64;
            let mut take = 0;
            while take < all.len() && need > 0 {
                need -= encoded(&all[take])?.len() as i64 + 1;
                take += 1;
            }
            let take = take.clamp(1, all.len());
            let reference = write_archive(dir, &id, &all[..take])?;
            let mut refs = list(row, "comment_archives");
            refs.push(reference);
            row.insert("comment_archives".into(), Value::Array(refs));
            row.insert("comments".into(), Value::Array(all[take..].to_vec()));
            moved += take;
            compact(dir, row, self.trigger, &id)?;
        }
        Ok(moved)
    }
}

pub fn comment_count(row: &Row) -> u64 {
    let inline = row.get("comments").and_then(Value::as_array).map_or(0, Vec::len) as u64;
    inline.saturating_add(list(row, "comment_archives").iter().map(count).fold(0u64, u64::saturating_add))
}

pub fn summary_line(row: &Row, dir: Option<&Path>) -> Option<String> {
    let refs = list(row, "comment_archives");
    if refs.is_empty() {
        return None;
    }
    let files: u64 = refs.iter().map(files).fold(0u64, u64::saturating_add);
    let total = comment_count(row);
    let inline = row.get("comments").and_then(Value::as_array).map_or(0, Vec::len) as u64;
    let at = dir.map_or_else(|| DIR.to_owned(), |d| d.display().to_string());
    Some(format!(
        "    {:<14} {total} total: {} archived off the row in {files} file{}, {inline} on the row ({at})",
        "comments",
        total.saturating_sub(inline),
        if files == 1 { "" } else { "s" },
    ))
}

/// Where this process's rows keep their archives.
pub(crate) fn home_dir() -> Option<PathBuf> {
    fleetd_infra::fabhome::fab_home().map(|h| h.join("_global").join(DIR))
}

#[allow(dead_code)]
pub(crate) fn archived(row: &Value, dir: &Path, find: fn(&str) -> Option<String>) -> Result<Option<String>, String> {
    let ids: Vec<&str> = ["id", "legacy_id"].iter().filter_map(|k| row[*k].as_str()).collect();
    let refs = row["comment_archives"].as_array().map_or(&[][..], Vec::as_slice);
    refs.iter().find_map(|r| entry(r, dir, &ids, find, u64::MAX).transpose()).transpose()
}

pub(crate) fn archived_block_events(
    row: &Value,
    dir: &Path,
) -> Result<Vec<fleetd_bones::row_block::CommentEvent>, String> {
    let ids: Vec<&str> = ["id", "legacy_id"].iter().filter_map(|k| row[*k].as_str()).collect();
    let refs = row["comment_archives"].as_array().map_or(&[][..], Vec::as_slice);
    let mut out = Vec::new();
    for r in refs {
        out.extend(entry_events(r, dir, &ids, u64::MAX)?);
    }
    Ok(out)
}

type HeldEvents = std::collections::HashMap<(PathBuf, String), Vec<fleetd_bones::row_block::CommentEvent>>;

fn held_events() -> &'static std::sync::Mutex<HeldEvents> {
    static HELD: std::sync::OnceLock<std::sync::Mutex<HeldEvents>> = std::sync::OnceLock::new();
    HELD.get_or_init(|| {
        fleetd_infra::heap::register(|| {
            use fleetd_infra::heap::Reading;
            let r = Reading::new("tasks.archive.block_events", "archive.rs:held_events", "digest-keyed comment archive block/unblock events")
                .bound(HELD_MAX);
            Some(vec![r.read(held_events(), |r, m| r.entries(m.len()))])
        });
        std::sync::Mutex::new(HeldEvents::new())
    })
}

fn entry_events(
    reference: &Value,
    dir: &Path,
    ids: &[&str],
    below: u64,
) -> Result<Vec<fleetd_bones::row_block::CommentEvent>, String> {
    let level = level(reference).filter(|l| *l < below).ok_or("a comment archive reference is malformed")?;
    let digest = reference["digest"].as_str().filter(|d| d.len() == 32 && d.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f')));
    let digest = digest.ok_or("a comment archive reference names no digest")?;
    let key = (dir.join(format!("{digest}.txt")), ids.join(" "));
    let held = |f: &mut dyn FnMut(&mut HeldEvents)| f(&mut held_events().lock().unwrap_or_else(std::sync::PoisonError::into_inner));
    let mut known = None;
    held(&mut |m| known = m.get(&key).cloned());
    if let Some(known) = known {
        return Ok(known);
    }
    let path = key.0.display();
    let bytes = read(&key.0).map_err(|e| format!("comment archive {path}: {e}"))?.ok_or_else(|| format!("comment archive {path} is missing"))?;
    if reference["bytes"].as_u64() != Some(bytes.len() as u64) || fleetd_infra::crypto::blake2b_hex(&bytes, 16) != digest {
        return Err(format!("comment archive {path} is not the one the row wrote"));
    }
    let body: Value = serde_json::from_slice(&bytes).map_err(|e| format!("comment archive {path}: {e}"))?;
    let (kind, list) = if level == 0 { (KIND, "comments") } else { (INDEX_KIND, "archives") };
    let (true, true, Some(items)) = (body["kind"] == kind, body["task"].as_str().is_some_and(|t| ids.contains(&t)), body[list].as_array()) else {
        return Err(format!("comment archive {path} is another task's or another kind"));
    };
    let mut got = Vec::new();
    if level == 0 {
        for c in items {
            got.extend(fleetd_bones::row_block::comment_events(c));
        }
    } else {
        for r in items {
            got.extend(entry_events(r, dir, ids, level)?);
        }
    }
    held(&mut |m| {
        if m.len() >= HELD_MAX {
            m.clear();
        }
        m.insert(key.clone(), got.clone());
    });
    Ok(got)
}

type Held = std::collections::HashMap<(PathBuf, String), Option<String>>;

/// The files whose answer is kept at most; past it the map starts again.
const HELD_MAX: usize = 4096;

/// One reference's answer. An index reads its entries, each of a level under its own (`below`), so none can name itself.
fn entry(reference: &Value, dir: &Path, ids: &[&str], find: fn(&str) -> Option<String>, below: u64) -> Result<Option<String>, String> {
    static HELD: std::sync::Mutex<Option<Held>> = std::sync::Mutex::new(None);
    let level = level(reference).filter(|l| *l < below).ok_or("a comment archive reference is malformed")?;
    let digest = reference["digest"].as_str().filter(|d| d.len() == 32 && d.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f')));
    let digest = digest.ok_or("a comment archive reference names no digest")?;
    let key = (dir.join(format!("{digest}.txt")), ids.join(" "));
    let held = |f: &mut dyn FnMut(&mut Held)| f(HELD.lock().unwrap_or_else(std::sync::PoisonError::into_inner).get_or_insert_with(Held::new));
    let mut known = None;
    held(&mut |m| known = m.get(&key).cloned());
    if let Some(known) = known {
        return Ok(known);
    }
    let path = key.0.display();
    let bytes = read(&key.0).map_err(|e| format!("comment archive {path}: {e}"))?.ok_or_else(|| format!("comment archive {path} is missing"))?;
    if reference["bytes"].as_u64() != Some(bytes.len() as u64) || fleetd_infra::crypto::blake2b_hex(&bytes, 16) != digest {
        return Err(format!("comment archive {path} is not the one the row wrote"));
    }
    let body: Value = serde_json::from_slice(&bytes).map_err(|e| format!("comment archive {path}: {e}"))?;
    let (kind, list) = if level == 0 { (KIND, "comments") } else { (INDEX_KIND, "archives") };
    let (true, true, Some(items)) = (body["kind"] == kind, body["task"].as_str().is_some_and(|t| ids.contains(&t)), body[list].as_array()) else {
        return Err(format!("comment archive {path} is another task's or another kind"));
    };
    let got = if level == 0 {
        items.iter().find_map(|c| find(c["text"].as_str().unwrap_or("")))
    } else {
        items.iter().find_map(|r| entry(r, dir, ids, find, level).transpose()).transpose()?
    };
    held(&mut |m| {
        if m.len() >= HELD_MAX {
            m.clear();
        }
        m.insert(key.clone(), got.clone());
    });
    Ok(got)
}

fn level(reference: &Value) -> Option<u64> {
    let reference = reference.as_object()?;
    match reference.get("index") {
        None => Some(0),
        Some(v) => v.as_u64(),
    }
}

fn count(reference: &Value) -> u64 {
    reference.get("count").and_then(Value::as_u64).unwrap_or(0)
}

fn files(reference: &Value) -> u64 {
    match level(reference) {
        Some(l) if l > 0 => reference.get("archives").and_then(Value::as_u64).unwrap_or(0),
        _ => 1,
    }
}

fn compact(dir: &Path, row: &mut Row, trigger: usize, id: &Value) -> Result<(), String> {
    let before = list(row, "comment_archives");
    let mut refs = before.clone();
    let mut start = 0;
    while start + 2 <= refs.len() {
        let take = INDEX_FANOUT.min(refs.len() - start);
        // A low trigger can run out of bytes before the fanout: judge the reference-only line, so inline text alone
        // does not force a fold.
        if take < INDEX_FANOUT {
            let mut bare = row.clone();
            bare.insert("comments".into(), json!([]));
            bare.insert("comment_archives".into(), Value::Array(refs.clone()));
            if line(&bare)? <= trigger {
                break;
            }
        }
        let entries = refs[start..start + take].to_vec();
        let Some(top) = entries.iter().map(level).collect::<Option<Vec<u64>>>().and_then(|l| l.into_iter().max()) else {
            start += 1;
            continue;
        };
        let Some(index) = top.checked_add(1) else {
            start += 1;
            continue;
        };
        let body = json!({"kind": INDEX_KIND, "task": id, "index": index, "archives": entries});
        let mut reference = write_body(dir, &body)?;
        let first = entries.iter().filter_map(|r| stamp(r.get("first_ts"))).reduce(f64::min);
        let last = entries.iter().filter_map(|r| stamp(r.get("last_ts"))).reduce(f64::max);
        reference.insert("index".into(), json!(index));
        reference.insert("count".into(), json!(entries.iter().map(count).fold(0u64, u64::saturating_add)));
        reference.insert("archives".into(), json!(entries.iter().map(files).fold(0u64, u64::saturating_add)));
        reference.insert("first_ts".into(), json!(first));
        reference.insert("last_ts".into(), json!(last));
        refs.splice(start..start + take, [Value::Object(reference)]);
    }
    if refs != before {
        row.insert("comment_archives".into(), Value::Array(refs));
    }
    Ok(())
}

fn write_archive(dir: &Path, id: &Value, comments: &[Value]) -> Result<Value, String> {
    let comments: Vec<Value> = comments.iter().filter(|c| c.is_object()).cloned().collect();
    if comments.is_empty() {
        return Err("an archive needs at least one comment".into());
    }
    let stamps: Vec<f64> = comments.iter().filter_map(|c| stamp(c.get("ts").filter(|t| !t.is_null()).or(c.get("at")))).collect();
    let mut reference = write_body(dir, &json!({"kind": KIND, "task": id, "comments": comments}))?;
    reference.insert("count".into(), json!(comments.len()));
    reference.insert("first_ts".into(), json!(stamps.iter().copied().reduce(f64::min)));
    reference.insert("last_ts".into(), json!(stamps.iter().copied().reduce(f64::max)));
    Ok(Value::Object(reference))
}

fn write_body(dir: &Path, body: &Value) -> Result<Map<String, Value>, String> {
    let text = encoded(body)?;
    let digest = fleetd_infra::crypto::blake2b_hex(&text, 16);
    DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(dir)
        .map_err(|e| format!("comment archive directory {} is not writable: {e}", dir.display()))?;
    let meta = std::fs::symlink_metadata(dir)
        .map_err(|e| format!("comment archive directory {} is not writable: {e}", dir.display()))?;
    if !meta.is_dir() {
        return Err(format!("comment archive directory {} is not a directory", dir.display()));
    }
    let path = dir.join(format!("{digest}.txt"));
    let there = read(&path).map_err(|e| format!("comment archive {} could not be read back: {e}", path.display()))?;
    if there.as_deref() != Some(text.as_slice()) {
        replace_atomic(&path, &text, ReplaceOptions { mode: 0o600 })
            .map_err(|e| format!("comment archive {} was not written: {e}", path.display()))?;
    }
    // PROVE IT THE WAY THE READER WILL: a reference the reader refuses stands a LOUD "unreadable" line where the history
    // was, which is worse than no archive at all.
    let got = read(&path).map_err(|e| format!("comment archive {} did not prove after writing: {e}", path.display()))?;
    if got.as_deref() != Some(text.as_slice()) || got.as_deref().map(|g| fleetd_infra::crypto::blake2b_hex(g, 16)) != Some(digest.clone()) {
        return Err(format!("comment archive {} did not prove after writing", path.display()));
    }
    let mut reference = Map::new();
    reference.insert("digest".into(), json!(digest));
    reference.insert("bytes".into(), json!(text.len()));
    Ok(reference)
}

const MAX_ARCHIVE_BYTES: u64 = 64 << 20;

/// A file's whole bytes, or None when there is none; never through a final link or non-regular file.
fn read(path: &Path) -> std::io::Result<Option<Vec<u8>>> {
    let file = match open_no_follow(path, OpenOptions::new().read(true), true) {
        Ok(f) => f,
        Err(e) if e.kind() == ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(e),
    };
    if !file.metadata()?.is_file() {
        return Err(std::io::Error::new(ErrorKind::InvalidInput, "not a regular file"));
    }
    let mut bytes = Vec::new();
    file.take(MAX_ARCHIVE_BYTES + 1).read_to_end(&mut bytes)?;
    if bytes.len() as u64 > MAX_ARCHIVE_BYTES {
        return Err(std::io::Error::new(ErrorKind::InvalidData, "archive exceeds size bound"));
    }
    Ok(Some(bytes))
}

/// The bytes a value is written as: compact UTF-8, no trailing newline (the ledger's own encoder).
fn encoded(value: &Value) -> Result<Vec<u8>, String> {
    fleetd_infra::json::encode(value).map_err(|e| format!("comment archive encode: {e}"))
}

fn line(row: &Row) -> Result<usize, String> {
    Ok(fleetd_infra::json::encode(row).map_err(|e| format!("row encode: {e}"))?.len() + 1)
}

fn comments(row: &Row) -> Vec<Value> {
    list(row, "comments").into_iter().filter(Value::is_object).collect()
}

fn list(row: &Row, key: &str) -> Vec<Value> {
    row.get(key).and_then(Value::as_array).cloned().unwrap_or_default()
}

pub(crate) fn stamp(value: Option<&Value>) -> Option<f64> {
    match value? {
        Value::Number(n) => n.as_f64().filter(|x| x.is_finite() && *x > 0.0),
        Value::String(s) => clock::parse_stamp(s).filter(|x| *x > 0.0),
        _ => None,
    }
}

#[cfg(test)]
mod hardening_w2_tests {
    use super::*;

    #[test]
    fn archive_counts_and_compact_do_not_overflow_on_u64_max() {
        let pid = std::process::id();
        let dir = std::env::temp_dir().join(format!("g5-archive-w2-ovf-{pid}"));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let mut row = Row::new();
        row.insert("id".into(), json!("task/1"));
        row.insert("comments".into(), json!([{"text": "hi"}]));
        row.insert(
            "comment_archives".into(),
            json!([
                {"digest": "a".repeat(32), "bytes": 10, "count": u64::MAX, "index": u64::MAX, "archives": u64::MAX},
                {"digest": "b".repeat(32), "bytes": 10, "count": 1u64, "index": 1u64, "archives": 1u64}
            ]),
        );
        assert_eq!(comment_count(&row), u64::MAX);
        assert!(summary_line(&row, None).is_some());
        let res = compact(&dir, &mut row, 1, &json!("task/1"));
        let _ = std::fs::remove_dir_all(&dir);
        assert!(res.is_ok(), "compact must not panic on u64::MAX index: {res:?}");
    }

    #[test]
    fn archive_read_rejects_fifo_as_non_regular() {
        let pid = std::process::id();
        let dir = std::env::temp_dir().join(format!("g5-archive-w2-fifo-{pid}"));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let fifo = dir.join("entry.txt");
        let ok = std::process::Command::new("mkfifo")
            .arg(&fifo)
            .status()
            .is_ok_and(|s| s.success());
        assert!(ok, "mkfifo failed");
        let got = read(&fifo);
        let _ = std::fs::remove_dir_all(&dir);
        assert!(got.is_err(), "archive::read must reject a FIFO, got {got:?}");
    }
}
