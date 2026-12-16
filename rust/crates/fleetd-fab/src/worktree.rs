//! Worktree broker (`peek`, `clone`, `gc`, `reap`, `install_guard`) backed by
//! flock-protected `.claims.json`.

use crate::{now_ms, ErrorCode, FabError};
use fleetd_infra::fs::{read_regular, replace_atomic, LockGuard, ReplaceOptions};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::collections::BTreeMap;
use std::fs;
use std::io::ErrorKind;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct WorktreeClaim {
    pub slot: String,
    pub project: String,
    pub repo: String,
    pub owner: String,
    pub path: String,
    pub claimed_ms: u64,
    pub ttl_ms: u64,
    pub guard_installed: bool,
    #[serde(flatten, default)]
    pub extra: BTreeMap<String, Value>,
}

#[derive(Debug, Default, Serialize, Deserialize)]
struct ClaimsDoc {
    claims: BTreeMap<String, WorktreeClaim>,
    #[serde(flatten, default)]
    extra: BTreeMap<String, Value>,
}

pub struct WorktreeBroker {
    root_dir: PathBuf,
    claims_path: PathBuf,
    lock_path: PathBuf,
    lock_wait: Duration,
    lock_poll: Duration,
    file_mode: u32,
}

impl WorktreeBroker {
    pub fn new(
        root_dir: PathBuf,
        claims_path: PathBuf,
        lock_wait: Duration,
        lock_poll: Duration,
        file_mode: u32,
    ) -> Result<Self, FabError> {
        fs::create_dir_all(&root_dir)?;
        if let Some(parent) = claims_path.parent() {
            fs::create_dir_all(parent)?;
        }
        let lock_path = claims_path.with_extension("json.lock");
        Ok(Self {
            root_dir,
            claims_path,
            lock_path,
            lock_wait,
            lock_poll,
            file_mode,
        })
    }

    fn with_claims_lock<F, T>(&self, f: F) -> Result<T, FabError>
    where
        F: FnOnce(&mut ClaimsDoc) -> Result<(T, bool), FabError>,
    {
        let _lock = LockGuard::exclusive_until(
            &self.lock_path,
            Instant::now() + self.lock_wait,
            self.lock_poll,
        )
        .map_err(|err| match err.kind() {
            ErrorKind::WouldBlock | ErrorKind::TimedOut => FabError::new(
                ErrorCode::Locked,
                format!(
                    "worktree claims lock '{}' busy: {err}",
                    self.lock_path.display()
                ),
            ),
            _ => FabError::from(err),
        })?;

        let mut doc = match read_regular(&self.claims_path) {
            Ok(raw) => serde_json::from_slice::<ClaimsDoc>(&raw)
                .map_err(|err| FabError::internal(format!("claims parse: {err}")))?,
            Err(err) if err.kind() == ErrorKind::NotFound => ClaimsDoc::default(),
            Err(err) => return Err(FabError::from(err)),
        };

        let (res, dirty) = f(&mut doc)?;
        if dirty {
            let bytes = serde_json::to_vec(&doc)?;
            replace_atomic(
                &self.claims_path,
                &bytes,
                ReplaceOptions {
                    mode: self.file_mode,
                },
            )
            .map_err(|err| FabError::internal(format!("claims replace: {err}")))?;
        }
        Ok(res)
    }

    pub fn peek(&self) -> Result<Value, FabError> {
        self.with_claims_lock(|doc| {
            Ok((
                json!({
                    "claims_path": self.claims_path.to_string_lossy(),
                    "claims": doc.claims.values().collect::<Vec<_>>(),
                }),
                false,
            ))
        })
    }

    pub fn clone_slot(
        &self,
        slot: &str,
        project: &str,
        repo: &str,
        owner: &str,
        ttl_ms: u64,
    ) -> Result<Value, FabError> {
        let slot = crate::path_segment(slot)?;
        self.with_claims_lock(|doc| {
            if let Some(existing) = doc.claims.get(slot) {
                if existing.owner != owner
                    && existing.claimed_ms.saturating_add(existing.ttl_ms) > now_ms()
                {
                    return Err(FabError::conflict(format!(
                        "worktree slot '{slot}' is already claimed by '{}'",
                        existing.owner
                    )));
                }
            }
            let slot_dir = crate::confined_child_path(&self.root_dir, slot)?;
            fs::create_dir_all(&slot_dir)?;
            let claim = WorktreeClaim {
                slot: slot.to_owned(),
                project: project.to_owned(),
                repo: repo.to_owned(),
                owner: owner.to_owned(),
                path: slot_dir.to_string_lossy().into_owned(),
                claimed_ms: now_ms(),
                ttl_ms,
                guard_installed: false,
                extra: BTreeMap::new(),
            };
            doc.claims.insert(slot.to_owned(), claim.clone());
            Ok((json!({ "claim": claim }), true))
        })
    }

    pub fn install_guard(&self, slot: &str) -> Result<Value, FabError> {
        let slot = crate::path_segment(slot)?;
        self.with_claims_lock(|doc| {
            let claim = doc
                .claims
                .get_mut(slot)
                .ok_or_else(|| FabError::not_found(format!("worktree slot '{slot}' not found")))?;
            let safe_dir = crate::confined_existing_path(&self.root_dir, Path::new(&claim.path))
                .ok_or_else(|| {
                    FabError::bad_request(format!(
                        "worktree slot '{slot}' path escapes worktree root"
                    ))
                })?;
            // Replace the final entry without following it. As with other
            // path-based replacements, the parent and ancestors must stay stable.
            let guard_file = safe_dir.join(".fab-guard");
            replace_atomic(
                &guard_file,
                b"guarded\n",
                ReplaceOptions {
                    mode: self.file_mode,
                },
            )
            .map_err(|err| FabError::internal(format!("guard marker replace: {err}")))?;
            claim.guard_installed = true;
            Ok((json!({ "slot": slot, "guard_installed": true }), true))
        })
    }

