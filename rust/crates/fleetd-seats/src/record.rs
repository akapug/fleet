//! Owns: the `<state>/seats/<seat>.json` schema, register (sole writer), the per-seat fence lock,
//! rename lineage (`actors.json`), archive, the record-side half of the ONE rename transaction, and
//! B15 naming canon (`<provider>-<account short>-<model>` + the distance check).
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

pub fn epoch_ts(epoch: f64) -> Option<String> {
    // Year 0 (-62167219200, 0000-01-01) up to 2.5e11 s (about year 9892): the range this reader has always spelled.
    let secs = epoch.floor();
    (secs.is_finite() && (-62_167_219_200.0..=2.5e11).contains(&secs)).then(|| fleetd_infra::time::epoch_ts(secs as i64))
}

pub fn now_ts() -> String {
    epoch_ts(now_epoch()).unwrap_or_default()
}

pub use fleetd_infra::time::now_epoch;

pub fn valid_time(value: &serde_json::Value) -> bool {
    let Some(number) = value.as_f64() else {
        return false;
    };
    number.is_finite() && epoch_ts(number).is_some()
}


/// What a seat record's `test` mark says: what the test is for, and the epoch it ends at.
#[derive(Debug, Clone, PartialEq)]
pub struct TestMark {
    /// `test.for` — what the test is for; None when the mark names none.
    pub for_what: Option<String>,
    /// The epoch (UTC seconds) the test ends at.
    pub until: f64,
}

/// The test mark a record carries, read the way `seat_card::test_end` reads it: `test` an object
/// naming `for` and an end (`until`, `end_date` or `expires_at`, an epoch number or ISO-8601 UTC
/// text), or `test: true` with the end at the top level's `end_date`/`expires_at`. None when the
/// record is no test seat.
pub fn test_mark(record: &serde_json::Map<String, serde_json::Value>) -> Option<TestMark> {
    let end = |v: Option<&serde_json::Value>| -> Option<f64> {
        match v? {
            serde_json::Value::Number(n) => n.as_f64().filter(|e| e.is_finite() && epoch_ts(*e).is_some()),
            serde_json::Value::String(s) => fleetd_infra::time::parse_ts_epoch(s),
            _ => None,
        }
    };
    match record.get("test") {
        Some(serde_json::Value::Object(t)) => {
            let until = ["until", "end_date", "expires_at"].into_iter().find_map(|k| end(t.get(k)))?;
            let for_what = t.get("for").and_then(serde_json::Value::as_str).map(str::trim).filter(|s| !s.is_empty()).map(str::to_owned);
            Some(TestMark { for_what, until })
        }
        Some(serde_json::Value::Bool(true)) => {
            let until = ["end_date", "expires_at"].into_iter().find_map(|k| end(record.get(k)))?;
            Some(TestMark { for_what: None, until })
        }
        _ => None,
    }
}

/// The `test` value `fleet seat start --test` writes: the end as the epoch number `test_end` reads,
/// `for` only when the start named what the test is for.
pub fn test_mark_value(for_what: Option<&str>, until: f64) -> serde_json::Value {
    let mut t = serde_json::Map::new();
    if let Some(f) = for_what.map(str::trim).filter(|f| !f.is_empty()) { t.insert("for".into(), serde_json::Value::from(f)); }
    t.insert("until".into(), serde_json::Value::from(until));
    serde_json::Value::Object(t)
}

fn has_test_word(s: &str) -> bool {
    s.split(|c: char| !c.is_ascii_alphanumeric()).any(|w| w == "TEST")
}

