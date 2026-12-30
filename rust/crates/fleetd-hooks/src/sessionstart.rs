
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

use fleetd_infra::pyjson::{self, PyJson};
use serde_json::{json, Map, Value};

pub(crate) const SIDECHAIN_RULE: &str = "the parent alone arms the bare-seat waiter; helpers do not arm, replace, or stop it; use only existing authorized role addresses; report to your parent";
const SEATS_ONLY: &str = "the seat's own conversation only; the parent alone arms the bare-seat waiter; helpers do not arm, replace, or stop it; use only existing authorized role addresses";
const PROJECT_BEACON: &str = "If your project runs its own beacon or wake monitor, arm that too; this line covers only the fleet chat waiter.";
const CV_LINE: &str = "cv: `cv search QUERY`, `cv show <id>`, `cv cat <id> <tool_use_id>`, `cv pack`, `cv splice`; `cv --help`.";
const SEEN_TTL_S: u64 = 7 * 86_400;
const COUNTERS_LOCK_WAIT: Duration = Duration::from_secs(1);
const COUNTERS_LOCK_STEP: Duration = Duration::from_millis(5);
const SEEN_LOCK_WAIT: Duration = Duration::from_secs(5);
/// The most bytes a seat key document may hold, metadata included (demo-codex's confined reader).
const MAX_SEAT_KEY_BYTES: u64 = 4096;
const RUNTIME_LABELS: &[(&str, &str)] =
    &[("agent_harness", "AGENT_HARNESS"), ("family", "MODEL_FAMILY"), ("backend", "MODEL_BACKEND"), ("model", "MODEL_ID")];

pub fn subagent_note() -> String {
    format!("[fleet chat] you are a subagent of this seat, not the seat: {SIDECHAIN_RULE}.")
}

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

#[derive(Clone, Debug, Default, PartialEq)]
pub struct JoinAsk {
    /// Only the front sets this for a recorded pane start, never a hook request.
    pub pane_only: bool,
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
    fn room_of(&self, cwd: &str) -> Option<String>;
    fn roster(&self) -> Map<String, Value>;
    fn pane_woken(&self, seat: &str) -> bool;
    /// Whether it runs on the headless host: each turn is one run of its program, and a message starts the next.
    fn windowless(&self, _seat: &str) -> bool {
        false
    }
    /// The names the seat's beacon recipe is looked up by (`fleetd_seats::recipe::arm_names` over its register record):
    /// none for a seat with no record, which arms the `*` recipe.
    fn arm_names(&self, _seat: &str) -> Vec<String> {
        Vec::new()
    }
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

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Caller {
    pub seat: KeySeat,
    pub runtime: Value,
    pub chat_room: Option<String>,
    pub chat_room_derived: bool,
    /// The pane: ORCA_TERMINAL_HANDLE, HERDR_PANE_ID, TMUX_PANE, the first that is set.
    pub pane: Option<String>,
    pub chat_name: Option<String>,
    /// The program that spoke the call, by its adapter (None: Claude Code's own spelling).
    pub program: Option<&'static str>,
    pub resume_turn: bool,
    resume_actor: String,
    resume_spiral: Option<String>,
    resume_window: Option<String>,
}

fn home_env<'a>(env: &'a BTreeMap<String, String>, name: &str) -> Option<&'a str> {
    env.get(&format!("FLEET_{name}")).or_else(|| env.get(&format!("MELD_{name}"))).map(String::as_str)
}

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
    /// The pane start and the later hook must agree on room ownership and runtime labels.
    pub fn join_ask(&self, seam: &SessionStartSeams, cwd: Option<&str>) -> JoinAsk {
        let (room, source) = match &self.chat_room {
            Some(room) => (Some(room.clone()), if self.chat_room_derived { "derived" } else { "explicit" }),
            None => (cwd.and_then(|c| seam.0.room_of(c)), "derived"),
        };
        JoinAsk {
            pane_only: false,
            runtime: self.runtime.clone(),
            room_source: room.as_ref().map(|_| source.to_string()),
            room: room.map(|r| fleetd_infra::text::pk_slug(&r, 60)),
            cwd: cwd.map(str::to_string),
        }
    }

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
            program: None,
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
    let raw = fleetd_infra::settings_read::off_if_unread(
        settings.get("seats.key_dir").and_then(Value::as_str).map(str::to_owned),
    );
    if raw.is_empty() {
        return None;
    }
    let path = Path::new(&raw);
    Some(if path.is_absolute() { path.to_path_buf() } else { global_dir.join(path) })
}