    pub fn reap(&self) -> Result<Value, FabError> {
        let now = now_ms();
        self.with_claims_lock(|doc| {
            let expired: Vec<String> = doc
                .claims
                .iter()
                .filter(|(_, c)| c.claimed_ms.saturating_add(c.ttl_ms) <= now)
                .map(|(k, _)| k.clone())
                .collect();
            for slot in &expired {
                if let Some(c) = doc.claims.remove(slot) {
                    if let Some(safe_path) =
                        crate::confined_existing_path(&self.root_dir, Path::new(&c.path))
                    {
                        let _ = fs::remove_dir_all(safe_path);
                    }
                }
            }
            Ok((json!({ "reaped": expired }), !expired.is_empty()))
        })
    }

    pub fn gc(&self) -> Result<Value, FabError> {
        self.with_claims_lock(|doc| {
            let mut removed = Vec::new();
            if let Ok(entries) = fs::read_dir(&self.root_dir) {
                for entry in entries.flatten() {
                    let name = entry.file_name().to_string_lossy().into_owned();
                    if !doc.claims.contains_key(&name) {
                        if let Some(safe_path) =
                            crate::confined_existing_path(&self.root_dir, &entry.path())
                        {
                            let _ = fs::remove_dir_all(safe_path);
                            removed.push(name);
                        }
                    }
                }
            }
            Ok((json!({ "removed_unclaimed": removed }), false))
        })
    }
}

#[cfg(test)]
mod failopen_read_tests {
    use super::*;
    use std::os::unix::fs::symlink;
    use std::time::{SystemTime, UNIX_EPOCH};

    fn scratch(label: &str) -> PathBuf {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        let dir = std::env::temp_dir().join(format!(
            "fo-fab-wt-{label}-{}-{nanos}",
            std::process::id()
        ));
        fs::create_dir_all(&dir).expect("mkdir tmp");
        dir
    }

    #[test]
    fn broker_refuses_symlinked_dangling_and_corrupt_claims() {
        let dir = scratch("claims");
        let worktrees = dir.join("worktrees");

        // 1. Symlinked claims file to a valid JSON doc must be refused, never followed.
        let real_claims = dir.join("real-claims.json");
        fs::write(&real_claims, json!({"claims": {}}).to_string()).expect("write real claims");
        let linked_claims = dir.join("linked.claims.json");
        symlink(real_claims, &linked_claims).expect("symlink claims");
        let broker_link = WorktreeBroker::new(
            worktrees.clone(),
            linked_claims,
            Duration::from_secs(1),
            Duration::from_millis(10),
            0o600,
        )
        .expect("broker link");
        let err = broker_link
            .peek()
            .expect_err("WorktreeBroker::peek must refuse symlinked claims file");
        assert_eq!(err.code, ErrorCode::Internal);

        // 2. Dangling symlink at claims file must be refused, never silently treated as empty.
        let dangling_claims = dir.join("dangling.claims.json");
        symlink(dir.join("absent-claims.json"), &dangling_claims).expect("symlink dangling");
        let broker_dangling = WorktreeBroker::new(
            worktrees.clone(),
            dangling_claims,
            Duration::from_secs(1),
            Duration::from_millis(10),
            0o600,
        )
        .expect("broker dangling");
        let err = broker_dangling
            .peek()
            .expect_err("WorktreeBroker::peek must refuse dangling symlink at claims file");
        assert_eq!(err.code, ErrorCode::Internal);

        // 3. Corrupt claims JSON must fail closed instead of silently returning empty claims.
        let corrupt_claims = dir.join("corrupt.claims.json");
        fs::write(&corrupt_claims, b"{corrupt json").expect("write corrupt claims");
        let broker_corrupt = WorktreeBroker::new(
            worktrees.clone(),
            corrupt_claims,
            Duration::from_secs(1),
            Duration::from_millis(10),
            0o600,
        )
        .expect("broker corrupt");
        let err = broker_corrupt
            .peek()
            .expect_err("WorktreeBroker::peek must refuse corrupt claims JSON");
        assert_eq!(err.code, ErrorCode::Internal);

        // 4. Positive control: absent claims file succeeds empty, and cloned claim persists and reads back.
        let good_claims = dir.join("good.claims.json");
        let broker_good = WorktreeBroker::new(
            worktrees,
            good_claims,
            Duration::from_secs(1),
            Duration::from_millis(10),
            0o600,
        )
        .expect("broker good");
        let empty = broker_good.peek().expect("absent claims must succeed empty");
        assert_eq!(empty["claims"], json!([]));
        broker_good
            .clone_slot("slot-a", "proj", "repo", "seat-a", 60_000)
            .expect("clone_slot");
        let populated = broker_good.peek().expect("regular claims must read back");
        assert_eq!(populated["claims"].as_array().map(Vec::len), Some(1));

        let _ = fs::remove_dir_all(dir);
    }
}
