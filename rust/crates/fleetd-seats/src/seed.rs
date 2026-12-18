
use crate::fold::valid_name;
use crate::identity::{self, FacesRead};
use fleetd_infra::fs::{self, ReplaceOptions};
use serde_json::{json, Value};
use std::collections::BTreeSet;
use std::path::{Path, PathBuf};

const QUEUE_NOTE_MAX: usize = 240;
const QUEUE_NOTES_CAP: usize = 20;
const QUEUE_LINE_MAX: usize = 800;
/// Upper bound on a fold-queue JSON file read, preventing unbounded allocation on corrupt files.
const QUEUE_MAX_BYTES: u64 = 1 << 20;
const JOIN: &str = "\n\n";
const FRAME_SEED_SETTING: &str = "fold.frame_seed_text";
pub const FRAME_SEED_DEFAULT: &str = "Before you continue the work above: say what it is for one level up, and one other way to get that. A fresh context is the cheapest moment to question the frame you inherited.";

#[derive(Clone, Debug, PartialEq)]
pub struct FoldQueue {
    pub seat: String,
    /// 1-based source lines to keep verbatim, sorted and deduplicated.
    pub keep_lines: Vec<i64>,
    /// 1-based source lines kept as pointers, sorted and deduplicated.
    pub pointer_lines: Vec<i64>,
    pub emphasize: Vec<String>,
    pub omit: Vec<String>,
    pub updated_at: Option<f64>,
}

impl FoldQueue {
    pub fn empty(seat: &str) -> FoldQueue {
        FoldQueue {
            seat: seat.to_owned(),
            keep_lines: Vec::new(),
            pointer_lines: Vec::new(),
            emphasize: Vec::new(),
            omit: Vec::new(),
            updated_at: None,
        }
    }
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct Selection {
    pub keep: BTreeSet<i64>,
    pub pointer: BTreeSet<i64>,
}

#[derive(Clone, Debug, Default)]
pub struct QueuePatch {
    pub keep_lines: Option<Vec<i64>>,
    pub pointer_lines: Option<Vec<i64>>,
    pub emphasize: Option<Vec<String>>,
    pub omit: Option<Vec<String>>,
}

pub fn queue_path(state_dir: &Path, seat: &str) -> PathBuf {
    state_dir.join("fold-queue").join(format!("{seat}.json"))
}

fn line_set(values: Option<&Vec<Value>>) -> Vec<i64> {
    let mut out: Vec<i64> = values.map(|vs| vs.iter().filter_map(Value::as_i64).filter(|n| *n >= 1).collect()).unwrap_or_default();
    out.sort_unstable();
    out.dedup();
    out
}

pub fn read_queue(state_dir: &Path, seat: &str) -> FoldQueue {
    let empty = || FoldQueue::empty(seat);
    if !valid_name(seat) { return empty(); }
    let Ok((bytes, false)) = fs::read_no_follow(&queue_path(state_dir, seat), QUEUE_MAX_BYTES, false) else { return empty(); };
    let Ok(doc) = fleetd_infra::json::decode::<Value>(&bytes) else { return empty(); };
    let Some(obj) = doc.as_object() else { return empty(); };
    if obj.get("seat").and_then(Value::as_str) != Some(seat) { return empty(); }
    let notes = |key: &str| -> Vec<String> {
        obj.get(key).and_then(Value::as_array).map(|vs| {
            vs.iter().filter_map(Value::as_str).map(str::trim).filter(|s| !s.is_empty())
                .map(|s| s.chars().take(QUEUE_NOTE_MAX).collect::<String>()).take(QUEUE_NOTES_CAP).collect()
        }).unwrap_or_default()
    };
    let updated_at = obj.get("updated_at").filter(|v| v.is_number()).and_then(Value::as_f64);
    FoldQueue {
        seat: seat.to_owned(),
        keep_lines: line_set(obj.get("keep_lines").and_then(Value::as_array)),
        pointer_lines: line_set(obj.get("pointer_lines").and_then(Value::as_array)),
        emphasize: notes("emphasize"),
        omit: notes("omit"),
        updated_at,
    }
}

pub fn write_queue(state_dir: &Path, seat: &str, doc: QueuePatch) -> std::io::Result<FoldQueue> {
    if !valid_name(seat) {
        return Err(std::io::Error::new(std::io::ErrorKind::InvalidInput, format!("invalid seat name {seat:?}")));
    }
    let path = queue_path(state_dir, seat);
    let dir = path.parent().ok_or_else(|| std::io::Error::new(std::io::ErrorKind::InvalidInput, "queue path has no parent"))?;
    if !dir.exists() {
        std::fs::create_dir_all(dir)?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let _ = std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o700));
        }
    }
    let updated_at = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_secs_f64()).unwrap_or(0.0);
    let out = FoldQueue {
        seat: seat.to_owned(),
        keep_lines: doc.keep_lines.unwrap_or_default(),
        pointer_lines: doc.pointer_lines.unwrap_or_default(),
        emphasize: doc.emphasize.unwrap_or_default(),
        omit: doc.omit.unwrap_or_default(),
        updated_at: Some(updated_at),
    };
    let stored = json!({
        "seat": out.seat, "keep_lines": out.keep_lines, "pointer_lines": out.pointer_lines,
        "emphasize": out.emphasize, "omit": out.omit, "updated_at": out.updated_at,
    });
    let mut bytes = serde_json::to_vec(&stored).map_err(std::io::Error::other)?;
    bytes.push(b'\n');
    fs::replace_atomic(&path, &bytes, ReplaceOptions { mode: 0o600 }).map_err(std::io::Error::other)?;
    Ok(out)
}

