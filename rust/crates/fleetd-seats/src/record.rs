//! `record` — B1 registry and records (MAP.md section 4, budget 1,600).
//!
//! Owns: the `<state>/seats/<seat>.json` schema, register (sole writer), the per-seat fence lock,
//! rename lineage (`actors.json`), archive, the record-side half of the ONE rename transaction, and
//! B15 naming canon (`<provider>-<account short>-<model>` + the distance check).
//!
//! Ported from gen3, file and line cited on every branch:
//! - `fleetd/seats/register.py` — the register, its records, the fence, import, the two note writers.
//! - `fleetd/seats/archive.py` — the archive record and its readers/writers.
//! - `fleetd/seats/seatfence.py` — the per-seat wall custody fence.
//! - `fleetd/seats/rest.py` — the rename-lineage reader `_renamed_to` (`actors.json`).
//! - `fleetd/seats/names.py` — B15 naming canon.
//! - `fleetd/seats/patterns.py` — `valid_name`.
//! - `fleetd/seats/rename.py` (gen3 branch `lane/seat-rename-reach-1203`, commit `1962c6cf9`) — the
//!   pending `fleet seat rename` verb: this module builds its RECORD HALF (record move + lineage
//!   alias) and leaves chat/pane as named seams (see [`seams`]).
//!
//! SOLE WRITER. This module is the only writer of `<state>/seats/<seat>.json` in the workspace. The
//! on-disk writer is a private `fn` (`write_json_object`, not `pub`); `tests/record_teeth.rs`
//! (`no_second_source_writes_the_seat_record_path`) scans every crate's `src/` for a second write
//! site and fails on one. That check is greppable, not a type-level seal — its strength is stated in
//! the test and in the report.
//!
//! OPEN 1 (rename): the cross-duty transaction is NOT built here. The record half is a pure plan +
//! apply with rollback; [`seams::ChatIdentityRename`] (duty 9) and [`seams::PaneRetitle`] (duty 2
//! `host`) are the two named seams the composing verb calls between and after it.

use crate::{Error, SeatRecord};
use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

// -------------------------------------------------------------------------------------------------
// patterns.py — the seat-name grammar (patterns.py:4-11)
// -------------------------------------------------------------------------------------------------

/// The seat-name grammar: `patterns.py:4-11` `valid_name`, `1-64 of [A-Za-z0-9._-]`, never `.` or `..`. The one rule
/// lives in fleetd-infra (crates below this one need it too); this crate re-exports it as THE FIRST DOOR.
pub use fleetd_infra::seat_name::{valid_name, SEAT_NAME_MAX};

/// `<root>/<seat>`: a seat's own directory under a seats root, or Refused when `seat` is no seat name. A bare
/// directory join is where `..` would escape the root, so the join takes the first door's rule with it.
pub fn seat_dir(root: &Path, seat: &str) -> Result<PathBuf, Error> {
    if !valid_name(seat) {
        return Err(Error::refused(format!(
            "{seat:?} is no seat name (1-64 of [A-Za-z0-9._-], never . or ..), so it names no folder under {}",
            root.display()
        )));
    }
    Ok(root.join(seat))
}

// -------------------------------------------------------------------------------------------------
// time — epoch stamps (pk.py `epoch_ts`, `now_ts`)
// -------------------------------------------------------------------------------------------------

/// `pk.py:98` `epoch_ts`: one UTC epoch -> `%Y-%m-%dT%H:%M:%SZ`, or None when the calendar cannot
/// spell it. Out-of-range years are `None` (gen3's `strftime` raises there and `_time` catches it).
pub fn epoch_ts(epoch: f64) -> Option<String> {
    // Year 0 (-62167219200, 0000-01-01) up to 2.5e11 s (about year 9892): the range this reader has always spelled.
    let secs = epoch.floor();
    (secs.is_finite() && (-62_167_219_200.0..=2.5e11).contains(&secs)).then(|| fleetd_infra::time::epoch_ts(secs as i64))
}

/// `pk.py:89-100` `now_ts`: the current instant in the timestamp spelling above. The present instant is
/// always in range, so an empty string (gen3's `epoch_ts` raising here cannot happen for `time.time()`)
/// never surfaces.
pub fn now_ts() -> String {
    epoch_ts(now_epoch()).unwrap_or_default()
}

/// Seconds since the Unix epoch as `f64`, the shape `time.time()` returns.
pub fn now_epoch() -> f64 {
    match SystemTime::now().duration_since(UNIX_EPOCH) {
        Ok(d) => d.as_secs() as f64 + d.subsec_nanos() as f64 / 1e9,
        Err(_) => 0.0,
    }
}

/// `rest.py:36` `_time`: is this JSON value a real instant the timestamp spelling can render?
///
/// `type(value) in (int, float)` and finite and `epoch_ts` does not raise — so a boolean is not a
/// time (`bool` is an `int` in Python but gen3's `type(...) is int` excludes it), and a string is not.
pub fn valid_time(value: &serde_json::Value) -> bool {
    let Some(number) = value.as_f64() else {
        return false;
    };
    // `type(v) is not int/float` in gen3 also refuses an integer-looking JSON bool; serde's bool is a
    // separate variant, so `as_f64` already returned None for it.
    number.is_finite() && epoch_ts(number).is_some()
}

// -------------------------------------------------------------------------------------------------
// JSON map helpers — the register speaks Python dicts, so this module speaks `serde_json::Map`
// -------------------------------------------------------------------------------------------------

type Map = serde_json::Map<String, serde_json::Value>;

fn as_map(value: serde_json::Value) -> Result<Map, Error> {
    match value {
        serde_json::Value::Object(map) => Ok(map),
        _ => Err(Error::unreadable("record is not a JSON object")),
    }
}

fn map_str<'a>(map: &'a Map, key: &str) -> Option<&'a str> {
    map.get(key).and_then(|v| v.as_str())
}

fn map_truthy(map: &Map, key: &str) -> bool {
    // Python truthiness of the field, which `_shaped` and `over` read: a non-empty str, a non-zero
    // number, a non-empty list/object or `true`. `None`/absent/`false`/`0`/`""` are falsy.
    match map.get(key) {
        None | Some(serde_json::Value::Null) => false,
        Some(serde_json::Value::Bool(b)) => *b,
        Some(serde_json::Value::Number(n)) => n.as_f64().map(|f| f != 0.0).unwrap_or(true),
        Some(serde_json::Value::String(s)) => !s.is_empty(),
        Some(serde_json::Value::Array(a)) => !a.is_empty(),
        Some(serde_json::Value::Object(o)) => !o.is_empty(),
    }
}

// -------------------------------------------------------------------------------------------------
// reading a record file — register.py `read_json` / `_load_json` (register.py:33-54)
// -------------------------------------------------------------------------------------------------

/// A record read has three answers, never two: absent, a document, or UNREADABLE.
///
/// `register.read_json` (register.py:49-54) returns `(None, None)` for no file and `(None, why)` for
/// a file that exists but will not parse. This port keeps them apart with `Option` and `Err`: an
/// unreadable record is not an absent one (the crate's `Error::Unreadable` rule).
const MAX_RECORD_BYTES: u64 = 16 << 20;

fn read_json_file(path: &Path) -> Result<Option<Map>, Error> {
    match read_json_value(path)? {
        None => Ok(None),
        Some(serde_json::Value::Object(map)) => Ok(Some(map)),
        // A parsed non-object is unusable to every dict reader here: an UNKNOWN, never `Ok(None)`.
        // (gen3's `_load_json` returns the raw value with no error, and its dict readers then raise
        // on it — `dict(non-dict)` / `.get` on a list — so this returns the error they would not.)
        Some(_) => Err(Error::unreadable(format!("{} is not a JSON object", path.display()))),
    }
}

/// One JSON value off disk, read without following a link and bounded at MAX_RECORD_BYTES: `Ok(None)` for no file,
/// `Err` naming gen3's exception class for one that will not read.
fn read_json_value(path: &Path) -> Result<Option<serde_json::Value>, Error> {
    // Stat-keyed (filecache): an unchanged record's repeat reads move 0 bytes; the stat still
    // invalidates on any write, so freshness is the file's own.
    match fleetd_infra::filecache::read_bounded(path, MAX_RECORD_BYTES) {
        Ok(bytes) => serde_json::from_slice(&bytes).map(Some).map_err(|err| {
            Error::unreadable(format!("{} unreadable ({})", path.display(), json_error_class(err.classify())))
        }),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(err) => Err(Error::unreadable(format!("{} unreadable ({})", path.display(), io_error_class(&err)))),
    }
}

/// The Python exception class name gen3's message embeds, so an error string reads the same shape.
fn json_error_class(class: serde_json::error::Category) -> &'static str {
    match class {
        serde_json::error::Category::Io => "OSError",
        serde_json::error::Category::Syntax => "JSONDecodeError",
        serde_json::error::Category::Data => "JSONDecodeError",
        serde_json::error::Category::Eof => "JSONDecodeError",
    }
}

fn io_error_class(err: &std::io::Error) -> &'static str {
    use std::io::ErrorKind::*;
    match err.kind() {
        NotFound => "FileNotFoundError",
        PermissionDenied => "PermissionError",
        _ => "OSError",
    }
}

// -------------------------------------------------------------------------------------------------
// the canonical seat record path and its plain readers — ONE owner, ONE path
// -------------------------------------------------------------------------------------------------
//
// `<state root>/seats/<seat>.json` is duty 2's file. This crate writes it (register.rs; the writer is
// the private `write_json_object`, [`Register`] is the sole writer) and READS it. Another duty that
// needs to know whether a seat has a record, or what one says, asks HERE — it must not build the path
// itself. Building the path elsewhere is the coupling the sole-writer tripwire
// (`tests/record_teeth.rs`) exists to break: a reader that joins `<global>/seats` and writes some
// unrelated file in the same module is not a second writer, but it IS a second owner of the path.
//
// These are free functions over a state root (the value a caller's `global_dir`/`Home.global_dir`
// holds) because a caller reads the records of THIS tree, with no import machinery and no write
// side effect: a read must never import an old tree, stamp a version, or take a fence.

/// The canonical seat record path under a state root: `<state_root>/seats/<seat>.json`.
///
/// The one builder of the record path. [`Register::own_path`] is the same join when a register's
/// `records` directory is `<state_root>/seats` (which it is, `Home.records`); this names that path for a
/// caller that holds only the state root and must not know the record's shape itself.
pub fn record_path(state_root: &Path, seat: &str) -> PathBuf {
    state_root.join("seats").join(format!("{seat}.json"))
}

/// Seat record field recording the live fleet release commit a seat launched on (`<state_root>/seats/<seat>.json`).
/// Strictly additive: absent when no valid live release was resolved at launch time, never fabricated.
pub const RELEASE_COMMIT_FIELD: &str = "release_commit";
/// The record field naming the seat's pane for good: the host's lasting name of its place in the window
/// (the pane host's `Pane::pane_key`), where `handle` is new after every restart of the host. A start goes back into it.
pub const PANE_KEY: &str = "pane_key";

/// True iff `s` is a canonical 40-character lowercase hex git commit SHA.
pub fn is_release_commit(s: &str) -> bool {
    s.len() == 40 && s.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}

/// Extract a validated `release_commit` SHA from a raw seat record map (or a [`SeatRecord`]'s `rest` map),
/// returning `None` when absent, null, or malformed.
pub fn release_commit_from_map(map: &serde_json::Map<String, serde_json::Value>) -> Option<&str> {
    map.get(RELEASE_COMMIT_FIELD)
        .and_then(serde_json::Value::as_str)
        .map(str::trim)
        .filter(|s| is_release_commit(s))
}

/// Resolve the live release commit SHA pointed to by `<estate_root>/live` (`releases/<40-hex>`).
///
/// Fails closed (`None`) if the link or `releases/` dir is absent, dangling, escapes outside `<estate_root>/releases`,
/// is not a directory, or does not name a canonical 40-character lowercase hex SHA.
pub fn estate_live_release_commit(estate_root: &Path) -> Option<String> {
    let releases_real = fs::canonicalize(estate_root.join("releases")).ok()?;
    let resolved = fs::canonicalize(estate_root.join("live")).ok()?;
    if !resolved.is_dir() || resolved.parent() != Some(releases_real.as_path()) {
        return None;
    }
    let sha = resolved.file_name()?.to_str()?;
    is_release_commit(sha).then(|| sha.to_owned())
}

/// Resolve the release commit SHA a seat launches on:
/// 1. When `artifact_root` is `Some` and `<artifact_root>/front-seats/<seat>` exists on disk, resolve that per-seat
///    pin (which may chain through `gen5/live` or point directly at a release under `releases/<40-hex>`). If the pin
///    exists but is dangling, escapes `releases/`, or is unreadable, return `None` (fail closed; never fabricate).
/// 2. Otherwise resolve `<estate_root>/live` via [`estate_live_release_commit`].
pub fn seat_release_commit_at(
    estate_root: &Path,
    artifact_root: Option<&Path>,
    seat: &str,
) -> Option<String> {
    if let Some(artifacts) = artifact_root.filter(|_| valid_name(seat)) {
        let pin = artifacts.join("front-seats").join(seat);
        match fs::symlink_metadata(&pin) {
            Ok(_) => {
                let resolved = fs::canonicalize(&pin).ok()?;
                if !resolved.is_dir() {
                    return None;
                }
                let parent = resolved.parent()?;
                let valid_parent = [estate_root.join("releases"), artifacts.join("releases")]
                    .into_iter()
                    .filter_map(|p| fs::canonicalize(p).ok())
                    .any(|releases| parent == releases.as_path());
                if !valid_parent {
                    return None;
                }
                let sha = resolved.file_name()?.to_str()?;
                return is_release_commit(sha).then(|| sha.to_owned());
            }
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
            Err(_) => return None,
        }
    }
    estate_live_release_commit(estate_root)
}

/// One surface a live seat runs fleet code through, and the release it resolves to now (`fleet q stack` layer 4).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ReleaseSurface {
    /// What the surface is: `hook pin`, `hook client`, `seat PATH fleet`, `launch env`, `launch args` or a config file.
    pub surface: String,
    /// The release it resolves to (a 40-hex commit).
    pub sha: String,
    /// It resolves through `<estate>/live`, the link the release follower moves at every flip, so it runs live
    /// whatever release was live when the seat launched.
    pub follows_live: bool,
}

/// Where an absolute `path` resolves, one component at a time, and whether a link on the way is `live_at` (a link's own
/// location: its canonical parent joined to its name). None when a component does not exist or the links loop.
fn resolve_via(path: &Path, live_at: Option<&Path>) -> Option<(PathBuf, bool)> {
    use std::ffi::OsString;
    use std::path::Component;
    if !path.is_absolute() {
        return None;
    }
    let push = |pending: &mut Vec<OsString>, p: &Path| {
        for c in p.components().rev() {
            match c {
                Component::Normal(s) => pending.push(s.to_owned()),
                Component::ParentDir => pending.push(OsString::from("..")),
                Component::CurDir | Component::RootDir | Component::Prefix(_) => {}
            }
        }
    };
    let mut pending = Vec::new();
    push(&mut pending, path);
    let (mut cur, mut via, mut hops) = (PathBuf::from("/"), false, 0u32);
    while let Some(name) = pending.pop() {
        if name == ".." {
            cur.pop();
            continue;
        }
        let next = cur.join(&name);
        if !fs::symlink_metadata(&next).ok()?.file_type().is_symlink() {
            cur = next;
            continue;
        }
        hops += 1;
        if hops > 40 {
            return None;
        }
        via |= live_at == Some(next.as_path());
        let target = fs::read_link(&next).ok()?;
        if target.is_absolute() {
            cur = PathBuf::from("/");
        }
        push(&mut pending, &target);
    }
    Some((cur, via))
}

