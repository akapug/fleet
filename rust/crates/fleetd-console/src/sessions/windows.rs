//! One pending request and up to [`APPROVED_MAX`] grants, each for a fixed term or until the owner ends it. The display code is
//! never a key.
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
use std::sync::{Mutex, OnceLock};

const LOCK: &str = "run/console-windows.lock";
const RECORD: &str = "run/console-windows.json";
const ANCHOR: &str = "run/console-windows.anchor";
const LIMIT: u64 = 64 * 1024;
/// How many approved windows stand at once. One more is refused; none is ended to make room.
pub(crate) const APPROVED_MAX: usize = 8;
// Serialize read/modify/publish across handles in the front. Never use a cached
// grant for a disk-backed door, including after an End through another handle.
static DISK: Mutex<()> = Mutex::new(());

type CallOver = dyn Fn(&str) + Send + Sync;

pub(crate) struct Windows {
    root: PathBuf,
    memory: Mutex<Value>,
    call_over: OnceLock<Box<CallOver>>,
}

/// What a window may do. A `Call` is one phone's, for its calls: far less than a `Tab` (http/window.rs has the list).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum WindowKind {
    Tab,
    Call,
}

pub(crate) struct Approved {
    pub(crate) kind: WindowKind,
    pub(crate) id: String,
    pub(crate) binding: String,
    pub(crate) device: String,
    pub(crate) peer: SocketAddr,
    /// None: until he signs out ([`SIGN_OUT`] in the record).
    pub(crate) until: Option<u64>,
}

fn empty() -> Value {
    json!({"pending": null, "approved": []})
}

/// The kept record as this release holds it, and whether it has to be written anew. An older release keeps its one window
/// under `active`, stamps `generation` where this one stamps `seal`, and carries what it does not know along unread: it reads
/// nothing under `approved` as a right, and an End or a sign-out made with it does not reach there. So a record it wrote
/// counts for its own window and for nothing under `approved`.
///
/// The Call window is kept as the row of `approved` whose end is the word [`CALL`] ([`written`]) and held here under `call`.
fn current(mut kept: Value) -> (Value, bool) {
    if kept["seal"].is_string() && kept.get("generation").is_none() && kept["approved"].is_array() {
        let call = kept["approved"].as_array_mut().and_then(|rows| rows.iter().position(|row| row["until"] == CALL).map(|at| rows.remove(at)));
        if let Some(mut call) = call {
            call["until"] = call[CALL].take();
            kept["call"] = call;
        }
        return (kept, false);
    }
    let mut doc = empty();
    if kept["pending"].is_object() {
        doc["pending"] = kept["pending"].clone();
    }
    if kept["active"].is_object() {
        doc["approved"] = json!([kept["active"]]);
    }
    (doc, true)
}

/// `doc` as it is kept. A release that knows no kinds must never take the Call window for a tab, nor carry it unread past a
/// sign-out made there: to it this row's end is long past, so its first look ends it and writes that.
fn written(mut doc: Value) -> Value {
    if let Some(mut call) = doc.as_object_mut().and_then(|doc| doc.remove("call")) {
        call[CALL] = std::mem::replace(&mut call["until"], json!(CALL));
        if let Some(rows) = doc["approved"].as_array_mut() {
            rows.push(call);
        }
    }
    doc
}

fn approved(doc: &Value) -> impl Iterator<Item = &Value> {
    doc["approved"].as_array().into_iter().flatten()
}

fn end_call(doc: &mut Value, ends: impl Fn(&Value) -> bool) {
    if doc.get("call").is_some_and(ends) {
        doc.as_object_mut().map(|doc| doc.remove("call"));
    }
}

/// The id of the Call window that stands.
fn call_id(doc: &Value) -> Option<String> {
    doc.get("call")?["id"].as_str().map(str::to_owned)
}