pub fn clear_queue(state_dir: &Path, seat: &str) -> bool {
    valid_name(seat) && std::fs::remove_file(queue_path(state_dir, seat)).is_ok()
}

pub fn queue_carried(doc: &FoldQueue) -> Option<String> {
    let mut parts = Vec::new();
    if !doc.emphasize.is_empty() {
        parts.push(format!("emphasize: {}", doc.emphasize.join("; ")));
    }
    if !doc.omit.is_empty() {
        parts.push(format!("omit: {}", doc.omit.join("; ")));
    }
    if parts.is_empty() {
        return None;
    }
    let line = format!("[fleet fold queue] {}", parts.join(" | "));
    Some(line.chars().take(QUEUE_LINE_MAX).collect())
}

pub fn seed_carried(
    state_dir: &Path,
    seat: &str,
    queued: &FoldQueue,
    card: &dyn Fn(&str) -> String,
    setting: &dyn Fn(&str) -> Option<String>,
    shipped: &dyn Fn(&str) -> Option<String>,
) -> Option<String> {
    let face = face_line(state_dir, seat);
    let queue = queue_carried(queued);
    let head = [face, queue]
        .into_iter()
        .flatten()
        .collect::<Vec<_>>()
        .join("\n");
    let card_text = card(seat);
    let frame = setting(FRAME_SEED_SETTING)
        .or_else(|| shipped(FRAME_SEED_SETTING))
        .unwrap_or_default()
        .trim()
        .to_owned();
    let seed = [head, card_text, frame]
        .into_iter()
        .filter(|block| !block.is_empty())
        .collect::<Vec<_>>()
        .join(JOIN);
    if seed.is_empty() {
        None
    } else {
        Some(seed)
    }
}

/// Compose the fold seed for `seat` from `<global_dir>/settings.json` (falling back to
/// [`FRAME_SEED_DEFAULT`] when omitted, and adding no line when explicitly emptied).
pub fn seed_for_home(global_dir: &Path, state_dir: &Path, seat: &str, card: &dyn Fn(&str) -> String) -> Result<Option<String>, String> {
    let map = match crate::wake::read::read_regular(&global_dir.join("settings.json"))? {
        Some(b) => fleetd_infra::json::decode::<Value>(&b).map_err(|e| format!("settings.json: {e}"))?
            .as_object().cloned().ok_or_else(|| "settings.json is not a JSON object".to_owned())?,
        None => serde_json::Map::new(),
    };
    Ok(seed_carried(state_dir, seat, &read_queue(state_dir, seat), card,
        &|k| map.get(k).map(|v| v.as_str().unwrap_or("").to_owned()),
        &|k| (k == FRAME_SEED_SETTING).then(|| FRAME_SEED_DEFAULT.to_owned())))
}

