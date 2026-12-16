//! SessionStart, every leg (startup, resume, clear, compact): gen3 fleetd/hooks/sessionstart.py and rungs/session_start.py
//! (d7641b7c). The hosted rule (rules/session_start.ts) says what the `sessionstart.answer` fact answers; this module is that
//! fact and the two writes it asks for, both run only once the answer has left (crate::settle):
//!
//! 1. the join (`sessionstart_join`): an enrolled seat's native join, through the SessionStart seam ([`SessionStartSeam`],
//!    served by the front over duty 9's join). gen3 joined inside the call; here the call reads what the join would answer
//!    (the seam's `plan`) and the join itself is settled with the answer, so a reply that never reached the seat joins
//!    nothing (fleet-codex's ruling, meld row 12-04 01:54Z).
//! 2. the context boundary (`sessionstart_boundary`, gen3 `boundary`): the session's start edge in counters.json
//!    (`record.session_started`), and for every source that does not keep its context (`inject.context_preserving_sources`)
//!    the inject seen-state dropped with its epoch marker (`_ledger.forget_session`), the taught hook texts
//!    (`hooktext.forget`) and the steer latches (`door_notes.forget_steers`). For an enabled compact, the same boundary
//!    consumes the exact PreCompact record vouched for before the answer and records the resume-turn outcome.
//!
//! WHO IS JOINING. A hook call carries no proof. gen3 reads the caller's FLEETD_KEY_FILE, from the kernel's read of the
//! peer (SO_PEERCRED and /proc), proves the file's seed makes the public key it names, and takes that key's enrolled
//! context (parts/join.py HookSeam). That is a same-UID compatibility signal, never a launch binding or an RPC identity:
//! here it is read natively ([`key_seat`]) only from the effective `seats.key_dir` (absolute as given, else under the global
//! dir; empty reads no key), held without following a link, and its key resolved through the front's identity store. A key
//! anywhere else answers the unenrolled banner (divergence `sessionstart-key-outside-key-dir`). Hosted code and the reply
//! see only the typed result's seat name, never the path or the key.

mod resume;

use std::collections::BTreeMap;
use std::fs::{self, OpenOptions};
use std::io::Read;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

use fleetd_infra::crypto::{dregg_seed_key, ed25519_public_key, hex_decode_lower, hex_encode, SDK_KEY_PATH};
use fleetd_infra::fs::{HeldDirectory, LockGuard};

use crate::settle::pk_slug;
use fleetd_infra::pyjson::{self, PyJson};
use serde_json::{json, Map, Value};

/// gen3 actors.SIDECHAIN_RULE.
pub(crate) const SIDECHAIN_RULE: &str = "the parent alone arms the bare-seat waiter; helpers do not arm, replace, or stop it; use only existing authorized role addresses; report to your parent";
/// gen3 `SEATS_ONLY`: who the arm is for.
const SEATS_ONLY: &str = "the seat's own conversation only; the parent alone arms the bare-seat waiter; helpers do not arm, replace, or stop it; use only existing authorized role addresses";
/// gen3 `PROJECT_BEACON`: what the arm covers, and what it does not (gen3 916e590e: a project's own beacon sat unarmed about
/// 2.5 days behind "Your beacon is already armed ..., so nothing is owed").
const PROJECT_BEACON: &str = "If your project runs its own beacon or wake monitor, arm that too; this line covers only the fleet chat waiter.";
/// gen3 `CV_LINE`.
const CV_LINE: &str = "cv: `cv search QUERY`, `cv show <id>`, `cv cat <id> <tool_use_id>`, `cv pack`, `cv splice`; `cv --help`.";
/// The real shipping command that enrolls a seat. The binary is named by its full path: it is not always on a seat's PATH.
fn enroll() -> String {
    format!("{} tick seat_keys --enrol-missing --apply", fleetd_seats::duty::fleetd_word())
}
/// gen3 inject/_common.py SEEN_TTL: an epoch marker older than this is swept at the next boundary.
const SEEN_TTL_S: u64 = 7 * 86_400;
/// gen3 record.COUNTERS_LOCK_WAIT_S: the counters' dir flock, waited for at most a second.
const COUNTERS_LOCK_WAIT: Duration = Duration::from_secs(1);
const COUNTERS_LOCK_STEP: Duration = Duration::from_millis(5);
/// gen3 _ledger.forget_session's seen-lock wait (`pk.flock_ex(..., timeout=5.0)`).
const SEEN_LOCK_WAIT: Duration = Duration::from_secs(5);
/// The most bytes a seat key document may hold, metadata included (fleet-codex's confined reader).
const MAX_SEAT_KEY_BYTES: u64 = 4096;
/// The labels a launch reports about itself (gen3 `_runtime`, client/cmd/fleet/chatjoin.go), each read as `home.env`.
const RUNTIME_LABELS: &[(&str, &str)] =
    &[("agent_harness", "AGENT_HARNESS"), ("family", "MODEL_FAMILY"), ("backend", "MODEL_BACKEND"), ("model", "MODEL_ID")];

/// gen3 `SUBAGENT_NOTE`: a subagent's whole SessionStart answer.
pub fn subagent_note() -> String {
    format!("[fleet chat] you are a subagent of this seat, not the seat: {SIDECHAIN_RULE}.")
}