/// The release a resolved path lies in: the 40-hex directory right under one of `releases` (canonical dirs).
fn release_of(resolved: &Path, releases: &[PathBuf]) -> Option<String> {
    resolved.ancestors().find_map(|a| {
        let sha = a.file_name()?.to_str()?;
        (is_release_commit(sha) && releases.iter().any(|r| a.parent() == Some(r.as_path()))).then(|| sha.to_owned())
    })
}

/// Each release a launch text (an environ or cmdline blob, a hook config file) names outright under one of `prefixes`
/// (`<root>/releases/`, as written and canonical): a path into a release directory pins that release, a path through a
/// link (`<estate>/live/...`) names none.
fn releases_named(text: &[u8], prefixes: &[String]) -> BTreeSet<String> {
    let text = String::from_utf8_lossy(text);
    let mut out = BTreeSet::new();
    for prefix in prefixes {
        for (at, _) in text.match_indices(prefix.as_str()) {
            let rest = &text[at + prefix.len()..];
            if let Some(sha) = rest.get(..40).filter(|s| is_release_commit(s)) {
                if !rest[40..].starts_with(|c: char| c.is_ascii_hexdigit()) {
                    out.insert(sha.to_owned());
                }
            }
        }
    }
    out
}

/// The releases a live seat runs fleet code from now, one row per surface, read from what exists rather than from the
/// launch record (gen3 bones/goal.py:2597-2615 `moved seats run minted releases`: a seat's release is its
/// `front-seats/<seat>` pin's, and "a seat with no pin runs the selected release"):
/// - the hook client: every family's fleet hook (seathooks.rs HookLine, agy's shared hooks file, devin's config) execs
///   `<artifact_root>/front-seats/<seat>/bin/fleetc` when that pin exists, else `<estate>/live/bin/fleetc`;
/// - the CLI: `<artifact_root>/seat-path/<seat>/fleet` when that directory exists (it leads the seat's PATH);
/// - `texts`: the harness's launch env and args and its hook config file, each release path they name outright.
///
/// A pin or CLI link that resolves through `<estate>/live` follows live. A pin that does not resolve (its release was
/// collected) reads the launch record's `recorded` release, the one surface the record still answers for; with no record
/// it is an `Err` naming why, as is an estate whose live link does not resolve.
pub fn seat_release_surfaces(
    estate_root: &Path,
    artifact_root: Option<&Path>,
    seat: &str,
    texts: &[(&str, &[u8])],
    recorded: Option<&str>,
) -> Result<Vec<ReleaseSurface>, String> {
    if !valid_name(seat) {
        return Err(format!("{seat:?} is not a seat name"));
    }
    let live = estate_root.join("live");
    let live_at = live.parent().and_then(|p| fs::canonicalize(p).ok()).map(|p| p.join("live"));
    let roots: Vec<PathBuf> = std::iter::once(estate_root).chain(artifact_root).map(|r| r.join("releases")).collect();
    let canon: Vec<PathBuf> = roots.iter().filter_map(|r| fs::canonicalize(r).ok()).collect();
    let mut prefixes: Vec<String> = roots.iter().chain(&canon).map(|r| format!("{}/", r.display())).collect();
    prefixes.sort();
    prefixes.dedup();
    let resolve = |path: &Path| -> Option<(String, bool)> {
        let (to, via) = resolve_via(path, live_at.as_deref())?;
        Some((release_of(&to, &canon)?, via))
    };
    let mut out = Vec::new();
    let pin = artifact_root.map(|a| a.join("front-seats").join(seat));
    match pin.filter(|p| fs::symlink_metadata(p).is_ok()) {
        Some(pin) => match (resolve(&pin), recorded.map(str::trim).filter(|s| is_release_commit(s))) {
            (Some((sha, follows_live)), _) => out.push(ReleaseSurface { surface: "hook pin".into(), sha, follows_live }),
            (None, Some(sha)) => out.push(ReleaseSurface {
                surface: "hook pin (does not resolve; launch record)".into(),
                sha: sha.to_owned(),
                follows_live: false,
            }),
            (None, None) => return Err(format!("hook pin {} does not resolve to a release and no launch record names one", pin.display())),
        },
        None => match resolve(&live) {
            Some((sha, follows_live)) => out.push(ReleaseSurface { surface: "hook client".into(), sha, follows_live }),
            None => return Err(format!("{} does not resolve to a release", live.display())),
        },
    }
    if let Some(cli) = artifact_root.map(|a| a.join("seat-path").join(seat).join("fleet")).filter(|p| fs::symlink_metadata(p).is_ok()) {
        match resolve(&cli) {
            Some((sha, follows_live)) => out.push(ReleaseSurface { surface: "seat PATH fleet".into(), sha, follows_live }),
            None => return Err(format!("seat PATH fleet {} does not resolve to a release", cli.display())),
        }
    }
    for (surface, text) in texts {
        for sha in releases_named(text, &prefixes) {
            out.push(ReleaseSurface { surface: (*surface).to_owned(), sha, follows_live: false });
        }
    }
    Ok(out)
}

/// Read one seat's record under a state root: `Some(map)` for a record, `None` when nothing is there.
///
/// Three answers, never two: no file at the path is `Ok(None)`; a file that will not parse (or is not a
/// JSON object) is `Err(Unreadable)`, never `Ok(None)` — an unreadable record is UNKNOWN, not absent
/// (register.py:49-54 `read_json` keeps the same two apart). A name that is empty or carries a `/` is
/// `Ok(None)` and never reaches the filesystem, so the builder above cannot be steered out of the
/// seats tree by the name (the same guard gen3's `register_record` holds, chat roster.py).
///
/// This is a PLAIN read: unlike [`Register::get_map`] it never imports an old tree and never writes.
pub fn record_read(
    state_root: &Path,
    seat: &str,
) -> Result<Option<serde_json::Map<String, serde_json::Value>>, Error> {
    if seat.is_empty() || seat.contains('/') {
        return Ok(None);
    }
    read_json_file(&record_path(state_root, seat))
}

/// Is anything at a seat's record path? `true` when a file (or a link, dangling or not) is there.
///
/// `symlink_metadata` does not follow the final link, so this answers "is something AT the path" exactly
/// as the existence probe it replaces did (`fs::symlink_metadata(path).is_err()` inverted). A name that
/// is empty or carries a `/` is `false` and never reaches the filesystem, for the same reason as
/// [`record_read`].
pub fn record_exists(state_root: &Path, seat: &str) -> bool {
    if seat.is_empty() || seat.contains('/') {
        return false;
    }
    fs::symlink_metadata(record_path(state_root, seat)).is_ok()
}

/// The strict VALUE read `rest._read` makes (rest.py:78-96): a regular file only, a non-file refused.
///
/// `Ok(Some(Value))` for any parseable JSON (object OR not — the caller judges the shape, as gen3's
/// `_read` does), `Ok(None)` for no file, `Err` for a symlink, a non-file, or unparseable bytes.
///
/// gen3 opens with `O_NOFOLLOW`. Without a libc dependency in this crate the no-follow guarantee is a
/// pre-open `symlink_metadata` check — a race window the pre-open test does not close. Noted as a
/// difference; the base crate's `fs` owns the no-follow open and this moves onto it when it lands.
fn read_json_value_strict(path: &Path) -> Result<Option<serde_json::Value>, Error> {
    // read_json_value opens with no follow (fleetd_infra::fs::read_no_follow): a link or a non-file refuses there.
    read_json_value(path)
}

// -------------------------------------------------------------------------------------------------
// writing a record file — register.py `atomic_json` (register.py:57-65) over pk.atomic_write
// -------------------------------------------------------------------------------------------------

/// Write one JSON object the way `register.atomic_json` does: **sorted keys, one trailing newline, a
/// private mode from creation, the parent made 0700** (register.py:57-65).
///
/// THE PRIVATE WRITER. This `fn` is deliberately not `pub`; `Register` is the only caller and
/// `tests/sole_writer.rs` proves no other crate writes `<state>/seats/<seat>.json`.
///
/// Fail-closed: any failure to create, write, sync or rename is `Err` — never a swallowed success.
/// The base crate's `replace_atomic` (tmp + fsync + rename + parent fsync, mode from creation) is the
/// mechanism; gen3 uses `pk.atomic_write`, whose guarantees are the same.
fn write_json_object(path: &Path, map: &Map) -> Result<(), Error> {
    let parent = path.parent().unwrap_or_else(|| Path::new("."));
    make_private_dir(parent)?;
    // Sorted keys: `serde_json::Map` is a `BTreeMap` without `preserve_order` (the workspace enables
    // no such feature), so a serialized object iterates in key order — the `sort_keys=True` gen3 asks.
    let mut bytes = serde_json::to_vec(&serde_json::Value::Object(map.clone()))
        .map_err(|err| Error::unreadable(format!("record encode failed: {err}")))?;
    bytes.push(b'\n'); // `+ "\n"` (register.py:65)
    fleetd_infra::fs::replace_atomic(
        path,
        &bytes,
        fleetd_infra::fs::ReplaceOptions { mode: 0o600 },
    )
    .map_err(|err| Error::unreadable(format!("{} not written: {err}", path.display())))
}

/// `os.makedirs(dir, mode=0o700, exist_ok=True)` (register.py:64): the records parent is private.
fn make_private_dir(dir: &Path) -> Result<(), Error> {
    use std::os::unix::fs::DirBuilderExt;
    if dir.as_os_str().is_empty() {
        return Ok(());
    }
    fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(dir)
        .map_err(|err| Error::unreadable(format!("{} not created: {err}", dir.display())))
}

// -------------------------------------------------------------------------------------------------
// the per-seat custody fence — seatfence.py, over ledgerfile.locked (refuse-fast)
// -------------------------------------------------------------------------------------------------

thread_local! {
    /// The seats THIS thread already holds (seatfence.py:34 `_HELD`). Reentry on a held seat yields
    /// without a second flock; a flock re-take on a second descriptor would block on itself forever.
    static HELD: std::cell::RefCell<BTreeSet<String>> = const { std::cell::RefCell::new(BTreeSet::new()) };
}

/// A held custody window. Dropping the OUTERMOST guard releases the lock; a nested guard releases
/// nothing (seatfence.py:50-60 `if held(seat): yield True; return`).
#[derive(Debug)]
#[must_use = "dropping the guard releases the seat's custody fence"]
pub struct Custody {
    seat: String,
    nested: bool,
    _lock: Option<fleetd_infra::fs::LockGuard>,
}

impl Drop for Custody {
    fn drop(&mut self) {
        if self.nested {
            return;
        }
        HELD.with(|held| {
            held.borrow_mut().remove(&self.seat);
        });
    }
}

/// The custody fence at `seatfence.py:37-38`: `<chat dir>/seat-custody/<seat>.custody`, and
/// `ledgerfile.locked` flocks its `.lock` sibling — so the held file is `<seat>.custody.lock`.
pub fn custody_path(chat_dir: &Path, seat: &str) -> PathBuf {
    chat_dir
        .join("seat-custody")
        .join(format!("{seat}.custody.lock"))
}

fn safe_seat(seat: &str) -> bool {
    valid_name(seat) && !matches!(seat, "." | "..")
}

/// Whether THIS thread already holds the seat's custody fence (seatfence.py:41 `held`): a caller that must not nest a
/// second guarded act inside one it already holds (gen3 `wallpark.custody_owner`) asks before it enters.
pub fn custody_held(seat: &str) -> bool {
    HELD.with(|held| held.borrow().contains(seat))
}

/// Take the seat's custody fence, REFUSE if held (seatfence.py:46-60, `timeout=0`).
///
/// Refuse-fast, never wait: a lifecycle decision and a state write both retry above; neither may
/// proceed outside custody. Reentry on a seat this thread already holds returns a no-op guard.
pub fn enter_custody(chat_dir: &Path, seat: &str) -> Result<Custody, Error> {
    if !safe_seat(seat) {
        return Err(Error::refused(format!("{seat:?} is not a seat name")));
    }
    let already = HELD.with(|held| held.borrow().contains(seat));
    if already {
        return Ok(Custody {
            seat: seat.to_string(),
            nested: true,
            _lock: None,
        });
    }
    let path = custody_path(chat_dir, seat);
    if let Some(parent) = path.parent() {
        make_private_dir(parent)?;
    }
    match fleetd_infra::fs::LockGuard::try_exclusive(&path) {
        Ok(lock) => {
            HELD.with(|held| {
                held.borrow_mut().insert(seat.to_string());
            });
            Ok(Custody {
                seat: seat.to_string(),
                nested: false,
                _lock: Some(lock),
            })
        }
        Err(err) if err.kind() == std::io::ErrorKind::WouldBlock => Err(Error::refused(format!(
            "seat {seat} custody fence held/UNKNOWN"
        ))),
        Err(err) => Err(Error::unreadable(format!(
            "seat {seat} custody fence unreadable: {err}"
        ))),
    }
}

// -------------------------------------------------------------------------------------------------
// the register — register.py Register
// -------------------------------------------------------------------------------------------------

/// What makes a top-level old folder a seat (register.py:28 `SEAT_FILES`).
const SEAT_FILES: [&str; 4] = [
    "spawn.json",
    "launch.sh",
    "config.yaml",
    "desired-down.json",
];
const OLD_RECORD: &str = "spawn.json";
const OLD_DOWN: &str = "desired-down.json";
const INSTANCES: &str = "instances";
/// register.py:30 `OLD_NATIVE_BACKEND`.
const OLD_NATIVE_BACKEND: &str = "native";
/// harnesses.py:21-23 `CLAUDE_NATIVE` / `CLAUDE_PROXY`.
const CLAUDE_NATIVE: &str = "claude-native";
const CLAUDE_PROXY: &str = "claude-proxy";
/// adopt.py:180 `LEGACY_ONLY`: a gen-1 record's own keys, dropped on import.
const LEGACY_ONLY: [&str; 7] = [
    "backend", "attempt", "pane_key", "source", "error", "v", "updated",
];
/// register.py:430 the record version `put` stamps.
pub const RECORD_VERSION: u64 = 2;

/// A registration view over one tree's records.
///
/// `records` is `<state root>/seats` (`Home.records`, seats/__init__.py:242) — THIS tree's records,
/// the register's own. `seats_root` is `<fleet global>/seats` (seats/__init__.py:206) — the OLD tree's
/// directories, read for import and never written. `native_family` is `seats.native_family`.
#[derive(Debug, Clone)]
pub struct Register {
    records: PathBuf,
    seats_root: PathBuf,
    /// `<fleet global>` (`Home.global_dir`): the archive tree and the rename lineage live under it. When
    /// not set, it is `seats_root`'s parent (`Home.global_dir == Home.seats_root.parent`, seats/__init__.py).
    global_dir: Option<PathBuf>,
    native_family: Option<String>,
    chat: Option<PathBuf>,
}

impl Register {
    /// A register over `records` with the old tree at `seats_root`.
    pub fn new(records: impl Into<PathBuf>, seats_root: impl Into<PathBuf>) -> Self {
        Self {
            records: records.into(),
            seats_root: seats_root.into(),
            global_dir: None,
            native_family: None,
            chat: None,
        }
    }

    /// Set `<fleet global>` explicitly (`Home.global_dir`). By default it is `seats_root`'s parent.
    pub fn with_global_dir(mut self, global_dir: impl Into<PathBuf>) -> Self {
        self.global_dir = Some(global_dir.into());
        self
    }