fn face_line(state_dir: &Path, seat: &str) -> Option<String> {
    let read = identity::faces_read(&identity::path_for(state_dir));
    let FacesRead::Read(rows) = read else {
        return None;
    };
    let line = identity::faces_line(&rows, &[seat], false);
    if line.is_empty() {
        None
    } else {
        Some(line)
    }
}

pub fn merge_selection(chosen: Option<&Selection>, queued: &FoldQueue) -> Option<Selection> {
    let q_keep: BTreeSet<i64> = queued.keep_lines.iter().copied().collect();
    let q_ptr: BTreeSet<i64> = queued.pointer_lines.iter().copied().collect();
    if q_keep.is_empty() && q_ptr.is_empty() {
        return chosen.cloned();
    }
    let cli_keep: BTreeSet<i64> = chosen.map(|c| c.keep.iter().copied().collect()).unwrap_or_default();
    let cli_ptr: BTreeSet<i64> = chosen.map(|c| c.pointer.iter().copied().collect()).unwrap_or_default();
    let keep: BTreeSet<i64> = q_keep.difference(&cli_ptr).copied().chain(cli_keep.iter().copied()).collect();
    let pointer: BTreeSet<i64> =
        q_ptr.difference(&cli_keep).copied().chain(cli_ptr.iter().copied()).collect();
    Some(Selection { keep, pointer })
}

pub fn selection(keep: &str, pointer: &str) -> Result<Option<Selection>, String> {
    if keep.is_empty() && pointer.is_empty() {
        return Ok(None);
    }
    let mut out = Selection::default();
    for (kind, raw) in [("keep", keep), ("pointer", pointer)] {
        let mut lines = BTreeSet::new();
        if !raw.is_empty() {
            for part in raw.split(',') {
                let part = part.trim();
                let ends: Vec<&str> = part.splitn(2, '-').collect();
                let parse = |n: &str| n.trim().parse::<i64>().map_err(|_| ());
                let mut nums = Vec::with_capacity(ends.len());
                for end in &ends {
                    match parse(end) {
                        Ok(n) => nums.push(n),
                        Err(()) => {
                            return Err(format!(
                                "invalid {kind} line range {part:?}; use N,M-O, 1-based inclusive"
                            ))
                        }
                    }
                }
                if nums.iter().any(|n| *n < 1) || (nums.len() == 2 && nums[0] > nums[1]) {
                    return Err(format!(
                        "invalid {kind} line range {part:?}; use N,M-O, 1-based inclusive"
                    ));
                }
                const SELECTION_MAX_LINES: usize = 100_000;
                let (first, last) = (nums[0], *nums.last().unwrap_or(&nums[0]));
                let span = usize::try_from((last - first).saturating_add(1)).ok();
                if span.is_none_or(|s| s > SELECTION_MAX_LINES || lines.len().saturating_add(s) > SELECTION_MAX_LINES) {
                    return Err(format!("invalid {kind} line range {part:?}; exceeds {SELECTION_MAX_LINES} lines"));
                }
                lines.extend(first..=last);
            }
        }
        if kind == "keep" {
            out.keep = lines;
        } else {
            out.pointer = lines;
        }
    }
    Ok(Some(out))
}

#[cfg(test)]
mod hardening_audit_tests {
    use super::*;

    #[test]
    fn read_queue_ignores_oversized_queue_file() {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        let dir = std::env::temp_dir().join(format!("seed-hardening-{}-{nanos}", std::process::id()));
        let path = queue_path(&dir, "alpha");
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        let mut body = json!({"seat": "alpha", "keep_lines": [1]}).to_string();
        body.push_str(&" ".repeat(1_100_000));
        std::fs::write(&path, body).unwrap();
        assert!(read_queue(&dir, "alpha").keep_lines.is_empty(), "oversized fold queue must degrade to empty");
        let _ = std::fs::remove_dir_all(&dir);
    }
}
