//! Seat roster, `join`, `disown`, `rename` (`native-identity-rename/1` + `.dm-redirect`),
//! and permanent actor alias lookup for signature verification and ack ownership.

use crate::error::{ChatError, Result};
use crate::nativejoin::{roster_write, RosterAuthority, RosterWrite};
use crate::store::{atomic_write, dm_room, now_ts, slug, ChatStore, ROSTER_FAMILY};
use crate::types::{RosterEntry, SeatRenameRecord};
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::fs::{self, OpenOptions};
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock};

pub const RENAME_SCHEMA: &str = "native-identity-rename/1";

pub fn seat_name<'a>(store: &ChatStore, name: &'a str) -> Result<&'a str> {
    let name = seat_token(name)?;
    if store
        .settings()
        .words("chat.join_reserved_names")
        .iter()
        .any(|r| r.eq_ignore_ascii_case(name))
    {
        return Err(ChatError::InvalidInput(
            "seat name is reserved (owner/broadcast name)".into(),
        ));
    }
    match fleetd_seats::record::owner_name_refusal(store.settings_root(), name) {
        Some(why) => Err(ChatError::InvalidInput(why)),
        None => Ok(name),
    }
}

fn seat_token(name: &str) -> Result<&str> {
    if fleetd_seats::record::valid_name(name) { return Ok(name); }
    Err(ChatError::InvalidInput("seat name must be 1-64 chars of [A-Za-z0-9._-], never . or ..".into()))
}

pub(crate) type Rows = serde_json::Map<String, serde_json::Value>;

const ROSTER_CACHE_MAX: usize = 32;
const ALIAS_CACHE_MAX: usize = 32;
const ROSTER_RACY_NS: i64 = 2_000_000_000;
const ACTORS_MAX_BYTES: u64 = 16 << 20;

struct RosterSnapshot {
    rows: Arc<Rows>,
    sessions: HashMap<String, String>,
}

#[derive(Default)]
struct RosterCache {
    tick: u64,
    /// `(lru_tick, stamp, snapshot, write_through)`: a `write_through` entry was placed by this
    /// process's own atomic `publish`, so it is served inside the 2s racy window while the file's
    /// exact `(dev, ino, size, mtime_ns, ctime_ns)` stamp still matches; external writes invalidate
    /// immediately.
    entries: HashMap<PathBuf, (u64, crate::statkey::Stamp, Arc<RosterSnapshot>, bool)>,
}

static ROSTER_CACHE: OnceLock<Mutex<RosterCache>> = OnceLock::new();

fn roster_cache() -> &'static Mutex<RosterCache> {
    ROSTER_CACHE.get_or_init(Default::default)
}

type AliasMap = BTreeMap<String, BTreeSet<String>>;
type DualStamp = (crate::statkey::Stamp, crate::statkey::Stamp);
type AliasStamp = (crate::statkey::Stamp, crate::statkey::Stamp, DualStamp);

#[derive(Default)]
struct AliasCache {
    tick: u64,
    entries: HashMap<(PathBuf, PathBuf), (u64, AliasStamp, Arc<AliasMap>)>,
}

static ALIAS_CACHE: OnceLock<Mutex<AliasCache>> = OnceLock::new();

fn alias_cache() -> &'static Mutex<AliasCache> {
    ALIAS_CACHE.get_or_init(Default::default)
}

#[cfg(test)]
thread_local! {
    pub(crate) static ALIAS_MAP_ASKS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

/// own-stamp: a checked ns fold, settled past ROSTER_RACY_NS of its own
fn settled_meta_stamp(meta: &fs::Metadata) -> Option<crate::statkey::Stamp> {
    use std::os::unix::fs::MetadataExt;
    let mtime_ns = meta.mtime().checked_mul(1_000_000_000)?.checked_add(meta.mtime_nsec())?;
    let ctime_ns = meta.ctime().checked_mul(1_000_000_000)?.checked_add(meta.ctime_nsec())?;
    let now = fleetd_infra::time::unix_now_ns()?;
    (now - i128::from(mtime_ns.max(ctime_ns)) > i128::from(ROSTER_RACY_NS))
        .then_some((meta.dev(), meta.ino(), meta.size(), mtime_ns, ctime_ns))
}

fn settled_regular_stamp(meta: &fs::Metadata) -> Option<crate::statkey::Stamp> {
    if !meta.file_type().is_file() {
        return None;
    }
    settled_meta_stamp(meta)
}

/// Settled dual `(lstat, stat)` stamp for `<global>/.state/actors.json` (which may be a regular file,
/// absent, or a `FRONT_SHARED` symlink): any target write or symlink retarget invalidates immediately.
fn actors_dual_stamp(path: &Path) -> Option<DualStamp> {
    let lstat = match fs::symlink_metadata(path) {
        Ok(m) => m,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            return Some((crate::statkey::ABSENT, crate::statkey::ABSENT));
        }
        Err(_) => return None,
    };
    if lstat.file_type().is_file() {
        let s = settled_meta_stamp(&lstat)?;
        return Some((s, s));
    }
    if lstat.file_type().is_symlink() {
        let ls = settled_meta_stamp(&lstat)?;
        let ts = match fs::metadata(path) {
            Ok(m) if m.file_type().is_file() => settled_meta_stamp(&m)?,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => crate::statkey::ABSENT,
            _ => return None,
        };
        return Some((ls, ts));
    }
    None
}

fn roster_trustable_stamp(path: &Path) -> Option<crate::statkey::Stamp> {
    let m = match fs::symlink_metadata(path) {
        Ok(m) if m.file_type().is_file() => m,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Some(crate::statkey::ABSENT),
        _ => return None,
    };
    let stamp = crate::statkey::stamp_of(&m);
    if crate::statkey::is_settled(stamp) {
        return Some(stamp);
    }
    let wt_hit = roster_cache()
        .lock()
        .ok()
        .is_some_and(|g| g.entries.get(path).is_some_and(|(_, st, _, wt)| *wt && *st == stamp));
    wt_hit.then_some(stamp)
}

