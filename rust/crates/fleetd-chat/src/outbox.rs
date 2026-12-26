//! With a writer named in `<state root>/outbox.json`, every row a seat commits through this front (`chat.post`) is also kept,
//! as the seat's exact signed commit, in `<state root>/room-outbox/`, and every block it has this front hear (`meld.block`)
//! as the very request it made. The drain sends each kept entry to the writer's socket as the same op, authenticated by
//! that seat's own key on this box (`<fleet global>/<seats.key_dir>/<seat>.json`, the enrol door's file), so the writer
//! checks the seat's own signature and writes the seat's own row; its commit dedupes a resend by row id.

use crate::error::ChatError;
use crate::store::{now_ts, slug};
use fleetd_infra::crypto::sha256_hex;
use fleetd_infra::frame::{read_frame, write_frame, MAX_FRAME_BYTES};
use fleetd_infra::fs::{create_private_dirs, open_no_follow, read_regular, replace_atomic, ReplaceOptions};
use serde_json::{json, Map, Value};
use std::fs::{self, OpenOptions};
#[cfg(target_os = "linux")]
use std::os::fd::AsRawFd;
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::time::Duration;

pub const SETTINGS_FILE: &str = "outbox.json";
pub const FOLDER: &str = "room-outbox";
pub const REFUSED: &str = "refused";
const KNOWN: [&str; 3] = ["writer", "poll_s", "timeout_s"];
const RETIRED_DOWNLINK: [&str; 3] = ["pull", "pull_s", "pull_page_bytes"];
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
    if let Some(retired) = obj.keys().filter(|k| RETIRED_DOWNLINK.contains(&k.as_str())).min() {
        return Err(ChatError::InvalidInput(format!("{SETTINGS_FILE}: {retired} is retired (room downlink is not in 0.1)")));
    }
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
            let doc = serde_json::from_slice::<Value>(&read_regular(&path).ok()?).ok()?;
            Some((path, doc))
        })
        .collect();
    let ts = |v: &Value| v.get("row").and_then(|r| r.get("ts")).or_else(|| v.get("ts")).map(crate::render::py_str).unwrap_or_default();
    got.sort_by(|a, b| (ts(&a.1), a.0.file_name()).cmp(&(ts(&b.1), b.0.file_name())));
    got
}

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
    if socket.len() < fleetd_infra::accept::SUN_PATH_BYTES {
        return UnixStream::connect(socket);
    }
    #[cfg(target_os = "linux")]
    {
        let path = Path::new(socket);
        let (Some(dir), Some(name)) = (path.parent(), path.file_name().and_then(|n| n.to_str())) else {
            return Err(std::io::Error::new(std::io::ErrorKind::InvalidInput, "the writer's socket path names no file"));
        };
        let held = open_no_follow(dir, OpenOptions::new().read(true), false)?;
        UnixStream::connect(format!("/proc/self/fd/{}/{name}", held.as_raw_fd()))
    }
    #[cfg(not(target_os = "linux"))]
    {
        UnixStream::connect(socket)
    }
}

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

/// What the writer said to one row asked of it before this front commits it.
pub enum Asked {
    /// It read the row and refused it, in these words: nothing is written anywhere.
    Refused(Vec<String>, i64),
    /// It wrote the row: its answer.
    Wrote(Map<String, Value>),
    /// It was not reached, or did not take this seat's key: the row waits in the outbox.
    Waits,
}