/// An enrolled identity, as the front's identity store holds it (gen3 seatauth context). Native only: hosted code sees
/// its name and nothing else, and its Debug shows the name alone.
#[derive(Clone, PartialEq, Eq)]
pub struct EnrolledSeat {
    pub name: String,
    /// The provenance members (public_key_hex, project_id, repo_id, principal_id, seat_id, session_id,
    /// incarnation_id), each the store's string or null.
    pub provenance: Map<String, Value>,
}

impl std::fmt::Debug for EnrolledSeat {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("EnrolledSeat").field("name", &self.name).finish_non_exhaustive()
    }
}

/// What the caller's key file proves (gen3 HookSeam.context): typed, never the path or the key.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum KeySeat {
    /// The key is one this resident holds for an enrolled seat.
    Enrolled(EnrolledSeat),
    /// FLEETD_KEY_FILE is unset or empty.
    NoKey,
    /// A key is named, but this unsigned hook did not declare a fleet home so it was not checked.
    UncheckedHome,
    /// A key is named, and it is not one this resident holds for a seat (outside the key directory, unreadable, a seed
    /// that does not make its key, no enrolled seat).
    NotHeld,
}

/// The join a SessionStart asks for (gen3 `answer`'s request).
#[derive(Clone, Debug, Default, PartialEq)]
pub struct JoinAsk {
    pub runtime: Value,
    pub room: Option<String>,
    pub room_source: Option<String>,
    pub cwd: Option<String>,
}

/// What a join answers: the seat, and the room the banner names.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Joined {
    pub seat: String,
    pub room: String,
}

/// The duties SessionStart reads and writes through, wired by the front (fleetd-front sessionseam.rs).
pub trait SessionStartSeam: Send + Sync {
    /// The enrolled seat holding `public_key_hex` in the front's identity store, or None.
    fn by_key(&self, public_key_hex: &str) -> Option<EnrolledSeat>;
    /// The one enrolled seat named `name` (case-exact, unambiguous), or None.
    fn by_name(&self, name: &str) -> Option<EnrolledSeat>;
    /// What the join would answer on the roster as it stands, or its refusal. Writes nothing.
    fn plan(&self, seat: &EnrolledSeat, ask: &JoinAsk) -> Result<Joined, String>;
    /// The join itself (run once the answer has left).
    fn join(&self, seat: &EnrolledSeat, ask: &JoinAsk) -> Result<Joined, String>;
    /// The room a working directory's checkout names (gen3 seatwho `_room_of_root`), or None.
    fn room_of(&self, cwd: &str) -> Option<String>;
    /// The chat roster's rows (gen3 seatwho.roster): {} when unreadable.
    fn roster(&self) -> Map<String, Value>;
    /// gen3 seatwho.pane_woken: only a pane line wakes this seat (a hookless family).
    fn pane_woken(&self, seat: &str) -> bool;
    /// The names the seat's beacon recipe is looked up by (`fleetd_seats::recipe::arm_names` over its register record):
    /// none for a seat with no record, which arms the `*` recipe.
    fn arm_names(&self, _seat: &str) -> Vec<String> {
        Vec::new()
    }
    /// gen3 sessionstart.covering: who already serves (seat, session) as a live beacon, or None.
    fn covering(&self, seat: &str, session: &str) -> Option<String>;
    /// The chat folder (the steer latches live there).
    fn chat_dir(&self) -> PathBuf;
    /// The Fab receipt root bound by the resident, never a path supplied by a hook caller.
    fn resume_receipt_global(&self) -> Option<&Path> {
        None
    }
}

/// The seam as the engine holds it.
#[derive(Clone)]
pub struct SessionStartSeams(pub Arc<dyn SessionStartSeam>);

/// What a SessionStart call's caller is, read natively from the peer environment the front read (gen3 `caller.environ`)
/// before the call is evaluated. The key file's path stays here; the fact sees `seat`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Caller {
    pub seat: KeySeat,
    /// The launch's self-reported labels (gen3 `_runtime`).
    pub runtime: Value,
    /// FLEET_CHAT_ROOM and FLEET_CHAT_ROOM_SOURCE (gen3 resolve_homing's launch seam).
    pub chat_room: Option<String>,
    pub chat_room_derived: bool,
    /// The pane: ORCA_TERMINAL_HANDLE, HERDR_PANE_ID, TMUX_PANE, the first that is set.
    pub pane: Option<String>,
    /// The declared seat name (gen3 home.chat_name); None when unset or not a seat name.
    pub chat_name: Option<String>,
    /// gen3 resumeturn.enabled: FLEET_RESUME_TURN is not 0/off/no.
    pub resume_turn: bool,
    resume_actor: String,
    resume_spiral: Option<String>,
    resume_window: Option<String>,
}

/// gen3 `home.env(name)`: FLEET_<name>, then MELD_<name>.
fn home_env<'a>(env: &'a BTreeMap<String, String>, name: &str) -> Option<&'a str> {
    env.get(&format!("FLEET_{name}")).or_else(|| env.get(&format!("MELD_{name}"))).map(String::as_str)
}

/// gen3 home.chat_name: the declared name, the keeper suffix cut; a control character is no name.
fn chat_name(env: &BTreeMap<String, String>) -> Option<String> {
    let raw = home_env(env, "CHAT_NAME").filter(|s| !s.is_empty())?;
    if raw.chars().any(char::is_control) {
        return None;
    }
    Some(raw.strip_suffix(".keeper").unwrap_or(raw).to_string())
}