fn read_row(row: &Value, kind: WindowKind) -> io::Result<Approved> {
    let word = |key: &str| row[key].as_str().ok_or_else(invalid);
    Ok(Approved {
        kind,
        id: word("id")?.to_owned(),
        binding: word("binding")?.to_owned(),
        device: word("device")?.to_owned(),
        peer: word("peer")?.parse().map_err(|_| invalid())?,
        until: if row["until"] == SIGN_OUT { None } else { Some(row["until"].as_u64().ok_or_else(invalid)?) },
    })
}

/// End every approved window `ends` names, the Call window with them, and no other.
fn end_where(doc: &mut Value, ends: impl Fn(&Value) -> bool) {
    end_call(doc, &ends);
    if let Some(rows) = doc["approved"].as_array_mut() {
        rows.retain(|row| !ends(row));
    }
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

/// What the record says in place of an end time when only the owner ends a window. It is a word on purpose: this
/// release takes no other word for it, and an older one reads a word as a time long past.
const SIGN_OUT: &str = "sign-out";
/// What the kept row of the Call window says there, and the field that holds its end.
const CALL: &str = "call";

/// The end of an approval of `ttl` seconds; 0 is until he signs out.
fn end_of(now: u64, ttl: u64) -> io::Result<Value> {
    if ttl == 0 { Ok(json!(SIGN_OUT)) } else { deadline(now, ttl).map(Value::from) }
}

fn live(row: &Value, now: u64) -> bool {
    row["until"] == SIGN_OUT || row["until"].as_u64().is_some_and(|until| until > now)
}

fn matches(row: &Value, window: &str) -> bool {
    is_digest(window)
        && row["h"]
            .as_str()
            .is_some_and(|h| constant_eq(h.as_bytes(), sha256_hex(window.as_bytes()).as_bytes()))
}

/// What his device is shown: the request that waits, and every approved window with when he approved it (null for one an
/// older release approved, which did not keep that).
fn summary(doc: &Value) -> Value {
    let row = &doc["pending"];
    let pending = if row.is_null() { Value::Null } else { json!({"id": row["id"], "address": row["address"], "until": row["until"], "code": row["code"]}) };
    let active: Vec<Value> = approved(doc).map(|row| json!({"id": row["id"], "address": row["address"], "until": row["until"], "approved": row["approved"]})).collect();
    json!({"pending": pending, "active": active})
}

impl Windows {
    pub(crate) fn new(state_root: &Path) -> Self {
        Self {
            root: state_root.to_owned(),
            memory: Mutex::new(empty()),
            call_over: OnceLock::new(),
        }
    }

    /// The record, and whether it has to be written before anything is answered from it: a missing or torn one, or one an
    /// older release wrote.
    fn load(&self) -> io::Result<(Value, bool)> {
        let bytes = match read_no_follow(&self.root.join(RECORD), LIMIT, false) {
            Ok((bytes, false)) => bytes,
            Ok((_, true)) => return Ok((empty(), true)),
            Err(e) if e.kind() == ErrorKind::NotFound => return Ok((empty(), true)),
            Err(e) => return Err(e),
        };
        let anchor = match read_no_follow(&self.root.join(ANCHOR), 64, false) {
            Ok((bytes, false)) => bytes,
            Ok((_, true)) => return Ok((empty(), true)),
            Err(e) if e.kind() == ErrorKind::NotFound => return Ok((empty(), true)),
            Err(e) => return Err(e),
        };
        if !constant_eq(&anchor, sha256_hex(&bytes).as_bytes()) {
            return Ok((empty(), true));
        }
        decode(&bytes).map(current).map_err(|e| io::Error::new(ErrorKind::InvalidData, e))
    }

    fn save(&self, doc: Value) -> io::Result<()> {
        // Commit the digest last. A torn pair or a restored record alone cannot
        // match, even if the logical state cycles back to a previous value.
        let mut doc = written(doc);
        doc["seal"] = json!(hex_encode(&random_bytes::<32>()?));
        let bytes = encode(&doc).map_err(|e| io::Error::new(ErrorKind::InvalidData, e))?;
        if bytes.len() as u64 > LIMIT {
            return Err(invalid());
        }
        write_private(&self.root.join(RECORD), &bytes)?;
        write_private(&self.root.join(ANCHOR), sha256_hex(&bytes).as_bytes())
    }

    /// `over` is told of every end of a Call window: ended, signed out, off his list, out of time, or another in its place.
    pub(crate) fn on_call_over(&self, over: impl Fn(&str) + Send + Sync + 'static) {
        let _ = self.call_over.set(Box::new(over));
    }

    fn access<T>(&self, now: u64, op: impl FnOnce(&mut Value) -> io::Result<T>) -> io::Result<T> {
        let mut over = None;
        let result = self.access_locked(now, op, &mut over);
        // No lock is held here: who is told may ask this store again.
        if let (Some(tell), Some(id)) = (self.call_over.get(), over) {
            tell(&id);
        }
        result
    }

    fn access_locked<T>(&self, now: u64, op: impl FnOnce(&mut Value) -> io::Result<T>, over: &mut Option<String>) -> io::Result<T> {
        let disk = !self.root.as_os_str().is_empty();
        let _guard = disk.then(|| DISK.lock().unwrap_or_else(|e| e.into_inner()));
        let _file_lock = if disk {
            create_private_dirs(&self.root.join("run"))?;
            Some(LockGuard::try_exclusive(&self.root.join(LOCK))?)
        } else {
            None
        };
        let mut memory = self.memory.lock().unwrap_or_else(|e| e.into_inner());
        let (original, unsealed) = if disk { self.load()? } else { (memory.clone(), false) };
        let mut doc = original.clone();
        if !live(&doc["pending"], now) {
            doc["pending"] = Value::Null;
        }
        end_where(&mut doc, |row| !live(row, now));
        // Operations validate before mutation. Persist expiry even if approval
        // failed because its request had just expired.
        let result = op(&mut doc);
        let stood = call_id(&original);
        if stood != call_id(&doc) { *over = stood; }
        // Missing, truncated or mismatched pairs load empty and unsealed.
        // Seal that empty state even on a no-op End or sign-out: otherwise
        // restoring just the missing record could match the surviving anchor.
        if doc != original || unsealed {
            if disk {
                self.save(doc)?;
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
            if let Some(active) = approved(doc).find(|row| matches(row, window)) {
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

    /// None: [`APPROVED_MAX`] windows stand already. The request goes on waiting, so he can end one and approve it.
    pub(crate) fn approve(
        &self,
        id: &str,
        binding: &str,
        device: &str,
        peer: SocketAddr,
        now: u64,
        ttl: u64,
    ) -> io::Result<Option<Value>> {
        let binding = field(binding)?;
        let device = field(device)?;
        let until = end_of(now, ttl)?;
        self.access(now, |doc| {
            if doc["pending"]["id"].as_str() != Some(id) {
                return Err(io::Error::new(ErrorKind::NotFound, "window request not pending"));
            }
            if approved(doc).count() >= APPROVED_MAX {
                return Ok(None);
            }
            let pending = doc["pending"].take();
            let row = json!({"id": id, "address": pending["address"], "h": pending["h"], "binding": binding, "device": device, "peer": peer.to_string(), "until": until, "approved": now});
            if let Some(rows) = doc["approved"].as_array_mut() {
                rows.push(row);
            }
            Ok(Some(summary(doc)))
        })
    }

    pub(crate) fn active(&self, window: &str, now: u64) -> io::Result<Option<Approved>> {
        self.access(now, |doc| {
            let tab = approved(doc).find(|row| matches(row, window)).map(|row| (row, WindowKind::Tab));
            let found = tab.or_else(|| doc.get("call").filter(|row| matches(row, window)).map(|row| (row, WindowKind::Call)));
            found.map(|(row, kind)| read_row(row, kind)).transpose()
        })
    }

    /// The Call window that stands, whoever holds its key.
    pub(crate) fn call(&self, now: u64) -> io::Result<Option<Approved>> {
        self.access(now, |doc| doc.get("call").map(|row| read_row(row, WindowKind::Call)).transpose())
    }

    /// Give the device `binding` the one Call window, in the place of the one that stood, for `ttl` seconds (0: until he signs
    /// out). It takes no place of the [`APPROVED_MAX`]. Nobody is told a key: each call gets its own ([`Self::rekey_call`]).
    pub(crate) fn grant_call(&self, binding: &str, device: &str, peer: SocketAddr, now: u64, ttl: u64) -> io::Result<()> {
        let (binding, device, until) = (field(binding)?, field(device)?, end_of(now, ttl)?);
        let window = hex_encode(&random_bytes::<32>()?);
        let row = json!({"id": hex_encode(&random_bytes::<16>()?), "h": sha256_hex(window.as_bytes()), "binding": binding, "device": device, "peer": peer.to_string(), "until": until, "approved": now});
        self.access(now, |doc| {
            doc["call"] = row;
            Ok(())
        })
    }

    /// A new key for the Call window `id`: the same window, phone and end, and the key before it opens nothing from here on.
    /// Only the console's own line for calls asks for it (http/calls.rs), for the child it starts; no request does.
    pub(crate) fn rekey_call(&self, id: &str, now: u64) -> io::Result<String> {
        let window = hex_encode(&random_bytes::<32>()?);
        self.access(now, |doc| match doc.get_mut("call").filter(|call| call["id"].as_str() == Some(id)) {
            Some(call) => {
                call["h"] = json!(sha256_hex(window.as_bytes()));
                Ok(())
            }
            None => Err(io::Error::new(ErrorKind::NotFound, "no such call window")),
        })?;
        Ok(window)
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
            end_where(doc, |row| row["id"].as_str() == Some(id));
            Ok(summary(doc))
        })
    }

    pub(crate) fn end_window(&self, window: &str, now: u64) -> io::Result<Value> {
        self.access(now, |doc| {
            if matches(&doc["pending"], window) {
                doc["pending"] = Value::Null;
            }
            end_where(doc, |row| matches(row, window));
            Ok(json!({"state": "ended"}))
        })
    }

    /// End every window whose approving device `gone` names, asked with its binding and when it approved.
    pub(crate) fn end_gone(&self, now: u64, gone: impl Fn(&str, Option<u64>) -> bool) -> io::Result<()> {
        self.access(now, |doc| {
            end_where(doc, |row| row["binding"].as_str().is_some_and(|binding| gone(binding, row["approved"].as_u64())));
            Ok(())
        })
    }

    pub(crate) fn sign_out(&self, binding: &str, now: u64) -> io::Result<Value> {
        self.access(now, |doc| {
            end_where(doc, |row| row["binding"].as_str() == Some(binding));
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
        assert_eq!(grant.until, Some(151));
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
        assert_eq!(open().list(143).unwrap(), summary(&empty()));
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
        assert_eq!(store.list(10).unwrap(), summary(&empty()));
        let (token, id) = request(&store, 11);
        store.approve(&id, "ref", "label", peer(), 12, 90).unwrap();
        let held = LockGuard::try_exclusive(&dir.0.join(LOCK)).unwrap();
        assert!(store.active(&token, 13).is_err());
        assert!(store.end(&id, 13).is_err());
        drop(held);
        assert!(store.active(&token, 14).unwrap().is_some());
    }

    #[test]
    fn only_explicit_approval_adds_a_window_and_ends_no_other() {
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
        assert!(store.active(&first, 7).unwrap().is_some(), "a second approval ends nothing");
        assert_eq!(store.active(&last, 7).unwrap().unwrap().binding, "b");
        store.sign_out("a", 7).unwrap();
        assert!(store.active(&first, 7).unwrap().is_none());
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
        assert_eq!(store.active(&token, 31).unwrap().unwrap().until, Some(32));
        assert!(store.active(&token, 32).unwrap().is_none());
        let (token, id) = request(&store, 33);
        store.approve(&id, "a", "label", peer(), 34, 10).unwrap();
        store.end_window(&token, 35).unwrap();
        assert!(store.active(&token, 36).unwrap().is_none());
    }

    #[test]
    fn until_sign_out_is_a_word_and_only_the_owner_ends_it() {
        let dir = TempDir::new("until-sign-out");
        let store = Windows::new(&dir.0);
        let approved = |now| {
            let (token, id) = request(&store, now);
            store.approve(&id, "ref", "label", peer(), now, 0).unwrap();
            (token, id)
        };
        let far = 100 * 365 * 86_400;
        let (token, _) = approved(100);
        assert_eq!(store.active(&token, far).unwrap().unwrap().until, None, "no time ends it, nor a restart");
        assert_eq!(Windows::new(&dir.0).status(&token, far).unwrap(), json!({"state": "approved", "device": "label", "until": "sign-out"}));
        store.end_window(&token, 101).unwrap();
        assert!(store.active(&token, 102).unwrap().is_none(), "Sign out in the tab");
        let (token, id) = approved(103);
        store.end(&id, 104).unwrap();
        assert!(store.active(&token, 105).unwrap().is_none(), "End on the phone");
        let (token, _) = approved(106);
        store.sign_out("ref", 107).unwrap();
        assert!(store.active(&token, 108).unwrap().is_none(), "signing out on the approving device");
        // Anything else that is no time is an end that has passed, never "until he signs out".
        for until in [json!(null), json!(0), json!(-1), json!("SIGN-OUT"), json!(""), json!("300"), json!(1e30), json!(true), json!([])] {
            assert!(!live(&json!({"until": until}), 109), "{until}");
        }
        assert!(!live(&Value::Null, 0));
        assert_eq!(json!({"until": SIGN_OUT})["until"].as_u64().unwrap_or(0), 0, "a release before this one compares this with now");
    }

    #[test]
    fn eight_windows_stand_and_a_ninth_is_refused_without_ending_one() {
        let dir = TempDir::new("eight");
        let store = Windows::new(&dir.0);
        // The longest names each field admits, as JSON writes them at their longest: eight rows still fit the record.
        let long = "\"".repeat(512);
        let windows: Vec<_> = (0..APPROVED_MAX as u64).map(|n| {
            let (token, id) = request(&store, 100 + n);
            let listed = store.approve(&id, &long, &long, peer(), 100 + n, if n == 0 { 40 } else { 0 }).unwrap().unwrap();
            assert_eq!(listed["active"].as_array().unwrap().len() as u64, n + 1);
            assert_eq!(listed["active"][n as usize]["approved"], 100 + n, "each says when it was approved");
            (token, id)
        }).collect();
        let (ninth, id) = request(&store, 110);
        assert!(store.approve(&id, "ref", "label", peer(), 110, 0).unwrap().is_none());
        assert_eq!(store.status(&ninth, 110).unwrap()["state"], "waiting", "the request still waits");
        assert!(windows.iter().all(|(token, _)| store.active(token, 110).unwrap().is_some()), "none was ended");
        store.end(&windows[3].1, 111).unwrap();
        let standing: Vec<bool> = windows.iter().map(|(token, _)| store.active(token, 111).unwrap().is_some()).collect();
        assert_eq!(standing, [true, true, true, false, true, true, true, true], "End ends the one it names");
        assert!(store.approve(&id, "ref", "label", peer(), 112, 0).unwrap().is_some());
        // One whose time is up makes room by itself.
        let (_, id) = request(&store, 139);
        assert!(store.approve(&id, "ref", "label", peer(), 139, 0).unwrap().is_none());
        assert!(store.approve(&id, "ref", "label", peer(), 140, 0).unwrap().is_some());
        store.sign_out("ref", 141).unwrap();
        assert_eq!(store.list(141).unwrap()["active"].as_array().unwrap().len(), 6, "signing out ends every window that device approved");
    }

    // danger: login: a phone he signed out while an older release ran goes on calling once this one is back
    #[test]
    fn the_record_of_an_older_release_is_read_and_ours_gives_it_nothing() {
        let dir = TempDir::new("older-record");
        let keep = |doc: &Value| {
            let bytes = encode(doc).unwrap();
            fs::write(dir.0.join(RECORD), &bytes).unwrap();
            fs::write(dir.0.join(ANCHOR), sha256_hex(&bytes)).unwrap();
        };
        let read = || decode::<Value>(&fs::read(dir.0.join(RECORD)).unwrap()).unwrap();
        let old = "a".repeat(64);
        let one = json!({"id": "1".repeat(32), "address": "192.0.2.1", "h": sha256_hex(old.as_bytes()), "binding": "ref", "device": "label", "peer": peer().to_string(), "until": 500});
        fs::create_dir_all(dir.0.join("run")).unwrap();
        keep(&json!({"pending": null, "active": one, "generation": "0".repeat(64)}));
        let store = Windows::new(&dir.0);
        assert_eq!(store.active(&old, 100).unwrap().unwrap().until, Some(500), "an approval outlives the upgrade");
        assert_eq!(store.list(100).unwrap()["active"][0]["approved"], Value::Null);
        let (token, id) = request(&store, 101);
        store.approve(&id, "ref", "label", peer(), 101, 0).unwrap();
        assert!(store.active(&old, 102).unwrap().is_some() && store.active(&token, 102).unwrap().is_some());

        // A release that knows no kinds ends what is not live at its first look, whatever is asked of it, and writes that:
        // the Call window with it, and no tab. It never says that it carried one along.
        store.grant_call("ref", "label", peer(), 102, 0).unwrap();
        // Its key for one call: the window with it is kept as before.
        let call = store.rekey_call(&store.call(102).unwrap().unwrap().id, 102).unwrap();
        let mut ours = read();
        let kept = ours["approved"].as_array().unwrap().len();
        ours["approved"].as_array_mut().unwrap().retain(|row| live(row, 102));
        assert_eq!((kept, ours["approved"].as_array().unwrap().len(), ours.get("call")), (3, 2, None), "{ours}");
        assert!(Windows::new(&dir.0).active(&call, 102).unwrap().is_some_and(|w| w.kind == WindowKind::Call && w.until.is_none()), "a restart alone ends none");
        ours["seal"] = json!("1".repeat(64));
        keep(&ours);
        let back = Windows::new(&dir.0);
        assert!(back.active(&call, 103).unwrap().is_none() && back.call(103).unwrap().is_none());
        assert!(back.active(&token, 103).unwrap().is_some());

        // The older release looks for its one window and finds none.
        let mut ours = read();
        assert!(ours.get("active").is_none() && ours.get("generation").is_none(), "{ours}");
        // It has no generation, so its first look writes the record again, with ours carried along. Whatever he ended there
        // stays ended when this release comes back.
        ours["generation"] = json!("0".repeat(64));
        ours["active"] = Value::Null;
        keep(&ours);
        let back = Windows::new(&dir.0);
        assert!(back.active(&token, 103).unwrap().is_none() && back.active(&old, 103).unwrap().is_none());
        assert_eq!(back.list(103).unwrap(), summary(&empty()));
        for odd in [json!([]), json!("x"), json!({"seal": "x", "approved": {}}), json!({"approved": [{"until": SIGN_OUT}]})] {
            keep(&odd);
            assert_eq!(Windows::new(&dir.0).list(104).unwrap(), summary(&empty()), "{odd}");
        }
    }
}