    /// `<fleet global>`: the configured one, else `seats_root`'s parent.
    pub fn global_dir(&self) -> PathBuf {
        self.global_dir
            .clone()
            .or_else(|| self.seats_root.parent().map(Path::to_path_buf))
            .unwrap_or_else(|| self.seats_root.clone())
    }

    /// Set `seats.native_family` (register.py:101, :326).
    pub fn with_native_family(mut self, family: Option<String>) -> Self {
        self.native_family = family;
        self
    }

    /// Set the chat dir; with it, every write serialises on the seat's custody fence
    /// (register.py:424-443). Without it, a home composes no fence and writes as it always did.
    pub fn with_chat(mut self, chat: Option<PathBuf>) -> Self {
        self.chat = chat;
        self
    }

    /// The records directory (`Home.records`).
    pub fn records_dir(&self) -> &Path {
        &self.records
    }

    /// register.py:131-132 `_own_path`: `<records>/<seat>.json`.
    pub fn own_path(&self, seat: &str) -> PathBuf {
        self.records.join(format!("{seat}.json"))
    }

    /// register.py:228-241 `get`: one seat's record, or None when nothing names it.
    ///
    /// A seat with no own record and an old directory is imported first (once). An own record that
    /// will not read is `Err(Unreadable)`, never `Ok(None)`.
    pub fn get(&self, seat: &str) -> Result<Option<SeatRecord>, Error> {
        match self.get_map(seat)? {
            Some(map) => Ok(Some(map_to_record(map)?)),
            None => Ok(None),
        }
    }

    /// The raw record as a Python-shaped dict, with gen3's `seat`/`source` view fields folded in
    /// (register.py:243-249 `_shaped`). The stored file never carries `source`/`error`.
    pub fn get_map(&self, seat: &str) -> Result<Option<Map>, Error> {
        if !valid_name(seat) {
            return Ok(None);
        }
        match read_json_file(&self.own_path(seat))? {
            Some(map) => Ok(Some(shaped(seat, map))),
            None => match self.index().get(seat).cloned() {
                Some((family, directory)) => {
                    // `_import` writes the record and returns its shaped dict (register.py:298-299); the
                    // port writes it via `put` and re-reads the shaped view here.
                    match self.import(seat, &family, Path::new(&directory))? {
                        Some(_) => {
                            Ok(read_json_file(&self.own_path(seat))?.map(|map| shaped(seat, map)))
                        }
                        None => Ok(None),
                    }
                }
                None => Ok(None),
            },
        }
    }

    /// What `get_map` would answer for `seat`, read without writing: its own record, else the record an import of its old
    /// folder would write (the folder's `spawn.json` facts, or a bare folder's derived ones), else None. A peer's facts for a
    /// plan or a name check, which must not import anything (12-12: `seat add --dry-run` said "nothing recorded" while the
    /// canon check imported every bare folder it read, the added seat's own among them).
    pub fn peek_map(&self, seat: &str) -> Result<Option<Map>, Error> {
        if !valid_name(seat) {
            return Ok(None);
        }
        if let Some(own) = read_json_file(&self.own_path(seat))? {
            return Ok(Some(shaped(seat, own)));
        }
        let Some((family, directory)) = self.index().remove(seat) else { return Ok(None) };
        let old = read_json_file(&Path::new(&directory).join(OLD_RECORD))?;
        Ok(Some(shaped(seat, self.legacy_fields(seat, &family, Path::new(&directory), old.as_ref()))))
    }

    /// What stands where `fleet seat add` would write `seat`: `Held` (a record, or an old folder's `spawn.json`, which IS
    /// one), or `Folder` (a folder with no record: a bare folder, or the stub a read imported from one and no start has
    /// touched since), carrying the facts the folder gives, or `Free`. A folder is never a record (12-12, fleet-astra-api:
    /// `fleet secrets render-proxy` wrote its config.yaml first, and the add was refused "already has a record").
    pub fn add_slot(&self, seat: &str) -> Result<AddSlot, Error> {
        if !valid_name(seat) {
            return Ok(AddSlot::Free);
        }
        if let Some(own) = read_json_file(&self.own_path(seat))? {
            return Ok(if bare_stub(&own) { AddSlot::Folder(shaped(seat, own)) } else { AddSlot::Held });
        }
        let Some((family, directory)) = self.index().remove(seat) else { return Ok(AddSlot::Free) };
        match read_json_file(&Path::new(&directory).join(OLD_RECORD))? {
            Some(_) => Ok(AddSlot::Held),
            None => Ok(AddSlot::Folder(shaped(seat, self.legacy_fields(seat, &family, Path::new(&directory), None)))),
        }
    }

    /// Check an exact seat without materializing a legacy record as `get_map` would.
    pub(crate) fn has_seat(&self, seat: &str) -> Result<bool, Error> {
        if !valid_name(seat) {
            return Ok(false);
        }
        if read_json_file(&self.own_path(seat))?.is_some() {
            return Ok(true);
        }
        let Some((_, directory)) = self.index().remove(seat) else { return Ok(false) };
        // A minted directory can lack spawn.json, but a corrupt spawn record is not a readable seat.
        let _ = read_json_file(&Path::new(&directory).join(OLD_RECORD))?;
        Ok(true)
    }

    /// register.py:134-142 `own_names`: `<records>/*.json`, name without the suffix, sorted.
    pub fn own_names(&self) -> Result<Vec<String>, Error> {
        read_dir_names(&self.records)
    }

    /// register.py:144-145 `names`: the index's names union the own names, sorted.
    pub fn names(&self) -> Result<BTreeSet<String>, Error> {
        let mut out: BTreeSet<String> = self.index().keys().cloned().collect();
        out.extend(self.own_names()?);
        Ok(out)
    }

    /// register.py:147-168 `members` as the raw shaped maps (register.py:243-249 `_shaped`), name -> record dict:
    /// the wall-park source's read (`fleetd/bones/wallpark.py` `Records.poll` calls `episode` on exactly these).
    pub fn members_map(&self) -> Result<BTreeMap<String, Map>, Error> {
        let mut out = BTreeMap::new();
        for seat in self.own_names()? {
            if !valid_name(&seat) {
                continue;
            }
            let map = read_json_file(&self.own_path(&seat))?
                .ok_or_else(|| Error::unreadable(format!("seat membership vanished: {seat}")))?;
            out.insert(seat.clone(), shaped(&seat, map));
        }
        Ok(out)
    }

    /// register.py:147-168 `members`: every canonical record, name -> record. An unreadable member is
    /// an error, never silently dropped — losing its key/family is not evidence of empty membership.
    pub fn members(&self) -> Result<BTreeMap<String, SeatRecord>, Error> {
        self.members_map()?
            .into_iter()
            .map(|(seat, map)| map_to_record(map).map(|record| (seat, record)))
            .collect()
    }