/// Whether `record` marks a TEST seat/stand-in — either via its structured `test` mark (`fleet seat start --test`), `role: "test"`, or a standalone `TEST` word in its name/title/purpose line (`title`, `name`, `purpose`, `note`, `fold_recipe.topic`).
pub fn is_test_seat(record: &serde_json::Map<String, serde_json::Value>) -> bool {
    if test_mark(record).is_some()
        || record.get("test").is_some_and(|v| v.as_bool() == Some(true) || v.is_object())
        || record.get("role").and_then(serde_json::Value::as_str).is_some_and(|r| r.trim().eq_ignore_ascii_case("test"))
    {
        return true;
    }
    for key in ["title", "name", "purpose", "note"] {
        if record.get(key).and_then(serde_json::Value::as_str).is_some_and(has_test_word) {
            return true;
        }
    }
    record
        .get("fold_recipe")
        .and_then(|r| r.get("topic"))
        .and_then(serde_json::Value::as_str)
        .is_some_and(has_test_word)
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


/// A record read has three answers, never two: absent, a document, or UNREADABLE.
const MAX_RECORD_BYTES: u64 = 16 << 20;

fn read_json_file(path: &Path) -> Result<Option<Map>, Error> {
    match read_json_value(path)? {
        None => Ok(None),
        Some(serde_json::Value::Object(map)) => Ok(Some(map)),
        Some(_) => Err(Error::unreadable(format!("{} is not a JSON object", path.display()))),
    }
}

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
pub const OPENED_BY: &str = "opened_by";
/// The record field that remembers which group of its window the seat's tab was in, and whether a hand put it there
/// (`duty/tiergroup.rs`).
pub const TAB_GROUP: &str = "tab_group";
pub const CHATS_TO_TRAINING_FIELD: &str = "chats_to_training";

/// Why a seat whose record marks `chats_to_training` may not take another project's row; `None` when the record does
/// not mark chats going to training (`false`, `null`, empty string, or absent).
pub fn chats_to_training_why_map(map: &serde_json::Map<String, serde_json::Value>) -> Option<String> {
    match map.get(CHATS_TO_TRAINING_FIELD) {
        Some(serde_json::Value::Bool(true)) => Some("chats go to training".to_owned()),
        Some(serde_json::Value::String(s)) => {
            let trimmed = s.trim();
            (!trimmed.is_empty()).then(|| format!("chats go to training ({trimmed})"))
        }
        Some(serde_json::Value::Object(obj)) => {
            if obj.get("enabled") == Some(&serde_json::Value::Bool(false)) {
                return None;
            }
            let detail = ["reason", "why", "because"]
                .into_iter()
                .find_map(|k| obj.get(k).and_then(serde_json::Value::as_str).map(str::trim).filter(|s| !s.is_empty()));
            Some(match detail {
                Some(d) => format!("chats go to training ({d})"),
                None => "chats go to training".to_owned(),
            })
        }
        _ => None,
    }
}

/// [`chats_to_training_why_map`] over a raw JSON [`serde_json::Value`] record.
pub fn chats_to_training_why(record: &serde_json::Value) -> Option<String> {
    record.as_object().and_then(chats_to_training_why_map)
}

/// True iff `s` is a canonical 40-character lowercase hex git commit SHA.
pub fn is_release_commit(s: &str) -> bool {
    fleetd_infra::crypto::is_lower_hex(s, 40)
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

/// Resolve the release commit SHA a seat launches on: 1.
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

/// Canonical and as-written `<root>/releases/` prefixes for matching outright release paths in launch texts.
pub(crate) fn release_prefixes(estate_root: &Path, artifact_root: Option<&Path>) -> Vec<String> {
    let roots: Vec<PathBuf> = std::iter::once(estate_root)
        .chain(artifact_root)
        .map(|r| r.join("releases"))
        .collect();
    let canon: Vec<PathBuf> = roots.iter().filter_map(|r| fs::canonicalize(r).ok()).collect();
    let mut prefixes: Vec<String> = roots
        .iter()
        .chain(&canon)
        .map(|r| format!("{}/", r.display()))
        .collect();
    prefixes.sort();
    prefixes.dedup();
    prefixes
}

/// Each release a launch text (an environ or cmdline blob, a hook config file) names outright under one of `prefixes`
/// (`<root>/releases/`, as written and canonical): a path into a release directory pins that release, a path through a
/// link (`<estate>/live/...`) names none.
pub(crate) fn releases_named(text: &[u8], prefixes: &[String]) -> BTreeSet<String> {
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

pub fn record_read_in_dir(
    records_dir: &Path,
    seat: &str,
) -> Result<Option<serde_json::Map<String, serde_json::Value>>, Error> {
    if seat.is_empty() || seat.contains('/') {
        return Ok(None);
    }
    read_json_file(&records_dir.join(format!("{seat}.json")))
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

fn read_json_value_strict(path: &Path) -> Result<Option<serde_json::Value>, Error> {
    // read_json_value opens with no follow (fleetd_infra::fs::read_no_follow): a link or a non-file refuses there.
    read_json_value(path)
}


/// THE PRIVATE WRITER. This `fn` is deliberately not `pub`; `Register` is the only caller and
/// `tests/sole_writer.rs` proves no other crate writes `<state>/seats/<seat>.json`.
// writes: fleet's own
fn write_json_object(path: &Path, map: &Map) -> Result<(), Error> {
    let parent = path.parent().unwrap_or_else(|| Path::new("."));
    make_private_dir(parent)?;
    let mut bytes = serde_json::to_vec(&serde_json::Value::Object(map.clone()))
        .map_err(|err| Error::unreadable(format!("record encode failed: {err}")))?;
    bytes.push(b'\n');
    fleetd_infra::fs::replace_atomic(
        path,
        &bytes,
        fleetd_infra::fs::ReplaceOptions { mode: 0o600 },
    )
    .map_err(|err| Error::unreadable(format!("{} not written: {err}", path.display())))
}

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
    static HELD: std::cell::RefCell<BTreeSet<String>> = const { std::cell::RefCell::new(BTreeSet::new()) };
}

/// A held custody window.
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

pub fn custody_path(chat_dir: &Path, seat: &str) -> PathBuf {
    chat_dir
        .join("seat-custody")
        .join(format!("{seat}.custody.lock"))
}

fn safe_seat(seat: &str) -> bool {
    valid_name(seat) && !matches!(seat, "." | "..")
}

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

const SEAT_FILES: [&str; 4] = [
    "spawn.json",
    "launch.sh",
    "config.yaml",
    "desired-down.json",
];
const OLD_RECORD: &str = "spawn.json";
const OLD_DOWN: &str = "desired-down.json";
const INSTANCES: &str = "instances";
/// A seat folder whose seat was renamed: the file holds the new name. The renamed seat keeps running from the
/// folder, so it stays, but no read lists or imports it under its old name, nor answers a stub a read blind to the
/// mark imported from it.
pub const RENAMED_MARK: &str = ".renamed-to";
const OLD_NATIVE_BACKEND: &str = "native";
const CLAUDE_NATIVE: &str = "claude-native";
const CLAUDE_PROXY: &str = "claude-proxy";
const LEGACY_ONLY: [&str; 7] = [
    "backend", "attempt", "pane_key", "source", "error", "v", "updated",
];
pub const RECORD_VERSION: u64 = 2;

/// A registration view over one tree's records.
#[derive(Debug, Clone)]
pub struct Register {
    records: PathBuf,
    seats_root: PathBuf,
    /// `<fleet global>` (`Home.global_dir`): the archive tree and the rename lineage live under it. When
    /// not set, it is `seats_root`'s parent (`Home.global_dir == Home.seats_root.parent`, seats/__init__.py).
    global_dir: Option<PathBuf>,
    native_family: Option<String>,
    chat: Option<PathBuf>,
    launch_words: Option<LaunchWords>,
}

/// An import's launch-word fill: `(seat, its old folder, the record being imported, the import's origin)`. It sets the
/// adopted words on the record and says where they came from (or why none were adopted) in the origin. The reading lives
/// with the seats duty (duty/adopt.rs), so this register stays free of the heavy modules (tests/duty2_naming_canon.rs).
#[derive(Clone)]
pub struct LaunchWords(pub std::sync::Arc<LaunchFill>);

/// [`LaunchWords`]'s fill: `(seat, its old folder, the record being imported, the import's origin)`.
pub type LaunchFill = dyn Fn(&str, &Path, &mut Map, &mut Map) + Send + Sync;

impl std::fmt::Debug for LaunchWords {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("LaunchWords(..)")
    }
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
            launch_words: None,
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

    /// Bind the reader an import fills a seat's launch words with ([`LaunchWords`]).
    pub fn with_launch_words(mut self, words: LaunchWords) -> Self {
        self.launch_words = Some(words);
        self
    }

    pub fn with_chat(mut self, chat: Option<PathBuf>) -> Self {
        self.chat = chat;
        self
    }

    /// The records directory (`Home.records`).
    pub fn records_dir(&self) -> &Path {
        &self.records
    }

    pub fn own_path(&self, seat: &str) -> PathBuf {
        self.records.join(format!("{seat}.json"))
    }

    /// `<records>/<seat>.json` as every read answers it: none for a stub a read imported from a folder a rename has since
    /// marked for another seat ([`Self::renamed_stub`]). An own record that will not read is `Err`, never none.
    fn own_record(&self, seat: &str) -> Result<Option<Map>, Error> {
        Ok(read_json_file(&self.own_path(seat))?.filter(|own| !self.renamed_stub(seat, own)))
    }

    /// A record a read imported from a renamed seat's old folder under that folder's own former name: the folder's
    /// facts, no seat of its own. All four must hold, each tied to the folder's own identity:
    /// - the record is the folder's own: `seat` is its `directory`'s name (a seat renamed on from it carries that
    ///   folder and its import facts under another name, and is the live seat);
    /// - no start has touched the record since its import;
    /// - the folder's mark names another seat;
    /// - the rename lineage reads `seat` as a former name of another seat ([`current_names`]).
    ///
    /// A mark or lineage that will not read is no evidence of a rename.
    pub fn renamed_stub(&self, seat: &str, own: &Map) -> bool {
        let Some(dir) = own.get("directory").and_then(serde_json::Value::as_str).map(Path::new) else { return false };
        if !own.contains_key("imported_from") || !dir.file_name().is_some_and(|name| name.to_string_lossy() == seat) {
            return false;
        }
        let mut since = own.clone();
        since.remove("imported_from");
        if !never_started(&since) {
            return false;
        }
        let marked = match fleetd_infra::fs::read_no_follow(&dir.join(RENAMED_MARK), 4096, false) {
            Ok((raw, _)) => {
                let to = String::from_utf8_lossy(&raw);
                let to = to.trim();
                !to.is_empty() && !to.eq_ignore_ascii_case(seat)
            }
            Err(_) => false,
        };
        marked && current_names(&self.global_dir()).get(&seat.to_lowercase()).is_some_and(|now| !now.eq_ignore_ascii_case(seat))
    }

    /// A seat with no own record and an old directory is imported first (once). An own record that
    /// will not read is `Err(Unreadable)`, never `Ok(None)`.
    pub fn get(&self, seat: &str) -> Result<Option<SeatRecord>, Error> {
        match self.get_map(seat)? {
            Some(map) => Ok(Some(map_to_record(map)?)),
            None => Ok(None),
        }
    }

    pub fn get_map(&self, seat: &str) -> Result<Option<Map>, Error> {
        if !valid_name(seat) {
            return Ok(None);
        }
        match self.own_record(seat)? {
            Some(map) => Ok(Some(shaped(seat, map))),
            None => match self.index().get(seat).cloned() {
                Some((family, directory)) => {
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

    /// What `get_map` would answer for `seat`, read without writing: its own record, else the record an import of its
    /// old folder would write (the folder's `spawn.json` facts, or a bare folder's derived ones), else None. A peer's
    /// facts for a plan or a name check, which must not import anything.
    pub fn peek_map(&self, seat: &str) -> Result<Option<Map>, Error> {
        if !valid_name(seat) {
            return Ok(None);
        }
        if let Some(own) = self.own_record(seat)? {
            return Ok(Some(shaped(seat, own)));
        }
        let Some((family, directory)) = self.index().remove(seat) else { return Ok(None) };
        let old = read_json_file(&Path::new(&directory).join(OLD_RECORD))?;
        Ok(Some(shaped(seat, self.legacy_fields(seat, &family, Path::new(&directory), old.as_ref()))))
    }

    /// Whether `<records>/<seat>.json` holds a seat of its own — `false` for the stub a read imported from a renamed
    /// seat's folder, which keeps the file but is no seat of the name it sits under. A caller asking "does a record
    /// still hold this name" (fleetd-land's teams_of, whose bare `Path::exists` answered yes for the stub and closed
    /// the former name to the teams of the name the seat has now) asks here rather than the filesystem. An own record
    /// that will not read is `Err`, never false.
    pub fn own_seat(&self, seat: &str) -> Result<bool, Error> {
        if !valid_name(seat) {
            return Ok(false);
        }
        self.own_record(seat).map(|own| own.is_some())
    }

    /// What stands where `fleet seat add` would write `seat`: `Held` (a record, or an old folder's `spawn.json`, which
    /// IS one), or `Folder` (a folder with no record: a bare folder, or the stub a read imported from one and no start
    /// has touched since), carrying the facts the folder gives, or `Free`. A folder is never a record.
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
        if self.own_record(seat)?.is_some() {
            return Ok(true);
        }
        let Some((_, directory)) = self.index().remove(seat) else { return Ok(false) };
        // A minted directory can lack spawn.json, but a corrupt spawn record is not a readable seat.
        let _ = read_json_file(&Path::new(&directory).join(OLD_RECORD))?;
        Ok(true)
    }

    pub fn own_names(&self) -> Result<Vec<String>, Error> {
        read_dir_names(&self.records)
    }

    pub fn names(&self) -> Result<BTreeSet<String>, Error> {
        let mut out: BTreeSet<String> = self.index().keys().cloned().collect();
        // Only a former name in the rename lineage can be such a stub, so no other record is read here, and a name this
        // skips is exactly one every record read loses ([`Self::own_record`]). A record that will not read stays listed.
        let former = current_names(&self.global_dir());
        for seat in self.own_names()? {
            if former.contains_key(&seat.to_lowercase()) && matches!(self.own_record(&seat), Ok(None)) {
                continue;
            }
            out.insert(seat);
        }
        Ok(out)
    }

    pub fn members_map(&self) -> Result<BTreeMap<String, Map>, Error> {
        let mut out = BTreeMap::new();
        for seat in self.own_names()? {
            if !valid_name(&seat) {
                continue;
            }
            let map = read_json_file(&self.own_path(&seat))?
                .ok_or_else(|| Error::unreadable(format!("seat membership vanished: {seat}")))?;
            if self.renamed_stub(&seat, &map) {
                continue;
            }
            out.insert(seat.clone(), shaped(&seat, map));
        }
        Ok(out)
    }

    pub fn members(&self) -> Result<BTreeMap<String, SeatRecord>, Error> {
        self.members_map()?
            .into_iter()
            .map(|(seat, map)| map_to_record(map).map(|record| (seat, record)))
            .collect()
    }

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
    /// [`crate::census::seat_waiter_with_lazy_options`] so a vendor-cli seat's live waiter reads armed, not DEAF.
    pub fn walk_options(&self) -> crate::census::WalkOptions {
        crate::census::WalkOptions {
            vendored: self.vendor_comms(),
            state_dir: self.records_dir().parent().map(std::path::Path::to_path_buf),
            global_dir: Some(self.global_dir()),
            ..Default::default()
        }
    }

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

    pub fn put(&self, seat: &str, record: &SeatRecord) -> Result<(), Error> {
        if !valid_name(seat) {
            return Err(Error::refused(format!("{seat:?} is not a seat name")));
        }
        let _guard = self.fence(seat)?;
        let mut map = map_from_record(record)?;
        self.write_map(seat, &mut map)
    }

    /// The fenced write `put` and the note writers share: strip view fields, stamp `v`/`seat`/`updated`, write atomically.
    // writes: fleet's own
    fn write_map(&self, seat: &str, map: &mut Map) -> Result<(), Error> {
        // `<fleet global>/seats` holds seats' folders. Records there, beside a live register, are a second store every
        // reader of the live one misses: an import run with the global as the state root wrote 108 of them.
        if let Some(global) = self.records.parent().filter(|g| self.records.ends_with("_global/seats") && g.join("fleetd-front/seats").is_dir()) {
            return Err(Error::refused(format!(
                "seat {seat}: not written: the state root is the fleet global {}, whose records are in fleetd-front/seats",
                global.display()
            )));
        }
        map.remove("source");
        map.remove("error");
        self.keep_prev(seat, map);
        map.insert("v".into(), RECORD_VERSION.into());
        map.insert("seat".into(), seat.into());
        map.insert("updated".into(), now_epoch().into());
        write_json_object(&self.own_path(seat), map)
    }

    /// THE SESSION AND PANE HANDLE A CHANGE REPLACED: a write that changes or drops the record's `session` keeps the one it had as `session_prev` (and when, `session_prev_at`), and a write that keeps the session keeps the last one recorded.
    fn keep_prev(&self, seat: &str, map: &mut Map) {
        let Ok(Some(own)) = read_json_file(&self.own_path(seat)) else { return };
        let word = |m: &Map, k: &str| m.get(k).and_then(serde_json::Value::as_str).filter(|s| !s.is_empty()).map(str::to_owned);
        match word(&own, "session") {
            Some(old) if word(map, "session").as_deref() != Some(old.as_str()) => {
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
        match word(&own, "handle") {
            Some(old) if word(map, "handle").as_deref() != Some(old.as_str()) => {
                map.insert("handle_prev".into(), old.into());
                map.insert("handle_prev_at".into(), now_epoch().into());
                if let Some(sess) = word(&own, "session") {
                    map.insert("handle_prev_session".into(), sess.into());
                } else {
                    map.remove("handle_prev_session");
                }
            }
            _ => {
                for key in ["handle_prev", "handle_prev_at", "handle_prev_session"] {
                    if let (false, Some(kept)) = (map.contains_key(key), own.get(key)) {
                        map.insert(key.into(), kept.clone());
                    }
                }
            }
        }
    }

    /// Take the custody fence when this home has a chat dir; otherwise an unbounded no-op guard.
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
                if seat.path().is_dir() && !seat.path().join(RENAMED_MARK).exists() {
                    out.insert(seat.file_name().to_string_lossy().to_string(), (name.clone(), seat.path().to_string_lossy().to_string()));
                }
            }
        }
        Ok(out)
    }

    pub fn index(&self) -> BTreeMap<String, (String, String)> { self.try_index().unwrap_or_default() }

    pub fn import(
        &self,
        seat: &str,
        family: &str,
        directory: &Path,
    ) -> Result<Option<SeatRecord>, Error> {
        let old = read_json_file(&directory.join(OLD_RECORD))?;
        let mut record = self.legacy_fields(seat, family, directory, old.as_ref());
        let mut origin = serde_json::Map::new();
        let from = if old.is_some() { directory.join(OLD_RECORD) } else { directory.to_path_buf() };
        origin.insert("from".into(), from.to_string_lossy().into_owned().into());
        origin.insert("at".into(), now_epoch().into());
        if let Some(LaunchWords(fill)) = &self.launch_words {
            fill(seat, directory, &mut record, &mut origin);
        }
        record.remove("adopted_from");
        record.insert("imported_from".into(), serde_json::Value::Object(origin));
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

    fn legacy_fields(&self, seat: &str, family: &str, directory: &Path, old: Option<&Map>) -> Map {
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
            let had_home = out.contains_key("config_home");
            out.entry("config_home".to_string()).or_insert_with(|| {
                directory
                    .join("claude")
                    .to_string_lossy()
                    .to_string()
                    .into()
            });
            if !had_home && !had_record {
                let cwd = out.get("worktree").and_then(serde_json::Value::as_str).unwrap_or("");
                let home = out.get("config_home").cloned().unwrap_or(serde_json::Value::Null);
                out.insert("minted_home".into(), serde_json::json!({ "config_home": home, "cwd": cwd }));
            }
        } else if out.get("model").is_some() || out.contains_key("model_source") {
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

fn carries_seat(directory: &Path) -> bool {
    !directory.join(RENAMED_MARK).exists() && SEAT_FILES
        .iter()
        .any(|name| directory.join(name).symlink_metadata().is_ok())
}

fn read_dir_sorted(path: &Path) -> std::io::Result<Vec<fs::DirEntry>> {
    let mut entries: Vec<fs::DirEntry> = fs::read_dir(path)?.collect::<Result<_, _>>()?;
    entries.sort_by_key(|e| e.file_name());
    Ok(entries)
}

/// The names of the records in `path` (a seat's name from its file name). Public because a reader of another crate
/// asks whether a register stands there before it reads it (`seat_projects_of`).
pub fn read_dir_names(path: &Path) -> Result<Vec<String>, Error> {
    match read_dir_sorted(path) {
        Ok(entries) => {
            let mut out: Vec<String> = entries
                .into_iter()
                .filter_map(|e| {
                    let name = e.file_name().to_string_lossy().to_string();
                    fleetd_infra::seat_name::record_of(&name).map(str::to_string)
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

/// Write what `now` changes in `was`, the record its caller read, onto the record as it stands under the custody hold: what
/// another writer (a start, a look at the live set) put there since the read stays.
pub(crate) fn put_changed(register: &Register, seat: &str, was: &Map, now: &Map) -> Result<(), Error> {
    let written = register.update_map(seat, |current| {
        for key in was.keys().chain(now.keys()).filter(|key| was.get(*key) != now.get(*key)) {
            match now.get(key) {
                Some(value) => current.insert(key.clone(), value.clone()),
                None => current.remove(key),
            };
        }
        true
    })?;
    if written { Ok(()) } else { Err(Error::refused(format!("{seat} has no record any more"))) }
}

/// Public so `archive`, `lineage` and the tests share the one writer; it delegates to the same
/// private `write_json_object`, so there is still one on-disk writer.
pub fn put_map(register: &Register, seat: &str, map: &mut Map) -> Result<(), Error> {
    if !valid_name(seat) {
        return Err(Error::refused(format!("{seat:?} is not a seat name")));
    }
    let _guard = register.fence(seat)?;
    register.write_map(seat, map)
}

// -------------------------------------------------------------------------------------------------
// archive — archive.py
// -------------------------------------------------------------------------------------------------

const ARCHIVE_VERSION: u64 = 1;
const ARCHIVE_SUBDIR: [&str; 2] = [".state", "seat-archive"];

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

pub fn archive_read(global_dir: &Path, seat: &str) -> Result<Option<Map>, Error> {
    if !valid_name(seat) {
        return Ok(None);
    }
    let where_ = archive_path(global_dir, seat);
    let rec = match read_json_value_strict(&where_) {
        Ok(Some(serde_json::Value::Object(rec))) => rec,
        Err(err) => {
            return Err(Error::unreadable(format!(
                "{} is not an archive record ({err})",
                where_.display()
            )))
        }
        Ok(None) => return Ok(None),
        Ok(_) => {
            return Err(Error::unreadable(format!(
                "{} is not an archive record",
                where_.display()
            )))
        }
    };
    let ending = rec.get("ended");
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

pub fn archive_over(rec: &Map) -> bool {
    !matches!(rec.get("ended"), None | Some(serde_json::Value::Null))
}

pub fn archive_live(global_dir: &Path, seat: &str) -> Result<(Option<Map>, Option<Error>), Error> {
    match archive_read(global_dir, seat) {
        Ok(Some(rec)) if !archive_over(&rec) => Ok((Some(rec), None)),
        Ok(_) => Ok((None, None)),
        // An unreadable record stays an error, never "not archived": return it as the caller's answer.
        Err(err) => Ok((None, Some(err))),
    }
}

pub fn archive_phrase(rec: &Map) -> String {
    let at = rec.get("at").and_then(|v| v.as_f64()).unwrap_or(0.0);
    let because = crate::pytext::clip(map_str(rec, "because").unwrap_or(""), 400);
    let by = crate::pytext::clip(map_str(rec, "by").unwrap_or(""), 64);
    format!(
        "ARCHIVED (since {}: \"{}\"; recorded by {})",
        epoch_ts(at).unwrap_or_default(),
        because,
        by
    )
}

// writes: fleet's own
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

// writes: fleet's own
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
    let (rec, why) = match archive_read(global_dir, seat) {
        Ok(rec) => (rec, None),
        Err(err) => (None, Some(err)),
    };
    let live = rec.clone().filter(|r| !archive_over(r));
    if live.is_none() && why.is_none() {
        return Ok(None);
    }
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
    Ok(Some(live.unwrap_or(base)))
}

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
/// A name off the generated pattern that `fleet seat rename` set (the rename lineage holds its former names): an
/// owner-chosen name is canonical, so it is kept and never counted as drift. Nothing renames a seat at relaunch.
pub const KEPT: &str = "KEPT";
pub const UNKNOWN: &str = "UNKNOWN";
pub const NAME_FAMILIES_KEY: &str = "seats.name_families";
/// What a start leaves in a record. `started_at` stands alone where the start proved no process and saved no session.
const STARTED: [&str; 8] = ["session", "session_seen", "pty_id", "session_pid", "boot_id", "onboarding", "imported_from", "started_at"];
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
    /// Former names the rename lineage gives this seat (newest first); non-empty makes an off-pattern name [`KEPT`].
    pub former: Vec<String>,
}

impl NameRow {
    /// The row in words, as `fleet seat names --check` and the seat card's name dot both say it.
    pub fn said(&self) -> String {
        match self.proposed.as_deref() {
            Some(_) if self.class == CANONICAL => format!("canonical name ({})", self.detail.as_deref().unwrap_or("")),
            Some(name) if self.class == KEPT =>
                format!("differs from pattern {name}; owner-chosen name (formerly {}), kept", self.former.join(", ")),
            Some(name) if self.why.is_empty() => format!("differs from pattern {name} (kept)"),
            _ => format!("UNKNOWN ({})", self.why.chars().filter(|&c| c == '\t' || !c.is_control()).collect::<String>()),
        }
    }
}

fn parse_family_pairs<'a>(words: impl IntoIterator<Item = &'a str>) -> BTreeMap<String, String> {
    words.into_iter().filter_map(|w| w.split_once('=')).filter_map(|(l, r)| {
        let (l, r) = (l.trim(), r.trim());
        (!l.is_empty() && !r.is_empty()).then(|| (l.to_owned(), r.to_owned()))
    }).collect()
}

pub fn name_families_table(global_dir: &Path) -> BTreeMap<String, String> {
    name_families_of(Some(&fleetd_infra::settings_read::ShippedSettings::load(global_dir).value(NAME_FAMILIES_KEY)))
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

/// The trainer a registered family word stands for: its word in `words` (the longest key it begins with, as
/// [`family_word`] reads a record's family), else the word itself.
pub fn trainer_word(family: &str, words: &BTreeMap<String, String>) -> String {
    look(words, Some(family), true).map(token).filter(|w| !w.is_empty()).unwrap_or_else(|| family.to_owned())
}

/// A model name's family: the word a vendor's names share (claude, openai, gemini, deepseek, qwen, ...).
pub fn vendor_word(model: &str) -> String {
    let low = model.trim().to_ascii_lowercase();
    let low = low.rsplit('/').next().unwrap_or(&low);
    const CLAUDE: [&str; 6] = ["claude", "anthropic", "opus", "sonnet", "haiku", "fable"];
    if CLAUDE.iter().any(|w| low.contains(w)) {
        return "claude".into();
    }
    if low.contains("gpt") || low.contains("codex") || low.starts_with("o1") || low.starts_with("o3") || low.starts_with("o4") {
        return "openai".into();
    }
    low.split(|c: char| !c.is_ascii_alphabetic()).find(|w| !w.is_empty()).unwrap_or("").to_string()
}

/// The family that trained `model`, for a judgement that counts families: read from the model alone, never from the
/// program, provider or family word beside it, which name a Claude model's seat after its harness. Claude and OpenAI names
/// are known by [`vendor_word`]; any other by the words of `seats.name_families` its name holds, wherever they stand
/// (morph-ds41f holds morph-ds). At one place the shortest word counts, so gemini-4-neon is gemini, whatever its seats are
/// called. None for a model that holds no such word, or words of two families: it counts for no family.
pub fn model_family(model: &str, words: &BTreeMap<String, String>) -> Option<String> {
    let vendor = vendor_word(model);
    if matches!(vendor.as_str(), "claude" | "openai") {
        return Some(vendor);
    }
    let low = model_base(Some(model)).to_ascii_lowercase();
    let letter = |c: Option<char>| c.is_some_and(char::is_alphabetic);
    let found: BTreeSet<String> = low
        .char_indices()
        .filter(|&(i, _)| !letter(low[..i].chars().next_back()))
        .filter_map(|(i, _)| {
            let here = words.iter().filter(|(k, _)| low[i..].strip_prefix(k.as_str()).is_some_and(|rest| !letter(rest.chars().next())));
            here.min_by_key(|(k, _)| k.len()).map(|(_, w)| vendor_word(w))
        })
        .filter(|w| !w.is_empty())
        .collect();
    if found.len() == 1 { found.into_iter().next() } else { None }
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
    let raw = facts.project.as_deref().unwrap_or("").trim();
    let project = words.get(&format!("project:{raw}")).map_or_else(|| token(raw), |w| token(w));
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

/// Whether `seat` names an area for the pair `<project>-<family>`, `<project>-<area>-<family>`: it says what the agent does.
pub fn area_named(seat: &str, pair: &str) -> bool {
    let Some((project, family)) = pair.rsplit_once('-') else { return false };
    if project.is_empty() || family.is_empty() { return false; }
    seat.strip_prefix(project)
        .and_then(|rest| rest.strip_prefix('-'))
        .and_then(|rest| rest.strip_suffix(family))
        .and_then(|rest| rest.strip_suffix('-'))
        .is_some_and(|area| area.chars().any(char::is_alphabetic))
}

/// names.py `assign`: canonical name per seat, with `new` judged as the last holder. An agent whose name names an area
/// keeps its own name, of every family ([`area_named`]), and is not counted among the numbered ones. A Claude agent's is
/// the pair `<project>-claude` while the project has no other Claude agent (`app-claude`); else the pattern itself: no
/// number is ever proposed for one.
pub fn assign_names(records: &[(String, NameFacts)], words: &BTreeMap<String, String>, new: Option<(&str, &NameFacts)>) -> BTreeMap<String, Canon> {
    let mut sorted: Vec<(&str, &NameFacts)> = records.iter().map(|(s, f)| (s.as_str(), f)).collect();
    sorted.sort_by(|a, b| a.0.cmp(b.0));
    sorted.extend(new);
    let mut out = BTreeMap::new();
    let mut groups: Vec<(String, Vec<(&str, String)>)> = Vec::new();
    let mut claudes: BTreeMap<String, usize> = BTreeMap::new();
    for (base, _) in sorted.iter().filter_map(|(_, facts)| canon_pair(facts, words).ok()) {
        if base.ends_with("-claude") { *claudes.entry(base).or_default() += 1; }
    }
    for (seat, facts) in sorted {
        match canon_pair(facts, words) {
            Err(why) => { out.insert(seat.to_owned(), Err(why)); }
            Ok((base, detail)) if base.ends_with("-claude") => {
                let alone = seat == base && claudes.get(&base) == Some(&1);
                let name = if alone || area_named(seat, &base) {
                    seat.to_owned()
                } else if let Some(project) = base.strip_suffix("-claude") {
                    format!("{project}-<area>-claude")
                } else {
                    base.clone()
                };
                out.insert(seat.to_owned(), Ok((name, detail)));
            }
            Ok((base, detail)) if area_named(seat, &base) => {
                out.insert(seat.to_owned(), Ok((seat.to_owned(), detail)));
            }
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
    let read: Vec<(String, Result<Option<Map>, String>)> = register.names()?.into_iter().map(|seat| {
        let map = register.get_map(&seat).map_err(|err| format!("its record did not read: {err}"));
        (seat, map)
    }).collect();
    Ok(judge_names(global_dir, read.iter().map(|(seat, map)| (seat.as_str(), map.as_ref().map(Option::as_ref).map_err(String::as_str)))))
}

/// THE ONE JUDGE OF SEAT NAMES over records already read (the console's seats page reads its own): each seat beside the name
/// the canon gives it among them all, sorted by seat. A record that did not read is UNKNOWN for the reason it carries.
pub fn judge_names<'a>(global_dir: &Path, seats: impl IntoIterator<Item = (&'a str, Result<Option<&'a Map>, &'a str>)>) -> Vec<NameRow> {
    let mut records: Vec<(String, Option<String>, Option<String>)> = Vec::new();
    let mut facts: Vec<(String, NameFacts)> = Vec::new();
    for (seat, map) in seats {
        let (family, of, err) = match map {
            Ok(Some(map)) => (map_str(map, "family").map(str::to_owned), NameFacts::of_map(map), None),
            Ok(None) => (None, NameFacts::default(), None),
            Err(why) => (None, NameFacts::default(), Some(why.to_owned())),
        };
        facts.push((seat.to_owned(), of));
        records.push((seat.to_owned(), family, err));
    }
    let assigned = assign_names(&facts, &name_families_table(global_dir), None);
    let lineage = read_lineage_opt(global_dir);
    let mut out: Vec<NameRow> = records.into_iter().map(|(seat, family, read_err)| {
        let canon = read_err.map_or_else(|| assigned.get(&seat).cloned().unwrap_or_else(|| Err("UNKNOWN".into())), Err);
        let (proposed, detail, why) = match canon { Ok((n, d)) => (Some(n), Some(d), None), Err(w) => (None, None, Some(w)) };
        let former = former_names_with_lineage(&seat, &RosterView::default(), lineage.as_ref());
        let class = if why.is_some() { UNKNOWN } else if proposed.as_deref() == Some(seat.as_str()) { CANONICAL }
            else if !former.is_empty() { KEPT } else { DRIFT };
        NameRow { seat, family, proposed, detail, class, why: why.unwrap_or_default(), former }
    }).collect();
    out.sort_by(|a, b| a.seat.cmp(&b.seat));
    out
}

/// A seat `fleet seat add` recorded (it stamps `ts`) that nobody has started: `state` Gone, yet a seat to act on, so
/// `seat list` and the web console list it. Whatever a start leaves in the record ([`never_started`]), its pane or pid,
/// and a mark that keeps the seat down, says otherwise.
pub fn added_never_started(state: &str, record: &Map) -> bool {
    state == crate::state::GONE && record.contains_key("ts") && never_started(record)
        && ["handle", "pid", "desired_down"].iter().all(|k| record.get(*k).is_none_or(serde_json::Value::is_null))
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
    (canonical != name).then(|| if canonical.contains("<area>") {
        let like = canonical.replace("<area>", "console");
        format!("{name}: name a Claude agent after its area, like {like}; without an area it is a helper, not an agent")
    } else {
        format!(
            "{name} is off the seat naming canon <project>-<family>: its canonical name is {canonical} \
             (an existing seat keeps the name it has: nothing renames it)"
        )
    })
}

/// Admit a new seat record under the `<project>-<family>` canon (refuses off-canon without writing).
///
/// A folder with no record (`AddSlot::Folder`) is not a record: the add writes over it, the folder's facts under the add's
/// own words. Nothing is read through an import, so a `dry_run` writes nothing.
pub fn admit_new_seat(global_dir: &Path, register: &Register, seat: &str, record: &mut Map, dry_run: bool) -> Result<(), Error> {
    admit_new_seat_mode(global_dir, register, seat, record, dry_run, false)
}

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

/// Why no agent may carry `name` on this host ([`fleetd_infra::owner_wait::no_agents_name`]), or None. Settings that do not
/// read leave the owner's names unknown, and then no name is given out.
pub fn owner_name_refusal(global_dir: &Path, name: &str) -> Option<String> {
    check_owner_name(global_dir, name).unwrap_or_else(|why| Some(format!("whether {name} is free is UNKNOWN, the names of the owner did not read ({why})")))
}

/// Starting a standing record gives out no name. Keep the default reservations even if settings do not read.
pub(crate) fn standing_owner_name_refusal(global_dir: &Path, name: &str) -> Option<String> {
    check_owner_name(global_dir, name).unwrap_or_else(|_| fleetd_infra::owner_wait::no_agents_name(None, name))
}

fn check_owner_name(global_dir: &Path, name: &str) -> Result<Option<String>, Error> {
    let settings = read_json_file(&global_dir.join("settings.json"))?;
    Ok(fleetd_infra::owner_wait::no_agents_name(settings.as_ref().and_then(|s| s.get("chat.owner_names")), name))
}

/// Why `seat` cannot be given out as a new seat name:
/// - Another existing seat in `register` already carries `seat` in another case;
/// - Chat's roster holds a case-variant live row or resolves `seat` (in any case) to another seat (`renamed_to`);
/// - The rename lineage (`actors.json`) maps `seat` (case-insensitively) to a seat still in `register` / `roster`;
/// - `<global>/seats/<seat>/.renamed-to` (or a case-variant / legacy instance folder's `.renamed-to`) names a seat
///   that still exists (directly or through a further rename in `actors.json`);
/// - Another existing seat in `register` has `config_home` or `directory` pointing at or under `<global>/seats/<seat>`
///   (case-insensitively on the seat name, or legacy `<global>/seats/<family>/instances/<seat>`).
pub(crate) fn add_name_refusal(
    global_dir: &Path,
    register: &Register,
    seat: &str,
    roster: Option<&RosterView>,
) -> Result<Option<String>, Error> {
    let existing = register.names()?;
    if let Some(held) = existing.iter().find(|name| name.as_str() != seat && name.eq_ignore_ascii_case(seat)) {
        return Ok(Some(format!(
            "{seat}: a seat record already names {held}, which {seat} matches whatever the case; take another name"
        )));
    }
    if let Some(roster) = roster {
        if let Some(other) = roster.live.iter().find(|name| name.as_str() != seat && name.eq_ignore_ascii_case(seat)) {
            return Ok(Some(format!(
                "{seat}: chat roster already holds {other}, which {seat} matches whatever the case; take another name"
            )));
        }
        if let Some(target) = renamed_to(global_dir, seat, roster)? {
            if !target.eq_ignore_ascii_case(seat) {
                return Ok(Some(format!(
                    "{seat} is a former name of {target} (active chat rename alias / lineage); take another name"
                )));
            }
        }
    }
    let (doc, _) = read_lineage_pub(&lineage_path(global_dir))?;
    let current = current_names_of(&doc);
    let is_present = |name: &str| {
        existing.iter().any(|n| n.eq_ignore_ascii_case(name))
            || roster.is_some_and(|r| r.live.iter().any(|n| n.eq_ignore_ascii_case(name)))
    };
    if let Some(target) = current.get(&seat.to_lowercase()) {
        if !target.eq_ignore_ascii_case(seat) && is_present(target) {
            return Ok(Some(format!(
                "{seat} is a former name of {target} in the rename lineage ({}); take another name",
                lineage_path(global_dir).display()
            )));
        }
    }
    if let Some(why) = renamed_mark_refusal(global_dir, seat, &current, &is_present)? {
        return Ok(Some(why));
    }
    let seats_root = global_dir.join("seats");
    let canon_root = fs::canonicalize(&seats_root).ok();
    for other in &existing {
        if other == seat {
            continue;
        }
        let Some(rec) = register.peek_map(other).ok().flatten() else { continue };
        for field in ["config_home", "directory"] {
            let Some(raw) = rec.get(field).and_then(serde_json::Value::as_str).map(str::trim).filter(|s| !s.is_empty()) else {
                continue;
            };
            if path_under_seat_folder(Path::new(raw), &seats_root, canon_root.as_deref(), seat) {
                return Ok(Some(format!(
                    "{seat}: seat {other} still uses {raw} ({field}) under {}; reusing {seat} would steal its folder; take another name",
                    seats_root.join(seat).display()
                )));
            }
        }
    }
    Ok(None)
}

fn renamed_mark_refusal(
    global_dir: &Path,
    seat: &str,
    current: &BTreeMap<String, String>,
    is_present: &dyn Fn(&str) -> bool,
) -> Result<Option<String>, Error> {
    let seats_root = global_dir.join("seats");
    let entries = match read_dir_sorted(&seats_root) {
        Ok(entries) => entries,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(Error::unreadable(format!("{} unreadable ({})", seats_root.display(), io_error_class(&e)))),
    };
    let mut marks = Vec::new();
    for entry in entries {
        let name = entry.file_name().to_string_lossy().into_owned();
        if name.starts_with('.') {
            continue;
        }
        let path = entry.path();
        if name.eq_ignore_ascii_case(seat) {
            marks.push(path.join(RENAMED_MARK));
        }
        if entry.file_type().is_ok_and(|t| t.is_dir()) {
            let instances = path.join(INSTANCES);
            match read_dir_sorted(&instances) {
                Ok(subs) => {
                    for sub in subs {
                        if sub.file_name().to_string_lossy().eq_ignore_ascii_case(seat) {
                            marks.push(sub.path().join(RENAMED_MARK));
                        }
                    }
                }
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
                Err(e) => return Err(Error::unreadable(format!("{} unreadable ({})", instances.display(), io_error_class(&e)))),
            }
        }
    }
    for mark in marks {
        match fleetd_infra::fs::read_no_follow(&mark, 4096, false) {
            Ok((raw, _)) => {
                let to = String::from_utf8_lossy(&raw).trim().to_owned();
                if !to.is_empty() && !to.eq_ignore_ascii_case(seat) {
                    let resolved = current.get(&to.to_lowercase()).map(String::as_str).unwrap_or(to.as_str());
                    if is_present(&to) || is_present(resolved) {
                        let folder = mark.parent().unwrap_or(&mark);
                        return Ok(Some(format!(
                            "{seat}: {} still belongs to renamed seat {resolved} ({}); take another name",
                            folder.display(),
                            mark.display()
                        )));
                    }
                }
            }
            Err(e) if matches!(e.kind(), std::io::ErrorKind::NotFound | std::io::ErrorKind::NotADirectory) => {}
            Err(e) => return Err(Error::unreadable(format!("{} unreadable ({})", mark.display(), io_error_class(&e)))),
        }
    }
    Ok(None)
}

fn normalize_lexical(path: &Path) -> PathBuf {
    use std::path::Component;
    let mut out = PathBuf::new();
    for comp in path.components() {
        match comp {
            Component::CurDir => {}
            Component::ParentDir => { out.pop(); }
            other => out.push(other.as_os_str()),
        }
    }
    out
}

fn path_under_seat_folder(path: &Path, seats_root: &Path, canon_root: Option<&Path>, seat: &str) -> bool {
    let matches_rel = |rel: &Path| -> bool {
        let mut comps = rel.components().filter_map(|c| match c {
            std::path::Component::Normal(s) => s.to_str(),
            _ => None,
        });
        let Some(first) = comps.next() else { return false };
        if first.eq_ignore_ascii_case(seat) {
            return true;
        }
        matches!((comps.next(), comps.next()), (Some(INSTANCES), Some(inst)) if inst.eq_ignore_ascii_case(seat))
    };
    let lex_root = normalize_lexical(seats_root);
    let lex_path = normalize_lexical(path);
    if lex_path.strip_prefix(&lex_root).is_ok_and(matches_rel) {
        return true;
    }
    if let Some(canon_root) = canon_root {
        if lex_path.strip_prefix(canon_root).is_ok_and(matches_rel) {
            return true;
        }
        if let Ok(canon_path) = fs::canonicalize(path) {
            if canon_path.strip_prefix(canon_root).is_ok_and(matches_rel) {
                return true;
            }
        }
    }
    false
}

pub fn admit_new_seat_mode(global_dir: &Path, register: &Register, seat: &str, record: &mut Map, dry_run: bool, replace: bool) -> Result<(), Error> {
    if !valid_name(seat) { return Err(Error::refused(format!("{seat:?} is not a seat name"))); }
    if let Some(why) = owner_name_refusal(global_dir, seat) { return Err(Error::refused(format!("fleet seat add: {why}"))); }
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
            // The one mark a run without a saved session leaves: dropped, the seat read as one nobody ever started.
            if let Some(at) = held.get("started_at").filter(|at| at.is_number()) { record.insert("started_at".into(), at.clone()); }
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
    if let Some(why) = add_name_refusal(global_dir, register, seat, None)? {
        return Err(Error::refused(format!("fleet seat add: {why}. Nothing was recorded")));
    }
    let mut peers = Vec::new();
    for name in register.names()? {
        if name != seat {
            let facts = register.peek_map(&name).ok().flatten().map(|m| NameFacts::of_map(&m)).unwrap_or_default();
            peers.push((name, facts));
        }
    }
    let words = name_families_table(global_dir);
    // A test seat takes any name (`fleet seat add --test`).
    if let Some(off) = name_refusal(&words, &peers, seat, &NameFacts::of_map(record)).filter(|_| !is_test_seat(record)) {
        return Err(Error::refused(format!("fleet seat add: refused - {off}")));
    }
    if !dry_run { register.write_map(seat, record)?; }
    Ok(())
}

pub fn room_project<'a>(room: &str, names: impl IntoIterator<Item = &'a str>) -> Option<String> {
    names.into_iter()
        .filter(|&n| room == n || (room.starts_with(n) && room.as_bytes().get(n.len()) == Some(&b'-')))
        .max_by_key(|n| n.len())
        .map(str::to_owned)
}

pub fn project_key(label: &str, registry_names: &[&str], checkout_owners: &BTreeMap<String, BTreeSet<String>>) -> Option<String> {
    if registry_names.contains(&label) { return Some(label.to_owned()); }
    if let Some(key) = room_project(label, registry_names.iter().copied()) { return Some(key); }
    let hit = room_project(label, checkout_owners.keys().map(String::as_str))?;
    checkout_owners.get(&hit).filter(|owners| owners.len() == 1).and_then(|o| o.iter().next().cloned())
}

// -------------------------------------------------------------------------------------------------
// rename lineage and the RECORD HALF of the one rename transaction
// -------------------------------------------------------------------------------------------------

pub use fleetd_infra::seat_name::{current_names, current_names_of, lineage_path};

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
    let raw = match fleetd_infra::filecache::read_bounded(path, MAX_RECORD_BYTES) {
        Ok(raw) => raw.to_vec(),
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

#[derive(Debug, Clone, Default)]
pub struct RosterView {
    pub live: Vec<String>,
    pub aliases: Vec<(String, String)>,
}

/// Returns the roster row this seat was renamed TO, or None. This is the read every lineage consumer
/// makes (rest, archive, recut, fold, lanes, `where`) and the one the signature verifier uses (sig.py),
/// so a row the seat signs under either name verifies.
pub fn renamed_to(
    global_dir: &Path,
    seat: &str,
    roster: &RosterView,
) -> Result<Option<String>, Error> {
    let key = seat.to_lowercase();
    if roster.live.iter().any(|n| n.to_lowercase() == key) {
        return Ok(None);
    }
    for (old, name) in &roster.aliases {
        if old.to_lowercase() == key {
            return Ok(Some(name.clone()));
        }
    }
    let Some(canon) = lineage_name(global_dir, seat) else {
        return Ok(None);
    };
    Ok(roster
        .live
        .iter()
        .find(|name| name.to_lowercase() == canon.to_lowercase())
        .cloned())
}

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

/// The folder under `seats_root` that holds `seat`'s `kept` (a path inside a seat folder): the seat's own, else a former
/// name's (newest first, by the rename lineage). A rename moves no folder, so what a program keeps by the seat's name
/// stays under the old one. With none, the seat's own.
pub fn kept_dir(global_dir: &Path, seats_root: &Path, seat: &str, kept: &str) -> PathBuf {
    let own = seats_root.join(seat);
    if own.join(kept).exists() {
        return own;
    }
    former_names(global_dir, seat, &RosterView::default()).iter().filter(|name| valid_name(name))
        .map(|name| seats_root.join(name)).find(|dir| dir.join(kept).exists()).unwrap_or(own)
}

/// Whether task `row` belongs to `asker`: its live `owner` field names `asker` (or the same seat under `global_dir`'s rename lineage), never matching blank, `"unowned"`, or `"-"`.
pub fn row_belongs_to(global_dir: &Path, row: &serde_json::Map<String, serde_json::Value>, asker: &str) -> bool {
    let asker = asker.trim();
    if asker.is_empty() || asker.eq_ignore_ascii_case("unowned") || asker == "-" {
        return false;
    }
    let owner = row
        .get("owner")
        .and_then(serde_json::Value::as_str)
        .map(str::trim)
        .filter(|o| !o.is_empty() && !o.eq_ignore_ascii_case("unowned") && *o != "-");
    let Some(owner) = owner else {
        return false;
    };
    if owner.eq_ignore_ascii_case(asker) {
        return true;
    }
    let aliases = current_names(global_dir);
    fleetd_bones::seat_passes::lifecycle::same_seat(owner, asker, &aliases)
}
/// A seat name written down before a rename (by a process at its start, or in a file), as the name its seat has now
/// ([`current_names`]). A name stays its own while a seat record in the front's register (`<front_root>/seats`) holds it
/// or that record will not read: the census's rule (`by_current_names`) and the session title's. The lineage costs one
/// stat per call; the register is read only for a name the lineage renamed.
pub fn current_name(global_dir: &Path, front_root: &Path, name: String) -> String {
    fleetd_infra::seat_name::current_name_with(global_dir, name, |n| {
        let register = Register::new(front_root.join("seats"), global_dir.join("seats")).with_global_dir(global_dir);
        register.peek_map(n).map(|rec| rec.is_some()).map_err(|_| ())
    })
}

/// Whether `a` and `b` name the same seat today after resolving both through [`current_name`].
pub fn same_seat_name(global_dir: &Path, front_root: &Path, a: &str, b: &str) -> bool {
    let a = a.trim().trim_start_matches('@');
    let b = b.trim().trim_start_matches('@');
    if a.is_empty() || b.is_empty() {
        return false;
    }
    if a.eq_ignore_ascii_case(b) {
        return true;
    }
    let ca = current_name(global_dir, front_root, a.to_owned());
    let cb = current_name(global_dir, front_root, b.to_owned());
    ca.eq_ignore_ascii_case(&cb)
}

/// [`same_seat_name`] for one pass over many rows: each name is looked up on disk once.
pub struct SameSeats<'a> {
    global_dir: &'a Path,
    front_root: &'a Path,
    now: std::cell::RefCell<BTreeMap<String, String>>,
}

impl<'a> SameSeats<'a> {
    pub fn new(global_dir: &'a Path, front_root: &'a Path) -> Self {
        Self { global_dir, front_root, now: Default::default() }
    }

    pub fn same(&self, a: &str, b: &str) -> bool {
        let (a, b) = (a.trim().trim_start_matches('@'), b.trim().trim_start_matches('@'));
        if a.is_empty() || b.is_empty() { return false; }
        if a.eq_ignore_ascii_case(b) { return true; }
        let mut now = self.now.borrow_mut();
        for name in [a, b] {
            if !now.contains_key(name) {
                now.insert(name.to_owned(), current_name(self.global_dir, self.front_root, name.to_owned()));
            }
        }
        now[a].eq_ignore_ascii_case(&now[b])
    }
}

#[cfg(test)]
mod same_seats_tests {
    #[test]
    fn a_pass_over_many_rows_looks_each_name_up_once() {
        let root = std::env::temp_dir().join(format!("g5-same-seats-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(root.join(".state")).unwrap();
        let lineage = root.join(".state/actors.json");
        std::fs::write(&lineage, r#"{"by_name":{"old-seat":"a1"},"actors":{"a1":{"canonical_name":"new-seat"}}}"#).unwrap();
        let front = root.join("fleetd-front");
        let pass = super::SameSeats::new(&root, &front);
        assert!(pass.same("old-seat", "@New-Seat"));
        assert!(!pass.same("other", "new-seat"));
        assert!(!pass.same("", "new-seat"));
        std::fs::remove_file(&lineage).unwrap();
        assert!(!super::same_seat_name(&root, &front, "old-seat", "new-seat"), "the lineage is gone from disk");
        let again = pass.same("old-seat", "new-seat");
        let _ = std::fs::remove_dir_all(&root);
        assert!(again, "the pass went to disk again for a name it had looked up");
    }
}

/// Seat-keyed entries read by current name: each current seat takes its own entry if the file has one, else the entry
/// of a former name it was renamed from (the rename lineage, [`current_names`]); only THEN are the entries `kept`
/// rejects dropped. Dropping first would let a former name's `true` stand in for the current name's explicit `false`.
/// A former name's entry comes back under the current name; of several former names the first in key order stands.
pub fn by_current_name<V>(global_dir: &Path, entries: impl IntoIterator<Item = (String, V)>, kept: impl Fn(&V) -> bool) -> BTreeMap<String, V> {
    let renamed = current_names(global_dir);
    let (mut out, mut former) = (BTreeMap::new(), Vec::new());
    for (name, v) in entries {
        match renamed.get(&name.to_lowercase()) {
            Some(now) => former.push((now.clone(), v)),
            None => { out.insert(name, v); }
        }
    }
    for (now, v) in former {
        // The current name's own entry is matched in any case, as the rename's keyed move matches it.
        if !out.keys().any(|k| k.eq_ignore_ascii_case(&now)) { out.insert(now, v); }
    }
    out.retain(|_, v| kept(v));
    out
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

pub(crate) fn lineage_refusal(global_dir: &Path, old: &str, new: &str) -> Result<Option<String>, Error> {
    // The shared lineage resolves through the front's link (read_lineage_pub), as main's rename plan read it.
    let (doc, _raw) = read_lineage_pub(&lineage_path(global_dir))?;
    let Some(by_name) = doc.get("by_name").and_then(|v| v.as_object()) else { return Ok(None) };
    let new_aid = by_name.get(&new.to_lowercase()).and_then(|v| v.as_str());
    let taken = new_aid.is_some() && new_aid != by_name.get(&old.to_lowercase()).and_then(|v| v.as_str());
    Ok(taken.then(|| format!("{new} is another seat's former name in the rename lineage ({})", lineage_path(global_dir).display())))
}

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

    /// The record half's two steps AS NAMED UNDOS, for the composing verb that owns the whole four-step transaction.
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

    pub fn apply(&self, said: &mut Vec<String>) -> Result<(), Error> {
        self.step_undos(said).map(drop)
    }

    fn step(&self, step: Step) -> Result<StepDone, Error> {
        match step {
            Step::Record => self.record_step(),
            Step::Lineage => self.lineage_step(),
        }
    }

    // writes: fleet's own
    fn record_step(&self) -> Result<StepDone, Error> {
        let src = self.register.own_path(&self.old);
        let dst = self.register.own_path(&self.new);
        let (raw, _) = fleetd_infra::fs::read_no_follow(&src, MAX_RECORD_BYTES, false)
            .map_err(|err| Error::unreadable(format!("{} unreadable ({err})", src.display())))?;
        let mut moved = match read_json_file(&src)? {
            Some(map) => map,
            None => return Err(Error::unreadable(format!("{} vanished", src.display()))),
        };
        if map_str(&moved, "title") == Some(self.old.as_str()) {
            moved.insert("title".into(), self.new.clone().into());
        }
        // Resolve the folder before writing: an unreadable index is not an absent folder.
        let mark = self.register.try_index()?.get(&self.old)
            .map(|(_, dir)| Path::new(dir).join(RENAMED_MARK));
        if !valid_name(&self.new) {
            return Err(Error::refused(format!("{:?} is not a seat name", self.new)));
        }
        // Hold put_map's fence through compensation. Only clean up a previously absent destination:
        // even a failed atomic write can have published it before the parent sync failed.
        let _guard = self.register.fence(&self.new)?;
        match fs::symlink_metadata(&dst) {
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
            Err(err) => return Err(Error::unreadable(format!("{} unreadable ({err})", dst.display()))),
            Ok(_) => return Err(Error::refused(format!("{} already exists", dst.display()))),
        }
        let mut created = None;
        let result = (|| {
            use std::io::Write;
            use std::os::unix::fs::OpenOptionsExt;
            self.register.write_map(&self.new, &mut moved)?;
            if let Some(path) = mark {
                let mut file = fleetd_infra::fs::open_no_follow(
                    &path,
                    fs::OpenOptions::new().write(true).create_new(true).mode(0o600),
                    false,
                )
                .map_err(|err| Error::unreadable(format!("{} not created ({err})", path.display())))?;
                created = Some(path);
                writeln!(file, "{}", self.new)
                    .map_err(|err| Error::unreadable(format!("{RENAMED_MARK} not written ({err})")))?;
            }
            fs::remove_file(&src)
                .map_err(|err| Error::unreadable(format!("{} not removed ({err})", src.display())))
        })();
        // No StepDone yet: the caller cannot undo these writes. The old record is still in place.
        if let Err(err) = result {
            return match remove_record_outputs(&dst, created.as_deref()) {
                Ok(()) => Err(err),
                Err(again) => Err(Error::refused(format!("{err}; NOT put back, by hand: {again}"))),
            };
        }
        Ok(StepDone {
            said: format!("record: {} -> {}", src.display(), dst.display()),
            undo: Some(Box::new(move || {
                make_private_dir(src.parent().unwrap_or(Path::new(".")))?;
                fleetd_infra::fs::replace_atomic(&src, &raw, fleetd_infra::fs::ReplaceOptions { mode: 0o600 })
                    .map_err(|err| Error::unreadable(format!("{} not restored ({err})", src.display())))?;
                remove_record_outputs(&dst, created.as_deref())
            })),
        })
    }

    // writes: fleet's own
    fn lineage_step(&self) -> Result<StepDone, Error> {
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

// Try both removals even if the first fails; never report a partial rollback as complete.
// writes: fleet's own
fn remove_record_outputs(dst: &Path, mark: Option<&Path>) -> Result<(), Error> {
    let mut failures = Vec::new();
    for path in mark.into_iter().chain([dst]) {
        if let Err(err) = fs::remove_file(path) {
            if err.kind() != std::io::ErrorKind::NotFound {
                failures.push(format!("{} not removed ({err})", path.display()));
            }
        }
    }
    if failures.is_empty() { Ok(()) } else { Err(Error::unreadable(failures.join("; "))) }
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

    pub trait ChatIdentityRename {
        /// Relabel the identity `public_key_hex` proves.
        fn rename_identity(&self, public_key_hex: &str, old: &str, new: &str, key: &str) -> Result<(), Error>;
        fn enrolled(&self, public_key_hex: &str) -> Result<Option<(String, String)>, Error>;
        fn others(&self) -> Result<Vec<(String, String, String)>, Error>;
        /// The roster's live names and its rename aliases, for the plan's "new name is free" check. A roster that
        /// will not read answers `Err`, which refuses the rename rather than reading "no members".
        fn roster(&self) -> Result<RosterView, Error>;
        /// Whether the identity `public_key_hex` proves may relabel itself now: the identity store's own
        /// `identity.rename` check, run read-only for the context [`Self::rename_identity`] acts as, so the dry run says
        /// what the apply will meet. A seam that cannot ask before the apply answers UNKNOWN, never held.
        fn relabel_authority(&self, _public_key_hex: &str) -> crate::rename::Held {
            crate::rename::Held::Unknown("this chat seam cannot ask the identity store before the apply".to_owned())
        }
        /// The chat half of a key renewal (`fleet seat key-renew`): `seat`'s roster row is bound to `new` where it was to `old`.
        /// Nothing else of the row moves, and a row that names `old` nowhere is left as it is.
        fn renew_key(&self, _seat: &str, _old: &str, _new: &str) -> Result<(), Error> {
            Err(Error::refused("this chat seam renews no key"))
        }
        /// `session.whoami` over this front's own socket, signed by the key file `key`: the whole reply, a refusal included.
        fn whoami(&self, _socket: &std::path::Path, _key: &std::path::Path) -> Result<serde_json::Value, Error> {
            Err(Error::refused("this chat seam makes no signed call"))
        }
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
        /// Put back the rename `rename_identity(public_key_hex, old, new, key)` made, when a later step failed and the rename never stood.
        fn undo_rename(
            &self,
            lease: Option<&crate::identity::store::shared::StoreLease>,
            public_key_hex: &str,
            old: &str,
            new: &str,
            key: &str,
        ) -> Result<(), Error> {
            let back = format!("{key}-back");
            match lease {
                Some(lease) => self.rename_identity_under(lease, public_key_hex, new, old, &back),
                None => self.rename_identity(public_key_hex, new, old, &back),
            }
        }
    }

    /// DUTY 2 `host` (`fleetd/seats/hosts/*.py` `title`/`list`).
    pub trait PaneRetitle {
        fn retitle(&self, host_name: Option<&str>, handle: &str, label: &str) -> Result<(), Error>;
    }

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

/// own-stamp: a fold in seconds as f64 beside the identity, for the vendor's own clock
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

/// The projects a seat of today names as its own: the records of the seat register this home keeps, those put away
/// left out, each by the seat's name for it and by the registry's key. A record that does not read names none;
/// None: the list does not read.
///
/// A caller with a routed state root passes it here; a caller with none takes [`seat_projects_of`], which finds the
/// register the seats duty itself reads.
pub fn seat_projects(state_root: &Path, global: &Path) -> Option<BTreeSet<String>> {
    let records = state_root.join("seats");
    // No register stands there: no list, never an empty one. `own_names` reads a missing directory as an empty list,
    // and `shelved` would take that for a project nobody works on (`fleetd_seats::team::shelved`).
    if !holds_records(&records) {
        return None;
    }
    let register = Register::new(records, global.join("seats")).with_global_dir(global.to_path_buf());
    seat_projects_by(&register, global)
}

/// Whether a register's records directory holds seats.
fn holds_records(records: &Path) -> bool {
    read_dir_names(records).map(|names| !names.is_empty()).unwrap_or(false)
}

/// [`seat_projects`] over the one seat register this home keeps. [`crate::carryoptin::record_of`] reads a seat's
/// record in the same order.
///
/// A register stands on its records: a directory that holds none answers as none.
pub fn seat_projects_of(global: &Path) -> Option<BTreeSet<String>> {
    seat_projects_at(global, global)
}

/// [`seat_projects_of`] over a state root that is not the global dir: the register stands under `state_root`
/// (`<state_root>/fleetd-front`, then `<state_root>`), while the registry's names and rename lineage read from
/// `global`, where they live. The console's own store is this shape (`BackingStore::root` and `global_dir`).
pub fn seat_projects_at(state_root: &Path, global: &Path) -> Option<BTreeSet<String>> {
    seat_project_counts_at(state_root, global).map(|m| m.into_keys().collect())
}

/// The register at `state_root`; None when none stands there.
fn register_of(state_root: &Path, global: &Path) -> Option<Register> {
    let front = state_root.join("fleetd-front");
    let dir = if holds_records(&front.join("seats")) { front } else { state_root.to_path_buf() };
    let records = dir.join("seats");
    holds_records(&records).then(|| Register::new(records, global.join("seats")).with_global_dir(global.to_path_buf()))
}

fn put_away(record: &Map) -> bool {
    ["retired", "archived"].iter().any(|k| record.get(*k).and_then(serde_json::Value::as_bool) == Some(true))
}

/// Active non-retired seat counts per project name and registry key, over the register at `state_root`.
pub fn seat_project_counts_at(state_root: &Path, global: &Path) -> Option<std::collections::BTreeMap<String, usize>> {
    seat_project_counts_by(&register_of(state_root, global)?, global)
}

/// The standing seats of `project`, which is its name or its key: none put away, none that runs on another person's computer.
/// A home where no register was ever written has an empty one; None: a register stands but does not read, or the registry
/// does not — which says nothing about anybody. Beside them those of other projects that `named` names, each with its project;
/// one that was renamed answers to the name it had.
pub fn standing_seats_of(state_root: &Path, global: &Path, project: &str, named: &[String]) -> Option<BTreeMap<String, Option<String>>> {
    let registry = crate::team::registered(global).ok()?;
    let asked = crate::team::led_on(&registry, project);
    let own = |r: &Map| r.get("project").and_then(serde_json::Value::as_str).is_some_and(|name| crate::team::led_on(&registry, name) == asked);
    let members = match register_of(state_root, global) {
        Some(register) => register.members_map().ok()?,
        // No register was ever written: an empty one. One whose records dir stands but does not read stays None.
        None => match records_unreadable(state_root) {
            true => return None,
            false => BTreeMap::new(),
        },
    };
    // Who is archived stands in a book of its own, not in the seat's record.
    let archived = archive_live_map(global).ok()??;
    let holds = |name: &String| members.keys().find(|seat| seat.eq_ignore_ascii_case(name)).cloned();
    let also: BTreeSet<String> = named.iter().filter_map(|name| holds(name).or_else(|| holds(current_names(global).get(&name.to_lowercase())?))).collect();
    let stands = |seat: &String, r: &Map| (own(r) || also.contains(seat)) && !put_away(r) && !archived.contains_key(seat) && !crate::guest::is_guest(global, seat);
    let of = |r: &Map| r.get("project").and_then(serde_json::Value::as_str).unwrap_or_default().to_owned();
    Some(members.iter().filter(|(seat, r)| stands(seat, r)).map(|(seat, r)| (seat.clone(), (!own(r)).then(|| of(r)))).collect())
}

/// Whether the seat register at `state_root` stands: a records dir that holds seat records, as `register_of` finds one.
/// [`standing_seats_of`] answers the empty set where none stands — right for `fleet room join`, which says the project
/// has no agent; a line tells its home of agents only where a register can say who they are.
pub fn seat_register_stands(state_root: &Path) -> bool {
    let front = state_root.join("fleetd-front");
    holds_records(&front.join("seats")) || holds_records(&state_root.join("seats"))
}

/// Whether a records dir of the register at `state_root` stands but does not read: `register_of` answers None for it as
/// for an absent one, and only the absent one is an empty register.
fn records_unreadable(state_root: &Path) -> bool {
    let front = state_root.join("fleetd-front").join("seats");
    [front, state_root.join("seats")].iter().any(|records| read_dir_names(records).is_err())
}

fn seat_projects_by(register: &Register, global: &Path) -> Option<BTreeSet<String>> {
    seat_project_counts_by(register, global).map(|m| m.into_keys().collect())
}

fn seat_project_counts_by(register: &Register, global: &Path) -> Option<std::collections::BTreeMap<String, usize>> {
    let registry = crate::team::registered(global).unwrap_or_default();
    let mut counts = std::collections::BTreeMap::new();
    for r in register
        .members_map()
        .ok()?
        .into_values()
        .filter(|r| !put_away(r))
    {
        let Some(name) = r.get("project").and_then(serde_json::Value::as_str) else { continue };
        *counts.entry(name.to_owned()).or_insert(0) += 1;
        if let Some((key, _)) = crate::team::registered_as(&registry, name).filter(|(k, _)| k.as_str() != name) { *counts.entry(key.clone()).or_insert(0) += 1; }
    }
    Some(counts)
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

#[cfg(test)]
mod model_family_tests {
    use super::*;

    /// danger: release: a public release goes out on one family's word
    #[test]
    fn the_family_is_the_models_and_an_unknown_model_has_none() {
        let dir = std::env::temp_dir().join(format!("g5-families-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("settings.json"), r#"{"seats.name_families":{"add":["morph-ds=deepseek"]}}"#).unwrap();
        let words = name_families_table(&dir);
        std::fs::remove_dir_all(&dir).unwrap();
        for (model, family) in [
            ("claude-opus-5-5", Some("claude")),
            ("claude-opus-5-5-medium", Some("claude")),
            ("claude-opus-5-6[1m]", Some("claude")),
            ("anthropic/opus-5-5", Some("claude")),
            ("gpt-6.3-astra", Some("openai")),
            ("gemini-4-neon-high", Some("gemini")),
            ("gemini-4-hydrogen-medium", Some("gemini")),
            ("glm53", Some("glm")),
            ("qwen4-35b-a3b", Some("qwen")),
            ("accounts/morph/morph-ds41f", Some("deepseek")),
            ("devin-gpt-6", Some("openai")),
            ("devin-gemini-4", None),
            ("morph-v3", None),
            ("mystery-1", None),
            ("unknown", None),
            ("", None),
        ] {
            assert_eq!(model_family(model, &words).as_deref(), family, "{model}");
        }
    }

    #[test]
    fn area_named_and_assign_names_require_dash_claude_suffix() {
        assert!(area_named("proj-area-claude", "proj-claude"));
        assert!(area_named("foo-claude-seats-claude", "foo-claude-claude"));
        assert!(!area_named("proj-claude", "proj-claude"));
        assert!(!area_named("proj-2-claude", "proj-claude"));
        assert!(!area_named("myarea-claude", "myclaude"));
        assert!(!area_named("area-claude", "claude"));
        assert!(!area_named("-area-claude", "-claude"));

        let words = name_families_of(None);
        let facts = NameFacts {
            project: Some("foo-claude".into()),
            family: Some("claude".into()),
            ..NameFacts::default()
        };
        let records = vec![
            ("foo-claude-claude".to_owned(), facts.clone()),
            ("foo-claude-claude-2".to_owned(), facts.clone()),
            ("foo-claude-seats-claude".to_owned(), facts),
        ];
        let assigned = assign_names(&records, &words, None);
        assert_eq!(
            assigned["foo-claude-claude"].as_ref().map(|(n, _)| n.as_str()),
            Ok("foo-claude-<area>-claude"),
        );
        assert_eq!(
            assigned["foo-claude-claude-2"].as_ref().map(|(n, _)| n.as_str()),
            Ok("foo-claude-<area>-claude"),
        );
        assert_eq!(
            assigned["foo-claude-seats-claude"].as_ref().map(|(n, _)| n.as_str()),
            Ok("foo-claude-seats-claude"),
        );
    }

    // danger: reached-people: a stranger's second computer could not add its agent under the README's form:
    // app-review-qwen was refused as off the canon for every family but Claude
    #[test]
    fn an_agent_of_any_family_may_carry_a_name_after_its_area() {
        // The pair is cut at its last dash: a project may hold dashes, the family word is one word.
        for (seat, pair) in [("app-review-qwen", "app-qwen"), ("app-review-codex", "app-codex"), ("some-project-review-qwen", "some-project-qwen"), ("foo-claude-seats-claude", "foo-claude-claude")] {
            assert!(area_named(seat, pair), "{seat} for {pair}");
        }
        // The bare pair, a number for an area, another project and another family say nothing.
        for (seat, pair) in [("app-qwen", "app-qwen"), ("app-qwen-2", "app-qwen"), ("app-2-qwen", "app-qwen"), ("apple-review-qwen", "app-qwen"), ("app-review-codex", "app-qwen"), ("app-review-qwen", "codex"), ("app-review-qwen", "app-")] {
            assert!(!area_named(seat, pair), "{seat} for {pair}");
        }

        let words = name_families_of(None);
        let qwen = NameFacts { project: Some("app".into()), family: Some("qwen".into()), ..NameFacts::default() };
        // The one named after its area stands; the numbered names beside it keep theirs and do not count it.
        let records = vec![
            ("app-review-qwen".to_owned(), qwen.clone()),
            ("app-qwen".to_owned(), qwen.clone()),
            ("app-qwen-2".to_owned(), qwen.clone()),
        ];
        let assigned = assign_names(&records, &words, None);
        for seat in ["app-review-qwen", "app-qwen", "app-qwen-2"] {
            assert_eq!(assigned[seat].as_ref().map(|(n, _)| n.as_str()), Ok(seat), "{seat}");
        }
        // An area with a number after the family is no name, as it is not for Claude: it is numbered as any other.
        let odd = assign_names(&[], &words, Some(("app-review-qwen-2", &qwen)));
        assert_eq!(odd["app-review-qwen-2"].as_ref().map(|(n, _)| n.as_str()), Ok("app-qwen"), "{odd:?}");
        let next = assign_names(&records, &words, Some(("app-qwen-3", &qwen)));
        assert_eq!(next["app-qwen-3"].as_ref().map(|(n, _)| n.as_str()), Ok("app-qwen-3"), "the next number is not moved by the area-named ones");
        // A Qwen agent whose name says another family is not named after its area: its canonical name is not its own.
        let wrong = NameFacts { project: Some("app".into()), family: Some("qwen".into()), ..NameFacts::default() };
        let said = assign_names(&[], &words, Some(("app-review-codex", &wrong)));
        assert_ne!(said["app-review-codex"].as_ref().map(|(n, _)| n.as_str()), Ok("app-review-codex"), "{said:?}");
    }
}

#[cfg(test)]
mod test_mark_tests {
    use super::*;

    #[test]
    fn test_mark_reads_the_start_flag_shape_and_the_hand_marked_one() {
        let rec = serde_json::json!({"test": {"for": "stand-in for task/24738", "until": 1767225600.0}});
        let mark = test_mark(rec.as_object().unwrap()).expect("object mark reads");
        assert_eq!(mark.for_what.as_deref(), Some("stand-in for task/24738"));
        assert_eq!(mark.until, 1767225600.0);

        let spelled = serde_json::json!({"test": {"until": "2026-01-01T00:00:00Z"}});
        assert_eq!(test_mark(spelled.as_object().unwrap()).map(|m| m.until), Some(1767225600.0));

        let hand = serde_json::json!({"test": true, "end_date": 1767225600.0});
        let mark = test_mark(hand.as_object().unwrap()).expect("bool mark reads the top-level end");
        assert_eq!(mark.until, 1767225600.0);
        assert_eq!(mark.for_what, None);

        for rec in [
            serde_json::json!({}),
            serde_json::json!({"test": false}),
            serde_json::json!({"test": {"for": "no end"}}),
            serde_json::json!({"test": true}),
            serde_json::json!({"test": {"until": "not a date"}}),
        ] {
            assert_eq!(test_mark(rec.as_object().unwrap()), None, "{rec}");
        }
    }

    /// The value `--test` writes round-trips through `test_mark`, with `for` only when one was given.
    #[test]
    fn test_mark_value_round_trips() {
        let v = test_mark_value(Some(" a probe "), 1767225600.0);
        let mark = test_mark(serde_json::json!({"test": v}).as_object().unwrap()).expect("written mark reads");
        assert_eq!(mark.for_what.as_deref(), Some("a probe"));
        assert_eq!(mark.until, 1767225600.0);

        let v = test_mark_value(None, 1767225600.0);
        assert!(v.get("for").is_none(), "no for_what writes no for: {v}");
        assert_eq!(test_mark(serde_json::json!({"test": v}).as_object().unwrap()).map(|m| m.until), Some(1767225600.0));
    }

    /// A verb that read the record before a start wrote it takes none of the start's fields back.
    // danger: lost-data: a face or a home written beside a start puts the old window and process back on the record
    #[test]
    fn a_change_of_a_record_read_before_a_start_keeps_what_the_start_wrote() {
        let dir = std::env::temp_dir().join(format!("g5-record-put-changed-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let reg = Register::new(dir.join("records"), dir.join("seats"));
        put_map(&reg, "seat-a", serde_json::json!({"handle": "old", "session_pid": 1, "rehomed_from": "/h"}).as_object_mut().unwrap()).unwrap();
        let was = reg.get_map("seat-a").unwrap().unwrap();
        assert!(reg.update_map("seat-a", |now| { now.insert("handle".into(), "new".into()); now.insert("session_pid".into(), 2.into()); true }).unwrap());
        let mut now = was.clone();
        now.insert("face".into(), "x".into());
        now.remove("rehomed_from");
        put_changed(&reg, "seat-a", &was, &now).unwrap();
        let kept = reg.get_map("seat-a").unwrap().unwrap();
        assert_eq!((&kept["handle"], &kept["session_pid"], &kept["face"], kept.get("rehomed_from")), (&"new".into(), &2.into(), &"x".into(), None), "{kept:?}");
    }

    #[test]
    fn write_map_keeps_handle_prev_and_session_across_relaunch() {
        let dir = std::env::temp_dir().join(format!("g5-record-handle-prev-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let reg = Register::new(dir.join("records"), dir.join("seats"));
        let mut initial = serde_json::json!({"session": "sess-old", "handle": "term_old"}).as_object().unwrap().clone();
        reg.write_map("seat-a", &mut initial).unwrap();
        let saved = reg.peek_map("seat-a").unwrap().unwrap();
        assert!(saved.get("handle_prev").is_none());

        // Relaunch onto a new pane and new session.
        let mut relaunched = serde_json::json!({"session": "sess-new", "handle": "term_new"}).as_object().unwrap().clone();
        reg.write_map("seat-a", &mut relaunched).unwrap();
        let saved = reg.peek_map("seat-a").unwrap().unwrap();
        assert_eq!(saved.get("handle").and_then(serde_json::Value::as_str), Some("term_new"));
        assert_eq!(saved.get("handle_prev").and_then(serde_json::Value::as_str), Some("term_old"));
        assert_eq!(saved.get("handle_prev_session").and_then(serde_json::Value::as_str), Some("sess-old"));
        assert_eq!(saved.get("session_prev").and_then(serde_json::Value::as_str), Some("sess-old"));

        // A later write that keeps the same handle preserves handle_prev and handle_prev_session.
        let mut touch = serde_json::json!({"session": "sess-new", "handle": "term_new", "note": "ok"}).as_object().unwrap().clone();
        reg.write_map("seat-a", &mut touch).unwrap();
        let saved = reg.peek_map("seat-a").unwrap().unwrap();
        assert_eq!(saved.get("handle_prev").and_then(serde_json::Value::as_str), Some("term_old"));
        assert_eq!(saved.get("handle_prev_session").and_then(serde_json::Value::as_str), Some("sess-old"));

        let _ = std::fs::remove_dir_all(&dir);
    }
}
