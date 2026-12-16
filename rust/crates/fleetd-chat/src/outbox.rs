//! A node front's outbox to its rooms' one writer (gen3 fleetd/roomoutbox.py; PLAN.md "A seat on any node runs without the
//! hub", step 5: "the node fleetd keeps an outbox of signed posts ... and on reconnect the room's writer takes them ... The
//! rows stay the seat's own signature, never foreign relay rows").
//!
//! With a writer named in `<state root>/outbox.json`, every row a seat commits through this front (`chat.post`) is also kept,
//! as the seat's exact signed commit, in `<state root>/room-outbox/`, and every block it has this front hear (`meld.block`)
//! as the very request it made. The drain sends each kept entry to the writer's socket as the same op, authenticated by
//! that seat's own key on this box (`<fleet global>/<seats.key_dir>/<seat>.json`, the enrol door's file), so the writer
//! checks the seat's own signature and writes the seat's own row; its commit dedupes a resend by row id.
//!
//! What a drain does with an entry, oldest row first (gen3 `drain`):
//!   delivered  the writer answered it (written now, or already there): the entry leaves the outbox
//!   held       the writer was not reached, or did not take this seat's key: kept; an unreached writer stops the drain, so
//!              the rest stay in order for the next one
//!   refused    the writer read it and refused it: moved to `refused/` with the writer's words, never sent again
//!
//! `outbox.json` keys, all optional (gen3's, an unknown one refused): writer (the socket; unset keeps and drains nothing),
//! poll_s (between drains when no post asks for one, 10), timeout_s (one call, 20), and pull, pull_s, pull_page_bytes, the
//! room downlink's (gen3 fleetd/roomdownlink.py, not built in gen5: py_file:fleetd/roomdownlink.py stays a gap).
//!
//! The drain runs on its own thread from the duty's `serving` when `outbox.json` exists at start, at once after a kept post
//! and every poll_s otherwise (gen3 `Watch`), and says one line to the front's log when what it holds or why changes.

use crate::error::ChatError;
use crate::store::{now_ts, slug};
use fleetd_infra::crypto::sha256_hex;
use fleetd_infra::frame::{read_frame, write_frame, MAX_FRAME_BYTES};
use fleetd_infra::fs::{create_private_dirs, open_no_follow, read_regular, replace_atomic, ReplaceOptions};
use serde_json::{json, Map, Value};
use std::fs::{self, OpenOptions};
use std::os::fd::AsRawFd;
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::time::Duration;

pub const SETTINGS_FILE: &str = "outbox.json";
pub const FOLDER: &str = "room-outbox";
pub const REFUSED: &str = "refused";
const KNOWN: [&str; 6] = ["writer", "poll_s", "timeout_s", "pull", "pull_s", "pull_page_bytes"];
/// A block's refusals that are its words' (gen3 agreementops `block_op`), never sent again; any other answer keeps it.
const BLOCK_REFUSED: [&str; 6] = ["invalid_room", "invalid_author", "block_refused", "invalid_tree", "invalid_target", "invalid_agreement_scope"];

/// `outbox.json`, read again at each use.
#[derive(Debug, Clone, PartialEq)]
pub struct Conf {
    pub writer: Option<String>,
    pub poll_s: f64,
    pub timeout_s: f64,
}

/// A seat's key file on this box, by seat name.
pub type KeyOf = Arc<dyn Fn(&str) -> Option<PathBuf> + Send + Sync>;

/// One call to the writer: `(writer socket, the seat's key file, request, timeout)` -> its answer, or why it was not reached.
pub type Call<'a> = dyn Fn(&str, &Path, &Value, Duration) -> Result<Value, String> + 'a;

/// A post kept since the last drain asks for the next one now (gen3 `_KICK`).
static KICK: (Mutex<u64>, Condvar) = (Mutex::new(0), Condvar::new());

