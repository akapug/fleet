//! Owns: the `seat.facts` publisher (fold card, door), plus the hook-side seat reads (seatlive, seatwho,
//! seat_reading/role, `_seat`) that TS rules consume.
//!
//! ## NOT covered; each stays `Unknown` with a `details` reason a caller can see
//! - `retired`, `expected`, `program`, `turn`, `listener`, `line`, `answered` — the roster, live sets, census, pane and
//!   hook/transcript reads [`crate::gather`] owns; it calls this reader and fills them.
//! - `harness`, `hooks` — no rule reads them (harnessver, `seatpins.reading`).

use crate::pytext::{py_str, py_truthy};
use crate::lifecycle::{PARK_HOLDS, PARK_PHASES, PARK_TERMINAL};
use crate::state::Facts;
use crate::wake::{rest, Reader};
use crate::{Fact, SeatRecord};
use fleetd_infra::time::parse_ts_epoch;
use serde_json::Value;
use std::collections::BTreeMap;
use std::path::Path;

pub const SETTINGS_KEPT: &str = "kept";
pub const SETTINGS_MISSING: &str = "missing";
pub const VENDOR_CLI: &str = "vendor-cli";
pub const CLAUDE_NATIVE: &str = "claude-native";
pub const CLAUDE_PROXY: &str = "claude-proxy";

pub const FREEZE_RECORD_DIR: &str = "freeze";


const KEY_DRIVER_STATE: &str = "driver_state";
const KEY_WALL_PARK: &str = "wall_park";
const KEY_STARTED_AT: &str = "started_at";

/// One on-disk source, read to exactly one of three answers.
///
/// The type is the cure: there is no `Option<Value>` a caller can `unwrap_or_default` into an empty answer,
/// because an absent file and a broken one are different variants. Every reader matches all three.
#[derive(Debug, Clone, PartialEq)]
pub enum Source {
    /// The file is not there. An answer, not an error.
    Absent,
    /// The file parsed.
    Read(Value),
    /// A read or decode failed. The answer is UNKNOWN; this carries why.
    Unread(String),
}

/// One seat record as the reader receives it: absent, read, or unreadable.
#[derive(Debug, Clone, Copy)]
pub enum RecordInput<'a> {
    /// No record file names this seat.
    Absent,
    /// A record, read.
    Read(&'a SeatRecord),
    /// A record file exists but would not read; the reason is carried.
    Unread(&'a str),
}

impl<'a> RecordInput<'a> {
    fn read(self) -> Option<&'a SeatRecord> {
        match self {
            RecordInput::Read(record) => Some(record),
            _ => None,
        }
    }

    fn unread_reason(self) -> Option<String> {
        match self {
            RecordInput::Unread(why) => Some(format!("its seat record would not read: {why}")),
            _ => None,
        }
    }
}

/// Bounds on the one directory-shaped read (`projects/` under a config home); what was skipped is reported in [`Reading::skipped`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Bounds {
    /// The most `projects/` entries one `saved` read will scan.
    pub max_project_dirs: usize,
}

impl Default for Bounds {
    fn default() -> Self {
        Self {
            max_project_dirs: 4096,
        }
    }
}

/// A facts read: the assembled [`Facts`] plus every bound that was hit.
#[derive(Debug, Clone, PartialEq)]
pub struct Reading {
    pub facts: Facts,
    /// One line per directory-shaped read a bound truncated: what was skipped, and why absence is therefore
    /// unproven for the fact it feeds.
    pub skipped: Vec<String>,
    /// The rest record exists and would not read (`paused` and, with no down mark, `stopped` are Unknown for it).
    pub rest_unread: bool,
    /// The seat record would not read ([`RecordInput::Unread`]).
    pub record_unread: bool,
}

/// What `facts` needs to run: the fleet global dir, the freeze dir name, and the bounds.
#[derive(Debug, Clone)]
pub struct Loadout<'a> {
    pub global_dir: &'a Path,
    pub freeze_dir: &'a str,
    pub bounds: Bounds,
}