fn alias_stamp(store: &ChatStore) -> Option<AliasStamp> {
    let roster = roster_trustable_stamp(&store.chat_dir.join(".roster.json"))?;
    let renames = crate::statkey::settled_or_absent(&renames_file(store))?;
    let actors = actors_dual_stamp(&store.global_dir.join(".state").join("actors.json"))?;
    Some((roster, renames, actors))
}

fn build_session_index(rows: &Rows) -> HashMap<String, String> {
    let mut keys: Vec<&String> = rows.keys().collect();
    keys.sort();
    let mut current: HashMap<String, String> = HashMap::new();
    let mut historical: HashMap<String, String> = HashMap::new();
    for name in keys {
        let Some(row) = rows.get(name).and_then(serde_json::Value::as_object) else {
            continue;
        };
        let cur_sid = row.get("session").and_then(serde_json::Value::as_str);
        if let Some(sid) = cur_sid {
            current.entry(sid.to_string()).or_insert_with(|| name.clone());
        }
        if let Some(arr) = row.get("sessions").and_then(serde_json::Value::as_array) {
            for sid in arr.iter().filter_map(serde_json::Value::as_str) {
                if cur_sid != Some(sid) {
                    historical.entry(sid.to_string()).or_insert_with(|| name.clone());
                }
            }
        }
    }
    historical.extend(current);
    historical
}

fn roster_rows_valid(rows: &Rows) -> bool {
    rows.values().all(|row| {
        let Some(row) = row.as_object() else { return false };
        let primary = row.get("session").is_none_or(|v| v.is_null() || v.is_string());
        let history = row.get("sessions").is_none_or(|v| {
            v.is_null() || v.as_array().is_some_and(|a| a.iter().all(serde_json::Value::is_string))
        });
        primary && history
    })
}

fn roster_cache_insert(path: PathBuf, stamp: crate::statkey::Stamp, snap: Arc<RosterSnapshot>, wt: bool) {
    if let Ok(mut guard) = roster_cache().lock() {
        if !guard.entries.contains_key(&path) && guard.entries.len() >= ROSTER_CACHE_MAX {
            if let Some(oldest) = guard
                .entries
                .iter()
                .min_by_key(|(_, (t, _, _, _))| *t)
                .map(|(k, _)| k.clone())
            {
                guard.entries.remove(&oldest);
            }
        }
        guard.tick = guard.tick.wrapping_add(1);
        let tick = guard.tick;
        guard.entries.insert(path, (tick, stamp, snap, wt));
    }
}

/// Load and validate `<chat_dir>/.roster.json` through a strictly bounded `statkey`-validated cache.
/// Returns `Ok(Some(snap))` when valid, `Ok(None)` when absent, and `Err(())` when unreadable/malformed.
/// Never holds the cache mutex across disk I/O or JSON parsing; opens the leaf `O_NOFOLLOW`.
fn load_snapshot(chat_dir: &Path) -> std::result::Result<Option<Arc<RosterSnapshot>>, ()> {
    let path = chat_dir.join(".roster.json");
    let pre_meta = match fs::symlink_metadata(&path) {
        Ok(m) if m.file_type().is_file() => m,
        Ok(_) => return Err(()),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            if let Ok(mut guard) = roster_cache().lock() {
                guard.entries.remove(&path);
            }
            return Ok(None);
        }
        Err(_) => return Err(()),
    };
    let pre_stamp = crate::statkey::stamp_of(&pre_meta);
    let pre_settled = crate::statkey::is_settled(pre_stamp);
    if let Ok(mut guard) = roster_cache().lock() {
        let hit = guard
            .entries
            .get(&path)
            .filter(|(_, st, _, wt)| *st == pre_stamp && (*wt || pre_settled))
            .map(|(_, _, snap, _)| Arc::clone(snap));
        if let Some(snap) = hit {
            let next = guard.tick.wrapping_add(1);
            guard.tick = next;
            if let Some(e) = guard.entries.get_mut(&path) {
                e.0 = next;
            }
            return Ok(Some(snap));
        }
    }
    let mut opts = OpenOptions::new();
    opts.read(true);
    let mut fh = match fleetd_infra::fs::open_no_follow(&path, &mut opts, true) {
        Ok(f) => f,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(_) => return Err(()),
    };
    let meta = fh.metadata().map_err(|_| ())?;
    if !meta.file_type().is_file() {
        return Err(());
    }
    let mut bytes = Vec::new();
    fh.read_to_end(&mut bytes).map_err(|_| ())?;
    let Ok(serde_json::Value::Object(rows)) = serde_json::from_slice::<serde_json::Value>(&bytes) else {
        return Err(());
    };
    if !roster_rows_valid(&rows) {
        return Err(());
    }
    let sessions = build_session_index(&rows);
    let snap = Arc::new(RosterSnapshot { rows: Arc::new(rows), sessions });
    if let Some(stamp) = settled_regular_stamp(&meta) {
        roster_cache_insert(path, stamp, Arc::clone(&snap), false);
    }
    Ok(Some(snap))
}

/// Shared read-only view of `<chat dir>/.roster.json` without cloning the parsed map.
pub fn roster_checked_shared(store: &ChatStore) -> (Arc<Rows>, bool) {
    static EMPTY: OnceLock<Arc<Rows>> = OnceLock::new();
    let empty = || Arc::clone(EMPTY.get_or_init(|| Arc::new(Rows::new())));
    match load_snapshot(&store.chat_dir) {
        Ok(Some(snap)) => (Arc::clone(&snap.rows), false),
        Ok(None) => (empty(), false),
        Err(()) => (empty(), true),
    }
}

/// Shared fail-open roster view without cloning the parsed map.
pub fn load_roster_shared(store: &ChatStore) -> Arc<Rows> {
    roster_checked_shared(store).0
}

/// `seatwho.seat_for_session`: the roster's seat whose current session is `session`, else one that held it,
/// ties broken by sorted seat name. Served in O(1) from the `statkey`-validated roster cache when valid;
/// falls back to a lenient uncached scan if an unrelated row in `.roster.json` fails strict validation.
pub fn seat_for_session(chat_dir: &Path, session: &str) -> Option<String> {
    match load_snapshot(chat_dir) {
        Ok(Some(snap)) => snap.sessions.get(session).cloned(),
        Ok(None) => None,
        Err(()) => {
            let bytes = fleetd_infra::fs::read_regular(&chat_dir.join(".roster.json")).ok()?;
            let serde_json::Value::Object(rows) = serde_json::from_slice(&bytes).ok()? else {
                return None;
            };
            build_session_index(&rows).remove(session)
        }
    }
}