fn kick() {
    if let Ok(mut n) = KICK.0.lock() {
        *n = n.wrapping_add(1);
        KICK.1.notify_all();
    }
}

pub fn settings(root: &Path) -> Result<Conf, ChatError> {
    let doc: Value = match read_regular(&root.join(SETTINGS_FILE)) {
        Ok(bytes) => serde_json::from_slice(&bytes).map_err(|e| ChatError::InvalidInput(format!("{SETTINGS_FILE}: {e}")))?,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => json!({}),
        Err(e) => return Err(ChatError::Io(e)),
    };
    let obj = doc.as_object().ok_or_else(|| ChatError::InvalidInput(format!("{SETTINGS_FILE}: not a JSON object")))?;
    if let Some(unknown) = obj.keys().filter(|k| !KNOWN.contains(&k.as_str())).min() {
        return Err(ChatError::InvalidInput(format!("{SETTINGS_FILE}: unknown setting {unknown}")));
    }
    let num = |k: &str, def: f64| obj.get(k).filter(|v| !v.is_boolean()).and_then(Value::as_f64).filter(|f| f.is_finite() && *f > 0.0).unwrap_or(def);
    Ok(Conf {
        writer: obj.get("writer").and_then(Value::as_str).filter(|s| !s.is_empty()).map(str::to_owned),
        poll_s: num("poll_s", 10.0),
        timeout_s: num("timeout_s", 20.0),
    })
}

/// A writer is named: this front's roster holds only its own seats, and the writer judges every other addressee (gen3
/// post.py `_writer_holds_the_roster`).
pub fn has_writer(root: &Path) -> bool {
    settings(root).is_ok_and(|c| c.writer.is_some())
}

pub fn folder(root: &Path) -> PathBuf {
    root.join(FOLDER)
}

fn keep_entry(root: &Path, name: String, doc: &Value) -> Result<Option<PathBuf>, ChatError> {
    let out = folder(root);
    create_private_dirs(&out)?;
    let path = out.join(name);
    if path.exists() {
        return Ok(Some(path)); // this commit again (a retry of a row already kept): kept once
    }
    let bytes = serde_json::to_vec(doc)?;
    replace_atomic(&path, &bytes, ReplaceOptions { mode: 0o600 }).map_err(|e| ChatError::UnknownStorage(format!("room-outbox: {e:?}")))?;
    open_no_follow(&out, OpenOptions::new().read(true), false)?.sync_all()?;
    kick();
    Ok(Some(path))
}

/// Keep one committed row for the writer as the seat signed it (`row` without `ksig`, its room, the seat's hex signature):
/// exactly the writer's `chat.post` fields. None when no writer is named.
pub fn hold(root: &Path, seat: &str, row: &Value, room: &str, sig: &str) -> Result<Option<PathBuf>, ChatError> {
    if settings(root)?.writer.is_none() {
        return Ok(None);
    }
    let id = row.get("id").and_then(Value::as_str).filter(|s| !s.is_empty()).ok_or_else(|| ChatError::InvalidInput("the row has no id".into()))?;
    keep_entry(root, format!("{}.{}.json", slug(room), slug(id)), &json!({"seat": seat, "room": room, "row": row, "sig": sig}))
}

/// Keep one block this front heard, as the seat asked it (the `meld.block` request's own fields, its key among them). None
/// when no writer is named. Kept once per key: the writer's operation key dedupes a resend.
pub fn hold_block(root: &Path, seat: &str, fields: &Map<String, Value>) -> Result<Option<PathBuf>, ChatError> {
    if settings(root)?.writer.is_none() {
        return Ok(None);
    }
    let room = fields.get("room").and_then(Value::as_str).unwrap_or("");
    let key = fields.get("key").map(crate::render::py_str).unwrap_or_default();
    let name = format!("{}.block-{}.json", slug(room), &sha256_hex(key.as_bytes())[..24]);
    keep_entry(root, name, &json!({"op": "meld.block", "seat": seat, "room": room, "ts": now_ts(), "fields": fields}))
}

