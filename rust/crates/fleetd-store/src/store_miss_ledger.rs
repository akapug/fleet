//! `fleet store miss --artifact`: retro-complete (`as-prevent`) obligation ledger
//! (`fleetd/bones/retrocomplete.py`). Appends one compact JSONL row under `<ledger>.lock`
//! via `LockGuard` + `open_no_follow` and fsyncs before releasing the lock.

use fleetd_infra::crypto::sha1_hex;
use fleetd_infra::fs::{open_no_follow, LockGuard};
use serde_json::{json, Value};
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

const LEDGER: &str = "retro-complete.jsonl";
const KIND: &str = "retro-complete";
const ANCHOR: &str = "as-prevent";
const LOCK_WAIT: Duration = Duration::from_secs(30);
const LOCK_POLL: Duration = Duration::from_millis(5);

pub(crate) fn ledger_path(state_root: &Path) -> PathBuf {
    state_root.join(".state").join(LEDGER)
}

/// Normalize a non-empty repo-relative POSIX path, refusing absolute, home-anchored, or escaping paths.
pub(crate) fn norm_relpath(path: &str) -> Result<String, String> {
    let raw = path.trim().replace('\\', "/");
    if raw.is_empty() || raw.starts_with('/') || raw.starts_with('~') {
        return Err(format!("artifact path must be a non-empty repo-relative path, got {path:?}"));
    }
    let norm = fleetd_infra::shell::normpath(&raw);
    if norm.is_empty() || norm == "." || norm == ".." || norm.starts_with("../") {
        return Err(format!("artifact path escapes repository root: {path:?}"));
    }
    Ok(norm)
}

pub(crate) struct OpenRequest<'a> {
    pub claimer: &'a str,
    pub artifact: &'a str,
    pub scope: Option<&'a str>,
    pub claim: &'a str,
    pub correction: &'a str,
    pub side_artifacts: &'a [&'a str],
}

/// Validate, normalize, and append one `open` obligation row under the ledger lock.
pub(crate) fn open_obligation(state_root: &Path, req: &OpenRequest<'_>, now: f64) -> Result<Value, String> {
    let seat = req.claimer.trim();
    if seat.is_empty() {
        return Err("retro-complete obligation requires a non-empty claimer".to_string());
    }
    let artifact = norm_relpath(req.artifact)?;
    let scope = req.scope.map(|s| s.trim().to_ascii_lowercase()).filter(|s| !s.is_empty());
    let mut sides: Vec<String> = Vec::new();
    for item in req.side_artifacts {
        if item.trim().is_empty() {
            continue;
        }
        let side = norm_relpath(item)?;
        if side != artifact && !sides.contains(&side) {
            sides.push(side);
        }
    }
    let raw_id = format!("{seat}|{artifact}|{}|{}", scope.as_deref().unwrap_or(""), req.claim);
    let id: String = sha1_hex(raw_id.as_bytes()).chars().take(12).collect();
    let row = json!({
        "kind": "open",
        "id": id,
        "obligation_kind": KIND,
        "anchor": ANCHOR,
        "claimer": seat,
        "artifact": artifact,
        "scope": scope,
        "side_artifacts": sides,
        "claim": req.claim.trim(),
        "correction": req.correction.trim(),
        "opened_by": "store-miss",
        "at": now,
    });
    append_row(state_root, &row)?;
    Ok(row)
}

fn append_row(state_root: &Path, row: &Value) -> Result<(), String> {
    let path = ledger_path(state_root);
    let dir = path.parent().ok_or_else(|| "retro-complete ledger has no parent directory".to_string())?;
    fs::create_dir_all(dir)
        .map_err(|e| format!("cannot create the retro-complete ledger directory at {}: {e}", dir.display()))?;
    let mut line = fleetd_infra::json::encode(row)
        .map_err(|e| format!("retro-complete row could not be encoded: {e}"))?;
    line.push(b'\n');
    if line.len() > 64 * 1024 {
        return Err("retro-complete row is over the 64 KiB ledger cap".to_string());
    }
    let lock_path = PathBuf::from(format!("{}.lock", path.display()));
    let _guard = LockGuard::exclusive_until(&lock_path, Instant::now() + LOCK_WAIT, LOCK_POLL)
        .map_err(|e| format!("retro-complete ledger lock at {}: {e}", lock_path.display()))?;
    let mut options = OpenOptions::new();
    options.append(true).create(true).mode(0o600);
    let mut file = open_no_follow(&path, &mut options, false)
        .map_err(|e| format!("retro-complete ledger open at {}: {e}", path.display()))?;
    let meta = file.metadata().map_err(|e| format!("retro-complete ledger stat at {}: {e}", path.display()))?;
    if !meta.is_file() || meta.nlink() != 1 || meta.uid() != fleetd_infra::peer::effective_uid() {
        return Err(format!("retro-complete ledger at {} is not a private regular file owned by this user", path.display()));
    }
    file.write_all(&line).map_err(|e| format!("retro-complete ledger write at {}: {e}", path.display()))?;
    file.sync_data().map_err(|e| format!("retro-complete ledger fsync at {}: {e}", path.display()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::symlink;

    #[test]
    fn norm_relpath_and_symlink_ledger_refusal() {
        assert_eq!(norm_relpath(r"./docs\a/../plan.md").unwrap(), "docs/plan.md");
        assert!(norm_relpath("../escape.md").is_err());
        assert!(norm_relpath("/abs.md").is_err());

        let root = std::env::temp_dir().join(format!("g5-miss-ledger-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(root.join(".state")).unwrap();
        let target = root.join("target.jsonl");
        fs::write(&target, "").unwrap();
        symlink(&target, ledger_path(&root)).unwrap();
        let req = OpenRequest { claimer: "amber", artifact: "docs/a.md", scope: None, claim: "done", correction: "fix", side_artifacts: &[] };
        assert!(open_obligation(&root, &req, 1.0).unwrap_err().contains("retro-complete ledger open"));
        let _ = fs::remove_dir_all(&root);
    }
}