pub fn load_roster_doc(store: &ChatStore) -> Rows {
    roster_checked(store).0
}

pub fn roster_checked(store: &ChatStore) -> (Rows, bool) {
    let (rows, failed) = roster_checked_shared(store);
    ((*rows).clone(), failed)
}

/// roster.py canonical_keys: every roster key naming this identity, casefold-exact.
pub fn canonical_keys(seat: &str, rows: &Rows) -> Vec<String> {
    let want = seat.to_lowercase();
    if want.is_empty() {
        return Vec::new();
    }
    rows.keys().filter(|k| k.to_lowercase() == want).cloned().collect()
}

/// The one look a name gets before anything is sent to it: `None` when a list that would say cannot be read, else whether the roster holds that seat under any spelling or Fleet's seat list does.
pub fn on_roster(store: &ChatStore, seat: &str) -> Option<bool> {
    let (rows, failed) = roster_checked_shared(store);
    if failed {
        return None;
    }
    if !canonical_keys(seat, &rows).is_empty() {
        return Some(true);
    }
    fleetd_seats::record::record_read(&store.global_dir, &seat.to_lowercase()).ok().map(|record| record.is_some())
}

/// roster.py seat_row: the one row this identity owns under any spelling, else None.
pub fn seat_row<'a>(seat: &str, rows: &'a Rows) -> Option<&'a Rows> {
    match canonical_keys(seat, rows).as_slice() {
        [one] => rows.get(one).and_then(serde_json::Value::as_object),
        _ => None,
    }
}

/// roster.py last_seen: the newest presence beat file mtime, else the roster row's `last_seen`.
pub fn last_seen(store: &ChatStore, seat: &str, row: Option<&Rows>) -> Option<f64> {
    let key = crate::store::seat_key(seat);
    let best = [
        store.state_path("seen", &format!(".seen.{key}")),
        store.chat_dir.join(format!(".seen.{key}")),
    ]
    .iter()
    .filter_map(|p| fs::metadata(p).ok()?.modified().ok())
    .filter_map(|t| t.duration_since(std::time::UNIX_EPOCH).ok().map(|d| d.as_secs_f64()))
    .reduce(f64::max);
    best.or_else(|| row.and_then(|r| r.get("last_seen")).and_then(serde_json::Value::as_f64))
}

pub fn seat_work_edge(store: &ChatStore, seat: &str, now: f64) -> Option<f64> {
    let (rows, _) = roster_checked_shared(store);
    let session = seat_row(seat, &rows)?
        .get("session")?
        .as_str()
        .filter(|s| !s.is_empty())?;
    let (call, opened, ended) = fleetd_seats::gather::hook_times(&store.global_dir, session, now)?;
    [call, opened, ended].into_iter().flatten().reduce(f64::max)
}

/// roster.py rename_aliases: (old name, until) for each rename hop on `row` still inside its window.
pub fn rename_aliases(row: Option<&Rows>, now: i64) -> Vec<(String, i64)> {
    let Some(event) = row.and_then(|r| r.get("renamed")).and_then(serde_json::Value::as_object) else { return Vec::new() };
    let prior = event.get("prior").and_then(serde_json::Value::as_array).cloned().unwrap_or_default();
    std::iter::once(event.clone())
        .chain(prior.iter().filter_map(|p| p.as_object().cloned()))
        .filter_map(|hop| {
            let old = hop.get("old").and_then(serde_json::Value::as_str).filter(|s| !s.is_empty())?.to_string();
            let until = crate::readop::parse_ts_epoch(hop.get("until").and_then(serde_json::Value::as_str)?)?;
            (now < until).then_some((old, until))
        })
        .collect()
}

/// roster.py alias_names: the old names still addressing `seat` through a live rename hop, less any name that is a row again.
pub fn alias_names(seat: &str, rows: &Rows, now: i64) -> Vec<String> {
    let taken: BTreeSet<String> = rows.keys().map(|k| k.to_lowercase()).collect();
    rename_aliases(seat_row(seat, rows), now)
        .into_iter()
        .map(|(old, _)| old)
        .filter(|old| !taken.contains(&old.to_lowercase()))
        .collect()
}

/// post.py _registered_names: the roster's keys and each seat's live rename aliases, sorted.
pub fn registered_names(rows: &Rows, now: i64) -> Vec<String> {
    let mut known: BTreeSet<String> = rows.keys().cloned().collect();
    for key in rows.keys() {
        known.extend(alias_names(key, rows, now));
    }
    known.into_iter().collect()
}

/// Select the whole register as `standing_seats_of` does. Never fill a hole in the front's register
/// with an older family from the launch tree. A broken setting is not the shipped default.
pub fn shared_plans(store: &ChatStore) -> impl Fn(&str) -> bool {
    use fleetd_seats::record::{read_dir_names, record_read};
    let root = &store.global_dir;
    let front = root.join(crate::store::FRONT_STATE_DIR);
    let register = read_dir_names(&front.join("seats")).ok().map(|names| if names.is_empty() { root.clone() } else { front });
    let key = fleetd_infra::seatfamily::SHARED_FAMILIES;
    let words = store.settings().try_foreign(key).ok().map(|own| fleetd_infra::seatfamily::shared_words(own.as_ref()));
    move |seat| {
        let (Some(root), Some(words)) = (&register, &words) else { return false };
        record_read(root, seat).ok().flatten().is_some_and(|record| fleetd_infra::seatfamily::serves_others(seat, &record, words))
    }
}

/// roster.py register_record: the seat register's record (duty 2's file, read through
/// [`fleetd_seats::record::record_read`] so this crate never builds the seat path itself), or None when
/// absent or unreadable.
pub fn register_record(store: &ChatStore, seat: &str) -> Option<Rows> {
    fleetd_seats::record::record_read(&store.global_dir, seat)
        .ok()
        .flatten()
}

