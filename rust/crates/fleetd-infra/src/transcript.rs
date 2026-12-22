//! A Claude Code session transcript, read without following a link: where a session's transcript is
//! ([`newest_transcript`]) and the model the session last ANSWERED with ([`served_model`]): the newest main-chain
//! assistant row's `message.model` in the transcript's tail. A sidechain (a subagent's) row and a `model` attachment never
//! count: an attachment is what Claude Code SELECTED (a proxy seat's is its Claude-side alias, and a session-start one can
//! be older than the rows after it), while an assistant row is what the provider served (a proxy writes its upstream id).

use serde_json::Value;
use std::collections::HashMap;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::sync::{LazyLock, Mutex};

/// `seats.transcript_tail_bytes`'s shipped default: how much of a transcript's end a reader that holds no settings reads.
pub const TAIL_BYTES: usize = 64 * 1024;
const MODEL_MEMO_CAP: usize = 2048;

type FileStamp = (u64, u64, u64, i64, i64, i64, i64);

#[derive(Default)]
struct ModelMemo {
    seq: u64,
    entries: HashMap<(PathBuf, usize), (u64, FileStamp, Vec<String>)>,
}

static MODEL_MEMO: LazyLock<Mutex<ModelMemo>> = LazyLock::new(|| Mutex::new(ModelMemo::default()));

fn stamp_of(meta: &std::fs::Metadata) -> FileStamp {
    (
        meta.dev(),
        meta.ino(),
        meta.len(),
        meta.mtime(),
        meta.mtime_nsec(),
        meta.ctime(),
        meta.ctime_nsec(),
    )
}

/// `transcripts.SESSION`: `[A-Za-z0-9_-]+`, so a session id is one path component and never a way out of `projects/*/`.
pub fn session_id(s: &str) -> bool {
    !s.is_empty() && s.bytes().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-'))
}

/// A config home a transcript may be read under: absolute, with no `.` or `..` component, and a directory.
pub fn config_home(home: &str) -> bool {
    let path = Path::new(home);
    home.starts_with('/')
        && path.components().all(|c| matches!(c, std::path::Component::RootDir | std::path::Component::Normal(_)))
        && path.is_dir()
}

/// `transcripts.newest_transcript(home, session)`: the newest regular file `<home>/projects/*/<session>.jsonl` by mtime;
/// dot-folders and non-files (a link included) never count.
pub fn newest_transcript(home: &str, session: &str) -> Option<PathBuf> {
    let target = format!("{session}.jsonl");
    let mut newest: Option<(std::time::SystemTime, PathBuf)> = None;
    for entry in std::fs::read_dir(Path::new(home).join("projects")).ok()?.flatten() {
        if entry.file_name().to_string_lossy().starts_with('.') {
            continue;
        }
        let candidate = entry.path().join(&target);
        let Ok(st) = std::fs::symlink_metadata(&candidate) else { continue };
        if !st.file_type().is_file() {
            continue;
        }
        let mtime = st.modified().unwrap_or(std::time::SystemTime::UNIX_EPOCH);
        if newest.as_ref().is_none_or(|(best, _)| mtime > *best) {
            newest = Some((mtime, candidate));
        }
    }
    newest.map(|(_, path)| path)
}

/// `newest_assistant_model`'s per-line test: the line decodes to an assistant row off the sidechain whose `message.model`
/// reads trimmed, non-empty and not `<synthetic>`.
pub fn assistant_model(line: &str) -> Option<String> {
    if !line.contains("\"model\"") {
        return None;
    }
    let Value::Object(row) = crate::json::decode::<Value>(line.as_bytes()).ok()? else { return None };
    if row.get("type").and_then(Value::as_str) != Some("assistant") {
        return None;
    }
    if row.get("isSidechain").and_then(Value::as_bool).unwrap_or(false) {
        return None;
    }
    let model = row.get("message")?.get("model")?.as_str()?.trim();
    (!model.is_empty() && model != "<synthetic>").then(|| model.to_owned())
}

/// The newest main-chain assistant model among `lines`, read from the end.
pub fn newest_main_model<'a>(lines: impl DoubleEndedIterator<Item = &'a str>) -> Option<String> {
    newest_main_model_matching(lines, |_| true)
}