/// Where a SessionStart's caller is read against: this resident's key directory and fleet home, its seam, and the seat
/// the front's proof already named (an authenticated caller is never replaced by the key-file signal).
pub struct Reading<'a> {
    pub key_dir: Option<&'a Path>,
    pub fleet_home: Option<&'a Path>,
    pub seam: Option<&'a SessionStartSeams>,
    pub authenticated: Option<&'a str>,
}

impl Caller {
    /// Read the caller from the peer's environment (the front's kernel read), resolving its seat natively: the name the
    /// front's proof gave, else the key file, honoured only for a caller whose own FLEET_HOME names this resident's home
    /// (narrower than the front's home fence: the same-UID signal never stands in for that fence).
    pub fn read(env: &BTreeMap<String, String>, at: &Reading<'_>) -> Self {
        let mut runtime = Map::new();
        runtime.insert("source".into(), json!("self-reported"));
        for (field, name) in RUNTIME_LABELS {
            if let Some(value) = home_env(env, name).filter(|v| !v.is_empty()) {
                runtime.insert((*field).into(), json!(value));
            }
        }
        let declared_home = home_env(env, "HOME");
        let ours = || declared_home.is_some_and(|h| at.fleet_home.is_some_and(|home| same_dir(Path::new(h), home)));
        let seat = match (at.authenticated, env.get("FLEETD_KEY_FILE").filter(|k| !k.is_empty()), at.seam) {
            (Some(name), _, Some(seam)) => seam.0.by_name(name).map_or(KeySeat::NotHeld, KeySeat::Enrolled),
            (Some(_), _, None) => KeySeat::NotHeld,
            (None, None, _) => KeySeat::NoKey,
            (None, Some(path), Some(seam)) if ours() => key_seat(Path::new(path), at.key_dir, seam.0.as_ref()),
            (None, Some(_), _) if declared_home.is_none_or(str::is_empty) => KeySeat::UncheckedHome,
            (None, Some(_), _) => KeySeat::NotHeld,
        };
        let chat_room = home_env(env, "CHAT_ROOM").filter(|s| !s.is_empty()).map(str::to_string);
        Caller {
            seat,
            runtime: Value::Object(runtime),
            chat_room_derived: home_env(env, "CHAT_ROOM_SOURCE") == Some("derived"),
            chat_room,
            pane: ["ORCA_TERMINAL_HANDLE", "HERDR_PANE_ID", "TMUX_PANE"]
                .iter()
                .filter_map(|k| env.get(*k))
                .find(|v| !v.is_empty())
                .cloned(),
            chat_name: chat_name(env),
            resume_turn: !matches!(home_env(env, "RESUME_TURN").map(str::to_lowercase).as_deref(), Some("0" | "off" | "no")),
            resume_actor: ["FLEET_ACTOR", "CLAUDE_CODE_SESSION_ID"].into_iter()
                .find_map(|key| env.get(key).filter(|s| !s.is_empty()).map(String::as_str))
                .or_else(|| home_env(env, "SESSION_ID").filter(|s| !s.is_empty()))
                .unwrap_or("cli").to_owned(),
            resume_spiral: home_env(env, "RESUME_TURN_SPIRAL_S").map(str::to_owned),
            resume_window: home_env(env, "RESUME_TURN_WINDOW_S").map(str::to_owned),
        }
    }
}

/// Two directory paths name the same directory: equal as written, or as each resolves.
fn same_dir(a: &Path, b: &Path) -> bool {
    a == b || matches!((fs::canonicalize(a), fs::canonicalize(b)), (Ok(x), Ok(y)) if x == y)
}

/// The effective key directory: `seats.key_dir` absolute as given, a relative one under the global dir; empty reads none.
pub fn key_dir(global_dir: &Path, settings: &BTreeMap<String, Value>) -> Option<PathBuf> {
    let raw = settings.get("seats.key_dir").and_then(Value::as_str).unwrap_or("");
    if raw.is_empty() {
        return None;
    }
    let path = Path::new(raw);
    Some(if path.is_absolute() { path.to_path_buf() } else { global_dir.join(path) })
}

/// The enrolled seat a key file names, read only from the key directory (fleet-codex's confined reader): the path's
/// directory must be the key directory itself, held without following a link and owned by this uid, writable by no one
/// else; the file a direct child, a private regular file of this uid with one link and at most MAX_SEAT_KEY_BYTES, whose
/// seed makes the public key it names; that key resolved through the front's identity store to a seat.
pub fn key_seat(path: &Path, key_dir: Option<&Path>, seam: &dyn SessionStartSeam) -> KeySeat {
    let held = || -> Option<String> {
        let dir = key_dir?;
        if !path.is_absolute() || path.parent()? != dir {
            return None;
        }
        let name = path.file_name()?;
        // The configured directory resolves as the owner wrote it; from there on nothing is followed.
        let held = HeldDirectory::open(&fs::canonicalize(dir).ok()?).ok()?;
        let uid = fleetd_infra::peer::effective_uid();
        let meta = held.metadata().ok()?;
        if meta.uid() != uid || meta.mode() & 0o022 != 0 {
            return None;
        }
        let file = held.open_read(name).ok()?;
        let meta = file.metadata().ok()?;
        if !meta.is_file() || meta.nlink() != 1 || meta.uid() != uid || meta.mode() & 0o077 != 0 || !(1..=MAX_SEAT_KEY_BYTES).contains(&meta.len()) {
            return None;
        }
        let mut bytes = Vec::new();
        file.take(MAX_SEAT_KEY_BYTES + 1).read_to_end(&mut bytes).ok()?;
        if bytes.len() as u64 > MAX_SEAT_KEY_BYTES {
            return None;
        }
        let doc: Value = fleetd_infra::json::decode(&bytes).ok()?;
        let named = doc.get("public_key_hex")?.as_str()?.to_string();
        let master: [u8; 64] = hex_decode_lower(doc.get("seed_hex")?.as_str()?)?.try_into().ok()?;
        (hex_encode(&ed25519_public_key(&dregg_seed_key(&master, SDK_KEY_PATH))) == named).then_some(named)
    };
    match held().and_then(|public| seam.by_key(&public)) {
        Some(seat) => KeySeat::Enrolled(seat),
        None => KeySeat::NotHeld,
    }
}