fn renames_file(store: &ChatStore) -> PathBuf {
    store.state_path(ROSTER_FAMILY, "renames.jsonl")
}

#[derive(Default)]
pub(crate) struct JoinOpts<'a> {
    pub room: Option<&'a str>,
    pub room_source: Option<&'a str>,
    pub cwd: Option<&'a str>,
    pub runtime: Option<serde_json::Map<String, serde_json::Value>>,
}

pub fn join(store: &ChatStore, seat: &str, room: &str) -> Result<RosterEntry> {
    let seat = seat_name(store, seat.trim())?;
    join_held(store, seat, room, roster_write(store, seat, RosterAuthority::Local, None)?)
}

pub(crate) fn join_held(store: &ChatStore, seat: &str, room: &str, write: RosterWrite) -> Result<RosterEntry> {
    join_held_with(
        store,
        seat,
        JoinOpts { room: Some(room), ..Default::default() },
        write,
    )
}

pub(crate) fn join_held_with(
    store: &ChatStore,
    seat: &str,
    opts: JoinOpts<'_>,
    mut write: RosterWrite,
) -> Result<RosterEntry> {
    let seat = seat_name(store, seat.trim())?;
    let room_slug = opts.room.map(slug).filter(|r| !r.is_empty());
    let key = canonical_keys(seat, &write.rows).into_iter().next().unwrap_or_else(|| seat.to_lowercase());
    let mut row = write.rows.get(&key).and_then(serde_json::Value::as_object).cloned().unwrap_or_default();
    let now = now_ts();
    row.remove("disowned");
    let old_source = row
        .get("home_room_source")
        .and_then(serde_json::Value::as_str)
        .map(str::to_string);
    let derived_or_none = matches!(old_source.as_deref(), None | Some("derived"));
    match opts.room_source {
        Some("explicit") => {
            row.insert("home_room_source".into(), serde_json::json!("explicit"));
            match &room_slug {
                Some(r) => {
                    row.insert("home_room".into(), serde_json::json!(r));
                }
                None => {
                    row.remove("home_room");
                }
            }
        }
        Some("cleared") if derived_or_none => {
            row.remove("home_room");
            row.remove("home_room_source");
        }
        _ => {
            if let (Some(r), true) = (&room_slug, derived_or_none) {
                if !row
                    .get("home_room")
                    .and_then(serde_json::Value::as_str)
                    .is_some_and(|s| !s.is_empty())
                    || opts.room_source == Some("derived")
                {
                    row.insert("home_room".into(), serde_json::json!(r));
                    if opts.room_source == Some("derived") {
                        row.insert("home_room_source".into(), serde_json::json!("derived"));
                    }
                }
            }
        }
    }
    if let Some(r) = &room_slug {
        let mut rooms: Vec<String> = row
            .get("rooms")
            .and_then(serde_json::Value::as_array)
            .map(|a| a.iter().filter_map(serde_json::Value::as_str).map(str::to_string).collect())
            .unwrap_or_default();
        if !rooms.iter().any(|existing| existing == r) {
            rooms.push(r.clone());
            rooms.sort();
        }
        row.insert("rooms".into(), serde_json::json!(rooms));
    }
    if let Some(cwd) = opts.cwd {
        let roots = store.settings().words("chat.join_temporary_roots");
        let temporary = |p: &str| roots.iter().any(|t| Path::new(p).starts_with(t));
        let keep_old = temporary(cwd)
            && row
                .get("cwd")
                .and_then(serde_json::Value::as_str)
                .is_some_and(|old| !temporary(old));
        if !keep_old {
            let base = Path::new(cwd.trim_end_matches('/'))
                .file_name()
                .map(|n| n.to_string_lossy().into_owned());
            row.insert("cwd".into(), serde_json::json!(cwd));
            row.insert(
                "project".into(),
                serde_json::json!(base.filter(|b| !b.is_empty()).unwrap_or_else(|| cwd.to_string())),
            );
        }
    }
    if let Some(rt) = opts.runtime {
        row.insert("runtime".into(), serde_json::Value::Object(rt));
        row.insert("runtime_verified".into(), serde_json::json!(false));
    }
    if !row.contains_key("joined") {
        row.insert("joined".into(), serde_json::json!(now));
    }
    let seen = row.get("last_seen").and_then(serde_json::Value::as_f64).unwrap_or(0.0);
    row.insert("last_seen".into(), serde_json::json!(seen.max(crate::readop::now_epoch() as f64)));
    write.rows.insert(key, serde_json::Value::Object(row.clone()));
    publish(store, &write.rows)?;
    Ok(typed_entry(seat, row))
}

pub(crate) fn disown_held(store: &ChatStore, seat: &str, mut write: RosterWrite) -> Result<RosterEntry> {
    let key = canonical_keys(seat, &write.rows)
        .into_iter()
        .next()
        .ok_or_else(|| ChatError::NotFound(format!("seat {seat} not found in roster")))?;
    let mut row = write.rows
        .get(&key)
        .and_then(serde_json::Value::as_object)
        .cloned()
        .ok_or_else(|| ChatError::NotFound(format!("seat {seat} not found in roster")))?;
    row.insert("disowned".into(), serde_json::json!(true));
    write.rows.insert(key, serde_json::Value::Object(row.clone()));
    publish(store, &write.rows)?;
    Ok(typed_entry(seat, row))
}

fn typed_entry(seat: &str, row: serde_json::Map<String, serde_json::Value>) -> RosterEntry {
    let strings = |key: &str| -> Vec<String> {
        row.get(key)
            .and_then(serde_json::Value::as_array)
            .map(|a| a.iter().filter_map(serde_json::Value::as_str).map(str::to_string).collect())
            .unwrap_or_default()
    };
    let stamp = |key: &str| row.get(key).and_then(serde_json::Value::as_str).unwrap_or("").to_string();
    let mut extra = row.clone();
    for key in ["seat", "rooms", "aliases", "joined_at", "updated_at", "disowned"] {
        extra.remove(key);
    }
    RosterEntry {
        seat: seat.to_string(),
        rooms: strings("rooms"),
        aliases: strings("aliases"),
        joined_at: stamp("joined"),
        updated_at: stamp("last_seen"),
        disowned: row.get("disowned").and_then(serde_json::Value::as_bool).unwrap_or(false),
        extra: extra.into_iter().collect(),
    }
}