fn newest_main_model_matching<'a>(lines: impl DoubleEndedIterator<Item = &'a str>, mut accepts: impl FnMut(&str) -> bool) -> Option<String> {
    lines.rev().find_map(|line| assistant_model(line).filter(|model| accepts(model)))
}

/// The model `session` last answered with, read from the last `tail_bytes` of its newest transcript under `home` (a
/// longer file's first partial line and an unterminated last line dropped). None when the home or the session id is not
/// one a transcript may be read under ([`config_home`], [`session_id`]), no transcript is there, or none of its tail's
/// main-chain assistant rows names a model.
pub fn served_model(home: &str, session: &str, tail_bytes: usize) -> Option<String> {
    served_model_matching(home, session, tail_bytes, |_| true)
}

/// Like [`served_model`], but skip any model rejected by `accepts` and keep looking within the same tail.
pub fn served_model_matching(home: &str, session: &str, tail_bytes: usize, mut accepts: impl FnMut(&str) -> bool) -> Option<String> {
    if !config_home(home) || !session_id(session) {
        return None;
    }
    let path = newest_transcript(home, session)?;
    let tail = tail_bytes.max(1);
    let meta = std::fs::symlink_metadata(&path).ok()?;
    if !meta.file_type().is_file() {
        return None;
    }
    let stamp = stamp_of(&meta);
    let key = (path.clone(), tail);
    {
        let mut memo = MODEL_MEMO.lock().unwrap_or_else(|p| p.into_inner());
        let seq = memo.seq.wrapping_add(1);
        memo.seq = seq;
        if let Some(entry) = memo.entries.get_mut(&key) {
            if entry.1 == stamp {
                entry.0 = seq;
                return entry.2.iter().find(|m| accepts(m)).cloned();
            }
        }
    }
    let (bytes, cut) = crate::fs::read_no_follow(&path, tail as u64, true).ok()?;
    let text = String::from_utf8_lossy(&bytes);
    let mut lines: Vec<&str> = text.split('\n').collect();
    if cut {
        lines.remove(0);
    }
    if !text.ends_with('\n') {
        lines.pop();
    }
    let mut models: Vec<String> = Vec::new();
    for line in lines.into_iter().rev() {
        if let Some(model) = assistant_model(line) {
            if !models.contains(&model) {
                models.push(model);
            }
        }
    }
    let answer = models.iter().find(|m| accepts(m)).cloned();
    {
        let mut memo = MODEL_MEMO.lock().unwrap_or_else(|p| p.into_inner());
        if memo.entries.len() >= MODEL_MEMO_CAP && !memo.entries.contains_key(&key) {
            let mut by_age: Vec<(u64, (PathBuf, usize))> = memo
                .entries
                .iter()
                .map(|(k, (s, _, _))| (*s, k.clone()))
                .collect();
            by_age.sort_unstable_by_key(|(s, _)| *s);
            let drop_n = by_age.len() / 2;
            for (_, old_key) in by_age.into_iter().take(drop_n) {
                memo.entries.remove(&old_key);
            }
        }
        let seq = memo.seq.wrapping_add(1);
        memo.seq = seq;
        memo.entries.insert(key, (seq, stamp, models));
    }
    answer
}

/// The sample immediately before a carry's cut. A trailing partial record can extend the sample.
pub const MANIFEST_CUT_BYTES: u64 = 4096;
/// Capture refuses a longer sample even if the caller has a larger scan budget.
pub const MAX_ANCHOR_BYTES: u64 = 1 << 20;

/// Capture and both readers bind the same bytes, including the newline before a partial record.
pub fn manifest_cut_start(cut: u64, offset: u64) -> u64 {
    cut.saturating_sub(MANIFEST_CUT_BYTES).min(offset.saturating_sub(1))
}

/// A file may have been rewritten in place since capture, even at the same inode and length.
pub fn manifest_cut_matches(start: u64, offset: u64, anchor: &[u8], expected: Option<&str>) -> bool {
    let line_start = start + anchor.iter().rposition(|b| *b == b'\n').map_or(0, |p| p as u64 + 1);
    offset == line_start && expected.is_some_and(|digest| crate::crypto::sha256_hex(anchor) == digest)
}

/// The bytes a transcript line must hold to be a compact boundary: a reader tests it before decoding the line.
pub const BOUNDARY_NEEDLE: &str = "\"compact_boundary\"";