/// gen3 pk.launder: controls, format characters and line separators dropped, tabs kept.
fn launder(s: &str) -> String {
    s.chars()
        .filter(|&c| c == '\t' || !(c.is_control() || matches!(c, '\u{200b}'..='\u{200f}' | '\u{202a}'..='\u{202e}' | '\u{2028}' | '\u{2029}' | '\u{2060}'..='\u{2064}' | '\u{2066}'..='\u{206f}' | '\u{feff}')))
        .collect()
}

/// A path setting with `{global}` read as the global dir and `~` expanded (gen3 `os.path.expanduser`).
fn dir_setting(global_dir: &Path, settings: &BTreeMap<String, Value>, key: &str) -> Option<PathBuf> {
    let raw = settings.get(key).and_then(Value::as_str).filter(|s| !s.is_empty())?;
    let raw = raw.replace("{global}", &global_dir.to_string_lossy());
    match raw.strip_prefix("~/") {
        Some(rest) => std::env::var_os("HOME").map(|home| PathBuf::from(home).join(rest)),
        None => Some(PathBuf::from(raw)),
    }
}

fn words(settings: &BTreeMap<String, Value>, key: &str) -> Vec<String> {
    settings.get(key).and_then(Value::as_array).map(|a| a.iter().filter_map(Value::as_str).map(str::to_string).collect()).unwrap_or_default()
}

/// One SessionStart call, as the fact reads it.
pub struct Answering<'a> {
    pub payload: &'a Map<String, Value>,
    pub caller: &'a Caller,
    pub seam: Option<&'a SessionStartSeams>,
    pub global_dir: &'a Path,
    pub settings: &'a BTreeMap<String, Value>,
    pub daemon_home: Option<&'a str>,
}

/// gen3 `sessionstart.answer`, as the `sessionstart.answer` fact: `{line}` and, when it records, the two writes it asks
/// for (`join`, `boundary`) as their effect args; or `{not_moved}`.
pub fn answer(a: &Answering<'_>) -> Value {
    let text = |key: &str| a.payload.get(key).and_then(Value::as_str);
    if text("agent_id").is_some_and(|s| !s.trim().is_empty()) {
        return json!({"line": subagent_note()});
    }
    let Some(session) = text("session_id").filter(|s| !s.is_empty()) else {
        return json!({"not_moved": "session-start.join"});
    };
    let source = text("source").unwrap_or("");
    let cwd = text("cwd").filter(|c| Path::new(c).is_absolute());
    let roster = a.seam.map(|s| s.0.roster()).unwrap_or_default();
    let enrolled = match &a.caller.seat {
        KeySeat::Enrolled(seat) => Some(seat),
        _ => None,
    };
    let legacy = if enrolled.is_none() && source == "compact" { bound_seat(session, &roster, a.caller.chat_name.as_deref()) } else { None };
    let (Some(seam), true) = (a.seam, enrolled.is_some() || legacy.is_some()) else {
        return json!({"line": unenrolled_banner(a.caller)});
    };
    let key_seat_name = enrolled
        .map(|s| s.name.clone())
        .or_else(|| seat_for_session(session, &roster))
        .or_else(|| a.caller.chat_name.clone());
    let preserving = words(a.settings, "inject.context_preserving_sources");
    if !preserving.iter().any(|p| p == source) {
        let seen_dir = crate::settle::inject_seen_dir(a.global_dir, a.settings, a.daemon_home);
        if !droppable(&seen_dir.join(format!("{}.json", pk_slug(session)))) {
            return json!({"not_moved": "session-start.suppression"});
        }
    }
    let snapshot = resume::Snapshot::read(a.global_dir, key_seat_name.as_deref(), session);
    let epoch = json!({"source": if source.is_empty() { "?" } else { source },
                       "vouch": snapshot.epoch_vouch(session)});
    let resume = (source == "compact" && a.caller.resume_turn).then(|| {
        snapshot.plan(session, text("transcript_path"), a.caller.resume_spiral.as_deref(),
                      a.caller.resume_window.as_deref(), &a.caller.resume_actor)
    });
    let boundary = json!({"session": session, "source": (!source.is_empty()).then_some(source), "pane": a.caller.pane, "epoch": epoch, "resume": resume});
    let homing = |cwd: Option<&str>| -> (Option<String>, Option<&'static str>) {
        if let Some(room) = &a.caller.chat_room {
            return (Some(pk_slug(room)), Some(if a.caller.chat_room_derived { "derived" } else { "explicit" }));
        }
        match cwd.and_then(|c| seam.0.room_of(c)) {
            Some(room) => (Some(pk_slug(&room)), Some("derived")),
            None => (None, None),
        }
    };
    let (seat, effective, shown, join) = if let Some(enrolled) = enrolled {
        let (room, room_source) = homing(cwd);
        let ask = JoinAsk {
            runtime: a.caller.runtime.clone(),
            room: room.clone(),
            room_source: room.as_ref().and(room_source).map(str::to_string),
            cwd: cwd.map(str::to_string),
        };
        match seam.0.plan(enrolled, &ask) {
            Ok(joined) => {
                let join = json!({"seat": enrolled.name, "session": session,
                                  "request": {"runtime": ask.runtime, "room": ask.room, "room_source": ask.room_source, "cwd": ask.cwd}});
                (joined.seat, Some(joined.room.clone()), joined.room, Some(join))
            }
            // A refused join is said, and the boundary still records (gen3's caller.after#2).
            Err(why) => return json!({"line": format!("[fleet chat] JOIN REFUSED: {}", launder(&why)), "boundary": boundary}),
        }
    } else {
        let seat = legacy.unwrap_or_default();
        let effective = roster.get(&seat).and_then(|r| r.get("home_room")).and_then(Value::as_str).map(str::to_string);
        let shown = effective.clone().or_else(|| homing(cwd).0).unwrap_or_else(|| "main".into());
        (seat, effective, shown, None)
    };
    let covered = if source == "compact" { seam.0.covering(&seat, session) } else { None };
    let line = join_banner(&seat, &shown, &scope_clause(effective.as_deref()), covered.as_deref(), seam, a.global_dir, a.settings);
    let mut out = json!({"line": line, "boundary": boundary});
    if let Some(join) = join {
        out["join"] = join;
    }
    out
}