    /// All process comms named by registered seats (gen3 `procs.vendor_comms(register)`): the comm every registered
    /// vendor-cli seat runs. A census walk needs these to classify a vendor main (agy, devin) as a seat row; without
    /// them a vendor-cli seat's main is "other", its live waiter proves DEAF, and a Stop falsely holds.
    ///
    /// Settled `<records>/<seat>.json` files reuse a bounded per-file stat-validated cache (0 file opens/reads on
    /// steady-state hits; immediate re-read on add, modify, remove, `<2s` racy window, or symlink replacement).
    pub fn vendor_comms(&self) -> BTreeSet<String> {
        let index = self.index();
        let mut names: BTreeSet<String> = index.keys().cloned().collect();
        if let Ok(own) = self.own_names() {
            names.extend(own);
        }
        let mut out = BTreeSet::new();
        let now = fleetd_infra::time::unix_now_ns().map_or(0.0, |ns| ns as f64 * 1e-9);
        for seat in names {
            if !valid_name(&seat) {
                continue;
            }
            let own_path = self.own_path(&seat);
            match fs::symlink_metadata(&own_path) {
                Ok(meta) if meta.file_type().is_file() => {
                    let pre = vendor_comm_stamp(&meta, now);
                    if let Some((stamp, true)) = pre {
                        if let Some(hit) = vendor_comm_cache_get(&own_path, stamp) {
                            out.extend(hit);
                            continue;
                        }
                    }
                    match read_json_file(&own_path) {
                        Ok(Some(own)) => {
                            let names = crate::census::vendor_names(&shaped(&seat, own));
                            if let Some((stamp, true)) = pre {
                                if fs::symlink_metadata(&own_path)
                                    .ok()
                                    .filter(|m| m.file_type().is_file())
                                    .and_then(|m| vendor_comm_stamp(&m, fleetd_infra::time::unix_now_ns().map_or(0.0, |ns| ns as f64 * 1e-9)))
                                    .is_some_and(|(post, post_settled)| post_settled && post == stamp)
                                {
                                    vendor_comm_cache_put(own_path, stamp, names.clone());
                                } else {
                                    vendor_comm_cache_remove(&own_path);
                                }
                            } else {
                                vendor_comm_cache_remove(&own_path);
                            }
                            out.extend(names);
                        }
                        Ok(None) | Err(_) => {
                            vendor_comm_cache_remove(&own_path);
                        }
                    }
                }
                Ok(_) => {
                    // Symlink or non-regular file: fail closed and evict any stale cached entry.
                    vendor_comm_cache_remove(&own_path);
                }
                Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
                    vendor_comm_cache_remove(&own_path);
                    if let Some((family, directory)) = index.get(&seat) {
                        if let Ok(old) = read_json_file(&Path::new(directory).join(OLD_RECORD)) {
                            let map = shaped(&seat, self.legacy_fields(&seat, family, Path::new(directory), old.as_ref()));
                            out.extend(crate::census::vendor_names(&map));
                        }
                    }
                }
                Err(_) => {
                    vendor_comm_cache_remove(&own_path);
                }
            }
        }
        out
    }

    /// The census walk's bindings for this register (mirror of `Duty::walk_options`): the registered vendor comms, the
    /// state root (`records`' parent) and the fleet global. A caller holding a register passes this to
    /// [`crate::census::seat_waiter_with_options`] so a vendor-cli seat's live waiter reads armed, not DEAF.
    pub fn walk_options(&self) -> crate::census::WalkOptions {
        crate::census::WalkOptions {
            vendored: self.vendor_comms(),
            state_dir: self.records_dir().parent().map(std::path::Path::to_path_buf),
            global_dir: Some(self.global_dir()),
            ..Default::default()
        }
    }

    /// register.py:170-191 `handle_holder`: the live seat whose record names pane `handle`, other than
    /// `but`, else None. A seat a standing archive set aside holds no pane for this answer.
    pub fn handle_holder(
        &self,
        handle: Option<&str>,
        but: Option<&str>,
    ) -> Result<Option<String>, Error> {
        let Some(handle) = handle.filter(|h| !h.is_empty()) else {
            return Ok(None);
        };
        let members = match self.members() {
            Ok(members) => members,
            // A register that will not read names no holder: it is no evidence of one.
            Err(_) => return Ok(None),
        };
        for (seat, record) in &members {
            if Some(seat.as_str()) == but {
                continue;
            }
            let names_pane = record
                .rest
                .get("handle")
                .and_then(|v| v.as_str())
                .map(|h| h == handle)
                .unwrap_or(false);
            if !names_pane {
                continue;
            }
            // register.py:188-190 `archive.live(self.home, seat)`: a standing archive sets the seat
            // aside (no holder); an unreadable archive is no evidence either way, so it does not stop us.
            if let Ok((None, None)) = archive_live(&self.global_dir(), seat) {
                return Ok(Some(seat.clone()));
            }
        }
        Ok(None)
    }

    /// register.py:340-370 `note_session`: write the session a seat's live process holds, under the
    /// fence, read LAST inside it. Returns whether it wrote.
    pub fn note_session(
        &self,
        seat: &str,
        session: &str,
        via: &str,
        replace: bool,
        read_at: Option<f64>,
    ) -> Result<bool, Error> {
        if !valid_name(seat) || session.is_empty() {
            return Ok(false);
        }
        let Some((_guard, mut own)) = self.fenced_own(seat)? else {
            return Ok(false);
        };
        let current = map_str(&own, "session").map(str::to_string);
        if current.as_deref() == Some(session) {
            return Ok(false);
        }
        if current.is_some() && !replace {
            return Ok(false);
        }
        let seen = own
            .get("session_seen")
            .cloned()
            .unwrap_or(serde_json::Value::Null);
        let seen_at = seen.get("at").and_then(|v| v.as_f64());
        if current.is_some() {
            if let (Some(read_at), Some(seen_at)) = (read_at, seen_at) {
                if seen_at > read_at {
                    return Ok(false); // a hub write that lands mid-flight is the newer word.
                }
            }
        }
        own.insert("session".into(), session.into());
        own.insert(
            "session_seen".into(),
            serde_json::json!({ "via": via, "at": now_epoch(), "was": current }),
        );
        self.write_map(seat, &mut own)?;
        Ok(true)
    }

    /// register.py:372-395 `note_pane`: write the pane handle a seat's live process sits in, under the
    /// fence. A moved handle carries the antigravity launch witness's handle with it (`moved_launch`,
    /// driver.py:79-88). Returns whether it wrote.
    pub fn note_pane(&self, seat: &str, handle: &str, via: &str) -> Result<bool, Error> {
        if !valid_name(seat) || handle.is_empty() {
            return Ok(false);
        }
        let Some((_guard, mut own)) = self.fenced_own(seat)? else {
            return Ok(false);
        };
        let current = map_str(&own, "handle").map(str::to_string);
        if current.as_deref() == Some(handle) {
            return Ok(false);
        }
        own.insert("handle".into(), handle.into());
        own.insert(
            "pane_seen".into(),
            serde_json::json!({ "via": via, "at": now_epoch(), "was": current }),
        );
        // driver.py:79-88 `moved_launch`: a witness moves with the handle ONLY when its own handle named
        // the record's prior handle; the moved witness carries the same generation under the new handle.
        if let Some(serde_json::Value::Object(witness)) = own.get("antigravity_launch").cloned() {
            let witness_handle = witness
                .get("handle")
                .and_then(|v| v.as_str())
                .map(str::to_string);
            if witness_handle.is_some() && witness_handle == current {
                let mut moved = witness;
                moved.insert("handle".into(), handle.into());
                own.insert(
                    "antigravity_launch".into(),
                    serde_json::Value::Object(moved),
                );
            }
        }
        self.write_map(seat, &mut own)?;
        Ok(true)
    }

    /// register.py `put` of a record read inside the same custody hold (gen3 model.py, task/12098): `edit` builds the write
    /// from the record as it stands under the fence, so a lifecycle writer landing between a caller's look and its write is
    /// never reverted. `edit` answering false writes nothing. Ok(false) when the record is absent or nothing was written;
    /// a held fence is the fence's refusal, before any read.
    pub fn update_map(&self, seat: &str, edit: impl FnOnce(&mut Map) -> bool) -> Result<bool, Error> {
        if !valid_name(seat) {
            return Err(Error::refused(format!("{seat:?} is not a seat name")));
        }
        let _guard = self.fence(seat)?;
        let Some(own) = read_json_file(&self.own_path(seat))? else {
            return Ok(false);
        };
        let mut map = shaped(seat, own);
        if !edit(&mut map) {
            return Ok(false);
        }
        self.write_map(seat, &mut map)?;
        Ok(true)
    }

    /// register.py:397-416 `note_fold_recipe`: record a seat's fold recipe on its register record.
    pub fn note_fold_recipe(
        &self,
        seat: &str,
        recipe: &str,
        topic: Option<&str>,
    ) -> Result<bool, Error> {
        if !valid_name(seat) || recipe.is_empty() {
            return Ok(false);
        }
        let mut entry = Map::new();
        entry.insert("recipe".into(), recipe.into());
        if let Some(topic) = topic {
            entry.insert("topic".into(), topic.trim().into());
        }
        let entry = serde_json::Value::Object(entry);
        let Some((_guard, mut own)) = self.fenced_own(seat)? else {
            return Ok(false);
        };
        if own.get("fold_recipe") == Some(&entry) {
            return Ok(false);
        }
        own.insert("fold_recipe".into(), entry);
        self.write_map(seat, &mut own)?;
        Ok(true)
    }

    /// Record what `fleet seat launch` published before it execs, under the seat's custody fence: the session its
    /// line resumes (the id fleet minted, when its family cannot report one) and the live release commit it
    /// launched on (`RELEASE_COMMIT_FIELD`). A valid 40-char lowercase hex commit is stamped; `None` (or invalid
    /// input) clears any prior value so an unread release never leaves a stale commit standing. A session is
    /// written only when one is given: a launch that minted none keeps the record's. Returns whether the record
    /// changed on disk.
    pub fn note_launch(
        &self,
        seat: &str,
        session: Option<&str>,
        release_commit: Option<&str>,
    ) -> Result<bool, Error> {
        if !valid_name(seat) {
            return Ok(false);
        }
        let validated = release_commit
            .map(str::trim)
            .filter(|s| is_release_commit(s));
        let session = session.map(str::trim).filter(|s| !s.is_empty());
        let Some((_guard, mut own)) = self.fenced_own(seat)? else {
            return Ok(false);
        };
        let mut changed = false;
        let current = release_commit_from_map(&own).map(str::to_owned);
        match validated {
            Some(sha) => {
                if current.as_deref() != Some(sha) {
                    own.insert(RELEASE_COMMIT_FIELD.into(), sha.into());
                    changed = true;
                }
            }
            None => {
                if own.remove(RELEASE_COMMIT_FIELD).is_some() {
                    changed = true;
                }
            }
        }
        if let Some(id) = session {
            if own.get("session").and_then(serde_json::Value::as_str) != Some(id) {
                own.insert("session".into(), serde_json::Value::from(id));
                changed = true;
            }
        }
        if changed {
            self.write_map(seat, &mut own)?;
        }
        Ok(changed)
    }

    /// register.py:418-443 `put`: write the seat's record whole, `v=2`, `seat`, `updated` stamped.
    ///
    /// `source`/`error` are view fields a caller may hold and are stripped (register.py:423). The write
    /// serialises on the seat's custody fence when this home has a chat dir.
    pub fn put(&self, seat: &str, record: &SeatRecord) -> Result<(), Error> {
        if !valid_name(seat) {
            return Err(Error::refused(format!("{seat:?} is not a seat name")));
        }
        let _guard = self.fence(seat)?;
        let mut map = map_from_record(record)?;
        self.write_map(seat, &mut map)
    }

    /// The fenced write `put` and the note writers share: strip view fields, stamp `v`/`seat`/`updated`,
    /// write atomically. The caller already holds the custody fence (register.py:426-443).
    fn write_map(&self, seat: &str, map: &mut Map) -> Result<(), Error> {
        map.remove("source");
        map.remove("error");
        self.keep_session_prev(seat, map);
        map.insert("v".into(), RECORD_VERSION.into());
        map.insert("seat".into(), seat.into());
        map.insert("updated".into(), now_epoch().into());
        write_json_object(&self.own_path(seat), map)
    }

    /// THE SESSION A CHANGE REPLACED: a write that changes or drops the record's `session` keeps the one it had as
    /// `session_prev` (and when, `session_prev_at`), and a write that keeps the session keeps the last one recorded. A
    /// relaunch onto a fresh conversation or an account switch otherwise left nothing naming the conversation the seat had
    /// worked in, and `fleet seat fold <seat> --from-session` (foldcarry.rs) carries from it (12-12: agy neon, moved off
    /// a 7.2 GB resume, read `names no session`). A record that does not read adds nothing.
    fn keep_session_prev(&self, seat: &str, map: &mut Map) {
        let Ok(Some(own)) = read_json_file(&self.own_path(seat)) else { return };
        let session = |m: &Map| m.get("session").and_then(serde_json::Value::as_str).filter(|s| !s.is_empty()).map(str::to_owned);
        match session(&own) {
            Some(old) if session(map).as_deref() != Some(old.as_str()) => {
                map.insert("session_prev".into(), old.into());
                map.insert("session_prev_at".into(), now_epoch().into());
            }
            _ => {
                for key in ["session_prev", "session_prev_at"] {
                    if let (false, Some(kept)) = (map.contains_key(key), own.get(key)) {
                        map.insert(key.into(), kept.clone());
                    }
                }
            }
        }
    }

    /// Take the custody fence when this home has a chat dir; otherwise an unbounded no-op guard.
    /// The seat's own record under its fence, or `None` when another holds the custody (register.py:353-369,
    /// 393-394, 414-415: that pass skips its note) or no record stands; any other read failure is the caller's.
    fn fenced_own(&self, seat: &str) -> Result<Option<(Option<Custody>, Map)>, Error> {
        let guard = match self.fence(seat) {
            Ok(guard) => guard,
            Err(Error::Refused(_)) => return Ok(None),
            Err(err) => return Err(err),
        };
        Ok(read_json_file(&self.own_path(seat))?.map(|own| (guard, own)))
    }

    fn fence(&self, seat: &str) -> Result<Option<Custody>, Error> {
        match &self.chat {
            Some(chat) => Ok(Some(enter_custody(chat, seat)?)),
            None => Ok(None),
        }
    }

    /// register.py:95-129 `index`: `{seat: (family, directory)}` from the OLD tree's directories alone,
    /// recomputed on every call (the caching in front of it is a reader's; the index itself is pure).
    /// Fails closed on non-`NotFound` I/O errors reading `seats_root` or any family's `instances/` dir.
    pub(crate) fn try_index(&self) -> Result<BTreeMap<String, (String, String)>, Error> {
        let mut out: BTreeMap<String, (String, String)> = BTreeMap::new();
        let families = match read_dir_sorted(&self.seats_root) {
            Ok(f) => f,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(out),
            Err(e) => return Err(Error::unreadable(format!("{} unreadable ({})", self.seats_root.display(), io_error_class(&e)))),
        };
        for family in families {
            let family_path = family.path();
            let name = family.file_name().to_string_lossy().to_string();
            if name.starts_with('.') || !family_path.is_dir() { continue; }
            if Some(name.as_str()) != self.native_family.as_deref() && carries_seat(&family_path) {
                out.insert(name.clone(), (name.clone(), family_path.to_string_lossy().to_string()));
            }
            let instances = family_path.join(INSTANCES);
            let minted = match read_dir_sorted(&instances) {
                Ok(m) => m,
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => continue,
                Err(e) => return Err(Error::unreadable(format!("{} unreadable ({})", instances.display(), io_error_class(&e)))),
            };
            for seat in minted {
                if seat.path().is_dir() {
                    out.insert(seat.file_name().to_string_lossy().to_string(), (name.clone(), seat.path().to_string_lossy().to_string()));
                }
            }
        }
        Ok(out)
    }

    pub fn index(&self) -> BTreeMap<String, (String, String)> { self.try_index().unwrap_or_default() }

    /// register.py:262-299 `_import`: the old `spawn.json` (or a minted directory's bare facts) written
    /// as this seat's record. A record that will not read is answered with its error and nothing is
    /// written, so the next read tries again.
    ///
    /// LAUNCH WORDS ARE A SEAM. gen3 also reads a native seat's live harness (`_launchers`/`from_proc`)
    /// and a proxy seat's `launch.sh` (`adopt.from_launch_sh`) into `launch_env`/`launch_args`. Those
    /// live in `fleetd/seats/adopt.py`, the `adopt`/`recipe` surface this lane does not own and the
    /// base crate's procfs does not yet provide. This port writes the record fields it can prove and
    /// records `imported_from`, leaving the launch-word fill to that seam.
    pub fn import(
        &self,
        seat: &str,
        family: &str,
        directory: &Path,
    ) -> Result<Option<SeatRecord>, Error> {
        let old = read_json_file(&directory.join(OLD_RECORD))?;
        let mut record = self.legacy_fields(seat, family, directory, old.as_ref());
        record.insert(
            "imported_from".into(),
            serde_json::json!({
                "from": if old.is_some() {
                    directory.join(OLD_RECORD).to_string_lossy().to_string()
                } else {
                    directory.to_string_lossy().to_string()
                },
                "at": now_epoch(),
            }),
        );
        // register.py:290-294: `down, why = read_json(...)`; an unreadable one keeps the seat down, named.
        match read_json_file(&directory.join(OLD_DOWN)) {
            Ok(Some(down)) => {
                record.insert(
                    "desired_down".into(),
                    serde_json::json!({
                        "by": down.get("by").cloned().unwrap_or(serde_json::Value::Null),
                        "at": down.get("at").cloned().unwrap_or(serde_json::Value::Null),
                        "reason": down.get("reason").cloned().unwrap_or(serde_json::Value::Null),
                    }),
                );
            }
            Ok(None) => {}
            Err(err) => {
                record.insert(
                    "desired_down".into(),
                    serde_json::json!({
                        "by": "UNKNOWN",
                        "at": serde_json::Value::Null,
                        "reason": format!("its earlier desired-down record would not read ({err})"),
                    }),
                );
            }
        }
        if old.is_none() {
            record.insert("minted".into(), serde_json::Value::Bool(true));
        }
        let record = serde_json::Value::Object(record);
        let parsed: SeatRecord =
            serde_json::from_value(record).map_err(|err| Error::unreadable(err.to_string()))?;
        self.put(seat, &parsed)?;
        self.get(seat)
    }

    /// register.py:325-338 `_from_old`: the old record's fields, its backend deciding native/proxy.
    ///
    /// adopt.py:185 `LEGACY_ONLY` drops gen-1's own keys (`backend`, `attempt`, `pane_key`, `source`,
    /// `error`, `v`, `updated`); `harness` is removed separately because its old meaning (the pane host)
    /// moves to `pane_host` (register.py:327-329).
    fn legacy_fields(&self, seat: &str, family: &str, directory: &Path, old: Option<&Map>) -> Map {
        // Whether an old record existed at all: the shadowed `old` below can no longer say (register.py:331).
        let had_record = old.is_some();
        let old = old.cloned().unwrap_or_default();
        let native = old.get("backend").and_then(|v| v.as_str()) == Some(OLD_NATIVE_BACKEND)
            || Some(family) == self.native_family.as_deref();
        let mut out: Map = old
            .iter()
            .filter(|(key, _)| key.as_str() != "harness" && !LEGACY_ONLY.contains(&key.as_str()))
            .map(|(k, v)| (k.clone(), v.clone()))
            .collect();
        let pane_harness = old
            .get("harness")
            .cloned()
            .unwrap_or(serde_json::Value::Null);
        out.insert("seat".into(), seat.into());
        out.insert("family".into(), family.into());
        out.insert(
            "directory".into(),
            directory.to_string_lossy().to_string().into(),
        );
        out.insert(
            "harness".into(),
            if native { CLAUDE_NATIVE } else { CLAUDE_PROXY }.into(),
        );
        out.insert("pane_host".into(), pane_harness);
        if !native {
            // register.py:331 `out.setdefault("config_home", join(directory, "claude"))`.
            let had_home = out.contains_key("config_home");
            out.entry("config_home".to_string()).or_insert_with(|| {
                directory
                    .join("claude")
                    .to_string_lossy()
                    .to_string()
                    .into()
            });
            if !had_home && !had_record {
                // verbs.py:2072-2073: a home fleet DERIVED itself is stamped with the first-run proof
                // (seathooks.minted_cwd): the one folder the seat was minted to start in. A home the
                // caller named is never stamped, and `minted` (the legacy stub flag) is never written.
                let cwd = out.get("worktree").and_then(serde_json::Value::as_str).unwrap_or("");
                let home = out.get("config_home").cloned().unwrap_or(serde_json::Value::Null);
                out.insert("minted_home".into(), serde_json::json!({ "config_home": home, "cwd": cwd }));
            }
        } else if out.get("model").is_some() || out.contains_key("model_source") {
            // register.py:332-337: a native seat's old `model` is its FIRST spawn's word; keep it for a
            // reader, never launch on it. Both keys are popped before the insert so `out` is borrowed once.
            let model = out.remove("model").unwrap_or(serde_json::Value::Null);
            let source = out
                .remove("model_source")
                .unwrap_or(serde_json::Value::Null);
            out.insert(
                "imported_model".into(),
                serde_json::json!({ "model": model, "source": source }),
            );
        }
        out
    }
}

/// What stands where `fleet seat add` would write a seat (`Register::add_slot`).
#[derive(Debug, Clone, PartialEq)]
pub enum AddSlot {
    /// Nothing: no record and no folder.
    Free,
    /// A folder with no record; its facts (what an import of it writes) are the add's base, the add's own words over them.
    Folder(Map),
    /// A record (or an old folder's `spawn.json`): the add refuses.
    Held,
}

/// The keys an import of a bare folder writes that only say it was imported; an add over the folder drops them.
const IMPORT_ONLY: [&str; 4] = ["imported_from", "minted", "source", "error"];

/// A record a read imported from a bare folder (no `spawn.json`: `imported_from` names the folder itself) that no start has
/// touched since: the folder's facts, not a seat anyone recorded.
fn bare_stub(own: &Map) -> bool {
    let from = own.get("imported_from").and_then(|i| i.get("from")).and_then(serde_json::Value::as_str);
    let dir = own.get("directory").and_then(serde_json::Value::as_str);
    let mut since = own.clone();
    since.remove("imported_from");
    from.is_some() && from == dir && never_started(&since)
}

/// register.py:68-70 `_carries_seat`: does an old folder hold a seat? A name only, never a read.
fn carries_seat(directory: &Path) -> bool {
    SEAT_FILES
        .iter()
        .any(|name| directory.join(name).symlink_metadata().is_ok())
}

fn read_dir_sorted(path: &Path) -> std::io::Result<Vec<fs::DirEntry>> {
    let mut entries: Vec<fs::DirEntry> = fs::read_dir(path)?.collect::<Result<_, _>>()?;
    entries.sort_by_key(|e| e.file_name());
    Ok(entries)
}

fn read_dir_names(path: &Path) -> Result<Vec<String>, Error> {
    match read_dir_sorted(path) {
        Ok(entries) => {
            let mut out: Vec<String> = entries
                .into_iter()
                .filter_map(|e| {
                    let name = e.file_name().to_string_lossy().to_string();
                    name.strip_suffix(".json").map(str::to_string)
                })
                .collect();
            out.sort();
            Ok(out)
        }
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(Vec::new()),
        Err(err) => Err(Error::unreadable(format!(
            "{} unreadable ({})",
            path.display(),
            io_error_class(&err)
        ))),
    }
}

/// register.py:243-249 `_shaped`: the stored record plus the `seat` and `source` view fields.
///
/// ONE SEAM: gen3 also derives `config_home` for a `vendor-cli` seat with none, through
/// `harnesses.vendor_config_home` (register.py:245-248). `harnesses.py` is the `recipe` module's
/// (B4), not `record`'s, so the derivation is not performed here; a caller that needs it asks the
/// recipe surface. The view fields themselves are `record`'s and are filled.
fn shaped(seat: &str, mut own: Map) -> Map {
    own.insert("seat".into(), seat.into());
    let source = if map_truthy(&own, "minted") {
        "minted"
    } else {
        "record"
    };
    own.insert("source".into(), source.into());
    own
}