impl<'a> Loadout<'a> {
    /// The shipped defaults, over one global dir.
    pub fn new(global_dir: &'a Path) -> Self {
        Self {
            global_dir,
            freeze_dir: FREEZE_RECORD_DIR,
            bounds: Bounds::default(),
        }
    }
}

#[derive(Debug, Clone, Copy)]
pub struct Inputs<'a> {
    pub seat: &'a str,
    pub record: RecordInput<'a>,
    pub row_session: Option<&'a str>,
}

/// Read one seat's file-shaped facts at `now` (epoch seconds). Thin: files in, [`Facts`] out.
pub fn read(loadout: &Loadout<'_>, inputs: &Inputs<'_>, now: f64) -> Reading {
    let mut facts = Facts::default();
    let mut skipped = Vec::new();
    let mut det: BTreeMap<String, String> = BTreeMap::new();
    let record = inputs.record.read();
    let unread = inputs.record.unread_reason();

    let (archived, archived_why) = archived(loadout, inputs.seat);
    facts.archived = archived;
    note(&mut det, "archived", archived_why);

    let rest_src = crate::wake::read::rest_record(loadout.global_dir, inputs.seat);
    let live_rest = match &rest_src {
        Reader::Read(rec) if !rest::over(rec, now) => Some(rec),
        _ => None,
    };
    let rest_owners = rest::owner_names(loadout.global_dir);
    let rest_phrase = |rec: &rest::RestRecord| rest::phrase_named(rec, &rest_owners);
    let (paused, paused_why) = match &rest_src {
        Reader::Unknown(why) => (Fact::Unknown, Some(why.clone())),
        _ => (Fact::Bool(live_rest.is_some()), live_rest.map(rest_phrase)),
    };
    facts.paused = paused;
    note(&mut det, "paused", paused_why);
    let (mut stopped, mut stopped_why) = if unread.is_some() {
        // The down mark lives on the record; unread, it cannot be proven absent, so stopped is UNKNOWN
        // (the marked departure; a `true` down would still make it stopped).
        (Fact::Unknown, unread.clone())
    } else {
        match (record.and_then(crate::lifecycle::down_of), &rest_src) {
            (Some(mark), _) => (Fact::Bool(true), Some(rest::describe_down(&mark))),
            (None, Reader::Unknown(why)) => (Fact::Unknown, Some(why.clone())),
            (None, _) => (Fact::Bool(live_rest.is_some()), live_rest.map(rest_phrase)),
        }
    };

    let (park, park_why) = park_of(inputs.record);
    if unread.is_none() {
        if let Some(why) = &park_why {
            if matches!(park, Fact::Unknown | Fact::Word(_)) {
                stopped = Fact::Bool(true);
                stopped_why = Some(why.clone());
            }
        }
    }
    facts.park = park;
    note(&mut det, "park", park_why);
    facts.stopped = stopped;
    note(&mut det, "stopped", stopped_why);

    let (frozen, frozen_why) = frozen(loadout, inputs.seat, now);
    facts.frozen = frozen;
    note(&mut det, "frozen", frozen_why);

    let ((saved, saved_why), (settings, settings_why)) = match &unread {
        Some(why) => (
            (Fact::Unknown, Some(why.clone())),
            (Fact::Unknown, Some(why.clone())),
        ),
        None => saved_and_settings(loadout, &mut skipped, inputs, record),
    };
    facts.saved = saved;
    note(&mut det, "saved", saved_why);
    facts.settings = settings;
    note(&mut det, "settings", settings_why);

    let (coordinator, coordinator_why) = match &unread {
        Some(why) => (Fact::Unknown, Some(why.clone())),
        None => coordinator(record),
    };
    facts.coordinator = coordinator;
    note(&mut det, "coordinator", coordinator_why);

    let (hookless, hookless_why) = match &unread {
        Some(why) => (Fact::Unknown, Some(why.clone())),
        None => hookless(record),
    };
    facts.hookless = hookless;
    note(&mut det, "hookless", hookless_why);

    // Every fact this module does not cover stays Unknown (its `Facts::default`), with a reason so a
    // caller reading `details` sees why. A covered fact's reason is never overwritten here.
    for (name, who) in [
        ("retired", "the retirement record, roster and live sets (gather)"),
        ("expected", "the live set and roster (gather)"),
        ("program", "the process census"),
        ("turn", "the census, pane and hook readers"),
        ("listener", "the pane and hook readers"),
        ("line", "the pane reader"),
        ("harness", "the census reader"),
        ("answered", "the hook record reader (sessions)"),
        ("hooks", "the pin reader (home)"),
    ] {
        det.entry(name.to_owned())
            .or_insert_with(|| format!("not read here: it needs {who}"));
    }

    det.retain(|_, why| !why.is_empty());
    facts.details = det;
    Reading {
        facts,
        skipped,
        rest_unread: matches!(rest_src, Reader::Unknown(_)),
        record_unread: unread.is_some(),
    }
}