/// Rename `old_seat` -> `new_seat`:
/// - Writes `.dm-redirect.<dm_old>` -> `<dm_new>`
/// - Appends `native-identity-rename/1` record to `state/roster/renames.jsonl`
/// - Moves roster membership and records `old_seat` as a permanent alias
/// - Moves `keys/<old_seat>.json` -> `keys/<new_seat>.json` if present
pub fn rename(store: &ChatStore, old_seat: &str, new_seat: &str) -> Result<SeatRenameRecord> {
    rename_held(store, old_seat, new_seat, roster_write(store, old_seat.trim(), RosterAuthority::Local, None)?)
}

/// Refuse a taken target first. Carry the reader under the same roster fences before changing
/// the enrolled label: a failed cursor read must not leave an identity marked already renamed.
pub(crate) fn prepare_rename(store: &ChatStore, write: &RosterWrite, old: &str, new: &str) -> Result<String> {
    // Only the new name is asked for: one that should never have been given is what a rename takes away.
    let old = seat_token(old.trim())?;
    let new = seat_name(store, new.trim())?;
    if old.eq_ignore_ascii_case(new) {
        return Err(ChatError::InvalidInput("old_seat and new_seat must differ".into()));
    }
    let key = canonical_keys(old, &write.rows).into_iter().next().unwrap_or_else(|| old.to_lowercase());
    if write.rows.keys().any(|k| *k != key && k.eq_ignore_ascii_case(new)) {
        return Err(ChatError::Conflict("seat name is taken (case-insensitive)".into()));
    }
    crate::cursor::carry_reader(store, old, new)?;
    Ok(key)
}

pub(crate) fn rename_held(store: &ChatStore, old_seat: &str, new_seat: &str, write: RosterWrite) -> Result<SeatRenameRecord> {
    let old_key = prepare_rename(store, &write, old_seat, new_seat)?;
    finish_rename(store, old_seat, new_seat, write, old_key)
}

pub(crate) fn finish_rename(store: &ChatStore, old_seat: &str, new_seat: &str, mut write: RosterWrite, old_key: String) -> Result<SeatRenameRecord> {
    let (old_seat, new_seat) = (old_seat.trim(), new_seat.trim());
    let old_dm = dm_room(old_seat);
    let new_dm = dm_room(new_seat);
    store.remove_dm_redirect(&new_dm)?;
    store.write_dm_redirect(&old_dm, &new_dm)?;

    let ts = now_ts();
    let record = SeatRenameRecord {
        schema: RENAME_SCHEMA.to_string(),
        old_seat: old_seat.to_string(),
        new_seat: new_seat.to_string(),
        ts: ts.clone(),
        dm_redirect_from: old_dm,
        dm_redirect_to: new_dm,
        extra: BTreeMap::new(),
    };

    // Append rename record to permanent ledger.
    let rpath = renames_file(store);
    if let Some(parent) = rpath.parent() {
        fs::create_dir_all(parent)?;
    }
    let mut line = serde_json::to_vec(&record)?;
    line.push(b'\n');
    let mut fh = fleetd_infra::fs::open_no_follow(
        &rpath,
        OpenOptions::new().create(true).append(true),
        true,
    )?;
    if !fh.metadata()?.is_file() {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "renames ledger is not a regular file",
        )
        .into());
    }
    fh.write_all(&line)?;
    fh.sync_all()?;


    publish_rename(store, &mut write.rows, old_key, old_seat, new_seat)?;

    let old_key_file = store.keys_dir().join(format!("{old_seat}.json"));
    let new_key_file = store.keys_dir().join(format!("{new_seat}.json"));
    if old_key_file.is_file() && !new_key_file.exists() {
        if let Some(parent) = new_key_file.parent() {
            fs::create_dir_all(parent)?;
        }
        let _ = fs::hard_link(&old_key_file, &new_key_file);
    }

    Ok(record)
}

/// Use the same locked roster snapshot checked before the journal write.
fn publish_rename(store: &ChatStore, rows: &mut Rows, old_key: String, old_seat: &str, new_seat: &str) -> Result<()> {
    // No row, none written: a row that holds no enrolment refuses the seat's first join (nativejoin::decide).
    let Some(mut row) = rows.remove(&old_key).and_then(|v| v.as_object().cloned()) else { return Ok(()) };
    // roster.py RENAME_ALIAS_FIELD: {old, at, until, prior}; `prior` carries open hops under their own expiry so a
    // second rename inside a window never cancels the first.
    /// Seconds a renamed seat's old name stays aliased on chat join.
    const JOIN_RENAME_ALIAS_S: f64 = 86_400.0;
    let seconds = JOIN_RENAME_ALIAS_S;
    let now = crate::readop::now_epoch();
    if seconds > 0.0 {
        let prior = rename_aliases(Some(&row), now)
            .into_iter()
            .map(|(old, until)| serde_json::json!({"old": old, "until": crate::store::format_unix_ts(until.max(0) as u64)}))
            .collect::<Vec<_>>();
        row.insert(
            "renamed".into(),
            serde_json::json!({
                "old": old_seat,
                "at": crate::store::now_ts(),
                "until": crate::store::format_unix_ts((now + seconds as i64).max(0) as u64),
                "prior": prior,
            }),
        );
    } else {
        row.remove("renamed");
    }
    rows.insert(new_seat.to_lowercase(), serde_json::Value::Object(row));
    publish(store, rows)
}