/// A transcript record's own `timestamp` (ISO 8601 as Claude Code writes it, milliseconds included) as UTC epoch seconds.
pub fn record_epoch(rec: &serde_json::Map<String, Value>) -> Option<f64> {
    let ts = rec.get("timestamp").and_then(Value::as_str)?.trim();
    crate::time::UtcTimestamp::parse_rfc3339(ts)
        .or_else(|| crate::time::UtcTimestamp::parse_iso_utc(ts))
        .map(crate::time::UtcTimestamp::as_unix_f64)
}

/// The compaction a record marks: `Some(at)` for a `system`/`compact_boundary` record (its own time, None when it
/// states none that reads), None for any other record. Powercompact's carry (`fleetd-hooks` attach `since`) and the
/// stack's memory layer (`fleetd-bones` needs `read_memory`) count a fold by this one test.
pub fn compact_boundary(rec: &serde_json::Map<String, Value>) -> Option<Option<f64>> {
    (rec.get("type").and_then(Value::as_str) == Some("system")
        && rec.get("subtype").and_then(Value::as_str) == Some("compact_boundary"))
    .then(|| record_epoch(rec))
}

/// Open a transcript, following final links to a regular file while refusing FIFOs, devices, directories and link loops
/// without blocking.
pub fn open(transcript: impl AsRef<Path>) -> std::io::Result<std::fs::File> {
    let target = crate::fs::shared_target(transcript.as_ref())?;
    let file = crate::fs::open_no_follow(&target, std::fs::OpenOptions::new().read(true), true)?;
    if !file.metadata()?.is_file() {
        return Err(std::io::Error::new(std::io::ErrorKind::InvalidInput, "transcript is not a regular file"));
    }
    Ok(file)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;

    #[cfg(target_os = "linux")]
    fn thread_rchar() -> u64 {
        let raw = std::fs::read_to_string("/proc/thread-self/io").expect("read /proc/thread-self/io");
        raw.lines()
            .find_map(|l| l.strip_prefix("rchar:"))
            .and_then(|v| v.trim().parse::<u64>().ok())
            .expect("rchar line")
    }

    #[test]
    fn unchanged_transcript_reads_zero_bytes_on_second_pass_and_invalidates_on_append() {
        let dir = std::env::temp_dir().join(format!(
            "fleet-transcript-memo-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map_or(0, |d| d.as_nanos())
        ));
        let _ = std::fs::remove_dir_all(&dir);
        let proj = dir.join("projects").join("p");
        std::fs::create_dir_all(&proj).unwrap();
        let path = proj.join("sess-1.jsonl");
        let pad = format!("{{\"type\":\"user\",\"text\":\"{}\"}}\n", "x".repeat(4000));
        {
            let mut f = std::fs::File::create(&path).unwrap();
            for _ in 0..20 {
                f.write_all(pad.as_bytes()).unwrap();
            }
            f.write_all(b"{\"type\":\"assistant\",\"message\":{\"model\":\"claude-opus-4-6\"}}\n").unwrap();
        }
        let home = dir.to_string_lossy().into_owned();
        assert_eq!(served_model(&home, "sess-1", 65536).as_deref(), Some("claude-opus-4-6"));

        #[cfg(target_os = "linux")]
        {
            let before = thread_rchar();
            for _ in 0..10 {
                assert_eq!(served_model(&home, "sess-1", 65536).as_deref(), Some("claude-opus-4-6"));
            }
            let delta = thread_rchar().saturating_sub(before);
            assert!(
                delta < 4096,
                "10 warm served_model calls on unchanged 80KB transcript must read 0 transcript bytes (rchar delta={delta})"
            );
        }

        // Appending a new model invalidates the memo cleanly.
        {
            let mut f = std::fs::OpenOptions::new().append(true).open(&path).unwrap();
            f.write_all(b"{\"type\":\"assistant\",\"message\":{\"model\":\"claude-sonnet-4-6\"}}\n").unwrap();
        }
        assert_eq!(served_model(&home, "sess-1", 65536).as_deref(), Some("claude-sonnet-4-6"));
        // Predicate filtering still sees earlier models in the tail.
        assert_eq!(
            served_model_matching(&home, "sess-1", 65536, |m| m != "claude-sonnet-4-6").as_deref(),
            Some("claude-opus-4-6")
        );

        let _ = std::fs::remove_dir_all(&dir);
    }
}