fn map_to_record(map: Map) -> Result<SeatRecord, Error> {
    serde_json::from_value(serde_json::Value::Object(map))
        .map_err(|err| Error::unreadable(err.to_string()))
}

fn map_from_record(record: &SeatRecord) -> Result<Map, Error> {
    match serde_json::to_value(record) {
        Ok(serde_json::Value::Object(map)) => Ok(map),
        Ok(_) => Err(Error::unreadable("record is not an object")),
        Err(err) => Err(Error::unreadable(err.to_string())),
    }
}

/// register.py:418-443 `put` on a raw dict, for the crate's own callers that already hold one.
///
/// Public so `archive`, `lineage` and the tests share the one writer; it delegates to the same
/// private `write_json_object`, so there is still one on-disk writer.
pub fn put_map(register: &Register, seat: &str, map: &mut Map) -> Result<(), Error> {
    if !valid_name(seat) {
        return Err(Error::refused(format!("{seat:?} is not a seat name")));
    }
    // rename.py:264 calls `register.put`, which takes the fence (register.py:442); this shares it.
    let _guard = register.fence(seat)?;
    register.write_map(seat, map)
}

// -------------------------------------------------------------------------------------------------
// archive — archive.py
// -------------------------------------------------------------------------------------------------

const ARCHIVE_VERSION: u64 = 1;
const ARCHIVE_SUBDIR: [&str; 2] = [".state", "seat-archive"];

/// archive.py:23-24 `path`: `<global>/.state/seat-archive/<seat.casefold()>.json`.
pub fn archive_path(global_dir: &Path, seat: &str) -> PathBuf {
    let mut path = global_dir.to_path_buf();
    for part in ARCHIVE_SUBDIR {
        path.push(part);
    }
    path.join(format!("{}.json", seat.to_lowercase()))
}

/// The archive book's exclusive lock (`<global>/.state/seat-archive/.archive.lock`), held around every check-then-write
/// of a seat's archive record: `fleet seat archive`, the console's owner door and auto-archive, and the gc seat-archive
/// sweep take this one lock, so no two writers decide on the same stale read. Waits up to 2 s.
pub fn archive_lock(global_dir: &Path) -> Result<fleetd_infra::fs::LockGuard, String> {
    let mut path = global_dir.to_path_buf();
    for part in ARCHIVE_SUBDIR {
        path.push(part);
    }
    std::fs::create_dir_all(&path).map_err(|e| format!("mkdir {}: {e}", path.display()))?;
    let path = path.join(".archive.lock");
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(2);
    fleetd_infra::fs::LockGuard::exclusive_until(&path, deadline, std::time::Duration::from_millis(20))
        .map_err(|e| format!("the archive book's lock is busy: {e}"))
}

/// archive.py:27-43 `read`: `(record, error)`. A missing file is not an archive; an unreadable or
/// wrongly-shaped one is an error, never `not archived`.
pub fn archive_read(global_dir: &Path, seat: &str) -> Result<Option<Map>, Error> {
    if !valid_name(seat) {
        return Ok(None);
    }
    let where_ = archive_path(global_dir, seat);
    // archive.py:33-35: a missing file is not an archive; an unreadable one returns its error; a value
    // that is not an object is "not an archive record".
    let rec = match read_json_value_strict(&where_) {
        Ok(Some(serde_json::Value::Object(rec))) => rec,
        Err(err) => {
            return Err(Error::unreadable(format!(
                "{} is not an archive record ({err})",
                where_.display()
            )))
        }
        // A MISSING file is not an archive (archive.py:33-35, "A missing file is not an archive"): the strict reader
        // answers Ok(None) for it, and the earlier catch-all turned that into an error, so every seat read retired
        // UNKNOWN. A present value that is not an object is still the error below.
        Ok(None) => return Ok(None),
        Ok(_) => {
            return Err(Error::unreadable(format!(
                "{} is not an archive record",
                where_.display()
            )))
        }
    };
    let ending = rec.get("ended");
    // archive.py:36 `type(rec.get("v")) is not int or rec["v"] != VERSION`: an unsigned integer only,
    // so a JSON `1.0` float is not a valid version.
    let v_ok = rec
        .get("v")
        .map(|v| v.is_u64() && v.as_u64() == Some(ARCHIVE_VERSION))
        == Some(true);
    let seat_ok = map_str(&rec, "seat")
        .map(|s| s.to_lowercase() == seat.to_lowercase())
        .unwrap_or(false);
    let text_ok = ["by", "because"].iter().all(|k| {
        map_str(&rec, k)
            .map(|s| !s.trim().is_empty())
            .unwrap_or(false)
    });
    let at_ok = rec.get("at").map(valid_time).unwrap_or(false);
    let ended_ok = match ending {
        None | Some(serde_json::Value::Null) => true,
        Some(serde_json::Value::Object(end)) => {
            map_str(end, "by").is_some() && end.get("at").map(valid_time).unwrap_or(false)
        }
        Some(_) => false,
    };
    if !(v_ok && seat_ok && text_ok && at_ok && ended_ok) {
        return Err(Error::unreadable(format!(
            "{} is not an archive record",
            where_.display()
        )));
    }
    Ok(Some(rec))
}

/// archive.py:46-48 `over`: is the record ended?
pub fn archive_over(rec: &Map) -> bool {
    !matches!(rec.get("ended"), None | Some(serde_json::Value::Null))
}

/// archive.py:50-58 `live`: `(the STANDING archive record, error)` — the one `mark` wrote and
/// `--unarchive` has not ended, else None. An ended record is not an archive.
pub fn archive_live(global_dir: &Path, seat: &str) -> Result<(Option<Map>, Option<Error>), Error> {
    match archive_read(global_dir, seat) {
        Ok(Some(rec)) if !archive_over(&rec) => Ok((Some(rec), None)),
        Ok(_) => Ok((None, None)),
        // An unreadable record stays an error, never "not archived": return it as the caller's answer.
        Err(err) => Ok((None, Some(err))),
    }
}

/// archive.py:61-63 `phrase`: the `ARCHIVED (...)` render. `pk.epoch_ts(rec["at"])`; a record that
/// passed `read` always has a valid `at`.
pub fn archive_phrase(rec: &Map) -> String {
    let at = rec.get("at").and_then(|v| v.as_f64()).unwrap_or(0.0);
    let because = crate::pytext::clip(map_str(rec, "because").unwrap_or(""), 400);
    let by = crate::pytext::clip(map_str(rec, "by").unwrap_or(""), 64);
    // archive.py:62-63 `'ARCHIVED (since %s: "%s"; recorded by %s)'` — literal quotes, not escaping.
    format!(
        "ARCHIVED (since {}: \"{}\"; recorded by {})",
        epoch_ts(at).unwrap_or_default(),
        because,
        by
    )
}

/// archive.py:66-70 `mark`: write a seat's standing archive record.
pub fn archive_mark(
    global_dir: &Path,
    seat: &str,
    because: &str,
    by: &str,
    role: &str,
    now: f64,
) -> Result<Map, Error> {
    if !safe_seat(seat) {
        return Err(Error::refused(format!("{seat:?} is not a seat name")));
    }
    let rec = serde_json::json!({
        "v": ARCHIVE_VERSION,
        "seat": seat,
        "by": by,
        "role": role,
        "because": crate::pytext::clip(because, 400),
        "at": now,
        "ended": serde_json::Value::Null,
    });
    let map = as_map(rec)?;
    write_json_object(&archive_path(global_dir, seat), &map)?;
    Ok(map)
}

/// archive.py:73-84 `end`: `(the archive it ended, error)`. One already ended ends nothing.
pub fn archive_end(
    global_dir: &Path,
    seat: &str,
    by: &str,
    role: &str,
    because: Option<&str>,
    now: f64,
) -> Result<Option<Map>, Error> {
    if !safe_seat(seat) {
        return Err(Error::refused(format!("{seat:?} is not a seat name")));
    }
    // archive.py:76-79: `read` -> (rec, why); `live = rec if rec is not None and not over(rec) else None`;
    // nothing to end when live is None and why is None.
    let (rec, why) = match archive_read(global_dir, seat) {
        Ok(rec) => (rec, None),
        Err(err) => (None, Some(err)),
    };
    let live = rec.clone().filter(|r| !archive_over(r));
    if live.is_none() && why.is_none() {
        return Ok(None);
    }
    // archive.py:80-81: a readable record is the base; an unreadable one gets a synthetic base carrying
    // the reason it could not read.
    let base = rec.unwrap_or_else(|| {
        let mut m = Map::new();
        m.insert("v".into(), ARCHIVE_VERSION.into());
        m.insert("seat".into(), seat.into());
        m.insert("by".into(), by.into());
        m.insert("role".into(), role.into());
        m.insert(
            "because".into(),
            format!(
                "an unreadable record ({})",
                crate::pytext::clip(&why.as_ref().map(error_text).unwrap_or_default(), 200)
            )
            .into(),
        );
        m.insert("at".into(), now.into());
        m
    });
    // archive.py:82-83 writes `dict(base, ended=...)`, a copy: the base it returns carries no `ended`.
    let mut written = base.clone();
    written.insert(
        "ended".into(),
        serde_json::json!({
            "by": by,
            "role": role,
            "at": now,
            "because": because.map(|b| crate::pytext::clip(b, 400)),
        }),
    );
    write_json_object(&archive_path(global_dir, seat), &written)?;
    // archive.py:84: `live or base` — the standing record when there was one, else the synthetic base.
    Ok(Some(live.unwrap_or(base)))
}

/// archive.py:87-106 `live_map`: `{seat: record}` for archives that have not ended. `None` (an
/// `Err`) when a record will not read, so a caller does not hide a down seat.
pub fn archive_live_map(global_dir: &Path) -> Result<Option<BTreeMap<String, Map>>, Error> {
    let folder = {
        let mut p = global_dir.to_path_buf();
        for part in ARCHIVE_SUBDIR {
            p.push(part);
        }
        p
    };
    let names = match read_dir_sorted(&folder) {
        Ok(entries) => entries,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(Some(BTreeMap::new())),
        Err(err) => {
            return Err(Error::unreadable(format!(
                "{} unreadable ({})",
                folder.display(),
                io_error_class(&err)
            )))
        }
    };
    let mut out = BTreeMap::new();
    for entry in names {
        let name = entry.file_name().to_string_lossy().to_string();
        let Some(seat) = name.strip_suffix(".json") else {
            continue;
        };
        let rec = archive_read(global_dir, seat)?;
        if let Some(rec) = rec {
            if !archive_over(&rec) {
                let key = map_str(&rec, "seat").unwrap_or(seat).to_string();
                out.insert(key, rec);
            }
        }
    }
    Ok(Some(out))
}

/// The words an error carries, without the variant's own prefix: gen3's `why` is the reader's sentence alone.
fn error_text(err: &Error) -> String {
    match err {
        Error::Refused(why) | Error::Unreadable(why) | Error::NotFound(why) => why.clone(),
    }
}

// -------------------------------------------------------------------------------------------------
// Seat naming canon (<project>-<family>) & projectkey — names.py / seatnames.rs / projectkey.py
// -------------------------------------------------------------------------------------------------

pub const CANONICAL: &str = "CANONICAL";
pub const DRIFT: &str = "DRIFT";
pub const UNKNOWN: &str = "UNKNOWN";
pub const NAME_FAMILIES_KEY: &str = "seats.name_families";
const STARTED: [&str; 7] = ["session", "session_seen", "pty_id", "session_pid", "boot_id", "onboarding", "imported_from"];
pub const DEFAULT_NAME_FAMILIES: [&str; 17] = [
    "claude=claude", "claude-native=claude", "codex=codex", "cursor=cursor", "deepseek=deepseek", "devin=devin",
    "gemini=gemini", "gemini-agy=gemini", "gemini-4-neon=neon", "gemini-4-neon-high=neon",
    "gemini-4-neon-medium=neon", "gemini-4-hydrogen-medium=hydrogen", "glm=glm", "zai=glm", "grok=grok",
    "kimi=kimi", "qwen=qwen",
];

/// names.py `_token`: lowercase, every run of non-`[a-z0-9]` to one dash, trimmed.
pub fn token(text: &str) -> String {
    let (mut out, mut dash) = (String::with_capacity(text.len()), false);
    for ch in text.to_lowercase().chars() {
        if ch.is_ascii_lowercase() || ch.is_ascii_digit() { out.push(ch); dash = false; }
        else if !dash { out.push('-'); dash = true; }
    }
    out.trim_matches('-').to_owned()
}

/// The record fields the `<project>-<family>` naming canon reads (seatnames.rs `Facts`).
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct NameFacts {
    pub project: Option<String>, pub family: Option<String>, pub provider: Option<String>,
    pub harness: Option<String>, pub model: Option<String>, pub upstream_model: Option<String>,
}

impl NameFacts {
    pub fn of_map(map: &Map) -> Self {
        let f = |k: &str| map_str(map, k).map(str::to_owned);
        Self { project: f("project"), family: f("family"), provider: f("provider"), harness: f("harness"), model: f("model"), upstream_model: f("upstream_model") }
    }
}

/// One seat's `names.rows` row (names.py `rows`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NameRow {
    pub seat: String, pub family: Option<String>, pub proposed: Option<String>,
    pub detail: Option<String>, pub class: &'static str, pub why: String,
}

fn parse_family_pairs<'a>(words: impl IntoIterator<Item = &'a str>) -> BTreeMap<String, String> {
    words.into_iter().filter_map(|w| w.split_once('=')).filter_map(|(l, r)| {
        let (l, r) = (l.trim(), r.trim());
        (!l.is_empty() && !r.is_empty()).then(|| (l.to_owned(), r.to_owned()))
    }).collect()
}

/// names.py `table`: `{key: word}` from `seats.name_families`, falling back to `DEFAULT_NAME_FAMILIES` when unset.
pub fn name_families_table(global_dir: &Path) -> BTreeMap<String, String> {
    match read_json_file(&global_dir.join("settings.json")) {
        Ok(None) => name_families_of(None),
        Ok(Some(map)) => name_families_of(map.get(NAME_FAMILIES_KEY)),
        Err(_) => BTreeMap::new(),
    }
}

/// The same table from a settings value already read (a caller holding its effective settings, as the hooks do):
/// unset is `DEFAULT_NAME_FAMILIES`, a list is its `<key>=<word>` words, anything else is no table.
pub fn name_families_of(value: Option<&serde_json::Value>) -> BTreeMap<String, String> {
    match value {
        None => parse_family_pairs(DEFAULT_NAME_FAMILIES),
        Some(serde_json::Value::Array(items)) => parse_family_pairs(items.iter().filter_map(|v| v.as_str())),
        Some(_) => BTreeMap::new(),
    }
}

/// names.py `_model_base`: last path part without its `[..]` tail.
pub fn model_base(model: Option<&str>) -> String {
    let Some(model) = model.map(str::trim).filter(|m| !m.is_empty()) else { return String::new() };
    let mut base = model;
    if let Some(inner) = model.strip_suffix(']') {
        let from = inner.rfind(']').map_or(0, |i| i + 1);
        if let Some(open) = inner[from..].find('[') { base = &model[..from + open]; }
    }
    base.rsplit('/').next().unwrap_or("").to_owned()
}

