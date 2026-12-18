//! One pending request and one fixed-term grant. The display code is never a key.
//! Only a hash of the requester capability survives. `binding` must be a stable
//! non-secret device reference, not a cookie: callers need it back for revalidation.

use super::{
    constant_eq, decode, encode, hex_encode, is_digest, random_bytes, read_no_follow, sha256_hex, write_private,
};
use fleetd_infra::fs::{create_private_dirs, LockGuard};
use serde_json::{json, Value};
use std::io::{self, ErrorKind};
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::sync::Mutex;

const LOCK: &str = "run/console-windows.lock";
const RECORD: &str = "run/console-windows.json";
const ANCHOR: &str = "run/console-windows.anchor";
const LIMIT: u64 = 16 * 1024;
// Serialize read/modify/publish across handles in the front. Never use a cached
// grant for a disk-backed door, including after an End through another handle.
static DISK: Mutex<()> = Mutex::new(());

pub(crate) struct Windows {
    root: PathBuf,
    memory: Mutex<Value>,
}

pub(crate) struct Approved {
    pub(crate) id: String,
    pub(crate) binding: String,
    pub(crate) device: String,
    pub(crate) peer: SocketAddr,
    pub(crate) until: u64,
}

fn empty() -> Value {
    json!({"pending": null, "active": null})
}

fn invalid() -> io::Error {
    io::Error::new(ErrorKind::InvalidInput, "invalid window details or lifetime")
}

fn field(s: &str) -> io::Result<&str> {
    if s.len() > 512 || s.trim().is_empty() || s.chars().any(char::is_control) {
        return Err(invalid());
    }
    Ok(s)
}

fn deadline(now: u64, ttl: u64) -> io::Result<u64> {
    now.checked_add(ttl).filter(|end| *end > now).ok_or_else(invalid)
}

fn matches(row: &Value, window: &str) -> bool {
    is_digest(window)
        && row["h"]
            .as_str()
            .is_some_and(|h| constant_eq(h.as_bytes(), sha256_hex(window.as_bytes()).as_bytes()))
}

fn summary(doc: &Value) -> Value {
    let mut out = empty();
    for key in ["pending", "active"] {
        let row = &doc[key];
        if !row.is_null() {
            out[key] = json!({"id": row["id"], "address": row["address"], "until": row["until"]});
        }
    }
    if !out["pending"].is_null() {
        out["pending"]["code"] = doc["pending"]["code"].clone();
    }
    out
}

impl Windows {
    pub(crate) fn new(state_root: &Path) -> Self {
        Self {
            root: state_root.to_owned(),
            memory: Mutex::new(empty()),
        }
    }

    fn load(&self) -> io::Result<Value> {
        let bytes = match read_no_follow(&self.root.join(RECORD), LIMIT, false) {
            Ok((bytes, false)) => bytes,
            Ok((_, true)) => return Ok(empty()),
            Err(e) if e.kind() == ErrorKind::NotFound => return Ok(empty()),
            Err(e) => return Err(e),
        };
        let anchor = match read_no_follow(&self.root.join(ANCHOR), 64, false) {
            Ok((bytes, false)) => bytes,
            Ok((_, true)) => return Ok(empty()),
            Err(e) if e.kind() == ErrorKind::NotFound => return Ok(empty()),
            Err(e) => return Err(e),
        };
        if !constant_eq(&anchor, sha256_hex(&bytes).as_bytes()) {
            return Ok(empty());
        }
        decode(&bytes).map_err(|e| io::Error::new(ErrorKind::InvalidData, e))
    }

    fn save(&self, doc: &mut Value) -> io::Result<()> {
        // Commit the digest last. A torn pair or a restored record alone cannot
        // match, even if the logical state cycles back to a previous value.
        doc["generation"] = json!(hex_encode(&random_bytes::<32>()?));
        let bytes = encode(doc).map_err(|e| io::Error::new(ErrorKind::InvalidData, e))?;
        if bytes.len() as u64 > LIMIT {
            return Err(invalid());
        }
        write_private(&self.root.join(RECORD), &bytes)?;
        write_private(&self.root.join(ANCHOR), sha256_hex(&bytes).as_bytes())
    }

