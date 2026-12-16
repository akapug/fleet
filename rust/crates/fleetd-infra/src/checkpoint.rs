//! Private atomic fold checkpoints, the ONE port of gen3 `fleetd/foldcheckpoint.py` (the checkpointed-fold resume half of
//! gen3 `2f130bd5725e`): a fold's checkpoint is its per-ledger cursors beside a payload of plain data, written atomically
//! and private. Duty 8's task union (`fleetd-tasks` union.rs) and duty 10's transcript cost fold (`fleetd-planner`
//! agentcost.rs) both read and write it here; until 12-07 each crate held its own port (64f296e7e here, d00c9513c in
//! fleetd-tasks), and this file is their union.
//!
//! The file is gen3's shape: one JSON header line (`format`, `stamp`, `written`, `cursors`, `payload_bytes`,
//! `payload_sha256`), then the payload bytes, stored mode 0600 by one atomic replace (gen3's temp file + fsync + rename +
//! directory fsync is [`replace_atomic`]). [`load`] holds gen3 `load`'s checks: a private regular file of this user (one
//! name, no group or other bits), opened without following a link; the format word; the header line under 1 MiB; the
//! payload's length and sha256; and every cursor its fields. So a torn or altered checkpoint is a refold, never a state.
//! A header gen3's `Draft` padded with spaces to its reserved slot reads the same (trailing whitespace is JSON's).
//! Every writer's file loads in every reader: a checkpoint with no ledgers of its own carries `"cursors": []`.
//! gen3's unchanged-save skip (`within_tail`, `mark`, `still_written`) is the saver's policy, not the file's: its one
//! gen5 caller, the task union's `save_checkpoint`, holds it (fleetd-tasks union.rs).
//!
//! The prefix proof itself is not here: gen3's `prove`/`prove_verified`/`PrefixTap` read the ledger to hash its prefix,
//! and gen5's `fleetd_tasks::ledger::Ledger::resume` proves the checkpoint's prefix from the bytes the cold verification
//! already read. Not ported (named, not silently dropped): gen3's `code_stamp`/`_parse` machinery (a stamp names the code
//! that wrote the checkpoint and is recorded, never judged at load, so the caller passes a plain stamp word); `Draft`'s
//! chunked payload stream (every gen5 payload is built in memory, so [`save`] writes header and payload in one replace);
//! `Warmup`'s settle/GC machinery, which is CPython-specific.

use crate::crypto::sha256_hex;
use crate::fs::{create_private_dirs, open_no_follow, reap_scratch, replace_atomic, ReplaceOptions};
use crate::peer::effective_uid;
use serde_json::{json, Map, Value};
use std::fs::OpenOptions;
use std::io::{BufRead, BufReader, Read};
use std::os::unix::fs::MetadataExt;
use std::path::Path;
use std::time::{SystemTime, UNIX_EPOCH};

/// gen3 foldcheckpoint.FORMAT: the only header format read.
const FORMAT: u64 = 1;
/// gen3 reads the header line capped at `1 << 20`.
const MAX_HEADER_BYTES: u64 = 1 << 20;

/// gen3 foldcheckpoint.cursor: a ledger's cursor, the file's identity when it was folded (gen3 `identity`: device, inode,
/// size, mtime_ns, ctime_ns), the byte offset folded to, and the sha256 of those bytes as they were folded. `sha256` is
/// `None` for a cursor that carries no digest (gen3 writes the key only when it has one).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Cursor {
    pub path: String,
    pub identity: Vec<i64>,
    pub offset: u64,
    pub sha256: Option<String>,
}

impl Cursor {
    /// The header's form of the cursor: gen3's dict, `sha256` only when it has one.
    fn to_value(&self) -> Value {
        let mut m = Map::new();
        m.insert("path".into(), Value::from(self.path.as_str()));
        m.insert("identity".into(), Value::from(self.identity.clone()));
        m.insert("offset".into(), Value::from(self.offset));
        if let Some(sha) = &self.sha256 {
            m.insert("sha256".into(), Value::from(sha.as_str()));
        }
        Value::Object(m)
    }

    /// A header cursor read back: `path` a string, `identity` integers, `offset` a non-negative integer, `sha256` a
    /// string, absent or null. Other keys are ignored, as gen3's dict reads ignore them. None when a field is not its kind.
    fn from_value(v: &Value) -> Option<Cursor> {
        let o = v.as_object()?;
        let identity = o.get("identity")?.as_array()?.iter().map(Value::as_i64).collect::<Option<Vec<_>>>()?;
        let sha256 = match o.get("sha256") {
            None | Some(Value::Null) => None,
            Some(s) => Some(s.as_str()?.to_owned()),
        };
        Some(Cursor { path: o.get("path")?.as_str()?.to_owned(), identity, offset: o.get("offset")?.as_u64()?, sha256 })
    }
}

/// What [`load`] answers: the header's cursors and the payload bytes, sha256-verified.
#[derive(Clone, Debug)]
pub struct Checkpoint {
    pub cursors: Vec<Cursor>,
    pub payload: Vec<u8>,
}