pub fn publish(store: &ChatStore, rows: &serde_json::Map<String, serde_json::Value>) -> Result<()> {
    use std::os::unix::fs::MetadataExt;
    let body = serde_json::to_vec_pretty(rows)?;
    let path = store.chat_dir.join(".roster.json");
    let ino = crate::store::atomic_write_ino(&path, &body)?;
    if roster_rows_valid(rows) {
        match fs::symlink_metadata(&path) {
            Ok(m) if m.file_type().is_file() && m.ino() == ino && m.size() == body.len() as u64 => {
                let stamp = crate::statkey::stamp_of(&m);
                let sessions = build_session_index(rows);
                let snap = Arc::new(RosterSnapshot { rows: Arc::new(rows.clone()), sessions });
                roster_cache_insert(path, stamp, snap, true);
            }
            _ => {
                if let Ok(mut guard) = roster_cache().lock() {
                    guard.entries.remove(&path);
                }
            }
        }
    } else if let Ok(mut guard) = roster_cache().lock() {
        guard.entries.remove(&path);
    }
    let dir = store.global_dir.join(crate::positionkeep::DURABLE_DIR);
    fs::create_dir_all(&dir)?;
    atomic_write(&dir.join(".roster.json"), &body)?;
    Ok(())
}

/// Load all rename records from `state/roster/renames.jsonl`, streaming line by line.
pub fn load_renames(store: &ChatStore) -> Vec<SeatRenameRecord> {
    let path = renames_file(store);
    // fail-open-allow: load_renames returns empty Vec when the optional rename ledger is absent or unreadable
    let file = match fleetd_infra::fs::open_no_follow(&path, fs::OpenOptions::new().read(true), true) {
        Ok(f) => f,
        Err(_) => return Vec::new(),
    };
    let Ok(meta) = file.metadata() else { return Vec::new() };
    if !meta.is_file() {
        return Vec::new();
    }
    let mut out = Vec::new();
    let read = fleetd_infra::lines::Lines::new(&file, 0).for_each(|line| {
        if line.over_long {
            return;
        }
        let raw = line.bytes();
        if raw.iter().all(|b| b.is_ascii_whitespace()) {
            return;
        }
        if let Ok(rec) = serde_json::from_slice::<SeatRenameRecord>(raw) {
            out.push(rec);
        }
    });
    if meta.len() >= fleetd_infra::fs::COLD_FADVISE_BYTES {
        fleetd_infra::fs::fadvise_dontneed(&file);
    }
    if read.is_err() { Vec::new() } else { out }
}

fn merge_alias_group(map: &mut BTreeMap<String, BTreeSet<String>>, names: impl IntoIterator<Item = String>) {
    let mut group = BTreeSet::new();
    for name in names.into_iter().map(|s| s.trim().to_lowercase()).filter(|s| !s.is_empty()) {
        if let Some(prev) = map.get(&name) { group.extend(prev.iter().cloned()); }
        group.insert(name);
    }
    for member in &group { map.insert(member.clone(), group.clone()); }
}

fn load_actor_lineage(root: &std::path::Path, map: &mut BTreeMap<String, BTreeSet<String>>) {
    let path = root.join(".state").join("actors.json");
    let Ok(target) = fleetd_infra::fs::shared_target(&path) else { return };
    let Ok((bytes, _)) = fleetd_infra::fs::read_no_follow(&target, ACTORS_MAX_BYTES, false) else { return };
    let Ok(serde_json::Value::Object(doc)) = serde_json::from_slice(&bytes) else { return };
    let (Some(by_name), Some(actors)) = (doc.get("by_name").and_then(|v| v.as_object()), doc.get("actors").and_then(|v| v.as_object())) else { return };
    let mut by_actor: BTreeMap<&str, Vec<String>> = BTreeMap::new();
    for (name, aid) in by_name {
        if let Some(aid) = aid.as_str().filter(|_| !name.trim().is_empty()) { by_actor.entry(aid).or_default().push(name.clone()); }
    }
    for (aid, mut names) in by_actor {
        let Some(actor) = actors.get(aid).and_then(|v| v.as_object()) else { continue };
        if let Some(c) = actor.get("canonical_name").and_then(|v| v.as_str()) { names.push(c.to_string()); }
        if let Some(a) = actor.get("aliases").and_then(|v| v.as_array()) { names.extend(a.iter().filter_map(|v| v.as_str().map(str::to_string))); }
        merge_alias_group(map, names);
    }
}

pub fn load_alias_map(store: &ChatStore) -> Arc<BTreeMap<String, BTreeSet<String>>> {
    load_alias_map_with_roster(store, None)
}

fn load_alias_map_with_roster(
    store: &ChatStore,
    preloaded: Option<(&Rows, bool)>,
) -> Arc<BTreeMap<String, BTreeSet<String>>> {
    #[cfg(test)]
    ALIAS_MAP_ASKS.with(|c| c.set(c.get() + 1));
    let key = (store.chat_dir.clone(), store.global_dir.clone());
    let pre = alias_stamp(store);
    if let Some(stamp) = pre {
        if let Ok(mut guard) = alias_cache().lock() {
            if let Some(entry) = guard.entries.get_mut(&key) {
                if entry.1 == stamp {
                    let hit = Arc::clone(&entry.2);
                    let next = guard.tick.wrapping_add(1);
                    guard.tick = next;
                    if let Some(e) = guard.entries.get_mut(&key) {
                        e.0 = next;
                    }
                    return hit;
                }
            }
        }
    }
    let mut map: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();
    let loaded;
    let (roster, failed): (&Rows, bool) = match preloaded {
        Some(pair) => pair,
        None => {
            loaded = roster_checked_shared(store);
            (&loaded.0, loaded.1)
        }
    };
    if !failed {
        for (k, row) in roster.iter() {
            let mut names = vec![k.clone()];
            if let Some(a) = row.get("aliases").and_then(|v| v.as_array()) {
                names.extend(a.iter().filter_map(|v| v.as_str().map(str::to_string)));
            }
            merge_alias_group(&mut map, names);
        }
    }
    for rec in load_renames(store) {
        merge_alias_group(&mut map, [rec.old_seat, rec.new_seat]);
    }
    load_actor_lineage(&store.global_dir, &mut map);
    let built = Arc::new(map);
    if let Some(stamp) = pre.filter(|s| alias_stamp(store) == Some(*s)) {
        if let Ok(mut guard) = alias_cache().lock() {
            if !guard.entries.contains_key(&key) && guard.entries.len() >= ALIAS_CACHE_MAX {
                if let Some(oldest) = guard
                    .entries
                    .iter()
                    .min_by_key(|(_, (t, _, _))| *t)
                    .map(|(k, _)| k.clone())
                {
                    guard.entries.remove(&oldest);
                }
            }
            guard.tick = guard.tick.wrapping_add(1);
            let tick = guard.tick;
            guard.entries.insert(key, (tick, stamp, Arc::clone(&built)));
        }
    }
    built
}