/// The entries still owed to the writer, oldest row first. One that does not parse stays where it is, unsent.
pub fn pending(root: &Path) -> Vec<(PathBuf, Value)> {
    let Ok(dir) = fs::read_dir(folder(root)) else { return Vec::new() };
    let mut got: Vec<(PathBuf, Value)> = dir
        .flatten()
        .filter_map(|e| e.file_name().into_string().ok())
        .filter(|n| n.ends_with(".json") && !n.starts_with('.'))
        .filter_map(|n| {
            let path = folder(root).join(n);
            // fail-open-allow: gen3 roomoutbox.pending leaves an entry that does not parse on disk, unsent
            let doc = serde_json::from_slice::<Value>(&read_regular(&path).ok()?).ok()?;
            Some((path, doc))
        })
        .collect();
    let ts = |v: &Value| v.get("row").and_then(|r| r.get("ts")).or_else(|| v.get("ts")).map(crate::render::py_str).unwrap_or_default();
    got.sort_by(|a, b| (ts(&a.1), a.0.file_name()).cmp(&(ts(&b.1), b.0.file_name())));
    got
}

/// `seat` -> its key file: `seats.key_dir` (default `keys`) under the fleet global dir, an absolute one as it stands, None
/// when the setting is empty (gen3 `keys_in`; the rule fleetd-seats own_key_file reads).
pub fn keys_in(fleet_global: PathBuf, key_dir: Option<Value>) -> KeyOf {
    Arc::new(move |seat: &str| {
        let dir = match &key_dir {
            Some(Value::String(s)) if s.is_empty() => return None,
            Some(Value::String(s)) => s.as_str(),
            _ => "keys",
        };
        let base = if Path::new(dir).is_absolute() { PathBuf::from(dir) } else { fleet_global.join(dir) };
        Some(base.join(format!("{seat}.json")))
    })
}

fn connect(socket: &str) -> std::io::Result<UnixStream> {
    // A socket path past sun_path's 108 bytes is reached through its directory's fd (gen3 seatclient).
    if socket.len() < 108 {
        return UnixStream::connect(socket);
    }
    let path = Path::new(socket);
    let (Some(dir), Some(name)) = (path.parent(), path.file_name().and_then(|n| n.to_str())) else {
        return Err(std::io::Error::new(std::io::ErrorKind::InvalidInput, "the writer's socket path names no file"));
    };
    let held = open_no_follow(dir, OpenOptions::new().read(true), false)?;
    UnixStream::connect(format!("/proc/self/fd/{}/{name}", held.as_raw_fd()))
}

/// One fleetd call as the seat whose key file is `key` (gen3 fleetd/seatclient.py `call`): hello, the seat's proof over
/// the writer's challenge (fleetd_seats::identity::SeatKey, the proof the front checks), the request, its answer.
pub fn call(socket: &str, key: &Path, request: &Value, timeout: Duration) -> Result<Value, String> {
    let key = fleetd_seats::identity::SeatKey::load(key).map_err(|e| format!("ValueError: {e}"))?;
    let mut s = connect(socket).map_err(|e| format!("OSError: connect {socket}: {e}"))?;
    let _ = s.set_read_timeout(Some(timeout));
    let _ = s.set_write_timeout(Some(timeout));
    let mut ask = |body: &Value| -> Result<Value, String> {
        write_frame(&mut s, body, MAX_FRAME_BYTES).map_err(|e| format!("ConnectionError: {e}"))?;
        read_frame::<_, Value>(&mut s, MAX_FRAME_BYTES).map_err(|e| format!("ConnectionError: {e}"))
    };
    let ack = ask(&json!({"op": "hello", "proto": 1, "client": "seatclient"}))?;
    if ack.get("ok").and_then(Value::as_bool) != Some(true) {
        return Ok(ack);
    }
    let mut req = request.as_object().cloned().ok_or("ValueError: the request is not an object")?;
    let domain = ack.get("domain_id").and_then(Value::as_str).unwrap_or("");
    let challenge = ack.get("challenge").and_then(Value::as_str).unwrap_or("");
    req.insert("auth".into(), key.auth(domain, challenge));
    ask(&Value::Object(req))
}

