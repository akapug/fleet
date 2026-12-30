
use std::collections::BTreeSet;
use std::io;
use std::os::unix::fs::DirBuilderExt;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use fleetd_infra::{duty::Refusal, fs::LockGuard};
use serde_json::{json, Map, Value};

use crate::error::{ChatError, Result as ChatResult};
use crate::roster::{canonical_keys, roster_checked, roster_checked_shared, seat_name};
use crate::store::{dm_room, slug, ChatStore};

pub const BINDING: &str = "native_binding";
pub const IDENTITY: &[&str] = &["public_key_hex", "project_id", "repo_id", "principal_id", "seat_id"];
pub const PROVENANCE: &[&str] = &["public_key_hex", "project_id", "repo_id", "principal_id", "seat_id", "session_id", "incarnation_id"];
pub(crate) const ROSTER_LOCK: &str = ".roster.json.lock";

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Context { pub name: String, pub provenance: Map<String, Value>, pub domain_id: String }

#[derive(Clone, Debug, Default, PartialEq)]
pub struct Request {
    pub runtime: Value, pub room: Option<String>, pub room_source: Option<String>, pub cwd: Option<String>,
    /// The launch has proved an identity, not that the agent has read or even opened a turn.
    pub pane_only: bool,
}

/// What a join answers: the seat, the session it bound, and the room the banner names.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Joined { pub seat: String, pub session: String, pub room: String }

/// Error returned when self-reported runtime labels carry no backend (e.g. `fleetc chat join` with no `FLEET_MODEL_BACKEND`).
pub(crate) const RUNTIME_NO_BACKEND: &str = "runtime provenance is UNKNOWN (no backend)";

fn mstr<'a>(m: &'a Map<String, Value>, k: &str) -> Option<&'a str> { m.get(k).and_then(Value::as_str) }
fn vstr<'a>(v: &'a Value, k: &str) -> Option<&'a str> { v.get(k).and_then(Value::as_str) }
fn held_binding(row: &Map<String, Value>) -> Option<&Map<String, Value>> { row.get(BINDING).and_then(Value::as_object) }

pub fn runtime_metadata(runtime: &Value) -> Result<Map<String, Value>, String> {
    const FIELDS: &[&str] = &["agent_harness", "family", "backend", "model"];
    let unknown = || "runtime provenance is UNKNOWN (expected self-reported launch labels)".to_string();
    let obj = runtime.as_object().ok_or_else(unknown)?;
    if mstr(obj, "source") != Some("self-reported") || obj.keys().any(|k| k != "source" && !FIELDS.contains(&k.as_str())) { return Err(unknown()); }
    let mut out = Map::new();
    for &field in FIELDS {
        let Some(value) = obj.get(field).filter(|v| !v.is_null()) else { continue };
        let (max, extra): (usize, &[u8]) = if field == "model" { (512, b"._:/-") } else { (64, b"._-") };
        let Some(text) = value.as_str().filter(|s| !s.is_empty() && s.len() <= max && s.bytes().all(|b| b.is_ascii_alphanumeric() || extra.contains(&b))) else {
            return Err("runtime provenance has an invalid field".into());
        };
        out.insert(field.into(), Value::String(if field == "model" { text.to_string() } else { text.to_lowercase() }));
    }
    if !out.contains_key("backend") { return Err(RUNTIME_NO_BACKEND.into()); }
    Ok(out)
}

fn binding(ctx: &Context) -> Result<Map<String, Value>, String> {
    if ctx.domain_id.is_empty() { return Err("native binding provenance is UNKNOWN".into()); }
    let mut out = Map::from_iter([("domain_id".into(), Value::String(ctx.domain_id.clone()))]);
    for &key in PROVENANCE {
        let value = ctx.provenance.get(key).cloned().unwrap_or(Value::Null);
        if key != "repo_id" && value.as_str().is_none_or(str::is_empty) { return Err("native binding provenance is UNKNOWN".into()); }
        out.insert(key.into(), value);
    }
    Ok(out)
}

/// Authority the front supplies from the signed caller and re-reads from its own identity store.
pub struct WaitAuthority<'a> { pub context: &'a Context, pub native_joined: bool, pub still_current: &'a dyn Fn() -> bool }

pub(crate) struct WaitFence<'a> {
    authority: WaitAuthority<'a>, expected: Map<String, Value>, pub session: String, budget: Duration, retry: Duration,
}

