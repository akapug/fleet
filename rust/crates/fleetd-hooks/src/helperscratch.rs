
use std::os::unix::fs::{DirBuilderExt, FileExt};
use std::path::{Component, Path, PathBuf};

use serde_json::Value;

const MARK: &str = "\"scratchpadDirectory\":\"";
const CHUNK: u64 = 1 << 20;
/// How far back from a transcript's end the record is looked for. The harness writes it again every few MiB.
const REACH: u64 = 64 << 20;

/// The line that names `agent`'s own folder, made (mode 700). None where the session's scratch folder is not recorded
/// or the folder cannot be made: no line is better than a wrong one.
pub(crate) fn line(transcript: &Path, agent: &str) -> Option<String> {
    let plain = !agent.is_empty() && agent.len() <= 64 && agent.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_');
    if !plain {
        return None;
    }
    let own = recorded(transcript)?.join(agent);
    std::fs::DirBuilder::new().recursive(true).mode(0o700).create(&own).ok()?;
    std::fs::symlink_metadata(&own).ok().filter(std::fs::Metadata::is_dir)?;
    Some(format!("Your scratch folder is {}: write and delete only there, not beside it.", own.display()))
}

/// The newest scratch folder the transcript records: a resumed session is given another one.
fn recorded(transcript: &Path) -> Option<PathBuf> {
    let file = fleetd_infra::fs::open_no_follow(transcript, std::fs::OpenOptions::new().read(true), true).ok()?; // fail-open-allow: an unread transcript gives no line, never a guessed folder
    let meta = file.metadata().ok().filter(std::fs::Metadata::is_file)?;
    let floor = meta.len().saturating_sub(REACH);
    let mut end = meta.len();
    // The start of the line that the chunk read before this one began inside.
    let mut rest: Vec<u8> = Vec::new();
    while end > floor {
        let begin = end.saturating_sub(CHUNK).max(floor);
        let mut buf = vec![0; usize::try_from(end - begin).ok()?];
        file.read_exact_at(&mut buf, begin).ok()?;
        buf.append(&mut rest);
        let cut = if begin == 0 { 0 } else { buf.iter().position(|&b| b == b'\n').map_or(buf.len(), |p| p + 1) };
        if let Some(dir) = buf[cut..].split(|&b| b == b'\n').rev().find_map(named_by) {
            return Some(dir);
        }
        buf.truncate(cut);
        rest = buf;
        end = begin;
    }
    None
}

fn named_by(line: &[u8]) -> Option<PathBuf> {
    let line = std::str::from_utf8(line).ok().filter(|l| l.contains(MARK))?;
    let row: Value = serde_json::from_str(line).ok().filter(|r: &Value| r["type"] == "attachment")?;
    let dir = Path::new(row.pointer("/attachment/snapshot/scratchpadDirectory")?.as_str()?);
    let sure = dir.is_absolute()
        && dir.file_name().is_some_and(|n| n == "scratchpad")
        && dir.components().all(|c| c != Component::ParentDir)
        && !dir.to_string_lossy().chars().any(char::is_control);
    sure.then(|| dir.to_path_buf())
}