/// Store a fact's reason, if non-empty. An absent source's benign default has no reason and so leaves none.
fn note(det: &mut BTreeMap<String, String>, name: &str, why: Option<String>) {
    if let Some(why) = why {
        if !why.is_empty() {
            det.insert(name.to_owned(), why);
        }
    }
}

// -- the tri-state JSON read ------------------------------------------------------------------

/// Read one JSON file into a [`Source`]. Missing is `Absent`; an I/O or decode failure is `Unread`.
pub(crate) fn read_json(path: &Path) -> Source {
    match fleetd_infra::filecache::read_bounded(path, 1 << 20) {
        Ok(bytes) => match serde_json::from_slice::<Value>(&bytes) {
            Ok(value) => Source::Read(value),
            Err(err) => Source::Unread(format!("{} unreadable ({err})", path.display())),
        },
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Source::Absent,
        Err(err) => Source::Unread(format!("{} unreadable ({err})", path.display())),
    }
}

/// A JSON number as a finite `f64`, refusing bools (Python's `isinstance(x, (int, float)) and not
/// isinstance(x, bool)`).
pub(crate) fn num(value: &Value) -> Option<f64> {
    match value {
        Value::Number(number) => number.as_f64().filter(|n| n.is_finite()),
        _ => None,
    }
}

/// Python's `isinstance(value, (int, float))`, which admits a bool as 0/1.
pub(crate) fn num_or_bool(value: &Value) -> Option<f64> {
    match value {
        Value::Bool(flag) => Some(f64::from(u8::from(*flag))),
        other => num(other),
    }
}


/// `archive.read` then the live/phrase split, through the one port ([`crate::record::archive_live`]). An absent seat,
/// or one whose name is invalid, is `false`; an unreadable or shape-invalid record is `Unknown`; an ended record is
/// `false`; a standing one is `true`.
fn archived(loadout: &Loadout<'_>, seat: &str) -> (Fact, Option<String>) {
    match crate::record::archive_live(loadout.global_dir, seat) {
        Ok((Some(rec), _)) => (Fact::Bool(true), Some(crate::record::archive_phrase(&rec))),
        Ok((None, None)) => (Fact::Bool(false), None),
        Ok((None, Some(err))) | Err(err) => (Fact::Unknown, Some(err.to_string())),
    }
}


fn park_of(record: RecordInput<'_>) -> (Fact, Option<String>) {
    if let Some(why) = record.unread_reason() {
        return (Fact::Unknown, Some(why));
    }
    let Some(record) = record.read() else {
        return (Fact::Bool(false), None);
    };
    let Some(held) = record.rest.get(KEY_WALL_PARK) else {
        return (Fact::Bool(false), None);
    };
    if !custody_ok(held, record) {
        return (Fact::Unknown, Some("wall park custody UNKNOWN".to_owned()));
    }
    let phase = held["phase"].as_str().expect("custody_ok checked a string");
    if PARK_TERMINAL.contains(&phase) {
        return (Fact::Bool(false), None);
    }
    let id = held["id"].as_str().expect("custody_ok checked a string");
    (
        Fact::word(phase),
        Some(format!(
            "seat wall park {id} is {phase}; unpark releases only this machine hold"
        )),
    )
}