/// The enrolled seat a key file names, read only from the key directory (demo-codex's confined reader): the path's
/// directory must be the key directory itself, held without following a link and owned by this uid, writable by no one
/// else; the file a direct child, a private regular file of this uid with at most MAX_SEAT_KEY_BYTES, every one of whose
/// links stands in that same directory ([`links_all_held`]), whose seed makes the public key it names; that key resolved
/// through the front's identity store to a seat.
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
        let dir_meta = held.metadata().ok()?;
        if dir_meta.uid() != uid || dir_meta.mode() & 0o022 != 0 {
            return None;
        }
        let file = held.open_read(name).ok()?;
        let meta = file.metadata().ok()?;
        if !meta.is_file() || meta.uid() != uid || meta.mode() & 0o077 != 0 || !(1..=MAX_SEAT_KEY_BYTES).contains(&meta.len()) {
            return None;
        }
        if meta.nlink() != 1 && !links_all_held(&held, meta.dev(), meta.ino(), meta.nlink()) {
            return None;
        }
        let mut bytes = Vec::new();
        (&file).take(MAX_SEAT_KEY_BYTES + 1).read_to_end(&mut bytes).ok()?;
        // A directory walk is not a snapshot. Discard evidence if the held directory or
        // open file changed during verification, or this name no longer refers to it.
        let child = held.stat_child(name).ok()?;
        let stamp = |m: &fs::Metadata| (m.ctime(), m.ctime_nsec(), m.nlink());
        if (child.dev, child.ino) != (meta.dev(), meta.ino())
            || stamp(&file.metadata().ok()?) != stamp(&meta)
            || stamp(&held.metadata().ok()?) != stamp(&dir_meta)
            || bytes.len() as u64 > MAX_SEAT_KEY_BYTES
        {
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

/// Every link of the key file (`dev`, `ino`, `nlink` links) is a direct child of the held key directory. A seat rename
/// links the key under the new name and keeps the old name's link for the live process whose FLEETD_KEY_FILE names it
/// (fleetd-seats rename.rs step 4), so a renamed seat's key has two or more links, all here; a link anywhere else is
/// refused, as the one-link rule refused it.
fn links_all_held(held: &HeldDirectory, dev: u64, ino: u64, nlink: u64) -> bool {
    if nlink == 0 { return false; }
    let Ok(entries) = held.read_dir() else { return false };
    let mut here = 0u64;
    for entry in entries {
        let Ok(entry) = entry else { return false };
        let Ok(s) = held.stat_child(&entry.file_name()) else { return false };
        if s.dev == dev && s.ino == ino {
            here += 1;
        }
    }
    here == nlink
}

fn launder(s: &str) -> String {
    s.chars()
        .filter(|&c| c == '\t' || !(c.is_control() || matches!(c, '\u{200b}'..='\u{200f}' | '\u{202a}'..='\u{202e}' | '\u{2028}' | '\u{2029}' | '\u{2060}'..='\u{2064}' | '\u{2066}'..='\u{206f}' | '\u{feff}')))
        .collect()
}

fn dir_setting(global_dir: &Path, settings: &BTreeMap<String, Value>, key: &str) -> Option<PathBuf> {
    let raw = settings.get(key).and_then(Value::as_str).filter(|s| !s.is_empty())?;
    let raw = raw.replace("{global}", &global_dir.to_string_lossy());
    match raw.strip_prefix("~/") {
        Some(rest) => std::env::var_os("HOME").map(|home| PathBuf::from(home).join(rest)),
        None => Some(PathBuf::from(raw)),
    }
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

pub fn answer(a: &Answering<'_>) -> Value {
    let text = |key: &str| a.payload.get(key).and_then(Value::as_str);
    if text("agent_id").is_some_and(|s| !s.trim().is_empty()) {
        // The start a helper has of its own: its compaction, which dropped the line its brief began with, and an agy child's
        // first (HooksDuty::handle_policy names it a helper).
        let compact = constitution_path(a.global_dir, a.settings).map(|p| format!("\n{}", crate::inject::subagent_constitution_line(&p)));
        return json!({"line": format!("{}{}", subagent_note(), compact.unwrap_or_default())});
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
        return json!({"line": unenrolled_banner(a.caller, a.global_dir, a.settings)});
    };
    let key_seat_name = enrolled
        .map(|s| s.name.clone())
        .or_else(|| seat_for_session(session, &roster))
        .or_else(|| a.caller.chat_name.clone());
    let seen_dir = crate::settle::inject_seen_dir(a.global_dir, a.settings, a.daemon_home);
    if !droppable(&seen_dir.join(format!("{}.json", fleetd_infra::text::pk_slug(session, 60)))) {
        return json!({"not_moved": "session-start.suppression"});
    }
    let snapshot = resume::Snapshot::read(a.global_dir, key_seat_name.as_deref(), session);
    let epoch = json!({"source": if source.is_empty() { "?" } else { source },
                       "vouch": snapshot.epoch_vouch(session)});
    let resume = (source == "compact" && a.caller.resume_turn).then(|| {
        snapshot.plan(session, text("transcript_path"), a.caller.resume_spiral.as_deref(),
                      a.caller.resume_window.as_deref(), &a.caller.resume_actor)
    });
    let mut boundary = json!({"session": session, "source": (!source.is_empty()).then_some(source), "pane": a.caller.pane, "epoch": epoch, "resume": resume});
    let (seat, effective, shown, join) = if let Some(enrolled) = enrolled {
        let ask = a.caller.join_ask(seam, cwd);
        match seam.0.plan(enrolled, &ask) {
            Ok(joined) => {
                let join = json!({"seat": enrolled.name, "session": session,
                                  "request": {"runtime": ask.runtime, "room": ask.room, "room_source": ask.room_source, "cwd": ask.cwd}});
                (joined.seat, Some(joined.room.clone()), joined.room, Some(join))
            }
            Err(why) => return json!({"line": format!("[fleet chat] JOIN REFUSED: {}", launder(&why)), "boundary": boundary}),
        }
    } else {
        let seat = legacy.unwrap_or_default();
        let effective = roster.get(&seat).and_then(|r| r.get("home_room")).and_then(Value::as_str).map(str::to_string);
        let shown = effective.clone().or_else(|| a.caller.join_ask(seam, cwd).room).unwrap_or_else(|| "main".into());
        (seat, effective, shown, None)
    };
    let covered = if source == "compact" { seam.0.covering(&seat, session) } else { None };
    let mut line = join_banner(&seat, &shown, &scope_clause(effective.as_deref()), covered.as_deref(), seam, a.global_dir, a.settings);
    let kept = fleetd_infra::seatkeeps::of_value(a.settings.get(fleetd_infra::seatkeeps::KEY), Some(&seat));
    let keeps = |kind: &str| kept.as_ref().is_none_or(|k| k.contains(kind));
    if let Some(what) = orchestrator_line(a.global_dir, a.settings, &seat).filter(|_| keeps("hand")) {
        line.push('\n');
        line.push_str(&what);
    }
    if matches!(source, "compact" | "clear") {
        let memory = fleetd_seats::expert_demotb::after_summary(a.global_dir, &seat, session);
        for said in memory.into_iter().chain(fleetd_seats::duty::wish_of_seat(a.global_dir, &seat)) {
            line.push('\n');
            line.push_str(&said);
        }
    }
    let fresh = keeps("rules") && !matches!(source, "resume" | "compact") && !page_said(a.global_dir, session, source);
    if let Some(page) = fresh.then(|| page_one(a.caller.program, a.global_dir, a.settings)).flatten() {
        if let Some(id) = reserve_page(a.global_dir, session, source) {
            boundary["page_reservation"] = json!(id);
            line.push_str("\n\n");
            line.push_str(&page);
        }
    }
    let mut out = json!({"line": line, "boundary": boundary});
    if let Some(join) = join {
        out["join"] = join;
    }
    out
}

/// How old a seat's slots memo may be and still say its width at a start: a seat back from days away is told its last one.
const WIDTH_MEMO_S: f64 = 7.0 * 86_400.0;
const ORCHESTRATOR_LINE: &str = "[fleet seat] You orchestrate up to {width} helpers. Your output is work handed out, read and landed, not files you edit.\nTake each ready row to a helper with a brief \u{2014} first the expert whose area it is, then a worker with room; an own helper only for what lies between areas \u{2014} and keep your own calls for choosing, reading results and landing.";
const ORCHESTRATOR_LINE_HEADLESS: &str = "[fleet seat] You orchestrate up to {width} helpers. Your output is work handed out, read and landed, not files you edit.\nFleet starts a helper for each row of yours whose brief is whole. Your calls are for reading what comes back, answering, landing, closing and completing briefs; start by hand only what no row holds.";

/// Whether `seat` is named `on` in a `<seat>=on|off` words list (last matching word wins, exact name, any case), as
/// lane-fill's `names` reads it (fleetd-front/src/lib.rs `words_seat_on`). A setting that does not read names nobody.
fn words_seat_on(value: &Value, seat: &str) -> bool {
    let Some(words) = value.as_array() else { return false };
    let mut on = false;
    for word in words.iter().filter_map(Value::as_str) {
        if let Some((name, flag)) = word.split_once('=') {
            if name.trim().eq_ignore_ascii_case(seat.trim()) {
                on = flag.trim().eq_ignore_ascii_case("on");
            }
        }
    }
    on
}

/// Whether lane-fill would start a headless helper for `seat`: `bones.lanefill.enabled` on AND `lanefill.headless_seats` names the seat `=on`.
fn lane_fill_headless(settings: &BTreeMap<String, Value>, seat: &str) -> bool {
    settings.get("bones.lanefill.enabled").and_then(Value::as_bool) == Some(true)
        && words_seat_on(settings.get("lanefill.headless_seats").unwrap_or(&Value::Null), seat)
}

/// What a seat with helper places is, in two lines: said with every start and every compaction that starts a session, and beside agy's carry.
pub(crate) fn orchestrator_line(global_dir: &Path, settings: &BTreeMap<String, Value>, seat: &str) -> Option<String> {
    let now = fleetd_infra::time::UtcTimestamp::now()?.as_unix_f64();
    let width = fleetd_tasks::custodyserve::slots_memo(global_dir, seat, now, WIDTH_MEMO_S).0?.get("effective")?.as_i64()?;
    let headless = lane_fill_headless(settings, seat);
    let template = if headless { ORCHESTRATOR_LINE_HEADLESS } else { ORCHESTRATOR_LINE };
    let said = template.replace("{width}", &width.to_string());
    (width > 1 && !said.is_empty()).then_some(said)
}

fn bound_seat(session: &str, roster: &Map<String, Value>, declared: Option<&str>) -> Option<String> {
    let current: Vec<&String> = roster.iter().filter(|(_, row)| row.get("session").and_then(Value::as_str) == Some(session)).map(|(n, _)| n).collect();
    let [one] = current.as_slice() else { return None };
    if declared.is_some_and(|d| d.to_lowercase() != one.to_lowercase()) {
        return None;
    }
    Some((*one).clone())
}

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

fn unenrolled_banner(caller: &Caller, global_dir: &Path, _settings: &BTreeMap<String, Value>) -> String {
    let who = caller.chat_name.as_ref().map_or_else(|| "this seat".to_string(), |s| format!("seat '{s}'"));
    let state = match caller.seat {
        KeySeat::NoKey => "it has no seat key (FLEETD_KEY_FILE is unset)",
        KeySeat::UncheckedHome => return format!("[fleet chat] SessionStart did not check the key for {who}: the launcher did not set FLEET_HOME or MELD_HOME. This hook joined no room."),
        _ => "its FLEETD_KEY_FILE names a key this fleetd does not hold (another resident's, or no seat's)",
    };
    format!(
        "[fleet chat] {who} is not enrolled with this fleetd: {state}, so it joined no room and its hooks answer without a seat. Enroll it: {}.",
        fleetd_seats::keycheck::check_command(global_dir.parent().unwrap_or(global_dir))
    )
}

fn scope_clause(home_room: Option<&str>) -> String {
    match home_room {
        Some(room) if room != "main" => format!("; your home room {room} does NOT wake you row-by-row — catch up with fleet chat read when you wake, or arm the beacon with --ambient if the room is quiet"),
        _ => String::new(),
    }
}

fn guide_path(global_dir: &Path, settings: &BTreeMap<String, Value>) -> Option<String> {
    dir_setting(global_dir, settings, "chat.join_guide_path").filter(|p| p.is_file()).map(|p| p.to_string_lossy().into_owned())
}

/// The constitution the same reader points at (`chat.join_constitution_path`), when a file stands there.
pub(crate) fn constitution_path(global_dir: &Path, settings: &BTreeMap<String, Value>) -> Option<String> {
    dir_setting(global_dir, settings, "chat.join_constitution_path").filter(|p| p.is_file()).map(|p| p.to_string_lossy().into_owned())
}

/// Page one of the constitution whole, where a context holds none of it: a startup and a clear print it beside the banner
/// ([`answer`]), a compaction in its carry or the seat's first prompts after it (crate::powercompact::fold_carry). A resume
/// still holds it, and so does a `program` whose guide file has it: they get the pointer alone.
pub(crate) fn page_one(program: Option<&str>, global_dir: &Path, settings: &BTreeMap<String, Value>) -> Option<String> {
    if program.is_some_and(|p| fleetd_seats::guide::PAGE_ONE_IN_GUIDE.contains(&p)) {
        return None;
    }
    fleetd_seats::guide::constitution_page_one(Path::new(&constitution_path(global_dir, settings)?), fleetd_seats::guide::CONSTITUTION_CHARS_DEFAULT)
}

/// How long a second hook call for the same start may trail the first: past the hook's own timeout (18 s) it is a new one.
const SAME_START: Duration = Duration::from_secs(30);
/// The start each session was last given page one for, by global dir and session, kept for [`SAME_START`]: two calls for one
/// start print it once.
static PAGE_SAID: std::sync::Mutex<BTreeMap<(PathBuf, String), PageStamp>> = std::sync::Mutex::new(BTreeMap::new());

struct PageStamp {
    start: String,
    at: Instant,
    reservation: Option<String>,
}

impl PageStamp {
    fn covers(&self, start: &str) -> bool {
        self.start == start && self.at.elapsed() < SAME_START
    }
}

/// Whether `session` was already given page one for this `start` (its source, or a compaction's epoch).
pub(crate) fn page_said(global_dir: &Path, session: &str, start: &str) -> bool {
    let said = PAGE_SAID.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
    said.get(&(global_dir.to_path_buf(), session.to_owned())).is_some_and(|stamp| stamp.covers(start))
}

/// A compaction's inline page is independent of any outstanding start answer.
pub(crate) fn say_page(global_dir: &Path, session: &str, start: &str) {
    let mut said = PAGE_SAID.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
    said.retain(|_, stamp| stamp.at.elapsed() < SAME_START);
    said.insert((global_dir.to_path_buf(), session.to_owned()), PageStamp {
        start: start.to_owned(), at: Instant::now(), reservation: None,
    });
}

/// Reserve before answering so overlapping starts do not both print the page.
fn reserve_page(global_dir: &Path, session: &str, start: &str) -> Option<String> {
    use std::sync::atomic::{AtomicU64, Ordering};
    static NEXT: AtomicU64 = AtomicU64::new(1);
    let mut said = PAGE_SAID.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
    let key = (global_dir.to_path_buf(), session.to_owned());
    if said.get(&key).is_some_and(|stamp| stamp.covers(start)) { return None; }
    said.retain(|_, stamp| stamp.at.elapsed() < SAME_START);
    let id = NEXT.fetch_add(1, Ordering::Relaxed).to_string();
    said.insert(key, PageStamp { start: start.to_owned(), at: Instant::now(), reservation: Some(id.clone()) });
    Some(id)
}

/// A failed answer releases only its own reservation, never a newer clear or compaction.
pub(crate) fn settle_page(global_dir: &Path, args: &Map<String, Value>, delivered: bool) {
    let Some(id) = args.get("page_reservation").and_then(Value::as_str) else { return };
    let Some(session) = args.get("session").and_then(Value::as_str) else { return };
    let key = (global_dir.to_path_buf(), session.to_owned());
    let mut said = PAGE_SAID.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
    let Some(stamp) = said.get_mut(&key) else { return };
    if stamp.reservation.as_deref() != Some(id) { return; }
    if delivered { stamp.reservation = None; } else { said.remove(&key); }
}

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
    if seam.0.windowless(seat) {
        return format!(
            "[fleet chat] seat '{seat}' in room {room}. You have no window: this turn is one run of your program, and a message for you starts your next one, in this same session. So arm no `fleet chat wait` and leave nothing running. Read `fleet chat read --dm` and answer what waits before you stop.{}{}\n{CV_LINE}",
            guide_or_dot(), arc
        );
    }
    if seam.0.pane_woken(seat) {
        return format!(
            "[fleet chat] seat '{seat}' in room {room}. Fleet reaches you through your pane: a row for you is typed there as its `fleet chat read` line, so arm no `fleet chat wait` (your CLI starts no turn when a background command ends). Read `fleet chat read --dm` and your room at the start of each turn and before you stop{}{}\n{CV_LINE}",
            guide_or_dot(), arc
        );
    }
    // The one arm every beacon text teaches (fleetd_seats::wake::waiters::beacon_arm): the seat's `beacons.arm_recipes`
    // recipe, where it follows the background wait first and a Monitor --follow for expected rows, else the one-shot.
    let names = seam.0.arm_names(seat);
    let names: Vec<&str> = names.iter().map(String::as_str).collect();
    let arm = fleetd_seats::wake::waiters::beacon_arm(&names, seat, &|k| settings.get(k).cloned());
    let (monitor, expiry) = (&arm.first(), arm.expiry);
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

pub(crate) fn precompact_boundary_effect(
    call: &crate::Call,
    default_env: &BTreeMap<String, String>,
    _settings: &BTreeMap<String, Value>,
) -> Option<crate::effects::ValidatedEffect> {
    if call.payload().get("agent_id").and_then(Value::as_str).is_some_and(|a| !a.is_empty()) { return None; }
    let sid = call.payload().get("session_id").and_then(Value::as_str).filter(|s| !s.is_empty())?;
    let harness = call.harness_words().get("FLEET_AGENT_HARNESS")
        .or_else(|| call.peer_environ().unwrap_or(default_env).get("FLEET_AGENT_HARNESS"))
        .map(|s| s.trim().to_ascii_lowercase()).filter(|s| !s.is_empty())?;
    let admitted = harness == "devin";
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
    let ask = JoinAsk { pane_only: false, runtime: request.get("runtime").cloned().unwrap_or(Value::Null), room: text("room"), room_source: text("room_source"), cwd: text("cwd") };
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
    crate::hooktext::forget(global_dir, settings, daemon_home, session);
    let dropped = forget_session(&seen_dir, session, epoch);
    if let Some(chat_dir) = chat_dir { forget_steers(chat_dir, session); }
    dropped
}

fn write_py_json_atomic(path: &Path, doc: &PyJson) {
    let text = format!("{}\n", pyjson::dumps_indented(doc, 2));
    let _ = fleetd_infra::fs::replace_atomic(path, text.as_bytes(), fleetd_infra::fs::ReplaceOptions { mode: 0o644 });
}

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
    let suppression_survived =
        !clear_session_context(global_dir, settings, daemon_home, chat_dir, session, args.get("epoch"));
    if source == "compact" && !precompact {
        resume::settle(global_dir, resume_receipt_global, session, args.get("resume"));
    }
    if suppression_survived {
        return Err(format!("inject.suppression-survived: the seen-state took neither unlink nor truncate at SessionStart({})", if source.is_empty() { "?" } else { source }));
    }
    Ok(())
}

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

fn session_started(global_dir: &Path, sid: &str, pane: Option<&str>, source: &str) {
    if sid.len() > 80 || !sid.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-') { return; }
    let sd = crate::settle::session_dir(global_dir, sid);
    if fs::create_dir_all(&sd).is_err() { return; }
    let Ok(_held) = LockGuard::dir_until(&sd, Instant::now() + COUNTERS_LOCK_WAIT, COUNTERS_LOCK_STEP) else { return };
    let path = sd.join("counters.json");
    let mut doc = match fleetd_infra::fs::read_regular(&path) {
        Ok(bytes) => match std::str::from_utf8(&bytes).ok().and_then(pyjson::loads) {
            Some(doc @ PyJson::Object(_)) => doc,
            _ => return,
        },
        // Only absence starts a new ledger. A writable parent can replace even an
        // unreadable file, losing unrelated counters and settlement replay marks.
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => PyJson::Object(Vec::new()),
        Err(_) => return,
    };
    let now = fleetd_infra::time::UtcTimestamp::now().map(fleetd_infra::time::UtcTimestamp::as_unix_f64).unwrap_or(0.0);
    doc.set("session-started-at", PyJson::Float(now));
    match pane.filter(|p| !p.is_empty()) {
        Some(pane) => doc.set("session-start-pane", PyJson::str(pane)),
        None => if let PyJson::Object(pairs) = &mut doc { pairs.retain(|(k, _)| k != "session-start-pane"); },
    }
    if !source.is_empty() { doc.set("session-start-source", PyJson::str(source)); }
    write_py_json_atomic(&path, &doc);
    crate::settle::invalidate_counters_cache(&path);
}

/// Drop `<seen_dir>/<slug>.json` under its lock and clear any prior post-compact tool claim.
/// On contention defer the drop, not the epoch: PostCompact must never overwrite a vouched
/// SessionStart marker or modify a busy seen file.
fn drop_seen_file(seen_dir: &Path, session: &str) -> bool {
    crate::settle::prompt::release_post_compact_tool_claim(seen_dir, session);
    let slug = fleetd_infra::text::pk_slug(session, 60);
    let (seen, lock) = (seen_dir.join(format!("{slug}.json")), seen_dir.join(format!("{slug}.json.lock")));
    if !seen_dir.is_dir() {
        return true;
    }
    let lock_ok = fleetd_infra::fs::open_no_follow(&lock, OpenOptions::new().append(true).create(true), true)
        .and_then(|f| f.metadata()).is_ok_and(|m| m.is_file());
    if !lock_ok { return false; }
    match LockGuard::exclusive_until(&lock, Instant::now() + SEEN_LOCK_WAIT, COUNTERS_LOCK_STEP) {
        Ok(held) => drop_locked_seen(&seen, &held),
        Err(e) if e.kind() == std::io::ErrorKind::TimedOut => {
            let pending = seen.with_extension("json.reset");
            fleetd_infra::fs::open_no_follow(&pending, OpenOptions::new().write(true).create_new(true), true)
                .is_ok() || reset_pending(&seen)
        }
        Err(_) => false,
    }
}

pub(crate) fn reset_pending(seen: &Path) -> bool {
    fs::symlink_metadata(seen.with_extension("json.reset")).is_ok_and(|m| m.is_file())
}

pub(crate) fn drop_locked_seen(seen: &Path, _held: &LockGuard) -> bool {
    let dropped = fs::remove_file(seen).map_or_else(|e| e.kind() == std::io::ErrorKind::NotFound, |()| true);
    if !dropped {
        let truncated = fleetd_infra::fs::open_no_follow(seen, OpenOptions::new().write(true), true)
            .and_then(|f| if f.metadata()?.is_file() { f.set_len(0) } else { Err(std::io::ErrorKind::InvalidInput.into()) })
            .is_ok();
        if !truncated { return false; }
    }
    let _ = fs::remove_file(seen.with_extension("json.reset"));
    true
}

/// Drop only `<seen_dir>/<slug>.json` under its lock without touching `.epoch` (for `PostCompact`,
/// where `SessionStart(compact)` may have already stamped a vouched epoch marker).
pub(crate) fn forget_seen_only(
    global_dir: &Path,
    settings: &BTreeMap<String, Value>,
    daemon_home: Option<&str>,
    session: &str,
) -> bool {
    if session.is_empty() {
        return true;
    }
    let seen_dir = crate::settle::inject_seen_dir(global_dir, settings, daemon_home);
    drop_seen_file(&seen_dir, session)
}

/// Promote `<seen_dir>/<slug>.json.epoch` to `{"source":"compact","vouch":"postcompact"}` on
/// `PostCompact`, without overwriting an already-vouched `SessionStart(compact)` marker.
pub(crate) fn promote_postcompact_epoch(
    global_dir: &Path,
    settings: &BTreeMap<String, Value>,
    daemon_home: Option<&str>,
    session: &str,
) {
    if session.is_empty() {
        return;
    }
    let seen_dir = crate::settle::inject_seen_dir(global_dir, settings, daemon_home);
    if !crate::settle::prompt::is_vouched_compact_epoch(&seen_dir, session) {
        crate::settle::prompt::release_post_compact_tool_claim(&seen_dir, session);
        let path = seen_dir.join(format!("{}.json.epoch", fleetd_infra::text::pk_slug(session, 60)));
        let _ = fs::remove_file(&path);
        if fs::create_dir_all(&seen_dir).is_ok() {
            let mut doc = PyJson::Object(Vec::new());
            doc.set("source", PyJson::str("compact"));
            doc.set("vouch", PyJson::str("postcompact"));
            write_py_json_atomic(&path, &doc);
            sweep_epochs(&seen_dir);
        }
    }
}

fn forget_session(seen_dir: &Path, session: &str, epoch: Option<&Value>) -> bool {
    if !drop_seen_file(seen_dir, session) {
        return false;
    }
    mark_epoch(seen_dir, session, epoch);
    true
}

fn mark_epoch(seen_dir: &Path, session: &str, epoch: Option<&Value>) {
    crate::settle::prompt::release_post_compact_tool_claim(seen_dir, session);
    let path = seen_dir.join(format!("{}.json.epoch", fleetd_infra::text::pk_slug(session, 60)));
    let _ = fs::remove_file(&path);
    let Some(Value::Object(map)) = epoch else { return };
    if map.is_empty() || fs::create_dir_all(seen_dir).is_err() { return; }
    let mut doc = PyJson::Object(Vec::new());
    for (k, v) in map { doc.set(k, v.as_str().map_or_else(|| PyJson::Null, PyJson::str)); }
    write_py_json_atomic(&path, &doc);
    sweep_epochs(seen_dir);
}

fn sweep_epochs(seen_dir: &Path) {
    let Ok(entries) = fs::read_dir(seen_dir) else { return };
    let now = std::time::SystemTime::now();
    for entry in entries.flatten() {
        let path = entry.path();
        let name = path.to_string_lossy();
        if !name.ends_with(".epoch") && !name.ends_with(".tool-claim") { continue; }
        let old = fs::metadata(&path).and_then(|m| m.modified()).ok().and_then(|t| now.duration_since(t).ok());
        if old.is_some_and(|age| age.as_secs() > SEEN_TTL_S) { let _ = fs::remove_file(&path); }
    }
}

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
    fn an_unlinked_file_has_no_held_name() {
        let root = std::env::temp_dir().join(format!("sessionstart-unlinked-{}", std::process::id()));
        fs::create_dir(&root).unwrap();
        let dir = HeldDirectory::open(&root).unwrap();
        let path = root.join("ordinary-file");
        let file = std::fs::File::create_new(&path).unwrap();
        fs::remove_file(&path).unwrap();
        let meta = file.metadata().unwrap();
        assert_eq!(meta.nlink(), 0);
        let held = links_all_held(&dir, meta.dev(), meta.ino(), meta.nlink());
        fs::remove_dir(&root).unwrap();
        assert!(!held, "no name left in the held directory");
    }

    #[test]
    fn forget_session_does_not_block_on_fifo_lock() {
        static SEQ: AtomicU64 = AtomicU64::new(1);
        let n = SEQ.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!("g5-sessstart-w3-fifo-{}-{n}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();

        let session = "sess-fifo-lock";
        let lock = dir.join(format!("{}.json.lock", fleetd_infra::text::pk_slug(session, 60)));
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