impl<'a> WaitFence<'a> {
    pub fn for_caller(store: &ChatStore, authority: WaitAuthority<'a>) -> Result<Option<Self>, Refusal> {
        let (rows, failed) = roster_checked_shared(store);
        if !failed && !authority.native_joined && !canonical_keys(&authority.context.name, &rows).iter().any(|k| rows.get(k).and_then(|r| r.get(BINDING)).is_some()) {
            return Ok(None);
        }
        let expected = binding(authority.context).map_err(|_| binding_unknown())?;
        let session = expected["session_id"].as_str().ok_or_else(binding_unknown)?.to_owned();
        let (budget, retry) = fence_timing(store);
        let fence = Self { authority, expected, session, budget, retry };
        fence.check(store, &rows, failed)?;
        Ok(Some(fence))
    }

    fn check(&self, store: &ChatStore, rows: &Map<String, Value>, failed: bool) -> Result<(), Refusal> {
        let row = crate::roster::seat_row(&self.authority.context.name, rows).filter(|_| !failed).ok_or_else(binding_unknown)?;
        let held = held_binding(row).ok_or_else(binding_unknown)?;
        if mstr(row, "session") != Some(self.session.as_str()) || row.get("disowned") == Some(&Value::Bool(true))
            || self.expected.iter().any(|(k, v)| held.get(k).unwrap_or(&Value::Null) != v) || session_veto(store, &self.session) != Ok(false)
        { return Err(binding_unknown()); }
        Ok(())
    }

    pub fn hold(&self, store: &ChatStore, cutoff: Instant) -> Result<LockGuard, Refusal> {
        let deadline = cutoff.min(Instant::now() + self.budget);
        let io_refusal = |e: io::Error| match e.kind() {
            io::ErrorKind::TimedOut | io::ErrorKind::WouldBlock => session_busy(),
            _ => Refusal::with("session_fenced", e.to_string()),
        };
        let guard = LockGuard::exclusive_until(&fence_file(store, &self.session).map_err(io_refusal)?, deadline, self.retry).map_err(io_refusal)?;
        if Instant::now() >= deadline { return Err(session_busy()); }
        if !(self.authority.still_current)() { return Err(Refusal::new("authority_lost")); }
        let (rows, failed) = roster_checked_shared(store);
        self.check(store, &rows, failed)?;
        Ok(guard)
    }
}

fn binding_unknown() -> Refusal { Refusal::new("native_binding_unknown") }
pub(crate) fn session_busy() -> Refusal { Refusal::with("session_busy", "the wait expired before its gated final look completed") }

fn owns(row: &Map<String, Value>, expected: &Map<String, Value>) -> bool {
    held_binding(row).is_some_and(|h| std::iter::once("domain_id").chain(IDENTITY.iter().copied()).all(|k| h.get(k) == expected.get(k)))
}

fn orphaned(row: &Map<String, Value>, enrolled: &dyn Fn(&str) -> bool) -> bool {
    held_binding(row).and_then(|h| mstr(h, "public_key_hex")).is_some_and(|k| !k.is_empty() && !enrolled(k))
}

const SESSION_VETO_DIR: &str = "register-session-vetoes";

fn veto_path(store: &ChatStore, session: &str) -> Result<PathBuf, String> {
    let name = SESSION_VETO_DIR;
    if name.is_empty() || name == "." || name == ".." || name.contains(['/', '\0']) { return Err("session veto directory is UNKNOWN".into()); }
    Ok(store.global_dir.join(".state").join(name).join(format!("{}.json", token(session))))
}

fn token(session: &str) -> String { fleetd_infra::crypto::sha256_hex(session.as_bytes())[..32].to_string() }

pub fn session_fence_path(state_root: &Path, session: &str) -> PathBuf { state_root.join(".state/register-session-locks").join(format!("{}.lock", token(session))) }

fn fence_file(store: &ChatStore, session: &str) -> io::Result<PathBuf> {
    let path = session_fence_path(&store.global_dir, session);
    let dir = path.parent().expect("session fence has a directory");
    std::fs::DirBuilder::new().mode(0o700).recursive(true).create(dir)?;
    if !std::fs::symlink_metadata(dir)?.is_dir() { return Err(io::ErrorKind::InvalidInput.into()); }
    Ok(path)
}

fn fence_timing(store: &ChatStore) -> (Duration, Duration) {
    let s = store.settings();
    (fleetd_infra::time::safe_duration_secs(s.number("chat.shared_lock_wait_s")), fleetd_infra::time::safe_duration_secs(store.session_fence_retry_s))
}