/// gen3 `bound_seat`: the one seat whose roster row binds `session` as its current session, agreeing with the declared name.
fn bound_seat(session: &str, roster: &Map<String, Value>, declared: Option<&str>) -> Option<String> {
    let current: Vec<&String> = roster.iter().filter(|(_, row)| row.get("session").and_then(Value::as_str) == Some(session)).map(|(n, _)| n).collect();
    let [one] = current.as_slice() else { return None };
    if declared.is_some_and(|d| d.to_lowercase() != one.to_lowercase()) {
        return None;
    }
    Some((*one).clone())
}

/// gen3 seatwho.seat_for_session: the current binding's seat, else a historical one, the first by name.
fn seat_for_session(session: &str, roster: &Map<String, Value>) -> Option<String> {
    let mut current: Vec<&String> = Vec::new();
    let mut historical: Vec<&String> = Vec::new();
    for (name, row) in roster {
        if row.get("session").and_then(Value::as_str) == Some(session) {
            current.push(name);
        } else if row.get("sessions").and_then(Value::as_array).is_some_and(|s| s.iter().any(|x| x.as_str() == Some(session))) {
            historical.push(name);
        }
    }
    current.sort();
    historical.sort();
    current.first().or(historical.first()).map(|s| (*s).clone())
}

/// gen3 `unenrolled_banner`, with a separate diagnostic when SessionStart did not check the key.
fn unenrolled_banner(caller: &Caller) -> String {
    let who = caller.chat_name.as_ref().map_or_else(|| "this seat".to_string(), |s| format!("seat '{s}'"));
    let state = match caller.seat {
        KeySeat::NoKey => "it has no seat key (FLEETD_KEY_FILE is unset)",
        KeySeat::UncheckedHome => return format!("[fleet chat] SessionStart did not check the key for {who}: the launcher did not set FLEET_HOME or MELD_HOME. This hook joined no room."),
        _ => "its FLEETD_KEY_FILE names a key this fleetd does not hold (another resident's, or no seat's)",
    };
    format!(
        "[fleet chat] {who} is not enrolled with this fleetd: {state}, so it joined no room and its hooks answer without a seat. Enroll it: {}.",
        enroll()
    )
}

/// gen3 `scope_clause`.
fn scope_clause(home_room: Option<&str>) -> String {
    match home_room {
        Some(room) if room != "main" => format!("; your home room {room} does NOT wake you row-by-row — catch up with fleet chat read when you wake, or arm the beacon with --ambient if the room is quiet"),
        _ => String::new(),
    }
}

/// gen3 `guide_path`: `chat.join_guide_path` when a file stands there.
fn guide_path(global_dir: &Path, settings: &BTreeMap<String, Value>) -> Option<String> {
    dir_setting(global_dir, settings, "chat.join_guide_path").filter(|p| p.is_file()).map(|p| p.to_string_lossy().into_owned())
}

/// The constitution the same reader points at (`chat.join_constitution_path`), when a file stands there.
fn constitution_path(global_dir: &Path, settings: &BTreeMap<String, Value>) -> Option<String> {
    dir_setting(global_dir, settings, "chat.join_constitution_path").filter(|p| p.is_file()).map(|p| p.to_string_lossy().into_owned())
}