fn custody_ok(held: &Value, record: &SeatRecord) -> bool {
    let Some(object) = held.as_object() else {
        return false;
    };
    let phase_ok = object
        .get("phase")
        .and_then(Value::as_str)
        .is_some_and(|phase| PARK_PHASES.contains(&phase));
    let id_ok = object
        .get("id")
        .and_then(Value::as_str)
        .is_some_and(|id| !id.is_empty());
    let binding_ok = object
        .get("binding")
        .and_then(|binding| binding.get("seat"))
        .and_then(Value::as_str)
        == record.seat.as_deref();
    let process_ok = object
        .get("process")
        .and_then(|process| process.get("pid"))
        .and_then(Value::as_i64)
        .is_some_and(|pid| pid > 0);
    let reset_ok = object
        .get("reset_at")
        .and_then(num)
        .is_some_and(|reset| reset > 0.0);
    let hold_ok = object
        .get("hold")
        .and_then(Value::as_str)
        .is_some_and(|hold| PARK_HOLDS.contains(&hold));
    phase_ok && id_ok && binding_ok && process_ok && reset_ok && hold_ok
}



pub(crate) fn frozen(loadout: &Loadout<'_>, seat: &str, now: f64) -> (Fact, Option<String>) {
    let path = loadout
        .global_dir
        .join(".state")
        .join(loadout.freeze_dir)
        .join(format!("{seat}.json"));
    match read_json(&path) {
        Source::Absent => (Fact::Bool(false), None),
        Source::Unread(why) => (Fact::Unknown, Some(why)),
        Source::Read(doc) => {
            let Some(object) = doc.as_object() else {
                return (Fact::Bool(false), None);
            };
            let until = object.get("until").and_then(|until| match until {
                Value::String(text) => parse_ts_epoch(text),
                Value::Bool(flag) => Some(f64::from(u8::from(*flag))),
                other => num(other),
            });
            if until.is_some_and(|until| until <= now) {
                return (Fact::Bool(false), None);
            }
            let said = if py_truthy(object.get("until")) {
                py_str(object.get("until"))
            } else {
                "thawed".to_owned()
            };
            (
                Fact::Bool(true),
                Some(format!(
                    "a freeze record stands, until {said} (actor not recorded)"
                )),
            )
        }
    }
}


/// `coordinator_read`: no `driver_state` is `false`; an `exit.json` that will not read, is not an object, dates
/// no time, or cannot be anchored to this record's start is `Unknown`; an absent exit is `false`; an exit dated
/// at or after the start is `true`.
pub(crate) fn coordinator(record: Option<&SeatRecord>) -> (Fact, Option<String>) {
    let Some(record) = record else {
        return (Fact::Bool(false), None);
    };
    let Some(directory) = record.rest.get(KEY_DRIVER_STATE).and_then(Value::as_str) else {
        return (Fact::Bool(false), None);
    };
    let ended = match read_json(&Path::new(directory).join("exit.json")) {
        Source::Absent => return (Fact::Bool(false), None),
        Source::Unread(why) => return (Fact::Unknown, Some(format!("its coordinator's {why}"))),
        Source::Read(doc) => doc,
    };
    let Some(object) = ended.as_object() else {
        return (
            Fact::Unknown,
            Some("its coordinator's exit.json is not an object".to_owned()),
        );
    };
    let Some(at) = object.get("at").and_then(num) else {
        return (
            Fact::Unknown,
            Some("its coordinator's exit.json carries no time to date it".to_owned()),
        );
    };
    let Some(started) = coordinator_started(record) else {
        return (
            Fact::Unknown,
            Some("its record names no start to anchor the coordinator's exit against".to_owned()),
        );
    };
    if at < started {
        return (Fact::Bool(false), None);
    }
    let rc = py_str(ended.get("rc"));
    let line = if py_truthy(ended.get("line")) {
        one_line(&py_str(ended.get("line")), 200)
    } else {
        String::new()
    };
    let tail = if line.is_empty() {
        String::new()
    } else {
        format!(": {line}")
    };
    (
        Fact::Bool(true),
        Some(format!(
            "its coordinator has exited (rc {rc}) and nothing takes the next row{tail}"
        )),
    )
}