pub(crate) fn write_veto(store: &ChatStore, session: &str, active: bool, seat: &str) -> Result<(), String> {
    session_veto(store, session)?;
    let path = veto_path(store, session)?;
    let prior: Value = match fleetd_infra::fs::read_regular(&path) {
        Ok(bytes) => serde_json::from_slice(&bytes).map_err(|_| "session veto is UNKNOWN".to_string())?,
        Err(e) if e.kind() == io::ErrorKind::NotFound => Value::Null,
        Err(_) => return Err("session veto is UNKNOWN".into()),
    };
    let mut history: Vec<Value> = prior.get("history").and_then(Value::as_array).cloned().unwrap_or_default();
    history.push(json!({"at": crate::store::now_ts(), "active": active, "seat": seat, "by": "native join/bind"}));
    const SESSION_VETO_HISTORY_KEPT: usize = 8;
    let kept = SESSION_VETO_HISTORY_KEPT;
    let history = history.split_off(history.len().saturating_sub(kept));
    let generation = prior.get("gen").and_then(Value::as_i64).unwrap_or(0) + 1;
    let doc = json!({"v": 1, "session": session, "active": active, "seat": seat, "gen": generation, "history": history});
    let dir = path.parent().ok_or("session veto directory is UNKNOWN")?;
    std::fs::DirBuilder::new().mode(0o700).recursive(true).create(dir).map_err(|e| format!("session veto directory: {e}"))?;
    crate::store::atomic_write(&path, doc.to_string().as_bytes()).map_err(|e| format!("session veto: {e}"))
}

pub(crate) fn session_veto(store: &ChatStore, session: &str) -> Result<bool, String> {
    let err = || "session veto is UNKNOWN".to_string();
    let bytes = match fleetd_infra::fs::read_regular(&veto_path(store, session)?) {
        Ok(b) => b,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(false),
        Err(_) => return Err(err()),
    };
    let doc: Value = serde_json::from_slice(&bytes).map_err(|_| err())?;
    let active = doc.get("active").and_then(Value::as_bool);
    let ok = doc.get("v").and_then(Value::as_i64) == Some(1) && vstr(&doc, "session") == Some(session) && active.is_some()
        && doc.get("history").and_then(Value::as_array).is_some_and(|h| h.iter().all(Value::is_object))
        && doc.get("gen").is_none_or(|g| g.as_i64().is_some_and(|n| n >= 0))
        && (active != Some(true) || doc.get("seat").is_some_and(Value::is_string));
    if !ok { return Err(err()); }
    Ok(active == Some(true))
}

/// What the join decides on one roster snapshot: the row key, the row as it will be published, and the answer.
struct Decided { key: String, row: Map<String, Value>, joined: Joined }

