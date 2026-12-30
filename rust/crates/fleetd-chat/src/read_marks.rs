//! Per-project, non-log, crash-safe monotonic read marks (`read-marks.json`).

use fleetd_infra::duty::CliAnswer;
use fleetd_infra::fs::{read_regular, replace_atomic, ReplaceError, ReplaceOptions};
use serde_json::Value;
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

/// `actor -> room -> mark`, the shape `read-marks.json` holds.
type Marks = BTreeMap<String, BTreeMap<String, u64>>;

/// Sidecar filename inside the store directory.
pub const FILE_NAME: &str = "read-marks.json";

/// In-memory view + on-disk sidecar for per-actor, per-room monotonic read marks.
#[derive(Debug, Clone)]
pub struct ReadMarksStore {
    path: PathBuf,
    marks: Marks,
}

/// Read the sidecar's bytes and take the marks out of them. Anything that is not an object of
/// objects of numbers is an error, never an empty set: a mark read as none would send the actor
/// back to the start of the room.
fn parse_marks(path: &Path, bytes: &[u8]) -> Result<Marks, String> {
    let value: Value =
        serde_json::from_slice(bytes).map_err(|e| format!("{} is not JSON: {e}", path.display()))?;
    let Value::Object(actors) = value else {
        return Err(format!("{} holds a {}, not an object of actors", path.display(), kind_of(&value)));
    };
    let mut out: Marks = BTreeMap::new();
    for (actor, rooms) in actors {
        let Value::Object(rooms) = rooms else {
            return Err(format!("{FILE_NAME}: actor '{actor}' holds a {}, not an object of rooms", kind_of(&rooms)));
        };
        let mut row = BTreeMap::new();
        for (room, mark) in rooms {
            let Some(n) = mark.as_u64() else {
                return Err(format!("{FILE_NAME}: {actor}/{room} holds a {}, not a number", kind_of(&mark)));
            };
            row.insert(room, n);
        }
        out.insert(actor, row);
    }
    Ok(out)
}

/// What a parsed value is, for an error line: the JSON kind's own word.
fn kind_of(value: &Value) -> &'static str {
    match value {
        Value::Null => "null",
        Value::Bool(_) => "bool",
        Value::Number(_) => "number",
        Value::String(_) => "string",
        Value::Array(_) => "array",
        Value::Object(_) => "object",
    }
}

impl ReadMarksStore {
    /// Open `<dir>/read-marks.json`.
    ///
    /// - Absent file opens cleanly empty.
    /// - Corrupt JSON, non-object JSON, or unreadable file returns `Err(...)` (fail-closed).
    pub fn open(dir: &Path) -> Result<Self, String> {
        let path = dir.join(FILE_NAME);
        let marks = match read_regular(&path) {
            Ok(bytes) => parse_marks(&path, &bytes)?,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Marks::new(),
            Err(e) => return Err(format!("{} cannot be read: {e}", path.display())),
        };
        Ok(Self { path, marks })
    }

    /// Advance `(actor, room)` monotonically up to `up_to`, returning `(current_mark, moved_forward)`.
    ///
    /// - Rejects empty `actor` or empty `room` with `Err(...)`.
    /// - If `up_to <= prev`, leaves memory and disk untouched and returns `Ok((prev, false))`.
    /// - If `up_to > prev`, persists atomically via `fleetd_infra::fs::replace_atomic` (`0o600`,
    ///   fsynced) and returns `Ok((up_to, true))`.
    pub fn advance(&mut self, actor: &str, room: &str, up_to: u64) -> Result<(u64, bool), String> {
        if actor.is_empty() {
            return Err(format!("{FILE_NAME}: an actor is named, so the actor cannot be empty"));
        }
        if room.is_empty() {
            return Err(format!("{FILE_NAME}: a room is named, so the room cannot be empty"));
        }
        let prev = self.marks.get(actor).and_then(|rooms| rooms.get(room)).copied().unwrap_or(0);
        // Only an upward move touches the disk: a mark that came back, or stood still, is not news.
        if up_to <= prev {
            return Ok((prev, false));
        }
        let mut next = self.marks.clone();
        next.entry(actor.to_owned()).or_default().insert(room.to_owned(), up_to);
        let body = serde_json::to_vec(&next).map_err(|e| format!("{FILE_NAME}: {e}"))?;
        replace_atomic(&self.path, &body, ReplaceOptions { mode: 0o600 }).map_err(|e| match e {
            ReplaceError::NotPublished(err) | ReplaceError::PublishedButNotSynced(err) => err,
        })
        .map_err(|e| format!("{} cannot be written: {e}", self.path.display()))?;
        // The disk holds it before memory says so: a failed write leaves the old mark standing.
        self.marks = next;
        Ok((up_to, true))
    }