    fn access<T>(&self, now: u64, op: impl FnOnce(&mut Value) -> io::Result<T>) -> io::Result<T> {
        let disk = !self.root.as_os_str().is_empty();
        let _guard = disk.then(|| DISK.lock().unwrap_or_else(|e| e.into_inner()));
        let _file_lock = if disk {
            create_private_dirs(&self.root.join("run"))?;
            Some(LockGuard::try_exclusive(&self.root.join(LOCK))?)
        } else {
            None
        };
        let mut memory = self.memory.lock().unwrap_or_else(|e| e.into_inner());
        let original = if disk { self.load()? } else { memory.clone() };
        let mut doc = original.clone();
        for key in ["pending", "active"] {
            if doc[key]["until"].as_u64().unwrap_or(0) <= now {
                doc[key] = Value::Null;
            }
        }
        // Operations validate before mutation. Persist expiry even if approval
        // failed because its request had just expired.
        let result = op(&mut doc);
        // Missing, truncated or mismatched pairs load without a generation.
        // Seal that empty state even on a no-op End or sign-out: otherwise
        // restoring just the missing record could match the surviving anchor.
        if doc != original || (disk && original.get("generation").is_none()) {
            if disk {
                self.save(&mut doc)?;
            } else {
                *memory = doc;
            }
        }
        result
    }

    pub(crate) fn request(&self, address: &str, now: u64, request_ttl: u64) -> io::Result<Value> {
        let address = field(address)?;
        let until = deadline(now, request_ttl)?;
        let window = hex_encode(&random_bytes::<32>()?);
        let id = hex_encode(&random_bytes::<16>()?);
        let code = hex_encode(&random_bytes::<3>()?).to_ascii_uppercase();
        self.access(now, |doc| {
            doc["pending"] =
                json!({"id": id, "code": code, "address": address, "until": until, "h": sha256_hex(window.as_bytes())});
            Ok(json!({"window": window, "code": code, "address": address, "until": until}))
        })
    }

    pub(crate) fn status(&self, window: &str, now: u64) -> io::Result<Value> {
        self.access(now, |doc| {
            let active = &doc["active"];
            if matches(active, window) {
                Ok(json!({"state": "approved", "device": active["device"], "until": active["until"]}))
            } else if matches(&doc["pending"], window) {
                Ok(json!({"state": "waiting", "device": null, "until": doc["pending"]["until"]}))
            } else {
                Ok(json!({"state": "ended", "device": null, "until": null}))
            }
        })
    }

    pub(crate) fn list(&self, now: u64) -> io::Result<Value> {
        self.access(now, |doc| Ok(summary(doc)))
    }

    pub(crate) fn approve(
        &self,
        id: &str,
        binding: &str,
        device: &str,
        peer: SocketAddr,
        now: u64,
        ttl: u64,
    ) -> io::Result<Value> {
        let binding = field(binding)?;
        let device = field(device)?;
        let until = deadline(now, ttl)?;
        self.access(now, |doc| {
            if doc["pending"]["id"].as_str() != Some(id) {
                return Err(io::Error::new(ErrorKind::NotFound, "window request not pending"));
            }
            let pending = doc["pending"].take();
            doc["active"] = json!({"id": id, "address": pending["address"], "h": pending["h"], "binding": binding, "device": device, "peer": peer.to_string(), "until": until});
            Ok(summary(doc))
        })
    }

    pub(crate) fn active(&self, window: &str, now: u64) -> io::Result<Option<Approved>> {
        self.access(now, |doc| {
            let row = &doc["active"];
            if !matches(row, window) {
                return Ok(None);
            }
            Ok(Some(Approved {
                id: row["id"].as_str().ok_or_else(invalid)?.to_owned(),
                binding: row["binding"].as_str().ok_or_else(invalid)?.to_owned(),
                device: row["device"].as_str().ok_or_else(invalid)?.to_owned(),
                peer: row["peer"]
                    .as_str()
                    .ok_or_else(invalid)?
                    .parse()
                    .map_err(|_| invalid())?,
                until: row["until"].as_u64().ok_or_else(invalid)?,
            }))
        })
    }