/// Each former name, casefolded, and the name its seat has now, by the lineage under `global`. A name a seat on the roster
/// carries is that seat's own again, so a roster that does not read (None) or holds nobody proves no rename: empty.
pub fn renamed(global: &std::path::Path, roster: Option<&Rows>) -> BTreeMap<String, String> {
    let Some(rows) = roster.filter(|rows| !rows.is_empty()) else { return BTreeMap::new() };
    fleetd_seats::record::current_names(global).iter()
        .filter(|(old, _)| !rows.keys().any(|key| key.eq_ignore_ascii_case(old)))
        .map(|(old, now)| (old.clone(), now.clone())).collect()
}

/// [`renamed`] by this store's own roster.
pub(crate) fn renamed_here(store: &ChatStore) -> BTreeMap<String, String> {
    let (rows, failed) = roster_checked_shared(store);
    renamed(store.fleet_global(), (!failed).then_some(&*rows))
}

/// What [`renamed_here`] says of one name. Who asks it for each lane reads the roster alone for a name that stands on it.
pub(crate) fn seat_now(store: &ChatStore, name: &str) -> Option<String> {
    let (rows, failed) = roster_checked_shared(store);
    if failed || rows.is_empty() || rows.keys().any(|key| key.eq_ignore_ascii_case(name)) { return None; }
    fleetd_seats::record::current_names(store.fleet_global()).get(&name.to_lowercase()).cloned()
}

/// Former names of `seat` that no seat on the roster carries now, by [`renamed_here`].
pub(crate) fn former_names_here(store: &ChatStore, seat: &str) -> Vec<String> {
    renamed_here(store).into_iter()
        .filter(|(_, now)| now.eq_ignore_ascii_case(seat))
        .map(|(old, _)| old)
        .collect()
}

/// Return every name `seat` may act as (itself + all historical aliases).
pub fn aliases_for(store: &ChatStore, seat: &str) -> BTreeSet<String> {
    aliases_for_with_roster(store, seat, None)
}

fn aliases_for_with_roster(
    store: &ChatStore,
    seat: &str,
    preloaded: Option<(&Rows, bool)>,
) -> BTreeSet<String> {
    let norm = seat.trim().to_lowercase();
    let map = load_alias_map_with_roster(store, preloaded);
    let mut out = map.get(&norm).cloned().unwrap_or_default();
    out.insert(norm);
    out
}

/// Resolve `seat` (a live roster key, a live rename hop, or a permanent rename alias) to its
/// current live roster key in `<chat>/.roster.json`, if one exists.
pub(crate) fn resolve_live_seat(store: &ChatStore, seat: &str, now: i64) -> Option<String> {
    let (rows, failed) = roster_checked_shared(store);
    resolve_live_seat_in(store, &rows, failed, seat, now, None)
}

fn resolve_live_seat_in(
    store: &ChatStore,
    rows: &Rows,
    failed: bool,
    seat: &str,
    now: i64,
    precomputed_aliases: Option<&BTreeSet<String>>,
) -> Option<String> {
    let want = crate::names::canonical(seat)?;
    if failed || rows.is_empty() {
        return None;
    }
    if let Some(key) = rows.keys().find(|k| k.to_lowercase() == want) {
        return Some(key.clone());
    }
    if let Some(key) = rows
        .keys()
        .find(|k| alias_names(k, rows, now).iter().any(|old| old.to_lowercase() == want))
    {
        return Some(key.clone());
    }
    let owned;
    let aliases = match precomputed_aliases {
        Some(a) => a,
        None => {
            owned = aliases_for_with_roster(store, &want, Some((rows, failed)));
            &owned
        }
    };
    if aliases.len() > 1 {
        if let Some(key) = rows.keys().find(|k| aliases.contains(&k.to_lowercase())) {
            return Some(key.clone());
        }
    }
    None
}

/// Every name `seat` owns across permanent rename lineage (`aliases_for`) and live rename hops
/// (`alias_names` on `seat` or its resolved live roster row).
pub(crate) fn seat_all_aliases(store: &ChatStore, seat: &str, now: i64) -> Vec<String> {
    let (rows, failed) = roster_checked_shared(store);
    seat_all_aliases_with_roster(store, &rows, failed, seat, now)
}

/// Same as [`seat_all_aliases`], reusing an already-loaded shared roster view so callers do not
/// re-read `.roster.json` multiple times inside the racy window.
pub(crate) fn seat_all_aliases_with_roster(
    store: &ChatStore,
    rows: &Rows,
    failed: bool,
    seat: &str,
    now: i64,
) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    let mut push = |name: String| {
        if let Some(c) = crate::names::canonical(&name) {
            if !out.contains(&c) {
                out.push(c);
            }
        }
    };
    push(seat.to_string());
    let aliases = aliases_for_with_roster(store, seat, Some((rows, failed)));
    for alias in &aliases {
        push(alias.clone());
    }
    if !failed && !rows.is_empty() {
        for old in alias_names(seat, rows, now) {
            push(old);
        }
        let reused_aliases = crate::names::canonical(seat)
            .is_some_and(|w| w == seat.trim().to_lowercase())
            .then_some(&aliases);
        if let Some(live) = resolve_live_seat_in(store, rows, failed, seat, now, reused_aliases) {
            push(live.clone());
            for old in alias_names(&live, rows, now) {
                push(old);
            }
        }
    }
    out
}

#[cfg(test)]
#[path = "chat_delivery_speed_tests.rs"]
mod chat_delivery_speed_tests;

#[cfg(test)]
mod persistence_audit11_teeth {
    use super::*;
    include!(concat!(env!("CARGO_MANIFEST_DIR"), "/../../testsupport/thread_io.rs"));
    use std::os::unix::fs::symlink;