fn coordinator_started(record: &SeatRecord) -> Option<f64> {
    if let Some(at) = record.rest.get(KEY_STARTED_AT).and_then(num) {
        return Some(at);
    }
    record.ts.as_deref().and_then(parse_ts_epoch)
}


type Pair = (Fact, Option<String>);

pub fn saved_settings(loadout: &Loadout<'_>, inputs: &Inputs<'_>) -> (Pair, Pair) {
    match inputs.record.unread_reason() {
        Some(why) => ((Fact::Unknown, Some(why.clone())), (Fact::Unknown, Some(why))),
        None => saved_and_settings(loadout, &mut Vec::new(), inputs, inputs.record.read()),
    }
}

fn saved_and_settings(
    loadout: &Loadout<'_>,
    skipped: &mut Vec<String>,
    inputs: &Inputs<'_>,
    record: Option<&SeatRecord>,
) -> (Pair, Pair) {
    if record.and_then(remote_node).is_some() {
        return (
            (
                Fact::Unknown,
                Some("the node's saved sessions are not measured here".to_owned()),
            ),
            (
                Fact::Unknown,
                Some("the node's settings are not measured here".to_owned()),
            ),
        );
    }
    let session = record
        .and_then(|r| r.session.as_deref())
        .filter(|s| !s.is_empty())
        .or(inputs.row_session)
        .filter(|s| !s.is_empty());
    let harness = record.and_then(|r| r.harness.as_deref());
    if harness == Some(VENDOR_CLI) {
        return (
            vendor_saved(loadout.global_dir, record, session, inputs.seat),
            (
                Fact::word(SETTINGS_KEPT),
                Some("its record holds the start recipe".to_owned()),
            ),
        );
    }
    let home_dir = record.and_then(|r| r.config_home.as_deref());
    let mut settings = (
        Fact::word(SETTINGS_MISSING),
        Some("its record names no config home, so no start can be built from it".to_owned()),
    );
    if harness == Some(CLAUDE_NATIVE) && home_dir.is_some() {
        settings = (
            Fact::word(SETTINGS_KEPT),
            Some("its record holds the start recipe (config home, model, launch words)".to_owned()),
        );
    }
    if harness == Some(CLAUDE_PROXY) {
        let kept = record.is_some_and(|r| {
            !matches!(
                r.rest.get("source").and_then(Value::as_str),
                Some("old" | "minted")
            ) || r
                .launch_sh
                .as_deref()
                .is_some_and(|sh| !sh.is_empty() && Path::new(sh).exists())
        });
        settings = if kept {
            (
                Fact::word(SETTINGS_KEPT),
                Some("its config home and recipe are kept".to_owned()),
            )
        } else {
            (
                Fact::word(SETTINGS_MISSING),
                Some("no launch.sh: nothing minted to resume".to_owned()),
            )
        };
    }
    let (Some(session), Some(home_dir)) = (session, home_dir) else {
        return (
            (
                Fact::Bool(false),
                Some(format!("no session is recorded for {}", inputs.seat)),
            ),
            settings,
        );
    };
    let folder = Path::new(home_dir).join("projects");
    if harness == Some(CLAUDE_NATIVE) && !folder.is_dir() {
        return (
            (
                Fact::Unknown,
                Some("its config home isn't here, which proves no transcript's absence".to_owned()),
            ),
            (Fact::Unknown, settings.1),
        );
    }
    // A packed transcript is a saved one: the start puts the plain file back.
    let holds = |project: &str| ["jsonl", "jsonl.zst"].iter().any(|ext| folder.join(project).join(format!("{session}.{ext}")).exists());
    if let Some(worktree) = record.and_then(|r| r.worktree.as_deref()) {
        if holds(&munge(worktree)) {
            return (saved_true(), settings);
        }
    }
    match listed(&folder, loadout.bounds.max_project_dirs) {
        Listing::Missing => {}
        Listing::Truncated(total) => {
            skipped.push(format!(
                "{}: {total} entries, scanned {}; absence of its transcript is unproven",
                folder.display(),
                loadout.bounds.max_project_dirs
            ));
            return (
                (
                    Fact::Unknown,
                    Some(format!(
                        "its config home holds {total} project folders and the scan stopped at {}; absence of its transcript is unproven",
                        loadout.bounds.max_project_dirs
                    )),
                ),
                settings,
            );
        }
        Listing::Names(names) => {
            if names
                .iter()
                .any(|name| holds(name))
            {
                return (saved_true(), settings);
            }
        }
    }
    let short: String = session.chars().take(8).collect();
    (
        (
            Fact::Bool(false),
            Some(format!(
                "no transcript of session {short} under its config home"
            )),
        ),
        settings,
    )
}