    pub(crate) fn decline(&self, id: &str, now: u64) -> io::Result<Value> {
        self.access(now, |doc| {
            if doc["pending"]["id"].as_str() == Some(id) {
                doc["pending"] = Value::Null;
            }
            Ok(summary(doc))
        })
    }

    pub(crate) fn end(&self, id: &str, now: u64) -> io::Result<Value> {
        self.access(now, |doc| {
            if doc["active"]["id"].as_str() == Some(id) {
                doc["active"] = Value::Null;
            }
            Ok(summary(doc))
        })
    }

    pub(crate) fn end_window(&self, window: &str, now: u64) -> io::Result<Value> {
        self.access(now, |doc| {
            for key in ["pending", "active"] {
                if matches(&doc[key], window) {
                    doc[key] = Value::Null;
                }
            }
            Ok(json!({"state": "ended"}))
        })
    }

    pub(crate) fn sign_out(&self, binding: &str, now: u64) -> io::Result<Value> {
        self.access(now, |doc| {
            if doc["active"]["binding"].as_str() == Some(binding) {
                doc["active"] = Value::Null;
            }
            Ok(json!({"state": "signed_out"}))
        })
    }
}

#[cfg(test)]
mod tests {
    use super::super::tests::TempDir;
    use super::*;
    use std::fs;
    use std::os::unix::fs::PermissionsExt;

    fn peer() -> SocketAddr {
        "[2001:db8::5]:443".parse().unwrap()
    }

    fn request(store: &Windows, now: u64) -> (String, String) {
        let response = store.request("192.0.2.1", now, 10).unwrap();
        assert_eq!(response["address"], "192.0.2.1");
        let window = response["window"].as_str().unwrap();
        let list = store.list(now).unwrap();
        let pending = &list["pending"];
        assert_eq!(pending["code"], response["code"]);
        assert_eq!(pending["until"], now + 10);
        assert!(!list.to_string().contains(window));
        assert!(pending.get("h").is_none());
        assert_eq!(store.status(window, now).unwrap()["state"], "waiting");
        (window.into(), pending["id"].as_str().unwrap().into())
    }

    #[test]
    fn restart_end_and_record_only_rollback() {
        let dir = TempDir::new("windows");
        let open = || Windows::new(&dir.0);
        let (token, id) = request(&open(), 100);
        open().approve(&id, "reference", "label", peer(), 101, 50).unwrap();
        let store = open();
        let grant = store.active(&token, 140).unwrap().unwrap();
        assert_eq!(grant.id, id);
        assert_eq!(grant.binding, "reference");
        assert_eq!(grant.device, "label");
        assert_eq!(grant.peer, peer());
        assert_eq!(grant.until, 151);
        assert_eq!(
            store.status(&token, 141).unwrap(),
            json!({"state":"approved","device":"label","until":151})
        );
        for name in [RECORD, ANCHOR] {
            let path = dir.0.join(name);
            assert_eq!(fs::metadata(&path).unwrap().permissions().mode() & 0o777, 0o600);
            assert!(!fs::read_to_string(path).unwrap().contains(&token));
        }
        let path = dir.0.join(RECORD);
        let old = fs::read(&path).unwrap();
        open().end(&id, 142).unwrap();
        assert!(store.active(&token, 143).unwrap().is_none());
        assert_eq!(open().list(143).unwrap(), empty());
        fs::write(&path, old).unwrap();
        assert!(open().active(&token, 144).unwrap().is_none());
        assert_eq!(store.status(&token, 144).unwrap()["state"], "ended");
        request(&store, 145);
        assert!(open().active(&token, 146).unwrap().is_none());
    }