fn look<'a>(words: &'a BTreeMap<String, String>, value: Option<&str>, prefix: bool) -> Option<&'a str> {
    let value = value.filter(|v| !v.is_empty())?;
    words.get(value).map(String::as_str).or_else(|| {
        prefix.then(|| words.iter().filter(|(k, _)| value.starts_with(k.as_str())).max_by_key(|(k, _)| k.len()).map(|(_, w)| w.as_str())).flatten()
    })
}

/// names.py `family_word`: model -> upstream_model -> family -> provider (prefix) -> harness (exact).
pub fn family_word(facts: &NameFacts, words: &BTreeMap<String, String>) -> Result<String, String> {
    let (model, upstream) = (model_base(facts.model.as_deref()), model_base(facts.upstream_model.as_deref()));
    let hit = [
        look(words, Some(model.as_str()), true), look(words, Some(upstream.as_str()), true),
        look(words, facts.family.as_deref(), true), look(words, facts.provider.as_deref(), true),
        look(words, facts.harness.as_deref(), false),
    ].into_iter().flatten().find(|w| !w.is_empty());
    let Some(hit) = hit else {
        if !model.is_empty() || !upstream.is_empty() {
            let shown = if model.is_empty() { &upstream } else { &model };
            return Err(format!("its model {shown} has no model-family word in {NAME_FAMILIES_KEY}"));
        }
        return Err(match facts.family.as_deref().filter(|s| !s.is_empty()).or(facts.provider.as_deref().filter(|s| !s.is_empty())) {
            Some(named) => format!("its family {named} has no word in {NAME_FAMILIES_KEY}"),
            None => "its record names no model family".to_owned(),
        });
    };
    let word = token(hit);
    if word.is_empty() { Err(format!("its family word '{hit}' is empty")) } else { Ok(word) }
}

/// names.py `pair`: `(<project>-<family>, detail)`, or why not.
pub fn canon_pair(facts: &NameFacts, words: &BTreeMap<String, String>) -> Result<(String, String), String> {
    let project = token(facts.project.as_deref().unwrap_or(""));
    if project.is_empty() { return Err("its record names no project".into()); }
    let word = family_word(facts, words)?;
    Ok((format!("{project}-{word}"), format!("{project} + {word}")))
}

fn slot(name: &str, base: &str, holders: usize) -> Option<usize> {
    if name == base { return Some(1); }
    let digits = name.strip_prefix(base)?.strip_prefix('-')?;
    if digits.is_empty() || digits.starts_with('0') || !digits.bytes().all(|b| b.is_ascii_digit()) { return None; }
    digits.parse::<usize>().ok().filter(|&n| n >= 2 && n <= holders)
}

pub type Canon = Result<(String, String), String>;

/// names.py `assign`: canonical name per seat, with `new` judged as the last holder.
pub fn assign_names(records: &[(String, NameFacts)], words: &BTreeMap<String, String>, new: Option<(&str, &NameFacts)>) -> BTreeMap<String, Canon> {
    let mut sorted: Vec<(&str, &NameFacts)> = records.iter().map(|(s, f)| (s.as_str(), f)).collect();
    sorted.sort_by(|a, b| a.0.cmp(b.0));
    sorted.extend(new);
    let mut out = BTreeMap::new();
    let mut groups: Vec<(String, Vec<(&str, String)>)> = Vec::new();
    for (seat, facts) in sorted {
        match canon_pair(facts, words) {
            Err(why) => { out.insert(seat.to_owned(), Err(why)); }
            Ok((base, detail)) => match groups.iter_mut().find(|(b, _)| *b == base) {
                Some((_, members)) => members.push((seat, detail)),
                None => groups.push((base, vec![(seat, detail)])),
            },
        }
    }
    for (base, members) in groups {
        let mut taken: BTreeMap<usize, &str> = BTreeMap::new();
        for (seat, _) in &members { if let Some(n) = slot(seat, &base, members.len()) { taken.entry(n).or_insert(seat); } }
        let held: Vec<&str> = taken.values().copied().collect();
        let mut n = 1;
        for (seat, _) in &members {
            if held.contains(seat) { continue; }
            while taken.contains_key(&n) { n += 1; }
            taken.insert(n, seat);
        }
        for (n, seat) in taken {
            let detail = members.iter().find(|(s, _)| *s == seat).map(|(_, d)| d.clone()).unwrap_or_default();
            out.insert(seat.to_owned(), Ok((if n == 1 { base.clone() } else { format!("{base}-{n}") }, detail)));
        }
    }
    out
}

/// seatnames.rs `register_facts` (gen3 ee0d248f): an unreadable peer record holds no facts (never defers/errors).
pub fn register_facts(register: &Register) -> Result<Vec<(String, NameFacts)>, Error> {
    let mut out = Vec::new();
    for seat in register.names()? {
        let facts = match register.get_map(&seat) { Ok(Some(map)) => NameFacts::of_map(&map), _ => NameFacts::default() };
        out.push((seat, facts));
    }
    Ok(out)
}

/// names.py `rows`: every seat the register knows beside its canonical `<project>-<family>` name.
pub fn name_rows(global_dir: &Path, register: &Register) -> Result<Vec<NameRow>, Error> {
    let mut records: Vec<(String, Option<String>, NameFacts, Option<String>)> = Vec::new();
    for seat in register.names()? {
        match register.get_map(&seat) {
            Ok(Some(map)) => records.push((seat, map_str(&map, "family").map(str::to_owned), NameFacts::of_map(&map), None)),
            Ok(None) => records.push((seat, None, NameFacts::default(), None)),
            Err(err) => records.push((seat, None, NameFacts::default(), Some(format!("its record did not read: {err}")))),
        }
    }
    let facts: Vec<(String, NameFacts)> = records.iter().map(|(s, _, f, _)| (s.clone(), f.clone())).collect();
    let assigned = assign_names(&facts, &name_families_table(global_dir), None);
    let mut out: Vec<NameRow> = records.into_iter().map(|(seat, family, _, read_err)| {
        let canon = read_err.map_or_else(|| assigned.get(&seat).cloned().unwrap_or_else(|| Err("UNKNOWN".into())), Err);
        let (proposed, detail, why) = match canon { Ok((n, d)) => (Some(n), Some(d), None), Err(w) => (None, None, Some(w)) };
        let class = if why.is_some() { UNKNOWN } else if proposed.as_deref() == Some(seat.as_str()) { CANONICAL } else { DRIFT };
        NameRow { seat, family, proposed, detail, class, why: why.unwrap_or_default() }
    }).collect();
    out.sort_by(|a, b| a.seat.cmp(&b.seat));
    Ok(out)
}

/// names.py `never_started`: true when a record carries none of `STARTED`.
pub fn never_started(record: &Map) -> bool {
    !STARTED.iter().any(|k| match record.get(*k) {
        None | Some(serde_json::Value::Null) | Some(serde_json::Value::Bool(false)) => false,
        Some(serde_json::Value::String(s)) => !s.is_empty(),
        Some(serde_json::Value::Array(a)) => !a.is_empty(),
        Some(serde_json::Value::Object(o)) => !o.is_empty(),
        Some(serde_json::Value::Number(n)) => n.as_f64().is_some_and(|v| v != 0.0),
        Some(serde_json::Value::Bool(true)) => true,
    })
}

/// names.py `refusal`: refusal for minting `name` for `facts` beside `records`, or None when canonical/UNKNOWN.
pub fn name_refusal(words: &BTreeMap<String, String>, records: &[(String, NameFacts)], name: &str, facts: &NameFacts) -> Option<String> {
    let others: Vec<(String, NameFacts)> = records.iter().filter(|(s, _)| s != name).cloned().collect();
    let Ok((canonical, _)) = assign_names(&others, words, Some((name, facts))).remove(name)? else { return None };
    (canonical != name).then(|| format!(
        "{name} is off the seat naming canon <project>-<family>: its canonical name is {canonical} \
         (an existing seat moves to its canonical name at its next relaunch)"
    ))
}

/// Admit a new seat record under the `<project>-<family>` canon (refuses off-canon without writing).
///
/// A folder with no record (`AddSlot::Folder`) is not a record: the add writes over it, the folder's facts under the add's
/// own words. Nothing is read through an import, so a `dry_run` writes nothing.
pub fn admit_new_seat(global_dir: &Path, register: &Register, seat: &str, record: &mut Map, dry_run: bool) -> Result<(), Error> {
    admit_new_seat_mode(global_dir, register, seat, record, dry_run, false)
}

/// Gen3 `verbs.py:_adopt`: edit the existing record (including an unimported legacy one) under
/// one custody hold. A plan must not import a record or acquire a writer's fence.
pub(crate) fn adopt_launch(register: &Register, seat: &str, replace: bool, dry_run: bool,
                           edit: impl FnOnce(&mut Map) -> Result<(), Error>) -> Result<Map, Error> {
    if !valid_name(seat) { return Err(Error::refused("invalid seat name")); }
    let _guard = if dry_run { None } else { register.fence(seat)? };
    let mut held = register.peek_map(seat)?.filter(|m| !map_truthy(m, "error"))
        .ok_or_else(|| Error::refused(format!("{seat} has no record to adopt from")))?;
    if !replace && !dry_run {
        return Err(Error::refused(format!("{seat} has its record already; --replace reads the launcher's words into it again")));
    }
    edit(&mut held)?;
    if !dry_run { register.write_map(seat, &mut held)?; }
    Ok(held)
}

/// Gen3 `verbs.py:2039-2052`: only a new name needs canon admission. Replacing a recipe
/// preserves the current conversation; the read and write must share the same custody hold.
pub fn admit_new_seat_mode(global_dir: &Path, register: &Register, seat: &str, record: &mut Map, dry_run: bool, replace: bool) -> Result<(), Error> {
    if !valid_name(seat) { return Err(Error::refused(format!("{seat:?} is not a seat name"))); }
    let _guard = if dry_run { None } else { register.fence(seat)? };
    match register.add_slot(seat)? {
        AddSlot::Held if !replace => return Err(Error::refused(format!("fleet seat add: {seat} already has a record; --replace overwrites it"))),
        AddSlot::Held => {
            let held = register.peek_map(seat)?.ok_or_else(|| Error::refused("fleet seat add: record disappeared during replacement"))?;
            if !record.contains_key("session") && map_truthy(&held, "session") && !map_truthy(&held, "error") {
                record.insert("session".into(), held["session"].clone());
                let seen = if map_truthy(&held, "session_seen") { held["session_seen"].clone() }
                    else { serde_json::json!({"via": "replace", "at": now_epoch(), "was": null}) };
                record.insert("session_seen".into(), seen);
            }
            if !dry_run { register.write_map(seat, record)?; }
            return Ok(());
        }
        AddSlot::Folder(mut base) => {
            for key in IMPORT_ONLY {
                base.remove(key);
            }
            if record.get("config_home").is_some_and(|h| base.get("config_home") != Some(h)) {
                base.remove("minted_home"); // the stamp proves a home fleet derived; the add names its own
            }
            base.append(record);
            *record = base;
        }
        AddSlot::Free => {}
    }
    let mut peers = Vec::new();
    for name in register.names()? {
        if name != seat {
            let facts = register.peek_map(&name).ok().flatten().map(|m| NameFacts::of_map(&m)).unwrap_or_default();
            peers.push((name, facts));
        }
    }
    let words = name_families_table(global_dir);
    if let Some(off) = name_refusal(&words, &peers, seat, &NameFacts::of_map(record)) {
        return Err(Error::refused(format!("fleet seat add: refused - {off}")));
    }
    if !dry_run { register.write_map(seat, record)?; }
    Ok(())
}

/// `seams::CanonCheck` implementation backed by `<project>-<family>` (names.py `rename_refusal`).
pub struct RecordCanon<'a> { pub global_dir: &'a Path, pub register: &'a Register }

impl seams::CanonCheck for RecordCanon<'_> {
    fn refusal(&self, old: &str, new: &str) -> Option<String> {
        if old == new { return None; }
        let own = self.register.get_map(old).ok().flatten()?;
        let peers: Vec<(String, NameFacts)> = register_facts(self.register).ok()?.into_iter().filter(|(s, _)| s != old).collect();
        name_refusal(&name_families_table(self.global_dir), &peers, new, &NameFacts::of_map(&own))
    }
}

/// projectkey.py `room_project` (gen3 dd204ccd): longest registry name that IS `room` or opens it before `-`.
pub fn room_project<'a>(room: &str, names: impl IntoIterator<Item = &'a str>) -> Option<String> {
    names.into_iter()
        .filter(|&n| room == n || (room.starts_with(n) && room.as_bytes().get(n.len()) == Some(&b'-')))
        .max_by_key(|n| n.len())
        .map(str::to_owned)
}

/// projectkey.py `project_key` (gen3 5fe1adf8): registry key owning `label`, falling back to unique checkout owners.
pub fn project_key(label: &str, registry_names: &[&str], checkout_owners: &BTreeMap<String, BTreeSet<String>>) -> Option<String> {
    if registry_names.contains(&label) { return Some(label.to_owned()); }
    if let Some(key) = room_project(label, registry_names.iter().copied()) { return Some(key); }
    let hit = room_project(label, checkout_owners.keys().map(String::as_str))?;
    checkout_owners.get(&hit).filter(|owners| owners.len() == 1).and_then(|o| o.iter().next().cloned())
}

// -------------------------------------------------------------------------------------------------
// rename lineage and the RECORD HALF of the one rename transaction
// -------------------------------------------------------------------------------------------------

/// rename.py:63-64 `lineage_path`: `<global>/.state/actors.json`.
pub fn lineage_path(global_dir: &Path) -> PathBuf {
    global_dir.join(".state").join("actors.json")
}

/// rename.py:66-84 `_read_lineage`: `(document, raw bytes)`. An absent file is an empty lineage; one
/// that will not read, or is not an actor table, refuses.
///
/// Public for the composing verb ([`crate::rename`]), which makes the same pre-write lineage read the record
/// half does: one reader, not a second copy of the actor-table shape.
pub fn read_lineage_pub(path: &Path) -> Result<(Map, Option<Vec<u8>>), Error> {
    let target = fleetd_infra::fs::shared_target(path).map_err(|err| {
        Error::refused(format!(
            "the rename lineage {} will not read ({err})",
            path.display()
        ))
    })?;
    read_lineage(&target)
}

fn read_lineage(path: &Path) -> Result<(Map, Option<Vec<u8>>), Error> {
    let raw = match fleetd_infra::fs::read_no_follow(path, MAX_RECORD_BYTES, false) {
        Ok((raw, _)) => raw,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
            let mut doc = Map::new();
            doc.insert("v".into(), 1.into());
            doc.insert("actors".into(), serde_json::Value::Object(Map::new()));
            doc.insert("by_name".into(), serde_json::Value::Object(Map::new()));
            return Ok((doc, None));
        }
        Err(err) => {
            return Err(Error::refused(format!(
                "the rename lineage {} will not read ({err})",
                path.display()
            )))
        }
    };
    let doc: serde_json::Value = serde_json::from_slice(&raw).map_err(|err| {
        Error::refused(format!(
            "the rename lineage {} will not read ({err})",
            path.display()
        ))
    })?;
    let mut doc = as_map(doc).map_err(|_| {
        Error::refused(format!(
            "the rename lineage {} is not an actor table",
            path.display()
        ))
    })?;
    for key in ["actors", "by_name"] {
        let ok = doc.get(key).map(|v| v.is_object()).unwrap_or(true);
        if !ok {
            return Err(Error::refused(format!(
                "the rename lineage {} is not an actor table",
                path.display()
            )));
        }
        doc.entry(key.to_string())
            .or_insert(serde_json::Value::Object(Map::new()));
    }
    Ok((doc, Some(raw)))
}