    /// Current read mark for `(actor, room)`, or `0` if unset.
    pub fn get(&self, actor: &str, room: &str) -> u64 {
        self.marks.get(actor).and_then(|rooms| rooms.get(room)).copied().unwrap_or(0)
    }

    /// All rooms with a recorded read mark for `actor`.
    pub fn for_actor(&self, actor: &str) -> BTreeMap<String, u64> {
        self.marks.get(actor).cloned().unwrap_or_default()
    }

    /// Full snapshot of all recorded read marks (`actor -> room -> mark`).
    pub fn all(&self) -> Marks {
        self.marks.clone()
    }
}

/// Production CLI entrypoint (`ChatDuty::words` -> `fleet chat read-marks`) over [`ReadMarksStore`].
pub fn serve_read_marks(dir: &Path, caller: Option<&str>, args: &[String]) -> CliAnswer {
    if args.iter().any(|a| a == "-h" || a == "--help") {
        return CliAnswer::out(0, vec![format!(
            "usage: fleet chat read-marks [--actor NAME] [--room ROOM [--up-to N]]  (sidecar: {FILE_NAME})"
        )]);
    }
    let mut actor = caller.map(str::to_owned);
    let mut room: Option<String> = None;
    let mut up_to: Option<u64> = None;
    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--actor" if i + 1 < args.len() => {
                actor = Some(args[i + 1].clone());
                i += 2;
            }
            "--room" if i + 1 < args.len() => {
                room = Some(args[i + 1].clone());
                i += 2;
            }
            "--up-to" if i + 1 < args.len() => {
                let Ok(n) = args[i + 1].parse::<u64>() else {
                    return CliAnswer::refuse(2, format!("fleet chat read-marks: invalid --up-to '{}'", args[i + 1]));
                };
                up_to = Some(n);
                i += 2;
            }
            other => return CliAnswer::refuse(2, format!("fleet chat read-marks: unknown argument '{other}'")),
        }
    }
    let mut store = match ReadMarksStore::open(dir) {
        Ok(s) => s,
        Err(why) => return CliAnswer::refuse(1, format!("fleet chat read-marks: {why}")),
    };
    if let Some(n) = up_to {
        let (Some(a), Some(r)) = (actor.as_deref(), room.as_deref()) else {
            return CliAnswer::refuse(2, "fleet chat read-marks: --up-to requires --actor and --room".into());
        };
        return match store.advance(a, r, n) {
            Ok((mark, moved)) => CliAnswer::out(0, vec![format!("{a} {r} {mark} moved={moved}")]),
            Err(why) => CliAnswer::refuse(1, format!("fleet chat read-marks: {why}")),
        };
    }
    if let (Some(a), Some(r)) = (actor.as_deref(), room.as_deref()) {
        return CliAnswer::out(0, vec![format!("{a} {r} {}", store.get(a, r))]);
    }
    if let Some(a) = actor.as_deref() {
        let lines = store.for_actor(a).into_iter().map(|(r, n)| format!("{a} {r} {n}")).collect();
        return CliAnswer::out(0, lines);
    }
    let lines = store
        .all()
        .into_iter()
        .flat_map(|(a, rooms)| rooms.into_iter().map(move |(r, n)| format!("{a} {r} {n}")))
        .collect();
    CliAnswer::out(0, lines)
}