    #[test]
    fn rename_refuses_symlinked_renames_ledger() {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        let dir = std::env::temp_dir().join(format!("audit11-chat-roster-{}-{nanos}", std::process::id()));
        let chat = dir.join("chat");
        let global = dir.join("global");
        fs::create_dir_all(&chat).unwrap();
        fs::create_dir_all(&global).unwrap();
        let store = ChatStore::new(&chat, &global);
        let rpath = renames_file(&store);
        fs::create_dir_all(rpath.parent().unwrap()).unwrap();
        let victim = dir.join("victim.txt");
        fs::write(&victim, b"SENTINEL").unwrap();
        symlink(&victim, &rpath).unwrap();

        assert!(rename(&store, "alpha", "beta").is_err(), "roster::rename must refuse symlinked renames.jsonl");
        assert_eq!(fs::read_to_string(&victim).unwrap(), "SENTINEL");
        let _ = fs::remove_dir_all(&dir);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn alias_cache_cuts_rchar_on_symlinked_actors_and_invalidates_on_change() {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        let dir = std::env::temp_dir().join(format!("alias-cache-bench-{}-{nanos}", std::process::id()));
        let chat = dir.join("chat");
        let global = dir.join("front");
        let shared_dir = dir.join("shared");
        fs::create_dir_all(&chat).unwrap();
        fs::create_dir_all(global.join(".state")).unwrap();
        fs::create_dir_all(&shared_dir).unwrap();
        let store = ChatStore::new(&chat, &global);

        // Build ~44 KiB actors.json (live hub size) behind a FRONT_SHARED symlink.
        let mut by_name = serde_json::Map::new();
        let mut actors = serde_json::Map::new();
        let pad = "a".repeat(500);
        for i in 0..70 {
            let aid = format!("aid-{i:03}");
            let cur = format!("seat-{i:03}");
            let old = format!("old-seat-{i:03}");
            by_name.insert(cur.clone(), serde_json::json!(aid));
            by_name.insert(old.clone(), serde_json::json!(aid));
            actors.insert(
                aid,
                serde_json::json!({
                    "canonical_name": cur,
                    "aliases": [old],
                    "pad": pad,
                }),
            );
        }
        let target_a = shared_dir.join("actors-a.json");
        fs::write(&target_a, serde_json::json!({"v": 1, "by_name": by_name, "actors": actors}).to_string()).unwrap();
        let link_path = global.join(".state/actors.json");
        symlink(&target_a, &link_path).unwrap();

        // Build ~120 KiB .roster.json.
        let mut roster = serde_json::Map::new();
        let rpad = "r".repeat(1_800);
        for i in 0..60 {
            roster.insert(format!("seat-{i:03}"), serde_json::json!({"session": format!("s-{i}"), "pad": rpad}));
        }
        fs::write(chat.join(".roster.json"), serde_json::Value::Object(roster).to_string()).unwrap();

        // Shift thread-local clock past the 2s racy window so settled stamps populate the cache.
        let clk = fleetd_infra::time::advance_test_clock(std::time::Duration::from_secs(3));

        // Warm once.
        let warm = aliases_for(&store, "seat-005");
        assert!(warm.contains("old-seat-005"));
        assert!(warm.contains("seat-005"));

        let (r0, s0) = thread_io();
        for _ in 0..50 {
            let got = aliases_for(&store, "seat-005");
            assert!(got.contains("old-seat-005"));
        }
        let (r1, s1) = thread_io();
        let dr = r1 - r0;
        let ds = s1 - s0;
        eprintln!("MEASURE aliases_for_50x_cached: rchar={dr} B syscr={ds}");
        assert!(
            dr < 8_192,
            "50x aliases_for on settled 44 KiB symlinked actors.json read {dr} bytes / {ds} syscr (expected < 8 KiB; uncached > 2.2 MiB)"
        );

        // Retarget symlink -> must invalidate immediately even inside racy window.
        drop(clk);
        let target_b = shared_dir.join("actors-b.json");
        fs::write(
            &target_b,
            serde_json::json!({
                "v": 1,
                "by_name": {"seat-005": "a5", "retargeted-005": "a5"},
                "actors": {"a5": {"canonical_name": "seat-005", "aliases": ["retargeted-005"]}}
            })
            .to_string(),
        )
        .unwrap();
        let tmp_link = global.join(".state/actors.json.tmp");
        symlink(&target_b, &tmp_link).unwrap();
        fs::rename(&tmp_link, &link_path).unwrap();

        let after_retarget = aliases_for(&store, "seat-005");
        assert!(after_retarget.contains("retargeted-005"), "symlink retarget must invalidate alias cache");
        assert!(!after_retarget.contains("old-seat-005"), "old aliases must not linger after retarget");

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn load_renames_streams_ledger_over_16_mib_cap() {
        use std::io::{Seek as _, SeekFrom, Write as _};
        let dir = std::env::temp_dir().join(format!("g5-roster-renames-over16m-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let chat = dir.join("chat");
        let global = dir.join("global");
        fs::create_dir_all(&chat).unwrap();
        fs::create_dir_all(&global).unwrap();
        let store = ChatStore::new(&chat, &global);
        let path = renames_file(&store);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        let mut f = fs::File::create(&path).unwrap();
        f.set_len(16 << 20).unwrap();
        f.seek(SeekFrom::End(0)).unwrap();
        let row = serde_json::json!({
            "schema": "fleet-seat-rename/1",
            "old_seat": "alpha",
            "new_seat": "beta",
            "ts": "2026-12-17T00:00:00Z",
            "dm_redirect_from": "dm:alpha",
            "dm_redirect_to": "dm:beta",
        });
        writeln!(f, "\n{row}").unwrap();
        drop(f);
        let got = load_renames(&store);
        let _ = fs::remove_dir_all(&dir);
        assert_eq!(got.len(), 1, "load_renames over 16 MiB must stream, never silently collapse to []");
        assert_eq!(got[0].old_seat, "alpha");
        assert_eq!(got[0].new_seat, "beta");
    }
}