/// gen3 foldcheckpoint.save: the header line (`stamp` names the writer; `cursors` may be empty) then the payload, written
/// atomically as a private (0600) file, its parent directories made if missing. -> bytes written.
pub fn save(path: &Path, stamp: &str, cursors: &[Cursor], payload: &[u8]) -> Result<usize, String> {
    if let Some(parent) = path.parent().filter(|p| !p.as_os_str().is_empty()) {
        create_private_dirs(parent).map_err(|e| format!("checkpoint dir: {e}"))?;
    }
    let _ = reap_scratch(path);
    let written = SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_secs_f64()).unwrap_or(0.0);
    let header = json!({
        "format": FORMAT,
        "stamp": stamp,
        "written": written,
        "cursors": cursors.iter().map(Cursor::to_value).collect::<Vec<_>>(),
        "payload_bytes": payload.len(),
        "payload_sha256": sha256_hex(payload),
    });
    let mut bytes = serde_json::to_vec(&header).map_err(|e| format!("checkpoint header: {e}"))?;
    bytes.push(b'\n');
    bytes.extend_from_slice(payload);
    replace_atomic(path, &bytes, ReplaceOptions { mode: 0o600 }).map_err(|e| format!("checkpoint write: {e}"))?;
    Ok(bytes.len())
}

/// gen3 foldcheckpoint.load: the cursors and the verified payload, or why the checkpoint cannot stand. An absent file is
/// "no checkpoint", a broken or altered one its reason; either way the caller refolds whole, never resumes a state.
pub fn load(path: &Path) -> Result<Checkpoint, String> {
    let file = match open_no_follow(path, OpenOptions::new().read(true), true) {
        Ok(f) => f,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Err("no checkpoint".into()),
        Err(e) => return Err(format!("the checkpoint does not open: {e}")),
    };
    // gen3 `_private`: a regular file, one name, this user, no group or other bits.
    let meta = file.metadata().map_err(|e| format!("the checkpoint does not read: {e}"))?;
    if !(meta.is_file() && meta.nlink() == 1 && meta.uid() == effective_uid() && meta.mode() & 0o077 == 0) {
        return Err("the checkpoint is not a private regular file of this user".into());
    }
    let mut reader = BufReader::new(file);
    let mut head = Vec::new();
    reader
        .by_ref()
        .take(MAX_HEADER_BYTES + 1)
        .read_until(b'\n', &mut head)
        .map_err(|e| format!("the checkpoint does not read: {e}"))?;
    if head.len() as u64 > MAX_HEADER_BYTES || !head.ends_with(b"\n") {
        return Err("the checkpoint does not read: the header line is missing or over 1 MiB".into());
    }
    let header: Value =
        crate::json::decode_strict(&head[..head.len() - 1]).map_err(|e| format!("the checkpoint does not read: {e}"))?;
    let obj = header.as_object().ok_or("the checkpoint is another format")?;
    if obj.get("format").and_then(Value::as_u64) != Some(FORMAT) {
        return Err("the checkpoint is another format".into());
    }
    let size = obj.get("payload_bytes").and_then(Value::as_u64).ok_or("the checkpoint names no payload size")?;
    let want = obj.get("payload_sha256").and_then(Value::as_str).ok_or("the checkpoint names no payload sha256")?;
    if meta.len().checked_sub(head.len() as u64) != Some(size) {
        return Err("the checkpoint's payload is torn or altered".into());
    }
    let mut payload = Vec::new();
    reader
        .by_ref()
        .take(size.saturating_add(1))
        .read_to_end(&mut payload)
        .map_err(|e| format!("the checkpoint does not read: {e}"))?;
    if payload.len() as u64 != size || sha256_hex(&payload) != want {
        return Err("the checkpoint's payload is torn or altered".into());
    }
    let cursors = obj
        .get("cursors")
        .and_then(Value::as_array)
        .ok_or("the checkpoint names no cursors")?
        .iter()
        .map(Cursor::from_value)
        .collect::<Option<Vec<_>>>()
        .ok_or("the checkpoint names a cursor that is not its fields")?;
    Ok(Checkpoint { cursors, payload })
}

#[cfg(test)]
mod hardening_w3_tests {
    use super::*;
    use crate::crypto::{hex_encode, random_bytes};
    use std::fs::{self, Permissions};
    use std::os::unix::fs::PermissionsExt;
    use std::path::PathBuf;

    struct Scratch(PathBuf);

    impl Scratch {
        fn new() -> Self {
            let suffix = hex_encode(&random_bytes::<16>().unwrap());
            let dir = std::env::temp_dir().join(format!("fleet-infra-w3-ckpt-{suffix}"));
            fs::create_dir(&dir).unwrap();
            Self(dir)
        }
    }

    impl Drop for Scratch {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn load_rejects_duplicate_json_keys_and_save_creates_private_parent_dirs() {
        let scratch = Scratch::new();
        let payload = b"ok";
        let sha = sha256_hex(payload);
        let header = [
            "{\"format\":2,\"format\":1,\"cursors\":[],\"payload_bytes\":2,\"payload_sha256\":\"",
            &sha,
            "\"}\n",
        ]
        .concat();
        let mut raw = header.into_bytes();
        raw.extend_from_slice(payload);
        let dup = scratch.0.join("dup.ckpt");
        fs::write(&dup, &raw).unwrap();
        fs::set_permissions(&dup, Permissions::from_mode(0o600)).unwrap();
        let err = load(&dup).unwrap_err();
        assert!(err.contains("duplicate"), "expected duplicate error, got: {err}");

        let nested_dir = scratch.0.join("nested").join("priv");
        let saved = nested_dir.join("state.ckpt");
        save(&saved, "test", &[], payload).unwrap();
        let mode = fs::metadata(&nested_dir).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode & 0o077, 0, "expected private 0700 dir, got {mode:04o}");
    }
}
