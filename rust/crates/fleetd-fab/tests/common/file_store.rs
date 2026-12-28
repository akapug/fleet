//! `FileStore`: the JSON snapshot `FabStore` the tests run a `FabService` on (exclusive flock, writer epoch fence, atomic JSON, audit JSONL).

use fleetd_fab::probe::NodeProber;
use fleetd_fab::store::{AuditEntry, FabStore, StoreSnapshot, ZERO_HASH};
use fleetd_fab::{
    now_ms, ErrorCode, FabConfig, FabError, FabService, DEFAULT_LOCK_FILE_NAME, DEFAULT_STATE_FILE_NAME,
};
use fleetd_infra::crypto::{hex_encode, random_bytes};
use fleetd_infra::fs::{open_no_follow, read_regular, replace_unsynced, LockGuard, ReplaceOptions};
use std::collections::BTreeMap;
use std::fs::{self, File, OpenOptions};
use std::io::ErrorKind;
use std::io::{BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
use std::sync::Arc;

/// The audit chain a `FileStore` appends beside its state.json.
pub const DEFAULT_AUDIT_FILE_NAME: &str = "audit_outbox.jsonl";

/// Only for single-service fixtures that never reopen state or inspect the audit trail.
pub struct Quiet(pub FileStore);

impl FabStore for Quiet {
    fn writer_epoch(&self) -> u64 { self.0.writer_epoch() }
    fn writer_instance(&self) -> &str { self.0.writer_instance() }
    fn snapshot(&self) -> &StoreSnapshot { self.0.snapshot() }
    fn snapshot_mut(&mut self) -> &mut StoreSnapshot { self.0.snapshot_mut() }
    fn commit(&mut self) -> Result<(), FabError> { Ok(()) }
    fn append_audit(&mut self, actor: &str, op: &str, hash: &str) -> Result<AuditEntry, FabError> {
        let seq = self.0.snapshot().audit_seq + 1;
        self.0.snapshot_mut().audit_seq = seq;
        Ok(AuditEntry { seq, ts_ms: fleetd_fab::now_ms(), actor: actor.into(), op: op.into(), payload_hash: hash.into(), prev_hash: String::new(), entry_hash: String::new(), extra: BTreeMap::new() })
    }
    fn verify_audit_chain(&self) -> Result<u64, FabError> { Ok(0) }
}

pub fn transient(config: FabConfig) -> Result<FabService, FabError> {
    let store = Quiet(FileStore::open(&config)?);
    FabService::with_store(config, Box::new(store))
}

/// A `FabService` on a `FileStore` under `config.data_dir`, with the production executor and Duty 4 land bridge.
pub fn init(config: FabConfig) -> Result<FabService, FabError> {
    let store = FileStore::open(&config)?;
    FabService::with_store(config, Box::new(store))
}

/// A `FabService` on a `FileStore` with a custom `NodeProber` (a remote or test prober).
pub fn with_prober(config: FabConfig, prober: Arc<dyn NodeProber>) -> Result<FabService, FabError> {
    let store = FileStore::open(&config)?;
    let executor = FabService::default_executor(&config, store.snapshot());
    FabService::with_executor_and_prober(config, Box::new(store), executor, prober)
}

pub struct FileStore {
    _lock: LockGuard,
    file_mode: u32,
    state_path: PathBuf,
    audit_path: PathBuf,
    held_epoch: u64,
    held_instance: String,
    snapshot: StoreSnapshot,
}

impl FileStore {
    /// Open or initialize a `FileStore` under `config.data_dir`.
    /// Acquires an exclusive `fabd.lock` flock and bumps `writer_epoch` atomically.
    pub fn open(config: &FabConfig) -> Result<Self, FabError> {
        fs::create_dir_all(&config.data_dir)?;
        let lock_path = config.data_dir.join(DEFAULT_LOCK_FILE_NAME);
        let lock = LockGuard::try_exclusive(&lock_path).map_err(|err| {
            if err.kind() == ErrorKind::WouldBlock {
                FabError::new(
                    ErrorCode::Locked,
                    format!(
                        "exclusive lock '{}' is already held by another writer",
                        lock_path.display()
                    ),
                )
            } else {
                FabError::from(err)
            }
        })?;

        let state_path = config.data_dir.join(DEFAULT_STATE_FILE_NAME);
        let audit_path = config.data_dir.join(DEFAULT_AUDIT_FILE_NAME);
        let instance_bytes = random_bytes::<8>()?;
        let held_instance = format!("fabd-{}", hex_encode(&instance_bytes));

        let mut snapshot = match fs::symlink_metadata(&state_path) {
            Ok(_) => {
                let raw = read_regular(&state_path)?;
                serde_json::from_slice::<StoreSnapshot>(&raw)?
            }
            Err(e) if e.kind() == ErrorKind::NotFound => {
                StoreSnapshot::new(&config.domain_id, 0, held_instance.clone())
            }
            Err(e) => return Err(e.into()),
        };

        let held_epoch = snapshot.writer_epoch.saturating_add(1);
        snapshot.writer_epoch = held_epoch;
        snapshot.writer_instance = held_instance.clone();

        let store = Self {
            _lock: lock,
            file_mode: config.state_file_mode,
            state_path,
            audit_path,
            held_epoch,
            held_instance,
            snapshot,
        };
        store.write_snapshot_atomic()?;
        Ok(store)
    }

    /// Check the on-disk writer epoch/instance before mutating, fencing out stale writers.
    pub fn check_writer_fence(&self) -> Result<(), FabError> {
        let raw = match read_regular(&self.state_path) {
            Ok(raw) => raw,
            Err(e) if e.kind() == ErrorKind::NotFound => return Ok(()),
            Err(e) => return Err(e.into()),
        };
        let disk: StoreSnapshot = serde_json::from_slice(&raw)?;
        if disk.writer_epoch != self.held_epoch || disk.writer_instance != self.held_instance {
            return Err(FabError::writer_fenced(self.held_epoch, disk.writer_epoch));
        }
        Ok(())
    }

    fn write_snapshot_atomic(&self) -> Result<(), FabError> {
        let bytes = serde_json::to_vec(&self.snapshot)?;
        replace_unsynced(
            &self.state_path,
            &bytes,
            ReplaceOptions {
                mode: self.file_mode,
            },
        )
        .map_err(|err| FabError::internal(format!("state.json replace: {err}")))
    }

    pub fn audit_path(&self) -> &Path {
        &self.audit_path
    }

    pub fn state_path(&self) -> &Path {
        &self.state_path
    }
}

impl FabStore for FileStore {
    fn writer_epoch(&self) -> u64 {
        self.held_epoch
    }

    fn writer_instance(&self) -> &str {
        &self.held_instance
    }

    fn snapshot(&self) -> &StoreSnapshot {
        &self.snapshot
    }

    fn snapshot_mut(&mut self) -> &mut StoreSnapshot {
        &mut self.snapshot
    }

    fn commit(&mut self) -> Result<(), FabError> {
        self.check_writer_fence()?;
        self.write_snapshot_atomic()
    }

    fn append_audit(
        &mut self,
        actor: &str,
        op: &str,
        payload_hash: &str,
    ) -> Result<AuditEntry, FabError> {
        self.check_writer_fence()?;
        let seq = self.snapshot.audit_seq.saturating_add(1);
        let ts_ms = now_ms();
        let prev_hash = self.snapshot.audit_head_hash.clone();
        let entry_hash = AuditEntry::compute_hash(&prev_hash, seq, ts_ms, actor, op, payload_hash);
        let entry = AuditEntry {
            seq,
            ts_ms,
            actor: actor.to_owned(),
            op: op.to_owned(),
            payload_hash: payload_hash.to_owned(),
            prev_hash,
            entry_hash: entry_hash.clone(),
            extra: BTreeMap::new(),
        };

        let mut line = serde_json::to_vec(&entry)?;
        line.push(b'\n');
        let mut opts = OpenOptions::new();
        opts.create(true).append(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            // Audit outbox is append-only (unlike atomic-replaced snapshots), so owner must stay rw even if state_file_mode is read-only.
            opts.mode((self.file_mode & 0o644) | 0o600);
        }
        let mut file = open_no_follow(&self.audit_path, &mut opts, true)?;
        if !file.metadata()?.is_file() {
            return Err(FabError::from(std::io::Error::new(
                ErrorKind::InvalidInput,
                "audit_outbox is not a regular file",
            )));
        }
        file.write_all(&line)?;

        self.snapshot.audit_seq = seq;
        self.snapshot.audit_head_hash = entry_hash;
        self.write_snapshot_atomic()?;
        Ok(entry)
    }

    fn verify_audit_chain(&self) -> Result<u64, FabError> {
        if !self.audit_path.exists() {
            if self.snapshot.audit_seq != 0 || self.snapshot.audit_head_hash != ZERO_HASH {
                return Err(FabError::internal(
                    "audit_outbox missing for non-empty chain",
                ));
            }
            return Ok(0);
        }
        let file = File::open(&self.audit_path)?;
        let reader = BufReader::new(file);
        let mut expected_prev = ZERO_HASH.to_owned();
        let mut expected_seq = 0u64;
        for line_res in reader.lines() {
            let line = line_res?;
            if line.trim().is_empty() {
                continue;
            }
            let entry: AuditEntry = serde_json::from_str(&line)?;
            expected_seq = expected_seq.saturating_add(1);
            if entry.seq != expected_seq {
                return Err(FabError::internal(format!(
                    "audit chain seq mismatch: expected {expected_seq}, got {}",
                    entry.seq
                )));
            }
            if entry.prev_hash != expected_prev {
                return Err(FabError::internal(format!(
                    "audit chain prev_hash mismatch at seq {}",
                    entry.seq
                )));
            }
            let recomputed = AuditEntry::compute_hash(
                &entry.prev_hash,
                entry.seq,
                entry.ts_ms,
                &entry.actor,
                &entry.op,
                &entry.payload_hash,
            );
            if entry.entry_hash != recomputed {
                return Err(FabError::internal(format!(
                    "audit chain tamper detected at seq {}",
                    entry.seq
                )));
            }
            expected_prev = entry.entry_hash;
        }
        if expected_seq != self.snapshot.audit_seq || expected_prev != self.snapshot.audit_head_hash
        {
            return Err(FabError::internal(
                "audit chain head does not match store snapshot",
            ));
        }
        Ok(expected_seq)
    }
}

#[cfg(test)]
mod persistence_audit11_teeth {
    use super::*;
    use std::os::unix::fs::symlink;

    fn scratch(label: &str) -> PathBuf {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        let dir = std::env::temp_dir().join(format!(
            "audit11-fab-store-{label}-{}-{nanos}",
            std::process::id()
        ));
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn append_audit_and_open_refuse_symlinked_persistence_files() {
        let dir = scratch("audit-symlink");
        let cfg = FabConfig::for_dir(&dir);
        let mut store = FileStore::open(&cfg).unwrap();
        let victim = dir.join("victim.txt");
        fs::write(&victim, b"SENTINEL").unwrap();
        symlink(&victim, store.audit_path()).unwrap();

        assert!(
            store.append_audit("root", "op", "00").is_err(),
            "append_audit must refuse symlinked audit_outbox.jsonl"
        );
        assert_eq!(fs::read_to_string(&victim).unwrap(), "SENTINEL");
        drop(store);

        let dir2 = scratch("state-symlink");
        let victim_state = dir2.join("victim-state.json");
        let cfg2 = FabConfig::for_dir(&dir2);
        let snap = StoreSnapshot::new(&cfg2.domain_id, 7, "other".into());
        fs::write(&victim_state, serde_json::to_vec(&snap).unwrap()).unwrap();
        symlink(&victim_state, dir2.join(DEFAULT_STATE_FILE_NAME)).unwrap();
        assert!(FileStore::open(&cfg2).is_err(), "FileStore::open must refuse symlinked state.json");
        let _ = fs::remove_dir_all(&dir);
        let _ = fs::remove_dir_all(&dir2);
    }

    #[test]
    fn append_audit_succeeds_across_consecutive_writes_with_readonly_state_file_mode() {
        use std::os::unix::fs::PermissionsExt;

        for readonly_mode in [0o400u32, 0o444u32] {
            let dir = scratch(&format!("readonly-{readonly_mode:03o}"));
            let mut cfg = FabConfig::for_dir(&dir);
            cfg.state_file_mode = readonly_mode;
            let mut store = FileStore::open(&cfg).unwrap();

            store
                .append_audit("root", "op.first", "11")
                .expect("first append_audit must succeed");
            store
                .append_audit("root", "op.second", "22")
                .expect("second append_audit must not fail with EACCES under read-only state_file_mode");
            assert_eq!(store.verify_audit_chain().unwrap(), 2);

            let state_mode = fs::metadata(store.state_path()).unwrap().permissions().mode() & 0o777;
            assert_eq!(state_mode, readonly_mode, "snapshot must keep configured state_file_mode");
            let audit_mode = fs::metadata(store.audit_path()).unwrap().permissions().mode() & 0o777;
            assert_eq!(
                audit_mode & 0o600,
                0o600,
                "audit_outbox.jsonl must remain owner-rw, got {audit_mode:04o}"
            );
            let _ = fs::remove_dir_all(&dir);
        }
    }
}