/// Send each kept entry to the writer once (gen3 `drain`). -> what it did, per entry.
pub fn drain(root: &Path, key_of: &KeyOf, call: &Call<'_>) -> Result<Value, ChatError> {
    let conf = settings(root)?;
    let Some(writer) = conf.writer.as_deref() else {
        return Ok(json!({"drained": false, "why": format!("no writer in {SETTINGS_FILE}")}));
    };
    let timeout = fleetd_infra::time::safe_duration_secs(conf.timeout_s.min(3600.0));
    let kept = pending(root);
    let (mut delivered, mut held, mut refused, mut unreachable) = (0usize, 0usize, 0usize, false);
    let mut entries = Vec::new();
    for (index, (path, doc)) in kept.iter().enumerate() {
        let seat = doc.get("seat").and_then(Value::as_str);
        let block = doc.get("op").and_then(Value::as_str) == Some("meld.block");
        let id = if block { doc.pointer("/fields/key") } else { doc.pointer("/row/id") }.cloned().unwrap_or(Value::Null);
        let said = |state: &str, why: String| json!({"seat": seat, "room": doc.get("room"), "id": id, "state": state, "why": why});
        let Some(key) = seat.and_then(|s| key_of(s)).filter(|p| p.exists()) else {
            held += 1;
            entries.push(said("held", "no key file for this seat on this box".into()));
            continue;
        };
        let request = if block {
            let mut req = doc.get("fields").and_then(Value::as_object).cloned().unwrap_or_default();
            req.insert("op".into(), json!("meld.block"));
            Value::Object(req)
        } else {
            json!({"op": "chat.post", "row": doc.get("row"), "room": doc.get("room"), "sig": doc.get("sig")})
        };
        let reply = match call(writer, &key, &request, timeout) {
            Ok(r) => r,
            Err(why) => {
                // The writer is not reached: nothing after this one is either, so the rest stay, in order.
                held += kept.len() - index;
                entries.push(said("held", format!("writer unreachable: {}", why.chars().take(160).collect::<String>())));
                unreachable = true;
                break;
            }
        };
        let ok = reply.get("ok").and_then(Value::as_bool) == Some(true);
        let error = reply.get("error").and_then(Value::as_str).unwrap_or("");
        let data = match reply.get("data").and_then(Value::as_object) {
            _ if block && !ok && BLOCK_REFUSED.contains(&error) => {
                let detail = reply.get("detail").and_then(Value::as_str).unwrap_or("");
                Map::from_iter([("notes".to_owned(), json!([format!("{error}: {detail}")]))])
            }
            Some(d) if ok && block => {
                let mut d = d.clone();
                d.insert("wrote".into(), json!(!d.contains_key("unchanged")));
                d
            }
            Some(d) if ok => d.clone(),
            _ => {
                held += 1;
                entries.push(said("held", format!("writer said {}", if error.is_empty() { "no answer" } else { error })));
                continue;
            }
        };
        if let Some(wrote) = data.get("wrote") {
            fs::remove_file(path)?;
            delivered += 1;
            entries.push(json!({"seat": seat, "room": doc.get("room"), "id": id, "state": "delivered", "wrote": crate::render::truthy(Some(wrote)), "at": data.get("room")}));
            continue;
        }
        let aside = folder(root).join(REFUSED);
        create_private_dirs(&aside)?;
        let name = path.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
        fs::rename(path, aside.join(&name))?;
        let why: String = data.get("notes").and_then(Value::as_array)
            .map(|a| a.iter().map(crate::render::py_str).collect::<Vec<_>>().join(" "))
            .unwrap_or_default().chars().take(400).collect();
        let stem = name.strip_suffix(".json").unwrap_or(&name);
        let _ = replace_atomic(&aside.join(format!("{stem}.why")), format!("{why}\n").as_bytes(), ReplaceOptions { mode: 0o600 });
        refused += 1;
        entries.push(said("refused", why));
    }
    let mut out = json!({"drained": true, "writer": writer, "pending": kept.len(), "delivered": delivered, "held": held, "refused": refused, "entries": entries});
    if unreachable {
        out["unreachable"] = json!(true);
    }
    Ok(out)
}