    #[test]
    fn missing_record_and_torn_pair_are_sealed_on_revocation() {
        for action in ["end", "sign_out", "end_window"] {
            let dir = TempDir::new("torn");
            let store = Windows::new(&dir.0);
            let (token, id) = request(&store, 10);
            store.approve(&id, "ref", "label", peer(), 11, 90).unwrap();
            let path = dir.0.join(RECORD);
            let old = fs::read(&path).unwrap();
            let anchor = fs::read(dir.0.join(ANCHOR)).unwrap();
            fs::remove_file(&path).unwrap();
            match action {
                "end" => store.end(&id, 12).unwrap(),
                "sign_out" => store.sign_out("ref", 12).unwrap(),
                _ => {
                    fs::write(&path, b"{}").unwrap();
                    store.end_window(&token, 12).unwrap()
                }
            };
            assert_ne!(fs::read(dir.0.join(ANCHOR)).unwrap(), anchor);
            fs::write(&path, old).unwrap();
            assert!(Windows::new(&dir.0).active(&token, 13).unwrap().is_none());
        }
    }

    #[test]
    fn missing_run_and_busy_lock() {
        let dir = TempDir::new("lock");
        let store = Windows::new(&dir.0);
        assert_eq!(store.list(10).unwrap(), empty());
        let (token, id) = request(&store, 11);
        store.approve(&id, "ref", "label", peer(), 12, 90).unwrap();
        let held = LockGuard::try_exclusive(&dir.0.join(LOCK)).unwrap();
        assert!(store.active(&token, 13).is_err());
        assert!(store.end(&id, 13).is_err());
        drop(held);
        assert!(store.active(&token, 14).unwrap().is_some());
    }

    #[test]
    fn only_explicit_approval_replaces_active() {
        let store = Windows::new(Path::new(""));
        let (first, id) = request(&store, 1);
        let list = store.list(1).unwrap();
        let code = list["pending"]["code"].as_str().unwrap();
        assert!(store.approve(code, "a", "label", peer(), 1, 50).is_err());
        store.approve(&id, "a", "label", peer(), 2, 50).unwrap();
        assert!(store.active(code, 2).unwrap().is_none());
        let (second, stale) = request(&store, 3);
        assert!(store.active(&second, 3).unwrap().is_none());
        let (third, decline) = request(&store, 4);
        assert!(store.approve(&stale, "b", "label", peer(), 4, 50).is_err());
        assert_eq!(store.status(&second, 4).unwrap()["state"], "ended");
        store.decline(&decline, 5).unwrap();
        assert!(store.approve(&decline, "b", "label", peer(), 5, 50).is_err());
        assert_eq!(store.status(&third, 5).unwrap()["state"], "ended");
        let (last, current) = request(&store, 6);
        assert!(store.active(&first, 6).unwrap().is_some());
        store.approve(&current, "b", "label", peer(), 7, 50).unwrap();
        assert!(store.active(&first, 7).unwrap().is_none());
        store.end_window(&first, 7).unwrap();
        store.sign_out("a", 7).unwrap();
        assert!(store.active(&last, 8).unwrap().is_some());
        store.sign_out("b", 8).unwrap();
        assert!(store.active(&last, 8).unwrap().is_none());
    }

    #[test]
    fn expiry_is_fixed_and_requester_can_end() {
        let store = Windows::new(Path::new(""));
        assert!(store.request("test", u64::MAX, 1).is_err());
        let (_, expired) = request(&store, 10);
        assert!(store.approve(&expired, "a", "label", peer(), 20, 10).is_err());
        let (token, id) = request(&store, 21);
        store.approve(&id, "a", "label", peer(), 22, 10).unwrap();
        assert_eq!(store.active(&token, 31).unwrap().unwrap().until, 32);
        assert!(store.active(&token, 32).unwrap().is_none());
        let (token, id) = request(&store, 33);
        store.approve(&id, "a", "label", peer(), 34, 10).unwrap();
        store.end_window(&token, 35).unwrap();
        assert!(store.active(&token, 36).unwrap().is_none());
    }
}