/// gen3 `join_banner`.
fn join_banner(
    seat: &str,
    room: &str,
    scope: &str,
    covered: Option<&str>,
    seam: &SessionStartSeams,
    global_dir: &Path,
    settings: &BTreeMap<String, Value>,
) -> String {
    let guide = guide_path(global_dir, settings);
    let arc = constitution_path(global_dir, settings).map(|p| format!(" Constitution: {p}")).unwrap_or_default();
    let guide_or_dot = || guide.as_ref().map_or_else(|| ".".to_string(), |g| format!(" — see {g}"));
    if seam.0.pane_woken(seat) {
        return format!(
            "[fleet chat] seat '{seat}' in room {room}. Fleet reaches you through your pane: a row for you is typed there as its `fleet chat read` line, so arm no `fleet chat wait` (your CLI starts no turn when a background command ends). Read `fleet chat read --dm` and your room at the start of each turn and before you stop{}{}\n{CV_LINE}",
            guide_or_dot(), arc
        );
    }
    // The one arm every beacon text teaches (fleetd_seats::wake::waiters::beacon_arm): the seat's `beacons.arm_recipes`
    // recipe, WARM (a Monitor --follow, re-armed only at its timeout) where the recipe follows, else the one-shot.
    let names = seam.0.arm_names(seat);
    let names: Vec<&str> = names.iter().map(String::as_str).collect();
    let arm = fleetd_seats::wake::waiters::beacon_arm(&names, seat, &|k| settings.get(k).cloned());
    let (monitor, expiry) = (&arm.call, arm.expiry);
    if let Some(covered) = covered {
        return format!(
            "[fleet chat] seat '{seat}' in room {room}. Your fleet chat waiter is already armed for this session ({covered}); catch up with `fleet chat read`. {PROJECT_BEACON} If the waiter dies, or you are addressed and do not wake, re-arm it — {monitor}; {expiry} ({SEATS_ONLY}){}{}\n{CV_LINE}",
            guide_or_dot(), arc
        );
    }
    format!(
        "[fleet chat] seat '{seat}' in room {room} — mentions, DMs and @all wake you between tool calls{scope}. First action ({SEATS_ONLY}): arm your beacon — {monitor}; {expiry}. {PROJECT_BEACON}{}{}\n{CV_LINE}",
        guide.map_or_else(String::new, |g| format!(" See {g}")), arc
    )
}


/// gen3 `droppable`: the seen-state is absent, or its directory takes an unlink, or the file a truncation.
fn droppable(path: &Path) -> bool {
    if fs::symlink_metadata(path).is_err() {
        return true;
    }
    let writable = |p: &Path, mask: u32| {
        fs::metadata(p).is_ok_and(|m| {
            let mode = m.mode();
            let uid = fleetd_infra::peer::effective_uid();
            if m.uid() == uid { mode & (mask << 6) == mask << 6 } else { mode & mask == mask }
        })
    };
    path.parent().is_some_and(|d| writable(d, 0o3)) || writable(path, 0o2)
}

/// gen3 `compactend.py` (`93e114a82526`): harnesses that fire no SessionStart after a fold (default `["devin"]`)
/// drop their seen-state and steer latches on a main-thread `PreCompact`, stamped `vouch: "precompact"`.
pub(crate) fn precompact_boundary_effect(
    call: &crate::Call,
    default_env: &BTreeMap<String, String>,
    settings: &BTreeMap<String, Value>,
) -> Option<crate::effects::ValidatedEffect> {
    if call.payload().get("agent_id").and_then(Value::as_str).is_some_and(|a| !a.is_empty()) { return None; }
    let sid = call.payload().get("session_id").and_then(Value::as_str).filter(|s| !s.is_empty())?;
    let harness = call.harness_words().get("FLEET_AGENT_HARNESS")
        .or_else(|| call.peer_environ().unwrap_or(default_env).get("FLEET_AGENT_HARNESS"))
        .map(|s| s.trim().to_ascii_lowercase()).filter(|s| !s.is_empty())?;
    let admitted = match settings.get("inject.precompact_boundary_harnesses") {
        Some(_) => words(settings, "inject.precompact_boundary_harnesses").iter().any(|h| h.eq_ignore_ascii_case(&harness)),
        None => harness == "devin",
    };
    admitted.then(|| crate::effects::ValidatedEffect::from_host_effect(&crate::host::Effect {
        op: "sessionstart_boundary".into(),
        args: json!({"session": sid, "source": "compact", "pane": Value::Null, "epoch": {"source": "compact", "vouch": "precompact"}, "resume": Value::Null}),
    }).ok()).flatten()
}

/// The `sessionstart_join` effect: the enrolled seat, resolved again by name through the front's store, joined.
pub fn settle_join(seam: &SessionStartSeams, args: &Map<String, Value>) -> Result<(), String> {
    let name = args.get("seat").and_then(Value::as_str).ok_or("sessionstart_join.seat")?;
    let seat = seam.0.by_name(name).ok_or_else(|| format!("sessionstart_join: {name} is no longer an enrolled seat"))?;
    let request = args.get("request").and_then(Value::as_object).ok_or("sessionstart_join.request")?;
    let text = |k: &str| request.get(k).and_then(Value::as_str).map(str::to_string);
    let ask = JoinAsk { runtime: request.get("runtime").cloned().unwrap_or(Value::Null), room: text("room"), room_source: text("room_source"), cwd: text("cwd") };
    seam.0.join(&seat, &ask).map(|_| ())
}

