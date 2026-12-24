//! Shared Codex pool eligibility policy file (`<global>/codex/eligibility-policy.json`)
//! bootstrap and validation.
//!
//! CLIProxyAPI fails closed on all Codex accounts (`auth_not_found`) whenever
//! `codex-pool-policy-path` points to a missing, unreadable, or malformed policy file.
//! Both `fleetd-store::proxyconfig` (before publishing a config naming the path) and
//! `fleetd-seats::proxy` (before starting a proxy whose config names the path) call
//! [`ensure_valid`] so the policy file exists, is private (`0o600`), is never a symlink,
//! and matches the exact schema expected by both `fleetd-planner::codexstore` and
//! `CLIProxyAPI` (`sdk/cliproxy/auth/codex_pool_policy.go`).

use crate::crypto::{hex_encode, random_bytes};
use crate::fs::{sync_dir, HeldDirectory};
use crate::json::{decode, decode_strict};
use serde_json::Value;
use std::collections::BTreeSet;
use std::ffi::OsStr;
use std::fs::Permissions;
use std::io::{self, Read as _, Write as _};
use std::os::unix::fs::{MetadataExt as _, PermissionsExt as _};
use std::path::{Component, Path, PathBuf};

pub const POLICY_FILENAME: &str = "eligibility-policy.json";
const STATE_FILENAME: &str = "state.json";
pub const POLICY_VERSION: i64 = 1;
const MAX_POLICY_BYTES: u64 = 4 << 20;
const MAX_STATE_BYTES: u64 = 16 << 20;

/// Empty-withdrawn v1 policy document matching both `fleetd-planner::codexstore` and
/// `CLIProxyAPI` `parseCodexPoolPolicy`.
pub const INITIAL_POLICY_JSON: &[u8] = b"{\"v\":1,\"revision\":0,\"updated_at\":0,\"withdrawn\":[]}\n";

/// Canonical policy file path beneath a fleet global directory.
pub fn policy_path(global_dir: &Path) -> PathBuf {
    global_dir.join("codex").join(POLICY_FILENAME)
}

/// Ensure `path` names a valid, private (`0o600`), non-symlinked Codex pool eligibility
/// policy file.
///
/// - If `path` already exists and is a valid private regular policy file, it is preserved
///   untouched.
/// - If `path` is absent (and sibling `state.json` is absent or has no active
///   `pool_decisions`), an initial empty-withdrawn policy file is written atomically
///   with mode `0o600` via `rename_noreplace` so a concurrent writer is never overwritten.
/// - If `path` or any ancestor is a symlink, or an existing file is corrupt, non-private,
///   hard-linked, or missing while `state.json` holds active `pool_decisions`, this fails
///   closed and writes nothing.
pub fn ensure_valid(path: &Path) -> Result<(), String> {
    if !path.is_absolute()
        || path.components().any(|c| matches!(c, Component::CurDir | Component::ParentDir))
    {
        return Err(format!(
            "codex pool policy path {} must be an absolute path without . or ..",
            path.display()
        ));
    }
    let parent = path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .ok_or_else(|| format!("codex pool policy path {} has no parent directory", path.display()))?;
    let leaf = path
        .file_name()
        .ok_or_else(|| format!("codex pool policy path {} has no file name", path.display()))?;

    let dir = open_or_create_private_parent(parent)?;
    if validate_existing(&dir, leaf, path)? {
        return Ok(());
    }
    ensure_no_active_pool_decisions(&dir, parent)?;

    let rand = random_bytes::<8>()
        .map_err(|e| format!("could not generate staging suffix for {}: {e}", path.display()))?;
    let tmp_name = format!(".eligibility-policy.tmp.{}", hex_encode(&rand));
    let tmp_os = OsStr::new(&tmp_name);
    let write_res = (|| -> io::Result<()> {
        let mut tmp = dir.create_new_file_child(tmp_os)?;
        tmp.set_permissions(Permissions::from_mode(0o600))?;
        tmp.write_all(INITIAL_POLICY_JSON)?;
        tmp.sync_all()?;
        Ok(())
    })();
    if let Err(err) = write_res {
        let _ = dir.unlink_child(tmp_os, false);
        return Err(format!("could not stage initial codex pool policy {}: {err}", path.display()));
    }
    match dir.rename_child_noreplace(tmp_os, &dir, leaf) {
        Ok(()) => {
            sync_dir(parent).map_err(|e| {
                format!("initial codex pool policy {} written but parent sync failed: {e}", path.display())
            })?;
            Ok(())
        }
        Err(err) if err.kind() == io::ErrorKind::AlreadyExists => {
            let _ = dir.unlink_child(tmp_os, false);
            if validate_existing(&dir, leaf, path)? {
                Ok(())
            } else {
                Err(format!("codex pool policy {} vanished during concurrent initialization", path.display()))
            }
        }
        Err(err) => {
            let _ = dir.unlink_child(tmp_os, false);
            Err(format!("could not publish initial codex pool policy {}: {err}", path.display()))
        }
    }
}

