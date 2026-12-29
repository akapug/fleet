
use crate::crypto::{hex_decode_lower, hex_encode, sha256_hex};
use crate::fs::{create_private_dirs, open_no_follow, reap_scratch, replace_atomic, ReplaceOptions};
use crate::peer::effective_uid;
use serde::{de::DeserializeOwned, Deserialize, Serialize};
use serde_json::{json, Map, Value};
use std::collections::HashMap;
use std::fs::OpenOptions;
use std::io::{BufRead, BufReader, Read, Seek, SeekFrom};
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::{SystemTime, UNIX_EPOCH};

const FORMAT: u64 = 1;
const MAX_HEADER_BYTES: u64 = 1 << 20;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Cursor {
    pub path: String,
    pub identity: Vec<i64>,
    pub offset: u64,
    pub sha256: Option<String>,
}

impl Cursor {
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

    /// A header cursor read back: `path` a string, `identity` integers, `offset` a non-negative integer, `sha256` a string, absent or null.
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

pub fn load(path: &Path) -> Result<Checkpoint, String> {
    load_of(path, None)
}

/// [`load`] of a checkpoint that `stamp` wrote. One of another stamp is refused by its header, its payload unread: a
/// checkpoint that cannot be used costs a page, not its size.
pub fn load_stamped(path: &Path, stamp: &str) -> Result<Checkpoint, String> {
    load_of(path, Some(stamp))
}

fn load_of(path: &Path, stamp: Option<&str>) -> Result<Checkpoint, String> {
    let file = match open_no_follow(path, OpenOptions::new().read(true), true) {
        Ok(f) => f,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Err("no checkpoint".into()),
        Err(e) => return Err(format!("the checkpoint does not open: {e}")),
    };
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
    if stamp.is_some_and(|want| obj.get("stamp").and_then(Value::as_str) != Some(want)) {
        return Err("the checkpoint is of another stamp".into());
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

/// Sidecar checkpoint path beside a ledger (`<ledger>.ckpt`).
pub fn sidecar_path(ledger: &Path) -> PathBuf {
    let mut name = ledger.as_os_str().to_owned();
    name.push(".ckpt");
    PathBuf::from(name)
}

#[derive(Serialize)]
struct TailCkptOut<'a, T: Serialize> {
    kind: &'a str,
    tail: String,
    state: &'a T,
}

#[derive(Deserialize)]
struct TailCkptIn<T> {
    kind: String,
    tail: String,
    state: T,
}

/// Per-path write cadence gate for sidecar fold checkpoints: at most once per `every_s`, never for an unchanged offset.
#[derive(Default)]
pub struct SaveCadence(Mutex<HashMap<PathBuf, (f64, u64)>>);

impl SaveCadence {
    /// Save `state` as a private atomic sidecar checkpoint (`<ledger>.ckpt`) if due by `every_s` and offset growth.
    #[allow(clippy::too_many_arguments)]
    pub fn save_if_due<T: Serialize>(
        &self,
        ledger: &Path,
        kind: &str,
        dev: u64,
        ino: u64,
        offset: u64,
        tail: &[u8],
        state: &T,
        max_bytes: u64,
        every_s: f64,
    ) {
        let now = crate::time::unix_now_ns().map_or(0.0, |ns| ns as f64 * 1e-9);
        {
            let Ok(writes) = self.0.lock() else { return };
            if let Some((at, prev_off)) = writes.get(ledger) {
                if *prev_off == offset || now - at < every_s {
                    return;
                }
            }
        }
        let Ok(payload) = crate::json::encode(&TailCkptOut { kind, tail: hex_encode(tail), state }) else {
            return;
        };
        if payload.len() as u64 > max_bytes {
            return;
        }
        let cur = Cursor {
            path: ledger.to_string_lossy().into_owned(),
            identity: vec![dev as i64, ino as i64],
            offset,
            sha256: None,
        };
        if save(&sidecar_path(ledger), kind, &[cur], &payload).is_ok() {
            if let Ok(mut writes) = self.0.lock() {
                writes.insert(ledger.to_path_buf(), (now, offset));
            }
        }
    }
}

/// Load a sidecar fold checkpoint (`<ledger>.ckpt`) and prove its cursor against `ledger` (`file` if already open, else
/// opened no-follow): matching `(dev, ino)`, `offset <= len`, and the trailing bytes ending at `offset` equal the
/// checkpointed tail. Calls `on_proof_bytes` with the tail proof byte count read.
#[allow(clippy::too_many_arguments)]
pub fn load_tail_proven<T: DeserializeOwned>(
    ledger: &Path,
    kind: &str,
    open_file: Option<&mut std::fs::File>,
    dev: u64,
    ino: u64,
    len: u64,
    max_bytes: u64,
    on_proof_bytes: impl FnOnce(u64),
) -> Option<(u64, Vec<u8>, T)> {
    let ckpt = load(&sidecar_path(ledger)).ok()?;
    if ckpt.payload.len() as u64 > max_bytes || ckpt.cursors.len() != 1 {
        return None;
    }
    let cur = &ckpt.cursors[0];
    if cur.identity != [dev as i64, ino as i64] || cur.offset > len {
        return None;
    }
    let doc: TailCkptIn<T> = crate::json::decode(&ckpt.payload).ok()?;
    if doc.kind != kind {
        return None;
    }
    let tail = hex_decode_lower(&doc.tail)?;
    if tail.len() as u64 > cur.offset {
        return None;
    }
    if !tail.is_empty() {
        let mut owned;
        let fh = match open_file {
            Some(f) => f,
            None => {
                // fail-open-allow: resume proof only; a failure returns None and the caller's full read enforces refusal
                owned = open_no_follow(ledger, OpenOptions::new().read(true), false).ok()?;
                let fm = owned.metadata().ok()?;
                if !fm.is_file() || fm.dev() != dev || fm.ino() != ino {
                    return None;
                }
                &mut owned
            }
        };
        let mut proof = vec![0u8; tail.len()];
        fh.seek(SeekFrom::Start(cur.offset - tail.len() as u64)).ok()?;
        fh.read_exact(&mut proof).ok()?;
        on_proof_bytes(tail.len() as u64);
        if proof != tail {
            return None;
        }
    }
    Some((cur.offset, tail, doc.state))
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