fn clear_session_context(
    global_dir: &Path,
    settings: &BTreeMap<String, Value>,
    daemon_home: Option<&str>,
    chat_dir: Option<&Path>,
    session: &str,
    epoch: Option<&Value>,
) -> bool {
    let seen_dir = crate::settle::inject_seen_dir(global_dir, settings, daemon_home);
    if let Some(taught) = dir_setting(global_dir, settings, "hooktext.taught_dir") {
        let _ = fs::remove_file(taught.join(format!("{}.json", pk_slug(session))));
    }
    let dropped = forget_session(&seen_dir, session, epoch);
    if let Some(chat_dir) = chat_dir { forget_steers(chat_dir, session); }
    dropped
}

fn write_py_json_atomic(path: &Path, doc: &PyJson) {
    let text = format!("{}\n", pyjson::dumps_indented(doc, 2));
    let _ = fleetd_infra::fs::replace_atomic(path, text.as_bytes(), fleetd_infra::fs::ReplaceOptions { mode: 0o644 });
}

/// The `sessionstart_boundary` effect (gen3 `boundary`): the start edge, then for a source that does not keep its context
/// the seen-state, its epoch marker, the taught texts and the steer latches. Fail-open as gen3's: each record is lost alone.
pub fn settle_boundary(
    global_dir: &Path,
    settings: &BTreeMap<String, Value>,
    daemon_home: Option<&str>,
    chat_dir: Option<&Path>,
    resume_receipt_global: Option<&Path>,
    args: &Map<String, Value>,
) -> Result<(), String> {
    let session = args.get("session").and_then(Value::as_str).filter(|s| !s.is_empty()).ok_or("sessionstart_boundary.session")?;
    let source = args.get("source").and_then(Value::as_str).unwrap_or("");
    let precompact = args.get("epoch").and_then(|e| e.get("vouch")).and_then(Value::as_str) == Some("precompact");
    if !precompact {
        session_started(global_dir, session, args.get("pane").and_then(Value::as_str), source);
    }
    let suppression_survived = !words(settings, "inject.context_preserving_sources").iter().any(|p| p == source)
        && !clear_session_context(global_dir, settings, daemon_home, chat_dir, session, args.get("epoch"));
    if source == "compact" && !precompact {
        resume::settle(global_dir, resume_receipt_global, session, args.get("resume"));
    }
    if suppression_survived {
        return Err(format!("inject.suppression-survived: the seen-state took neither unlink nor truncate at SessionStart({})", if source.is_empty() { "?" } else { source }));
    }
    Ok(())
}

/// PreCompact context-boundary reset for harnesses in `inject.precompact_boundary_harnesses` (Devin by default;
/// gen3 93e114a82526 / c1ac3bb22712): drops seen-state, taught texts and steer latches and marks the epoch as
/// `{"source": "compact", "vouch": "precompact"}` so pinned rules return on the next prompt.
pub(crate) fn precompact_boundary(
    global_dir: &Path,
    settings: &BTreeMap<String, Value>,
    daemon_home: Option<&str>,
    chat_dir: Option<&Path>,
    session: &str,
) {
    if session.is_empty() { return; }
    let epoch = json!({"source": "compact", "vouch": "precompact"});
    let _ = clear_session_context(global_dir, settings, daemon_home, chat_dir, session, Some(&epoch));
}

/// gen3 record.session_started: the birth edge in `<reflex-state>/<sid>/counters.json`, under the counters' dir lock.
fn session_started(global_dir: &Path, sid: &str, pane: Option<&str>, source: &str) {
    if sid.len() > 80 || !sid.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-') { return; }
    let sd = crate::settle::session_dir(global_dir, sid);
    if fs::create_dir_all(&sd).is_err() { return; }
    let Ok(_held) = LockGuard::dir_until(&sd, Instant::now() + COUNTERS_LOCK_WAIT, COUNTERS_LOCK_STEP) else { return };
    let path = sd.join("counters.json");
    let mut doc = match fleetd_infra::fs::read_regular(&path).map(|b| String::from_utf8_lossy(&b).into_owned()) {
        Ok(text) => match pyjson::loads(&text) {
            Some(doc @ PyJson::Object(_)) => doc,
            Some(_) => PyJson::Object(Vec::new()),
            None => return,
        },
        Err(_) => PyJson::Object(Vec::new()),
    };
    let now = fleetd_infra::time::UtcTimestamp::now().map(fleetd_infra::time::UtcTimestamp::as_unix_f64).unwrap_or(0.0);
    doc.set("session-started-at", PyJson::Float(now));
    match pane.filter(|p| !p.is_empty()) {
        Some(pane) => doc.set("session-start-pane", PyJson::str(pane)),
        None => if let PyJson::Object(pairs) = &mut doc { pairs.retain(|(k, _)| k != "session-start-pane"); },
    }
    if !source.is_empty() { doc.set("session-start-source", PyJson::str(source)); }
    write_py_json_atomic(&path, &doc);
}