/// Ask the writer for one row now, after every older kept one. A caller that waits for the answer hears the writer's
/// refusal as its own; `within` bounds the wait below the call's deadline.
pub fn ask(root: &Path, key_of: &KeyOf, seat: &str, post: &Value, within: Duration, tell: &Tell<'_>) -> Result<Asked, ChatError> {
    let conf = settings(root)?;
    let (Some(writer), Some(key)) = (conf.writer.as_deref(), key_of(seat).filter(|p| p.exists())) else { return Ok(Asked::Waits) };
    if !pending(root).is_empty() && drain_telling(root, key_of, &call, tell)?.get("unreachable").is_some() {
        return Ok(Asked::Waits);
    }
    let timeout = fleetd_infra::time::safe_duration_secs(conf.timeout_s).min(within);
    let Ok(reply) = call(writer, &key, post, timeout) else { return Ok(Asked::Waits) };
    let data = reply.get("data").and_then(Value::as_object).filter(|_| reply.get("ok").and_then(Value::as_bool) == Some(true));
    Ok(match data {
        Some(d) if d.contains_key("wrote") => Asked::Wrote(d.clone()),
        Some(d) => Asked::Refused(
            d.get("notes").and_then(Value::as_array).map(|a| a.iter().map(crate::render::py_str).collect()).unwrap_or_default(),
            d.get("rc").and_then(Value::as_i64).filter(|rc| *rc != 0).unwrap_or(2),
        ),
        None => Asked::Waits,
    })
}

/// Told of each kept post the writer refused: the seat, the row it signed, the writer's words.
pub type Tell<'a> = dyn Fn(&str, &Value, &str) + Send + Sync + 'a;

/// One drain at a time: the watch's thread and a post's `ask` move the same files.
static DRAINING: Mutex<()> = Mutex::new(());

pub fn drain(root: &Path, key_of: &KeyOf, call: &Call<'_>) -> Result<Value, ChatError> {
    drain_telling(root, key_of, call, &|_, _, _| {})
}

fn drain_telling(root: &Path, key_of: &KeyOf, call: &Call<'_>, tell: &Tell<'_>) -> Result<Value, ChatError> {
    let _one = DRAINING.lock().unwrap_or_else(|e| e.into_inner());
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
        if let (false, Some(seat), Some(row)) = (block, seat, doc.get("row")) {
            tell(seat, row, &why);
        }
        entries.push(said("refused", why));
    }
    let mut out = json!({"drained": true, "writer": writer, "pending": kept.len(), "delivered": delivered, "held": held, "refused": refused, "entries": entries});
    if unreachable {
        out["unreachable"] = json!(true);
    }
    Ok(out)
}

pub struct Watch {
    root: PathBuf,
    key_of: KeyOf,
    tell: Arc<Tell<'static>>,
    stop: Arc<AtomicBool>,
    thread: Mutex<Option<std::thread::JoinHandle<()>>>,
}

impl Watch {
    pub fn new(root: PathBuf, key_of: KeyOf, tell: Arc<Tell<'static>>) -> Self {
        Self { root, key_of, tell, stop: Arc::new(AtomicBool::new(false)), thread: Mutex::new(None) }
    }

    pub fn start(&self) {
        let mut slot = self.thread.lock().unwrap_or_else(|e| e.into_inner());
        if slot.is_some() {
            return;
        }
        let (root, key_of, tell, stop) = (self.root.clone(), Arc::clone(&self.key_of), Arc::clone(&self.tell), Arc::clone(&self.stop));
        *slot = std::thread::Builder::new().name("room-outbox".into()).spawn(move || run(&root, &key_of, &*tell, &stop)).ok();
    }

    pub fn stop(&self) {
        self.stop.store(true, Ordering::SeqCst);
        kick();
        if let Some(h) = self.thread.lock().unwrap_or_else(|e| e.into_inner()).take() {
            let _ = h.join();
        }
    }
}

fn run(root: &Path, key_of: &KeyOf, tell: &Tell<'_>, stop: &AtomicBool) {
    let mut said: Option<String> = None;
    while !stop.load(Ordering::SeqCst) {
        let seen = KICK.0.lock().map(|n| *n).unwrap_or(0);
        let (wait, got) = match fleetd_infra::dutyio::fold("room-outbox", || settings(root)) {
            Ok(conf) => {
                let got = conf.writer.is_some().then(|| fleetd_infra::dutyio::fold("room-outbox", || drain_telling(root, key_of, &call, tell)).unwrap_or_else(|e| json!({"drained": false, "why": e.to_string()})));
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