/// The drain on its own thread: at once after a kept post, else every poll_s (gen3 `Watch`).
pub struct Watch {
    root: PathBuf,
    key_of: KeyOf,
    stop: Arc<AtomicBool>,
    thread: Mutex<Option<std::thread::JoinHandle<()>>>,
}

impl Watch {
    pub fn new(root: PathBuf, key_of: KeyOf) -> Self {
        Self { root, key_of, stop: Arc::new(AtomicBool::new(false)), thread: Mutex::new(None) }
    }

    pub fn start(&self) {
        let mut slot = self.thread.lock().unwrap_or_else(|e| e.into_inner());
        if slot.is_some() {
            return;
        }
        let (root, key_of, stop) = (self.root.clone(), Arc::clone(&self.key_of), Arc::clone(&self.stop));
        *slot = std::thread::Builder::new().name("room-outbox".into()).spawn(move || run(&root, &key_of, &stop)).ok();
    }

    pub fn stop(&self) {
        self.stop.store(true, Ordering::SeqCst);
        kick();
        if let Some(h) = self.thread.lock().unwrap_or_else(|e| e.into_inner()).take() {
            let _ = h.join();
        }
    }
}

fn run(root: &Path, key_of: &KeyOf, stop: &AtomicBool) {
    let mut said: Option<String> = None;
    while !stop.load(Ordering::SeqCst) {
        let seen = KICK.0.lock().map(|n| *n).unwrap_or(0);
        let (wait, got) = match settings(root) {
            Ok(conf) => {
                let got = conf.writer.is_some().then(|| drain(root, key_of, &call).unwrap_or_else(|e| json!({"drained": false, "why": e.to_string()})));
                (conf.poll_s, got)
            }
            Err(e) => (10.0, Some(json!({"drained": false, "why": e.to_string()}))),
        };
        if let Some(got) = got {
            say(&mut said, &got);
        }
        let Ok(n) = KICK.0.lock() else { break };
        if *n == seen && !stop.load(Ordering::SeqCst) {
            let _ = KICK.1.wait_timeout(n, fleetd_infra::time::safe_duration_secs(wait.min(86_400.0)));
        }
    }
}

/// One line to the front's log when what the outbox holds, or why, changes; never one a drain (gen3 `Watch._say`).
fn say(said: &mut Option<String>, got: &Value) {
    let failed = got.get("drained").and_then(Value::as_bool) == Some(false);
    let pending = got.get("pending").and_then(Value::as_u64).unwrap_or(0);
    if pending == 0 && !failed && said.is_none() {
        return;
    }
    let n = |k: &str| got.get(k).and_then(Value::as_u64).unwrap_or(0);
    let line = if failed {
        format!("room-outbox: {}", got.get("why").and_then(Value::as_str).unwrap_or(""))
    } else {
        let whys: String = got.get("entries").and_then(Value::as_array).into_iter().flatten()
            .filter_map(|e| Some(format!("; {} {}: {}", crate::render::py_str(e.get("id")?), e.get("state")?.as_str()?, e.get("why")?.as_str()?)))
            .collect::<String>().chars().take(400).collect();
        format!("room-outbox: {pending} kept, {} delivered, {} held, {} refused{whys}", n("delivered"), n("held"), n("refused"))
    };
    if said.as_deref() != Some(&line) {
        eprintln!("{line}");
        *said = Some(line);
    }
}