fn open_or_create_private_parent(parent: &Path) -> Result<HeldDirectory, String> {
    match HeldDirectory::open(parent) {
        Ok(dir) => Ok(dir),
        Err(err) if err.kind() == io::ErrorKind::NotFound => {
            let grandparent = parent.parent().ok_or_else(|| {
                format!("codex pool policy directory {} has no parent", parent.display())
            })?;
            let dir_name = parent.file_name().ok_or_else(|| {
                format!("codex pool policy directory {} has no name", parent.display())
            })?;
            let gp = HeldDirectory::open(grandparent).map_err(|e| {
                format!(
                    "codex pool policy ancestor {} is not safely accessible: {e}",
                    grandparent.display()
                )
            })?;
            match gp.create_fresh_dir_child(dir_name, 0o700) {
                Ok(dir) => {
                    let _ = sync_dir(grandparent);
                    Ok(dir)
                }
                Err(e) if e.kind() == io::ErrorKind::AlreadyExists => gp.open_dir_child(dir_name).map_err(|oe| {
                    format!("codex pool policy directory {} is not safely accessible: {oe}", parent.display())
                }),
                Err(e) => Err(format!(
                    "could not create private codex pool policy directory {}: {e}",
                    parent.display()
                )),
            }
        }
        Err(err) => Err(format!(
            "codex pool policy directory {} is not safely accessible: {err}",
            parent.display()
        )),
    }
}

fn read_private_child(
    dir: &HeldDirectory,
    name: &OsStr,
    label: &str,
    path: &Path,
    max_bytes: u64,
) -> Result<Option<Vec<u8>>, String> {
    let file = match dir.open_read(name) {
        Ok(f) => f,
        Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(err) => return Err(format!("{label} {} is not a safe private regular file: {err}", path.display())),
    };
    let meta = file
        .metadata()
        .map_err(|e| format!("could not stat {label} {}: {e}", path.display()))?;
    if !meta.is_file() || meta.nlink() != 1 || (meta.mode() & 0o077) != 0 {
        return Err(format!(
            "{label} {} is not a private regular file (mode {:04o}, nlink {})",
            path.display(),
            meta.mode() & 0o7777,
            meta.nlink()
        ));
    }
    let mut raw = Vec::new();
    file.take(max_bytes + 1)
        .read_to_end(&mut raw)
        .map_err(|e| format!("{label} {} could not be read: {e}", path.display()))?;
    if raw.len() as u64 > max_bytes {
        return Err(format!("{label} {} exceeds maximum size", path.display()));
    }
    Ok(Some(raw))
}

fn validate_existing(dir: &HeldDirectory, leaf: &OsStr, path: &Path) -> Result<bool, String> {
    let Some(raw) = read_private_child(dir, leaf, "codex pool policy", path, MAX_POLICY_BYTES)? else {
        return Ok(false);
    };
    validate_policy_bytes(&raw, path)?;
    Ok(true)
}

fn validate_policy_bytes(raw: &[u8], path: &Path) -> Result<(), String> {
    let val = decode_strict(raw)
        .map_err(|_| format!("codex pool policy {} could not be parsed as strict JSON", path.display()))?;
    let Some(obj) = val.as_object().filter(|o| o.len() == 4) else {
        return Err(format!("codex pool policy {} has invalid schema shape", path.display()));
    };
    let (Some(v), Some(rev), Some(updated), Some(arr)) = (
        obj.get("v").and_then(Value::as_i64),
        obj.get("revision").and_then(Value::as_i64),
        obj.get("updated_at").and_then(|x| x.as_f64().filter(|n| !x.is_boolean() && n.is_finite() && *n >= 0.0)),
        obj.get("withdrawn").and_then(Value::as_array),
    ) else {
        return Err(format!("codex pool policy {} has invalid schema fields", path.display()));
    };
    if v != POLICY_VERSION || rev < 0 || !updated.is_finite() || updated < 0.0 {
        return Err(format!("codex pool policy {} has unsupported version or revision", path.display()));
    }
    let mut seen = BTreeSet::new();
    for item in arr {
        let Some(row) = item.as_object().filter(|r| r.len() == 2) else {
            return Err(format!("codex pool policy {} has invalid withdrawn entry", path.display()));
        };
        let (Some(acct), Some(user)) = (
            row.get("account_id").and_then(Value::as_str),
            row.get("user_id").and_then(Value::as_str),
        ) else {
            return Err(format!("codex pool policy {} has invalid withdrawn entry", path.display()));
        };
        if acct.is_empty() || acct != acct.trim() || user.is_empty() || user != user.trim() {
            return Err(format!("codex pool policy {} has empty or whitespace-padded withdrawn entry", path.display()));
        }
        if !seen.insert((acct, user)) {
            return Err(format!("codex pool policy {} has duplicate withdrawn entry", path.display()));
        }
    }
    Ok(())
}

/// Match `fleetd-planner::codexstore`: refuse to synthesize an empty policy file if sibling
/// `state.json` exists with active `pool_decisions` (or cannot be safely read).
fn ensure_no_active_pool_decisions(dir: &HeldDirectory, parent: &Path) -> Result<(), String> {
    let state_path = parent.join(STATE_FILENAME);
    let Some(raw) = read_private_child(dir, OsStr::new(STATE_FILENAME), "codex store state", &state_path, MAX_STATE_BYTES)? else {
        return Ok(());
    };
    let doc: Value = decode(&raw)
        .map_err(|_| format!("codex store state {} is corrupt while policy is missing", state_path.display()))?;
    let Some(obj) = doc.as_object() else {
        return Err(format!("codex store state {} is not a JSON object", state_path.display()));
    };
    if let Some(decisions) = obj.get("pool_decisions") {
        if !decisions.as_array().is_some_and(Vec::is_empty) {
            return Err(format!(
                "codex eligibility policy is missing for active pool decisions in {}",
                state_path.display()
            ));
        }
    }
    Ok(())
}