/// The roster input `rest._renamed_to` reads (rest.py:191-207): the live row names, and the live rename
/// alias on each row.
///
/// The roster itself is duty 9's (`chatread/roster.py`); this struct is the seam by which its two
/// answers reach this module's lineage reader. `live` is `rows.keys()` (every key in the roster dict);
/// `aliases` is `[(old_name, row_name)]` for every live rename alias across the rows (rest.py:194-196).
#[derive(Debug, Clone, Default)]
pub struct RosterView {
    /// Every roster key (rest.py:191 `roster.canonical_keys` asks whether any key casefolds to `seat`).
    pub live: Vec<String>,
    /// `[(old_name, row_name)]` for every live rename alias across the rows (rest.py:194-196).
    pub aliases: Vec<(String, String)>,
}

/// rest.py:188-213 `_renamed_to`: the roster's live alias, then the old actor lineage when a catalog
/// rename left no alias window.
///
/// Returns the roster row this seat was renamed TO, or None. This is the read every lineage consumer
/// makes (rest, archive, recut, fold, lanes, `where`) and the one the signature verifier uses (sig.py),
/// so a row the seat signs under either name verifies.
pub fn renamed_to(
    global_dir: &Path,
    seat: &str,
    roster: &RosterView,
) -> Result<Option<String>, Error> {
    let key = seat.to_lowercase();
    // rest.py:191-192: any roster key that casefolds to the name means it is live — no rename.
    if roster.live.iter().any(|n| n.to_lowercase() == key) {
        return Ok(None);
    }
    // rest.py:194-196: a live rename alias on any row, latest hop first.
    for (old, name) in &roster.aliases {
        if old.to_lowercase() == key {
            return Ok(Some(name.clone()));
        }
    }
    // rest.py:197-208: the actor lineage, read off disk when no alias window is open.
    let Some(canon) = lineage_name(global_dir, seat) else {
        return Ok(None);
    };
    // rest.py:206-207: the canonical name, matched against a LIVE roster key (casefold).
    Ok(roster
        .live
        .iter()
        .find(|name| name.to_lowercase() == canon.to_lowercase())
        .cloned())
}

/// rest.py:197-206, the lineage half of `renamed_to`: the canonical name the actor lineage gives `seat`, when it is
/// another name. Whether that name is a live seat is the caller's roster read. An unreadable lineage is no evidence of
/// a rename (rest.py:198-199).
pub fn lineage_name(global_dir: &Path, seat: &str) -> Option<String> {
    let key = seat.to_lowercase();
    let path = fleetd_infra::fs::shared_target(&lineage_path(global_dir)).ok()?;
    let doc = read_json_file(&path).ok().flatten()?;
    let aid = doc.get("by_name")?.as_object()?.get(&key)?.as_str()?;
    let canon = doc.get("actors")?.as_object()?.get(aid)?.as_object()?.get("canonical_name")?.as_str()?;
    (canon.to_lowercase() != key).then(|| canon.to_owned())
}

/// Read `.roster.json` into a [`RosterView`] at `now`: live keys and open rename aliases.
pub fn read_roster_view(chat_dir: &Path, now: i64) -> Result<RosterView, Error> {
    let path = chat_dir.join(".roster.json");
    let Some(val) = read_json_value_strict(&path)? else { return Ok(RosterView::default()); };
    let Some(rows) = val.as_object() else { return Err(Error::unreadable(format!("{} is not a JSON object", path.display()))); };
    let live: Vec<String> = rows.keys().cloned().collect();
    let taken: std::collections::BTreeSet<String> = live.iter().map(|k| k.to_lowercase()).collect();
    let mut aliases = Vec::new();
    for (row_name, row_val) in rows {
        let Some(ev) = row_val.get("renamed").and_then(serde_json::Value::as_object) else { continue };
        let prior = ev.get("prior").and_then(serde_json::Value::as_array).cloned().unwrap_or_default();
        for hop in std::iter::once(ev).chain(prior.iter().filter_map(serde_json::Value::as_object)) {
            let (Some(old), Some(us)) = (hop.get("old").and_then(serde_json::Value::as_str).filter(|s| !s.is_empty()), hop.get("until").and_then(serde_json::Value::as_str)) else { continue };
            if fleetd_infra::time::UtcTimestamp::parse_iso_utc(us).is_some_and(|u| now < u.unix_parts().0) && !taken.contains(&old.to_lowercase()) {
                aliases.push((old.to_owned(), row_name.clone()));
            }
        }
    }
    Ok(RosterView { live, aliases })
}

/// Read `<global>/.state/actors.json` once for a multi-seat pass (None when absent or unreadable).
pub fn read_lineage_opt(global_dir: &Path) -> Option<serde_json::Map<String, serde_json::Value>> {
    let path = fleetd_infra::fs::shared_target(&lineage_path(global_dir)).ok()?;
    read_json_file(&path).ok().flatten()
}

/// Former names `seat` ran under (newest first) from open roster aliases then a pre-read `actors.json`, excluding live keys.
pub fn former_names_with_lineage(
    seat: &str,
    roster: &RosterView,
    lineage: Option<&serde_json::Map<String, serde_json::Value>>,
) -> Vec<String> {
    let cf = seat.to_lowercase();
    let taken: std::collections::BTreeSet<String> = roster.live.iter().map(|k| k.to_lowercase()).collect();
    let mut raw: Vec<String> = roster.aliases.iter().filter(|(_, r)| r.to_lowercase() == cf).map(|(o, _)| o.clone()).collect();
    if let Some(doc) = lineage {
        if let Some(actor) = doc.get("by_name").and_then(|m| m.get(&cf)).and_then(serde_json::Value::as_str)
            .and_then(|aid| doc.get("actors").and_then(|m| m.get(aid)).and_then(serde_json::Value::as_object))
        {
            if actor.get("canonical_name").and_then(serde_json::Value::as_str).is_some_and(|c| c.to_lowercase() == cf) {
                raw.extend(actor.get("aliases").and_then(serde_json::Value::as_array).into_iter().flatten().rev()
                    .filter_map(serde_json::Value::as_str).filter(|s| !s.is_empty()).map(str::to_owned));
            }
        }
    }
    let mut seen = std::collections::BTreeSet::new();
    raw.into_iter().filter(|n| { let k = n.to_lowercase(); !taken.contains(&k) && k != cf && seen.insert(k) }).collect()
}

/// Former names `seat` ran under (newest first) from open roster aliases then `actors.json`, excluding live keys.
pub fn former_names(global_dir: &Path, seat: &str, roster: &RosterView) -> Vec<String> {
    let doc = read_lineage_opt(global_dir);
    former_names_with_lineage(seat, roster, doc.as_ref())
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OwnerHolder { pub current: String, pub renamed: bool, pub known: bool }

pub fn resolve_owner(global_dir: &Path, owner: &str, roster: &RosterView) -> Result<OwnerHolder, Error> {
    let cf = owner.to_lowercase();
    if cf.is_empty() { return Ok(OwnerHolder { current: String::new(), renamed: false, known: false }); }
    if roster.live.iter().any(|n| n.to_lowercase() == cf) {
        return Ok(OwnerHolder { current: owner.to_owned(), renamed: false, known: true });
    }
    if let Some(m) = renamed_to(global_dir, owner, roster)? {
        if !m.is_empty() && m.to_lowercase() != cf && roster.live.iter().any(|n| n.to_lowercase() == m.to_lowercase()) {
            return Ok(OwnerHolder { current: m, renamed: true, known: true });
        }
    }
    Ok(OwnerHolder { current: owner.to_owned(), renamed: false, known: false })
}

/// The rollback a rename step hands back: put the prior state, or refuse having done so.
pub type Undo = Box<dyn FnOnce() -> Result<(), Error>>;

/// One rename step's answer: a line to say, and the undo that reverses it (`None` = nothing moved).
pub struct StepDone {
    pub said: String,
    pub undo: Option<Undo>,
}

/// rename.py:143-146: why `new` may not be taken, when another lineage actor already holds it as a former name.
pub(crate) fn lineage_refusal(global_dir: &Path, old: &str, new: &str) -> Result<Option<String>, Error> {
    // The shared lineage resolves through the front's link (read_lineage_pub), as main's rename plan read it.
    let (doc, _raw) = read_lineage_pub(&lineage_path(global_dir))?;
    let Some(by_name) = doc.get("by_name").and_then(|v| v.as_object()) else { return Ok(None) };
    let new_aid = by_name.get(&new.to_lowercase()).and_then(|v| v.as_str());
    let taken = new_aid.is_some() && new_aid != by_name.get(&old.to_lowercase()).and_then(|v| v.as_str());
    Ok(taken.then(|| format!("{new} is another seat's former name in the rename lineage ({})", lineage_path(global_dir).display())))
}

/// The RECORD HALF of `fleet seat rename` (rename.py:192-298): move the record `old` -> `new`, then
/// alias `old` as a former name of `new` in `actors.json`, each step with an undo, rolled back in
/// reverse if a later step fails.
///
/// This is the answer OPEN 1 gives `record`: the cross-duty transaction is composed by the verb, which
/// runs the chat step (duty 9, [`seams::ChatIdentityRename`]) BEFORE `apply`, then the pane step (duty
/// 2 `host`, [`seams::PaneRetitle`]) AFTER it, and rolls all of them back together. `plan` performs
/// the checks gen3 performs before any write (rename.py:140-190) that are the record's to check.
pub struct RenameRecordSide<'a> {
    register: &'a Register,
    global_dir: &'a Path,
    old: String,
    new: String,
}

impl<'a> RenameRecordSide<'a> {
    pub fn new(
        register: &'a Register,
        global_dir: &'a Path,
        old: impl Into<String>,
        new: impl Into<String>,
    ) -> Self {
        Self {
            register,
            global_dir,
            old: old.into(),
            new: new.into(),
        }
    }

    /// rename.py:140-190 `Plan.__init__`, the record-visible checks: the two names differ, the old
    /// record exists and reads, no record names the new name, and no OTHER lineage entry already holds
    /// the new name as a former name. (The key-file and enrolled-identity checks are the chat half's;
    /// the naming canon is a seam, [`seams::CanonCheck`].)
    pub fn plan(&self, canon: Option<&dyn seams::CanonCheck>) -> Result<(), Error> {
        if self.old.to_lowercase() == self.new.to_lowercase() {
            return Err(Error::refused("the new name is the old one"));
        }
        match self.register.get_map(&self.old) {
            Ok(Some(_)) => {}
            Ok(None) => return Err(Error::refused(format!("no seat record names {}", self.old))),
            Err(err) => {
                return Err(Error::refused(format!(
                    "no seat record names {} ({err})",
                    self.old
                )))
            }
        }
        if self.register.get_map(&self.new)?.is_some() {
            return Err(Error::refused(format!(
                "a seat record already names {}",
                self.new
            )));
        }
        if let Some(check) = canon {
            if let Some(why) = check.refusal(&self.old, &self.new) {
                return Err(Error::refused(why));
            }
        }
        match lineage_refusal(self.global_dir, &self.old, &self.new)? {
            Some(why) => Err(Error::refused(why)),
            None => Ok(()),
        }
    }