fn decide(store: &ChatStore, ctx: &Context, req: &Request, rows: &Map<String, Value>, enrolled: &dyn Fn(&str) -> bool, now: f64) -> Result<Decided, String> {
    let runtime = runtime_metadata(&req.runtime)?;
    if req.room.as_deref().is_some_and(|r| r.is_empty() || slug(r) != r) { return Err("room must be its canonical slug".into()); }
    if !matches!(req.room_source.as_deref(), None | Some("explicit" | "derived" | "cleared")) { return Err("room source is invalid".into()); }
    if req.cwd.as_deref().is_some_and(|c| !Path::new(c).is_absolute()) { return Err("cwd must be absolute".into()); }
    let (expected, name) = (binding(ctx)?, seat_name(store, &ctx.name).map_err(|e| e.to_string())?.to_string());
    let keys = canonical_keys(&name, rows);
    if keys.len() > 1 { return Err("case-variant roster keys are ambiguous".into()); }
    let key = keys.into_iter().next().unwrap_or(name);
    let mut row = rows.get(&key).and_then(Value::as_object).cloned().unwrap_or_default();
    if rows.contains_key(&key) && !owns(&row, &expected) && !orphaned(&row, enrolled) {
        return Err("roster binding provenance is UNKNOWN or belongs to another identity root".into());
    }
    let sid = mstr(&ctx.provenance, "session_id").unwrap_or("").to_string();
    let bound = |v: &Value| vstr(v, "session") == Some(sid.as_str()) || v.get("sessions").and_then(Value::as_array).is_some_and(|s| s.iter().any(|x| x.as_str() == Some(sid.as_str())));
    if rows.iter().any(|(k, v)| *k != key && bound(v)) { return Err("one session cannot bind two seats".into()); }
    if session_veto(store, &sid)? { return Err("disown veto is ACTIVE; only a named join may clear it".into()); }
    let derived_or_none = matches!(mstr(&row, "home_room_source"), None | Some("derived"));
    match (req.room_source.as_deref(), &req.room) {
        (Some("explicit"), Some(room)) => { row.insert("home_room_source".into(), json!("explicit")); row.insert("home_room".into(), json!(room)); }
        (Some("explicit"), None) => { row.insert("home_room_source".into(), json!("explicit")); row.remove("home_room"); }
        (Some("cleared"), _) if derived_or_none => { row.remove("home_room"); row.remove("home_room_source"); }
        (_, Some(room)) if derived_or_none => { row.insert("home_room".into(), json!(room)); row.insert("home_room_source".into(), json!("derived")); }
        _ => {}
    }
    let mut sessions: Vec<String> = row.get("sessions").and_then(Value::as_array).map(|a| a.iter().filter_map(Value::as_str).filter(|s| *s != sid).map(str::to_string).collect()).unwrap_or_default();
    sessions.push(sid.clone());
    const JOIN_SESSIONS_KEPT: usize = 8;
    let kept = JOIN_SESSIONS_KEPT;
    let sessions: Vec<String> = sessions[sessions.len().saturating_sub(kept)..].to_vec();
    let mut runtimes: Map<String, Value> = row.get("runtime_sessions").and_then(Value::as_object).map(|m| m.iter().filter(|(s, _)| sessions.contains(s)).map(|(s, v)| (s.clone(), v.clone())).collect()).unwrap_or_default();
    let joined_at = runtimes.get(&sid).and_then(|r| r.get("joined_at")).filter(|v| v.is_number()).cloned().unwrap_or_else(|| json!(now));
    runtimes.insert(sid.clone(), json!({"runtime": runtime, "verified": false, "source": "self-reported", "binding": expected, "joined_at": joined_at}));
    row.extend([
        ("session".into(), json!(sid)), ("sessions".into(), json!(sessions)), ("incarnation".into(), ctx.provenance.get("incarnation_id").cloned().unwrap_or(Value::Null)),
        ("runtime".into(), Value::Object(runtime)), ("runtime_verified".into(), json!(false)), ("runtime_sessions".into(), Value::Object(runtimes)), (BINDING.into(), Value::Object(expected)),
    ]);
    if let Some(cwd) = &req.cwd {
        let roots = store.settings().words("chat.join_temporary_roots");
        let temporary = |p: &str| roots.iter().any(|t| Path::new(p).starts_with(t));
        if !(temporary(cwd) && mstr(&row, "cwd").is_some_and(|old| !temporary(old))) {
            let base = Path::new(cwd.trim_end_matches('/')).file_name().map(|n| n.to_string_lossy().into_owned());
            row.insert("cwd".into(), json!(cwd));
            row.insert("project".into(), json!(base.filter(|b| !b.is_empty()).unwrap_or_else(|| cwd.clone())));
        }
    }
    row.entry("joined".to_string()).or_insert_with(|| json!(crate::store::now_ts()));
    if !req.pane_only {
        let seen = row.get("last_seen").and_then(Value::as_f64).unwrap_or(0.0);
        row.insert("last_seen".into(), json!(seen.max(now)));
    }
    let room = mstr(&row, "home_room").map(str::to_string).or_else(|| req.room.clone()).unwrap_or_else(|| "main".into());
    Ok(Decided { joined: Joined { seat: key.clone(), session: sid, room }, key, row })
}

use fleetd_infra::time::now_epoch as now;

/// The join's read: what [`join`] would answer on the roster as it stands, or the refusal it would make. Writes nothing.
pub fn plan(store: &ChatStore, ctx: &Context, req: &Request, enrolled: &dyn Fn(&str) -> bool) -> Result<Joined, String> {
    let (rows, failed) = roster_checked(store);
    if failed { return Err("roster is UNKNOWN".into()); }
    decide(store, ctx, req, &rows, enrolled, now()).map(|d| d.joined)
}

/// Only the enrolled context can introduce a new session. Signed mutations must own the binding they change.
#[derive(Clone, Copy)]
pub(crate) enum RosterAuthority<'a> { Local, Key { public_key: &'a str, session: Option<&'a str> }, Enroll(&'a str) }

