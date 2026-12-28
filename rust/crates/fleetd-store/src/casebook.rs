//! The calibration case book (`fleet store add` writes the cases it replayed here, under each row's `given`; `fleet tick calibrate`
//! keeps the book).

use fleetd_infra::fs::{create_private_dirs, read_regular, replace_atomic, LockGuard, ReplaceOptions};
use serde_json::{json, Value};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

/// Calibration state directory template under the fleet global state root.
const CALIBRATE_STATE_DIR: &str = "{global}/.state/calibrate";

/// A calibrate path setting with `{global}`, `{fleet}` and a leading `~` filled in.
pub fn expand(global: &Path, raw: &str) -> PathBuf {
    let fleet = global.parent().unwrap_or(global);
    let text = raw.replace("{global}", &global.to_string_lossy()).replace("{fleet}", &fleet.to_string_lossy());
    match (text.strip_prefix('~'), std::env::var_os("HOME")) {
        (Some(rest), Some(home)) if rest.is_empty() || rest.starts_with('/') => {
            PathBuf::from(format!("{}{rest}", home.to_string_lossy()))
        }
        _ => PathBuf::from(text),
    }
}

/// Writes `given` into the row of `rule`, under the lock a calibrate run holds while it rewrites the book. A book
/// that does not read as an object is left as it is.
pub(crate) fn keep_given(global: &Path, rule: &str, fires: &[String], quiet: &[String]) -> Result<(), String> {
    let dir = expand(global, CALIBRATE_STATE_DIR);
    create_private_dirs(&dir).map_err(|e| e.to_string())?;
    let _lock = LockGuard::exclusive_until(&dir.join("mutation.lock"), Instant::now() + Duration::from_secs(30), Duration::from_millis(20))
        .map_err(|e| format!("case book lock: {e}"))?;
    let path = dir.join("casebook.json");
    let mut book: Value = match read_regular(&path) {
        Ok(bytes) => serde_json::from_slice(&bytes).map_err(|e| format!("{}: {e}", path.display()))?,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => json!({}),
        Err(e) => return Err(format!("{}: {e}", path.display())),
    };
    let rows = book.as_object_mut().ok_or_else(|| format!("{}: not an object", path.display()))?;
    let row = rows.entry(rule).or_insert_with(|| json!({})).as_object_mut().ok_or_else(|| format!("row {rule}: not an object"))?;
    row.insert("given".into(), json!({ "fires": fires, "quiet": quiet }));
    replace_atomic(&path, book.to_string().as_bytes(), ReplaceOptions { mode: 0o600 }).map_err(|e| e.to_string())
}