    /// The record half's two steps AS NAMED UNDOS, for the composing verb that owns the whole four-step
    /// transaction. `Ok(vec[("record", undo), ("lineage", undo)])` in the order gen3 moves them; a failure
    /// returns after putting back whatever of the two moved (rename.py:260-298, and 232-244 for its own
    /// rollback). The composing verb appends these to its own `done` so a LATER step's failure can put the
    /// record and lineage back too, in reverse, beside the chat and key steps it holds.
    pub fn step_undos(&self, said: &mut Vec<String>) -> Result<Vec<(&'static str, Undo)>, Error> {
        let mut done: Vec<(&'static str, Undo)> = Vec::new();
        for (name, step) in [("record", Step::Record), ("lineage", Step::Lineage)] {
            match self.step(step) {
                Ok(StepDone { said: line, undo }) => {
                    said.push(line);
                    if let Some(undo) = undo {
                        done.push((name, undo));
                    }
                }
                Err(err) => {
                    let mut put_back = Vec::new();
                    let mut stuck = Vec::new();
                    for (done_name, undo) in std::mem::take(&mut done).into_iter().rev() {
                        match undo() {
                            Ok(()) => put_back.push(done_name),
                            Err(again) => stuck.push(format!("{done_name} ({again})")),
                        }
                    }
                    let mut line = format!(
                        "fleet seat rename {} {}: REFUSED - the {} step failed ({}); put back: {}",
                        self.old,
                        self.new,
                        name,
                        err,
                        if put_back.is_empty() {
                            "nothing had moved".to_string()
                        } else {
                            put_back.join(", ")
                        }
                    );
                    if !stuck.is_empty() {
                        line.push_str(&format!("; NOT put back, by hand: {}", stuck.join("; ")));
                    }
                    return Err(Error::refused(line));
                }
            }
        }
        Ok(done)
    }

    /// rename.py:260-298 the `record` then `lineage` steps.
    ///
    /// On a failure in either step the steps already done are put back in reverse and the refusal names
    /// what was put back and what was not (rename.py:236-244). `said` carries one line per step.
    pub fn apply(&self, said: &mut Vec<String>) -> Result<(), Error> {
        self.step_undos(said).map(drop)
    }

    fn step(&self, step: Step) -> Result<StepDone, Error> {
        match step {
            Step::Record => self.record_step(),
            Step::Lineage => self.lineage_step(),
        }
    }

    /// rename.py:260-271 `_record`: read the old file's raw bytes, `put` the record under the new name
    /// (carrying the `title` rename when it named the old name), unlink the old file. Undo restores the
    /// old bytes and removes the new file.
    fn record_step(&self) -> Result<StepDone, Error> {
        let src = self.register.own_path(&self.old);
        let dst = self.register.own_path(&self.new);
        let (raw, _) = fleetd_infra::fs::read_no_follow(&src, MAX_RECORD_BYTES, false)
            .map_err(|err| Error::unreadable(format!("{} unreadable ({err})", src.display())))?;
        let mut moved = match read_json_file(&src)? {
            Some(map) => map,
            None => return Err(Error::unreadable(format!("{} vanished", src.display()))),
        };
        // rename.py:192-196 `moved_record`: a `title` that named the old name follows the rename.
        if map_str(&moved, "title") == Some(self.old.as_str()) {
            moved.insert("title".into(), self.new.clone().into());
        }
        moved.remove("source");
        moved.remove("error");
        put_map(self.register, &self.new, &mut moved)?;
        fs::remove_file(&src)
            .map_err(|err| Error::unreadable(format!("{} not removed ({err})", src.display())))?;
        let dst_clone = dst.clone();
        Ok(StepDone {
            said: format!("record: {} -> {}", src.display(), dst.display()),
            undo: Some(Box::new(move || {
                // restore the old bytes (0600) and remove the new file (rename.py:267-270).
                make_private_dir(src.parent().unwrap_or(Path::new(".")))?;
                let mut bytes = raw.clone();
                if !bytes.ends_with(b"\n") {
                    bytes.push(b'\n');
                }
                let parsed: serde_json::Value = serde_json::from_slice(&bytes)
                    .map_err(|err| Error::unreadable(err.to_string()))?;
                let map = as_map(parsed)?;
                write_json_object(&src, &map)?;
                match fs::remove_file(&dst_clone) {
                    Ok(()) => Ok(()),
                    Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(()),
                    Err(err) => Err(Error::unreadable(format!(
                        "{} not removed ({err})",
                        dst_clone.display()
                    ))),
                }
            })),
        })
    }

    /// rename.py:273-298 `_alias`: under `<lineage>.lock`, make `old` a former name of `new` in the
    /// lineage: append to the actor's aliases, set its `canonical_name`, push a `renamed` evidence row,
    /// and point `by_name[old]` and `by_name[new]` at the actor. Undo restores the prior bytes (or
    /// removes the file it created).
    fn lineage_step(&self) -> Result<StepDone, Error> {
        // gen3's own file, which a front's state root carries as a link: lock, read and write the file it names.
        let path = fleetd_infra::fs::shared_target(&lineage_path(self.global_dir))
            .map_err(|err| Error::refused(format!("the rename lineage {} will not resolve ({err})", lineage_path(self.global_dir).display())))?;
        make_private_dir(path.parent().unwrap_or(Path::new(".")))?;
        let lock_path = PathBuf::from(format!("{}.lock", path.display()));
        let _lock = fleetd_infra::fs::LockGuard::exclusive_until(
            &lock_path,
            std::time::Instant::now() + std::time::Duration::from_secs(30),
            std::time::Duration::from_millis(5),
        )
        .map_err(|err| {
            Error::unreadable(format!(
                "the rename lineage lock {} is unavailable ({err})",
                lock_path.display()
            ))
        })?;
        let (mut doc, raw) = read_lineage(&path)?;
        let old_key = self.old.to_lowercase();
        let new_key = self.new.to_lowercase();
        let mut by_name = doc
            .get("by_name")
            .and_then(|v| v.as_object())
            .cloned()
            .unwrap_or_default();
        let mut actors = doc
            .get("actors")
            .and_then(|v| v.as_object())
            .cloned()
            .unwrap_or_default();
        let aid = by_name
            .get(&old_key)
            .and_then(|v| v.as_str())
            .map(str::to_string)
            .or_else(|| {
                by_name
                    .get(&new_key)
                    .and_then(|v| v.as_str())
                    .map(str::to_string)
            });
        let (aid, mut actor) = match aid.as_deref().and_then(|a| actors.get(a).cloned()) {
            Some(serde_json::Value::Object(actor)) => (aid.unwrap(), actor),
            _ => {
                let aid = hex_token(8);
                let mut actor = Map::new();
                actor.insert("actor_id".into(), aid.clone().into());
                actor.insert("canonical_name".into(), self.old.clone().into());
                actor.insert("aliases".into(), serde_json::Value::Array(Vec::new()));
                actor.insert("created".into(), now_ts().into());
                actor.insert("v".into(), 1.into());
                actor.insert("evidence".into(), serde_json::Value::Array(Vec::new()));
                (aid, actor)
            }
        };
        let mut former: Vec<String> = actor
            .get("aliases")
            .and_then(|v| v.as_array())
            .map(|a| {
                a.iter()
                    .filter_map(|x| x.as_str().map(str::to_string))
                    .collect()
            })
            .unwrap_or_default();
        former.push(
            actor
                .get("canonical_name")
                .and_then(|v| v.as_str())
                .unwrap_or(&self.old)
                .to_string(),
        );
        former.push(self.old.clone());
        let mut seen: BTreeSet<String> = BTreeSet::new();
        let mut aliases: Vec<serde_json::Value> = Vec::new();
        for name in former {
            if name.is_empty() || name.to_lowercase() == new_key {
                continue;
            }
            if seen.insert(name.to_lowercase()) {
                aliases.push(name.into());
            }
        }
        actor.insert("aliases".into(), serde_json::Value::Array(aliases));
        actor.insert("canonical_name".into(), self.new.clone().into());
        let mut evidence: Vec<serde_json::Value> = actor
            .get("evidence")
            .and_then(|v| v.as_array())
            .cloned()
            .unwrap_or_default();
        evidence.push(serde_json::json!([
            "renamed",
            format!("{}>{} {}", self.old, self.new, now_ts()),
        ]));
        actor.insert("evidence".into(), serde_json::Value::Array(evidence));
        actors.insert(aid.clone(), serde_json::Value::Object(actor));
        by_name.insert(old_key, aid.clone().into());
        by_name.insert(new_key, aid.into());
        doc.insert("actors".into(), serde_json::Value::Object(actors));
        doc.insert("by_name".into(), serde_json::Value::Object(by_name));
        write_json_object(&path, &doc)?;
        let path_clone = path.clone();
        Ok(StepDone {
            said: format!(
                "lineage: {} is a former name of {} ({})",
                self.old,
                self.new,
                path.display()
            ),
            undo: Some(Box::new(move || match raw {
                Some(bytes) => {
                    let parsed: serde_json::Value = serde_json::from_slice(&bytes)
                        .map_err(|err| Error::unreadable(err.to_string()))?;
                    write_json_object(&path_clone, &as_map(parsed)?)
                }
                None => match fs::remove_file(&path_clone) {
                    Ok(()) => Ok(()),
                    Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(()),
                    Err(err) => Err(Error::unreadable(format!(
                        "{} not removed ({err})",
                        path_clone.display()
                    ))),
                },
            })),
        })
    }
}

enum Step {
    Record,
    Lineage,
}

/// `hex_token`, public: the composing verb mints a chat rename's key the same way, from the same CSPRNG helper.
pub fn hex_token_pub(bytes: usize) -> String {
    hex_token(bytes)
}

fn hex_token(bytes: usize) -> String {
    // `secrets.token_hex(n)`: n random bytes, lowercase hex. Read at most 16 (the CSPRNG helper's array).
    let n = bytes.min(16);
    let random = fleetd_infra::crypto::random_bytes::<16>().unwrap_or([0u8; 16]);
    fleetd_infra::crypto::hex_encode(&random[..n])
}

// -------------------------------------------------------------------------------------------------
// the seams OPEN 1 composes across duties
// -------------------------------------------------------------------------------------------------

/// The seams `fleet seat rename` composes ACROSS duties. This module owns the record half; these are
/// the exact, named edges the composing verb (and only it) calls, so no second writer of the seat's
/// record grows inside `chat` or `host`.
pub mod seams {
    use super::{Error, RosterView};

    /// The pane retitle over a resolved pane host. DEFINED IN `rename` (the host reading needs the host and duty
    /// modules, which this light module must not name) and re-exported here so the seam's one public path stays put.
    pub use crate::rename::HostRetitle;

    /// DUTY 9 (chat, `fleetd/chatread/parts/joinrename.py` `rename`, `fleetd/seatauth.py`
    /// `rename_identity`). Relabel the enrolled identity, its roster row and every chat file keyed by
    /// the name, under the seat's own key. Called BEFORE the record half (rename.py:245-259).
    ///
    /// The two reads are the plan's, made before any write: the label the key proves and its project, and every
    /// live identity in that project for the name-collision check (gen3 `join.store.identities()` twice). A front
    /// whose store will not open answers `Err` here, which refuses the rename rather than guessing "nobody".
    pub trait ChatIdentityRename {
        /// Relabel the identity `public_key_hex` proves. THE ROW IS THE PLAN'S, not re-read here: gen3 calls
        /// `self.join.rename(dict(self.identity), …)` with the identity dict its plan already found in the store
        /// (`fleetd/seats/rename.py:246-249`), so the half that acts never resolves the key a second way. An impl
        /// that re-read a key file from its own directory would relabel a different row than the one the plan
        /// authorized, or none at all, while still reporting success.
        fn rename_identity(&self, public_key_hex: &str, old: &str, new: &str, key: &str) -> Result<(), Error>;
        fn enrolled(&self, public_key_hex: &str) -> Result<Option<(String, String)>, Error>;
        fn others(&self) -> Result<Vec<(String, String, String)>, Error>;
        /// The roster's live names and its rename aliases, for the plan's "new name is free" check. A roster that
        /// will not read answers `Err`, which refuses the rename rather than reading "no members".
        fn roster(&self) -> Result<RosterView, Error>;
        /// Acquire an admitted identity-store lease held across `rename`'s multi-step apply
        /// (including rollback) so handover waits for any compensation write before retiring SQLite.
        /// Default returns `Ok(None)` when no store is bound.
        fn hold_identity_store(
            &self,
        ) -> Result<Option<crate::identity::store::shared::StoreLease>, Error> {
            Ok(None)
        }
        /// Relabel the identity `public_key_hex` proves under an admitted [`StoreLease`].
        /// Default delegates to [`Self::rename_identity`] for seams without a shared store.
        fn rename_identity_under(
            &self,
            _lease: &crate::identity::store::shared::StoreLease,
            public_key_hex: &str,
            old: &str,
            new: &str,
            key: &str,
        ) -> Result<(), Error> {
            self.rename_identity(public_key_hex, old, new, key)
        }
    }

    /// DUTY 2 `host` (`fleetd/seats/hosts/*.py` `title`/`list`). Retitle the seat's pane and read the
    /// title back. Called AFTER the record half; a failure here never undoes the rename (rename.py:312-335).
    pub trait PaneRetitle {
        /// `host_name` is the seat record's own `pane_host`, which gen3 PREFERS over the box-wide setting
        /// (`rename.py:320`: `self.record.get("pane_host") or self.home.setting("seats.pane_host")`). A live estate
        /// mixes hosts (`tmux@node-a`, `headless`, `held`), so a retitle that always used the setting would ask the
        /// wrong host: at best "NOT retitled" where gen3 succeeded, at worst — two hosts sharing a handle space, both
        /// `%N` — the WRONG pane retitled and the read-back, from the same wrong host, reporting success.
        fn retitle(&self, host_name: Option<&str>, handle: &str, label: &str) -> Result<(), Error>;
    }

    /// The naming canon (`names.rename_refusal` on the pending `lane/seat-naming-canon-1203`). On a tree
    /// without it gen3 refuses nothing (rename.py:113-131), so a composing verb passes `None` today.
    pub trait CanonCheck {
        fn refusal(&self, old: &str, new: &str) -> Option<String>;
    }


}

const VENDOR_COMM_CACHE_MAX: usize = 1024;
const VENDOR_COMM_RACY_S: f64 = 2.0;

type VendorCommStamp = (u64, u64, u64, u32, i128, i128);

#[derive(Default)]
struct VendorCommCache {
    tick: u64,
    entries: std::collections::HashMap<PathBuf, (u64, VendorCommStamp, Vec<String>)>,
    order: BTreeMap<u64, PathBuf>,
}

static VENDOR_COMM_CACHE: std::sync::OnceLock<std::sync::Mutex<VendorCommCache>> =
    std::sync::OnceLock::new();

fn vendor_comm_cache() -> &'static std::sync::Mutex<VendorCommCache> {
    VENDOR_COMM_CACHE.get_or_init(Default::default)
}

fn vendor_comm_stamp(meta: &fs::Metadata, now: f64) -> Option<(VendorCommStamp, bool)> {
    use std::os::unix::fs::MetadataExt as _;
    if !meta.file_type().is_file() {
        return None;
    }
    let mtime_ns = i128::from(meta.mtime()) * 1_000_000_000 + i128::from(meta.mtime_nsec());
    let ctime_ns = i128::from(meta.ctime()) * 1_000_000_000 + i128::from(meta.ctime_nsec());
    let changed = (meta.mtime() as f64 + meta.mtime_nsec() as f64 * 1e-9)
        .max(meta.ctime() as f64 + meta.ctime_nsec() as f64 * 1e-9);
    let settled = now.is_finite() && now - changed >= VENDOR_COMM_RACY_S;
    Some(((meta.dev(), meta.ino(), meta.len(), meta.mode(), mtime_ns, ctime_ns), settled))
}

fn vendor_comm_cache_get(path: &Path, stamp: VendorCommStamp) -> Option<Vec<String>> {
    let mut guard = vendor_comm_cache().lock().ok()?;
    let (old_tick, cached_stamp, cached_val) = guard.entries.get(path)?;
    if *cached_stamp != stamp {
        return None;
    }
    let prev = *old_tick;
    let val = cached_val.clone();
    guard.tick = guard.tick.wrapping_add(1);
    let next = guard.tick;
    if let Some(slot) = guard.entries.get_mut(path) {
        slot.0 = next;
    }
    if let Some(p) = guard.order.remove(&prev) {
        guard.order.insert(next, p);
    }
    Some(val)
}

fn vendor_comm_cache_put(path: PathBuf, stamp: VendorCommStamp, names: Vec<String>) {
    let Ok(mut guard) = vendor_comm_cache().lock() else {
        return;
    };
    if let Some((old_tick, _, _)) = guard.entries.remove(&path) {
        guard.order.remove(&old_tick);
    }
    while guard.entries.len() >= VENDOR_COMM_CACHE_MAX {
        let Some((_, oldest)) = guard.order.pop_first() else {
            break;
        };
        guard.entries.remove(&oldest);
    }
    guard.tick = guard.tick.wrapping_add(1);
    let tick = guard.tick;
    guard.order.insert(tick, path.clone());
    guard.entries.insert(path, (tick, stamp, names));
}

fn vendor_comm_cache_remove(path: &Path) {
    let Some(cache) = VENDOR_COMM_CACHE.get() else {
        return;
    };
    let Ok(mut guard) = cache.lock() else {
        return;
    };
    if let Some((old_tick, _, _)) = guard.entries.remove(path) {
        guard.order.remove(&old_tick);
    }
}

/// Process-wide heap census reading for `Register::vendor_comms()`'s per-file stat cache.
pub fn vendor_comms_census() -> Vec<fleetd_infra::heap::Reading> {
    use fleetd_infra::heap::{bytes_of, shallow_hash, shallow_tree, Reading};
    let Some(cache) = VENDOR_COMM_CACHE.get() else {
        return Vec::new();
    };
    vec![Reading::new(
        "seats.record.vendor_comms",
        "record.rs:VENDOR_COMM_CACHE",
        "VENDOR_COMM_CACHE_MAX",
    )
    .bound(VENDOR_COMM_CACHE_MAX)
    .read(cache, |r, held| {
        let bytes: usize = shallow_hash(&held.entries)
            + shallow_tree(&held.order)
            + held
                .entries
                .iter()
                .map(|(k, (_, _, v))| bytes_of(k) as usize + v.iter().map(|name| size_of::<String>() + name.capacity()).sum::<usize>())
                .sum::<usize>();
        r.entries(held.entries.len()).bytes(bytes as u64)
    })]
}

#[cfg(test)]
mod hardening_w2_tests {
    use super::*;
    use std::os::unix::fs::symlink;

    #[test]
    fn read_json_file_and_read_lineage_refuse_symlinks_while_shared_lineage_resolves() {
        let dir = std::env::temp_dir().join(format!("g5-w2-record-sym-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join(".state")).unwrap();

        let outside = dir.join("outside.json");
        std::fs::write(&outside, r#"{"seat":"symseat"}"#).unwrap();
        let sym = dir.join("symseat.json");
        symlink(&outside, &sym).unwrap();

        assert!(read_json_file(&sym).is_err(), "read_json_file must refuse symlinks");
        assert!(read_lineage(&sym).is_err(), "read_lineage must refuse symlinks directly");

        let shared_actors = dir.join("shared_actors.json");
        std::fs::write(
            &shared_actors,
            r#"{"v":1,"by_name":{"old-seat":"a1"},"actors":{"a1":{"canonical_name":"new-seat"}}}"#,
        )
        .unwrap();
        symlink(&shared_actors, dir.join(".state/actors.json")).unwrap();
        assert_eq!(lineage_name(&dir, "old-seat").as_deref(), Some("new-seat"));

        let _ = std::fs::remove_dir_all(&dir);
    }
}