pub(crate) struct RosterWrite { pub rows: Map<String, Value>, _fences: Vec<LockGuard>, _writer: LockGuard }

/// Roster writer first, then nonblocking session takes, then any identity/cursor work. On contention drop
/// all locks before retrying so a busy seat cannot hold up an unrelated writer or a final reader.
pub(crate) fn roster_write(store: &ChatStore, seat: &str, authority: RosterAuthority<'_>, cutoff: Option<Instant>) -> ChatResult<RosterWrite> {
    let (budget, retry) = fence_timing(store);
    let base = Instant::now() + budget;
    let deadline = cutoff.map_or(base, |c| base.min(c));
    let roster = store.state_path(crate::store::LOCK_FAMILY, ROSTER_LOCK);
    std::fs::create_dir_all(roster.parent().expect("roster lock has a directory"))?;
    let poll = crate::settings::LOCK_POLL;
    loop {
        let writer = LockGuard::exclusive_until(&roster, deadline, poll)?;
        let (rows, failed) = roster_checked(store);
        if failed { return Err(ChatError::Conflict("roster is UNKNOWN".into())); }
        let keys = canonical_keys(seat, &rows);
        let mut sessions = keys.iter().filter_map(|k| rows.get(k)?.get(BINDING)).map(|binding| {
            let sid = vstr(binding, "session_id").filter(|s| !s.is_empty()).ok_or_else(|| ChatError::Conflict("native binding session is UNKNOWN".into()))?;
            if let RosterAuthority::Key { public_key, session } = authority {
                if vstr(binding, "public_key_hex") != Some(public_key) || session.is_some_and(|s| s != sid) {
                    return Err(ChatError::Conflict("native binding does not belong to this identity/session".into()));
                }
            }
            Ok(sid)
        }).collect::<ChatResult<BTreeSet<_>>>()?;
        if let RosterAuthority::Enroll(session) = authority { sessions.insert(session); }
        match sessions.into_iter().map(|sid| LockGuard::try_exclusive(&fence_file(store, sid)?)).collect::<io::Result<Vec<_>>>() {
            Ok(fences) if Instant::now() < deadline => return Ok(RosterWrite { rows, _fences: fences, _writer: writer }),
            Ok(_) => return Err(io::Error::from(io::ErrorKind::TimedOut).into()),
            Err(err) if err.kind() == io::ErrorKind::WouldBlock => {
                drop(writer);
                let left = deadline.saturating_duration_since(Instant::now());
                if left.is_zero() { return Err(ChatError::Conflict("session fence is busy; no roster changes started".into())); }
                std::thread::sleep(left.min(retry));
            }
            Err(err) => return Err(err.into()),
        }
    }
}

pub fn join(
    store: &ChatStore,
    ctx: &Context,
    req: &Request,
    enrolled: &dyn Fn(&str) -> bool,
    bind: &dyn Fn() -> Result<(), String>,
) -> Result<Joined, String> {
    let expected = binding(ctx)?;
    let new = mstr(&expected, "session_id").ok_or("native binding provenance is UNKNOWN")?;
    let mut write = roster_write(store, &ctx.name, RosterAuthority::Enroll(new), None).map_err(|err| match err {
        ChatError::Conflict(msg) => msg,
        err => format!("roster/session fence: {err}"),
    })?;
    let d = decide(store, ctx, req, &write.rows, enrolled, now())?;
    // A pane is not a reader. At first launch, an EOF cursor would suppress
    // the reach alarm for an ask already waiting in main or the home room.
    if !req.pane_only {
        baseline_rooms(store, &d.joined.seat, new, mstr(&d.row, "home_room"))?;
    }
    bind()?;
    write.rows.insert(d.key, Value::Object(d.row));
    crate::roster::publish(store, &write.rows).map_err(|e| format!("roster publish: {e}"))?;
    Ok(d.joined)
}

fn baseline_rooms(store: &ChatStore, seat: &str, session: &str, home: Option<&str>) -> Result<(), String> {
    let dm = dm_room(seat);
    for room in ["main", dm.as_str()].into_iter().chain(home).collect::<BTreeSet<_>>() {
        crate::wake::init_cursor(store, room, seat, Some(session), room == dm.as_str(), None).map_err(|e| format!("join cursor: {e}"))?;
    }
    Ok(())
}