/// Whether a vendor seat's conversation is saved, read where its CLI keeps it and agreeing with what `fleet seat
/// resume` does: a launcher's own session file (pi), else the recorded session in its family's store (agy and
/// cursor by path, Devin and OpenCode by their databases). A CLI whose store fleet does not read is UNKNOWN, never
/// "nothing is saved".
fn vendor_saved(global: &Path, record: Option<&SeatRecord>, session: Option<&str>, seat: &str) -> Pair {
    let unknown = |why: String| (Fact::Unknown, Some(why));
    let Some(Ok(Value::Object(map))) = record.map(serde_json::to_value) else {
        return unknown("its seat record does not re-encode as an object".to_owned());
    };
    if let Some(file) = crate::recipe::own_session_file(&map) {
        if let Some(path) = file.as_ref().ok().filter(|p| matches!(p.try_exists(), Ok(false))) {
            return (Fact::Bool(false), Some(format!("its launcher keeps no session file at {}", path.display())));
        }
        return match crate::recipe::own_session(&map) {
            (Some(own), _) => (Fact::Bool(true), Some(format!("its launcher's session file holds session {own}"))),
            (None, why) => unknown(why.unwrap_or_default()),
        };
    }
    let family = crate::recipe::program_row(&map).map_or("", |f| f.name);
    let Some(port) = crate::recipe::resume_port(&map) else {
        return unknown("fleet does not know where its CLI keeps its sessions".to_owned());
    };
    let Some(session) = session else {
        return (Fact::Bool(false), Some(format!("no session is recorded for {seat}")));
    };
    let held = match port.session_store {
        Some(store) => crate::recipe::store_holds(&map, store, session),
        None if family == "devin" => crate::devinstore::holds(&map, session),
        None if family == "opencode" => crate::opencodestore::holds(global, seat, &map, session),
        None => Err(format!("fleet does not read where {family} keeps its sessions")),
    };
    match held {
        Ok(true) => (Fact::Bool(true), Some(format!("its {family} store holds session {session}"))),
        Ok(false) => (Fact::Bool(false), Some(format!("its {family} store holds no session {session}"))),
        Err(why) => unknown(format!("{why}, so whether session {session} is saved is UNKNOWN")),
    }
}

fn saved_true() -> Pair {
    (
        Fact::Bool(true),
        Some("its newest session transcript is on disk".to_owned()),
    )
}

/// The bounded `projects/` listing.
enum Listing {
    Missing,
    Names(Vec<String>),
    Truncated(usize),
}

fn listed(folder: &Path, bound: usize) -> Listing {
    let Ok(entries) = std::fs::read_dir(folder) else {
        return Listing::Missing;
    };
    let mut names = Vec::new();
    let mut total = 0;
    for entry in entries.flatten() {
        total += 1;
        if names.len() < bound {
            if let Some(name) = entry.file_name().to_str() {
                names.push(name.to_owned());
            }
        }
    }
    if total > bound {
        Listing::Truncated(total)
    } else {
        Listing::Names(names)
    }
}

fn munge(path: &str) -> String {
    path.replace(['/', '.'], "-")
}

/// `procs.remote_node` (procs.py): the process namespace a record owns; hub/local are launch aliases, not remote.
fn remote_node(record: &SeatRecord) -> Option<&str> {
    match record.rest.get("node").and_then(Value::as_str) {
        Some(node) if !matches!(node, "" | "hub" | "local") => Some(node),
        _ => None,
    }
}