/// gen3 `_ledger.forget_session`: the seen-state dropped (unlink, else truncate) under its lock, then the epoch marker.
/// False only when the suppression provably survived.
fn forget_session(seen_dir: &Path, session: &str, epoch: Option<&Value>) -> bool {
    let slug = pk_slug(session);
    let (seen, lock) = (seen_dir.join(format!("{slug}.json")), seen_dir.join(format!("{slug}.json.lock")));
    if !seen_dir.is_dir() {
        // No directory, no state to drop; the boundary still happened, so its provenance is said.
        mark_epoch(seen_dir, session, epoch);
        return true;
    }
    let lock_ok = fleetd_infra::fs::open_no_follow(&lock, OpenOptions::new().append(true).create(true), true)
        .and_then(|f| f.metadata()).is_ok_and(|m| m.is_file());
    if !lock_ok { return false; }
    let Ok(_held) = LockGuard::exclusive_until(&lock, Instant::now() + SEEN_LOCK_WAIT, COUNTERS_LOCK_STEP) else { return false };
    let dropped = fs::remove_file(&seen).map_or_else(|e| e.kind() == std::io::ErrorKind::NotFound, |()| true);
    if !dropped {
        let truncated = fleetd_infra::fs::open_no_follow(&seen, OpenOptions::new().write(true), true)
            .and_then(|f| if f.metadata()?.is_file() { f.set_len(0) } else { Err(std::io::ErrorKind::InvalidInput.into()) })
            .is_ok();
        if !truncated { return false; }
    }
    mark_epoch(seen_dir, session, epoch);
    true
}

/// gen3 `_mark_epoch`: the old marker removed first, then this boundary's written when it says anything; then the sweep.
fn mark_epoch(seen_dir: &Path, session: &str, epoch: Option<&Value>) {
    let path = seen_dir.join(format!("{}.json.epoch", pk_slug(session)));
    let _ = fs::remove_file(&path);
    let Some(Value::Object(map)) = epoch else { return };
    if map.is_empty() || fs::create_dir_all(seen_dir).is_err() { return; }
    let mut doc = PyJson::Object(Vec::new());
    for (k, v) in map { doc.set(k, v.as_str().map_or_else(|| PyJson::Null, PyJson::str)); }
    write_py_json_atomic(&path, &doc);
    sweep_epochs(seen_dir);
}

/// gen3 `_sweep_epochs`: markers older than SEEN_TTL go, at the boundary's rate.
fn sweep_epochs(seen_dir: &Path) {
    let Ok(entries) = fs::read_dir(seen_dir) else { return };
    let now = std::time::SystemTime::now();
    for entry in entries.flatten() {
        let path = entry.path();
        if !path.to_string_lossy().ends_with(".epoch") { continue; }
        let old = fs::metadata(&path).and_then(|m| m.modified()).ok().and_then(|t| now.duration_since(t).ok());
        if old.is_some_and(|age| age.as_secs() > SEEN_TTL_S) { let _ = fs::remove_file(&path); }
    }
}

/// Plan how SessionStart after-work splits between the short lane (boundary records: session_started,
/// seen-state & steer drops) and the slow lane (skill-restore trim when a transcript is present and
/// `skills.restore_drop_stale` is enabled; gen3 `dfecc48fea5b`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BoundaryPlan {
    pub boundary_short: bool,
    pub trim_slow: Option<PathBuf>,
}

pub fn plan_boundary_work(payload: &Map<String, Value>, settings: &BTreeMap<String, Value>) -> BoundaryPlan {
    let drop_stale = settings.get("skills.restore_drop_stale").and_then(Value::as_bool).unwrap_or(false);
    let transcript = drop_stale.then(|| {
        payload.get("transcript_path").and_then(Value::as_str).map(str::trim).filter(|s| !s.is_empty()).map(PathBuf::from)
    }).flatten();
    BoundaryPlan { boundary_short: true, trim_slow: transcript }
}

/// gen3 door_notes.forget_steers: `ptusteer.<steer>.<blake2b8(session)>[.a<agent>]` in the chat folder, each dropped.
fn forget_steers(chat_dir: &Path, session: &str) {
    let sid = session.trim();
    if sid.is_empty() {
        return;
    }
    let key = fleetd_infra::crypto::blake2b_hex(sid.as_bytes(), 8);
    let Ok(entries) = fs::read_dir(chat_dir) else { return };
    for entry in entries.flatten() {
        let name = entry.file_name().to_string_lossy().into_owned();
        let parts: Vec<&str> = name.split('.').collect();
        if parts.first() == Some(&"ptusteer") && matches!(parts.len(), 3 | 4) && parts[2] == key {
            let _ = fs::remove_file(entry.path());
        }
    }
}

#[cfg(test)]
mod hardening_w3_tests {
    use super::*;
    use std::process::Command;
    use std::sync::atomic::{AtomicU64, Ordering};
    use std::sync::mpsc;

    #[test]
    fn forget_session_does_not_block_on_fifo_lock() {
        static SEQ: AtomicU64 = AtomicU64::new(1);
        let n = SEQ.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!("g5-sessstart-w3-fifo-{}-{n}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();

        let session = "sess-fifo-lock";
        let lock = dir.join(format!("{}.json.lock", pk_slug(session)));
        assert!(Command::new("mkfifo").arg(&lock).status().unwrap().success());

        let (tx, rx) = mpsc::channel();
        let seen_dir = dir.clone();
        let handle = std::thread::spawn(move || {
            let _ = tx.send(forget_session(&seen_dir, session, None));
        });
        match rx.recv_timeout(Duration::from_secs(2)) {
            Ok(ok) => {
                let _ = handle.join();
                let _ = fs::remove_dir_all(&dir);
                assert!(!ok, "forget_session must fail closed on FIFO lock");
            }
            Err(_) => {
                let _ = OpenOptions::new().read(true).open(&lock);
                let _ = handle.join();
                let _ = fs::remove_dir_all(&dir);
                panic!("forget_session blocked on FIFO lock");
            }
        }
    }
}