pub(crate) fn hookless(record: Option<&SeatRecord>) -> Pair {
    let Some(record) = record else { return (Fact::Bool(false), None) };
    let map = match serde_json::to_value(record) {
        Ok(Value::Object(map)) => map,
        _ => return (Fact::Unknown, Some("its seat record does not re-encode as an object".to_owned())),
    };
    (Fact::Bool(crate::recipe::hookless(record.harness.as_deref().unwrap_or(""), Some(&map))), None)
}

// -- the seat's model (cli_autocompact `SeatModels`/`model_of_record`, seat_facts_publish `model_of`) ----
//
// Not part of [`read`]: the `seat.facts` publisher's fallback for a board row that names no `upstream_model`.
// The model is what the seat's session last answered with — the newest non-sidechain assistant row's
// `message.model` in the transcript's tail — else the record's own `model`, else None.

/// `model_of_record(record, tail)`: the session transcript's newest main-chain assistant model ([`fleetd_infra::transcript::served_model`]), else the record's `model`.
pub fn seat_model(record: Option<&Value>, tail_bytes: usize) -> Option<String> {
    let rec = record?;
    let from_transcript = || {
        let home = rec.get("config_home")?.as_str()?;
        let session = rec.get("session")?.as_str()?;
        fleetd_infra::transcript::served_model(home, session, tail_bytes)
    };
    from_transcript().or_else(|| {
        rec.get("model")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty() && *s != "UNKNOWN")
            .map(str::to_owned)
    })
}

/// `transcripts.newest_transcript(home, session)`, which lives in fleetd-infra so duty 4's commit door reads it too.
pub use fleetd_infra::transcript::newest_transcript;

// -- small helpers ----------------------------------------------------------------------------

/// `" ".join(str(value or "").split())`, truncated to `cap` characters.
fn one_line(text: &str, cap: usize) -> String {
    crate::pytext::one_line(text).chars().take(cap).collect()
}

pub(crate) fn session_model(record: &serde_json::Map<String, Value>, tail_bytes: u64) -> Option<String> {
    model_read(record, tail_bytes).map(|(model, _)| model)
}

/// [`session_model`] beside where it was read: `transcript`, or `seat-record` for a program whose transcript fleet reads none of.
fn model_read(record: &serde_json::Map<String, Value>, tail_bytes: u64) -> Option<(String, &'static str)> {
    let from_tx = || -> Option<String> {
        let home = record.get("config_home").and_then(Value::as_str)?;
        let session = record
            .get("session")
            .and_then(Value::as_str)
            .filter(|s| crate::record::valid_name(s) && *s != "." && *s != "..")?;
        let tail = usize::try_from(tail_bytes).unwrap_or(usize::MAX);
        fleetd_infra::transcript::served_model(home, session, tail)
    };
    from_tx().map(|m| (m, "transcript")).or_else(|| {
        record.get("model").and_then(Value::as_str).map(str::trim).filter(|s| !s.is_empty() && *s != "UNKNOWN").map(|m| (m.to_owned(), "seat-record"))
    })
}

/// The model a seat runs at this moment, the family that trained it ([`crate::record::model_family`]) and where the model was
/// read, as the word a seat's agreement is stamped with: null for what does not read. The seat's program names no family.
pub fn model_stamp(settings_root: &Path, record: Option<&serde_json::Map<String, Value>>) -> Value {
    let settings = crate::duty::read_settings_map(settings_root).unwrap_or_default();
    let tail = settings.get("seats.transcript_tail_bytes").and_then(Value::as_u64).filter(|&n| n > 0).unwrap_or(262_144);
    let read = record.and_then(|r| model_read(r, tail));
    let family = read.as_ref().and_then(|(m, _)| crate::record::model_family(m, &crate::record::name_families_table(settings_root)));
    serde_json::json!({"model": read.as_ref().map(|(m, _)| m), "family": family, "source": read.as_ref().map(|(_, s)| s)})
}
