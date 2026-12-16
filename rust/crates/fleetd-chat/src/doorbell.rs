//! The beacon doorbell: one ring for many rows (gen3 `fleetd/chatread/doorbell.py`).
//!
//! Persisted per-seat state at `<global>/.state/beacon-doorbell/<seat_key>.json` keeps unread rows
//! across restarts, debounces non-urgent traffic under an hourly cap, offers deterministic ring
//! ids before answering, and moves only the offered keys once on `rung`.

use crate::address;
use crate::cursor;
use crate::deliverable::{hold_row, pair_fyi, pair_row};
use crate::delivery;
use crate::error::{ChatError, Result};
use crate::names::{names_match, scrub_cut, MAX_BYTES, PEER_HEADER, SERVICE_HEADER};
use crate::needs_act;
use crate::render::{launder, py_str, truthy, whole_command, Row};
use crate::rows::read_checked;
use crate::settings::Settings;
use crate::store::{is_machine, seat_key, ChatStore, DM_PREFIX};
use fleetd_infra::crypto;
use fleetd_infra::fs::{read_regular, replace_atomic, replace_atomic_ino, ReplaceOptions};
use serde_json::{json, Map, Value};
use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::io::ErrorKind;
use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::path::PathBuf;
use std::sync::OnceLock;

pub const HOUR_S: f64 = 3600.0;
pub const FIRST_LINE_CHARS: usize = 160;
pub const NAME_CHARS: usize = 80;
pub const FULL_TEXT_ID: &str = "fleet store get hook:doorbell";
pub const AT_ONCE: [&str; 3] = ["owner", "direct", "pointed"];
const UNCOUNTED: [&str; 5] = ["owner", "direct", "pointed", "catch-up", "hook-missed"];
const BREAK: &str = " \u{23ce} ";
const EVENT_KEYS: [&str; 6] = ["key", "room", "at", "kind", "owner", "id"];

/// One wake event handed to [`record`].
#[derive(Debug, Clone)]
pub struct WakeEvent {
    pub room: String,
    pub rows: Vec<Row>,
    pub at: [u64; 3],
    pub start: u64,
    pub line: String,
}

/// Persisted per-seat doorbell state (`<global>/.state/beacon-doorbell/<seat_key>.json`).
#[derive(Debug, Clone, Default)]
pub struct DoorbellState {
    pub rings: Vec<f64>,
    pub since: Option<f64>,
    pub last: Option<f64>,
    pub unrung: Vec<Map<String, Value>>,
    pub owed: Vec<Map<String, Value>>,
    pub closed: Vec<Map<String, Value>>,
    pub orphaned: Vec<Map<String, Value>>,
    /// Ordered `(ring_id, offer_obj)` so trimming to `beacon_doorbell.offers_kept` drops the oldest.
    pub offers: Vec<(String, Map<String, Value>)>,
    pub fyi_rung: BTreeMap<String, f64>,
}

fn knob_usize(settings: &Settings, name: &str) -> usize { settings.usize(&format!("beacon_doorbell.{name}")) }
fn knob_f64(settings: &Settings, name: &str) -> f64 { settings.number(&format!("beacon_doorbell.{name}")) }
fn knob_flag(settings: &Settings, name: &str) -> bool { settings.flag(&format!("beacon_doorbell.{name}")) }
fn mstr<'a>(m: &'a Map<String, Value>, k: &str) -> Option<&'a str> { m.get(k).and_then(Value::as_str) }
fn mstr_or<'a>(m: &'a Map<String, Value>, k: &str, d: &'a str) -> &'a str { mstr(m, k).unwrap_or(d) }
fn mu64(m: &Map<String, Value>, k: &str) -> Option<u64> { m.get(k).and_then(Value::as_u64) }
fn obj(v: Value) -> Map<String, Value> { match v { Value::Object(m) => m, _ => Map::new() } }
fn trim_front<T>(v: &mut Vec<T>, keep: usize) { if v.len() > keep { let drop_n = v.len() - keep; v.drain(..drop_n); } }

fn remap_offer_keys(offers: &mut [(String, Map<String, Value>)], moved: &BTreeMap<String, String>) {
    for (_id, offered) in offers {
        for item in offered.get_mut("keys").and_then(Value::as_array_mut).into_iter().flatten() {
            if let Some(nk) = item.as_str().and_then(|k| moved.get(k)) { *item = json!(nk); }
        }
    }
}

fn same_dev_ino(m: &Map<String, Value>, dev: u64, ino: u64) -> bool { mu64(m, "dev") == Some(dev) && mu64(m, "ino") == Some(ino) }
fn entry_at_idx(st: &DoorbellState, is_u: bool, idx: usize) -> &Map<String, Value> { if is_u { &st.unrung[idx] } else { &st.owed[idx] } }

fn row_is_broadcast(settings: &Settings, row: &Row) -> bool {
    address::broadcast(mstr_or(row, "text", ""), settings.flag("wake.broadcast_lead_only"), needs_act::owner_rail(row, settings))
}

/// The directory gen3 keeps the doorbell in, resolved: the front's store is built over its state root
/// (`<global>/fleetd-front`), whose `.state/beacon-doorbell` is gen3's symlink into `<global>/.state/beacon-doorbell`, and
/// [`replace_atomic`] opens the parent O_NOFOLLOW, so it is handed the directory the link names (12-07: through the
/// link every save failed ENOTDIR and every `chat.wait` exited 2). Unresolvable (not made yet): the path as given.
fn state_dir(store: &ChatStore) -> PathBuf {
    let dir = store.global_dir.join(".state").join("beacon-doorbell");
    fs::canonicalize(&dir).unwrap_or(dir)
}

pub fn state_path(store: &ChatStore, seat: &str) -> PathBuf { state_dir(store).join(format!("{}.json", seat_key(seat))) }
fn num_val(v: Option<&Value>) -> Option<f64> { v.filter(|v| !v.is_boolean()).and_then(Value::as_f64).filter(|n| n.is_finite()) }

fn clean_entry(raw: &Map<String, Value>) -> Map<String, Value> {
    let mut out: Map<String, Value> = raw.iter()
        .filter(|(k, v)| !((k.as_str() == "lead" || k.as_str() == "ts") && !v.is_string()))
        .map(|(k, v)| (k.clone(), v.clone())).collect();
    if out.get("refs").is_some_and(|r| !r.as_array().is_some_and(|a| a.iter().all(Value::is_string))) { out.remove("refs"); }
    out
}

fn valid_event(v: &Value) -> Option<Map<String, Value>> {
    let m = v.as_object()?;
    (EVENT_KEYS.iter().all(|k| m.contains_key(*k)) && m.get("at").and_then(Value::as_array).is_some_and(|a| a.len() == 3)).then(|| clean_entry(m))
}

fn parse_events(m: &Map<String, Value>, key: &str) -> Vec<Map<String, Value>> {
    m.get(key).and_then(Value::as_array).map(|a| a.iter().filter_map(valid_event).collect()).unwrap_or_default()
}

fn parse_timed(m: &Map<String, Value>, key: &str) -> Vec<Map<String, Value>> {
    m.get(key).and_then(Value::as_array)
        .map(|a| a.iter().filter_map(|v| v.as_object().filter(|o| num_val(o.get("t")).is_some()).cloned()).collect())
        .unwrap_or_default()
}

/// The readable part of what is on disk: malformed entries are dropped and everything else stands.
pub fn parse_state(got: Option<&Value>) -> DoorbellState {
    let mut st = DoorbellState::default();
    let Some(m) = got.and_then(Value::as_object) else { return st };
    if let Some(rings) = m.get("rings").and_then(Value::as_array) { st.rings = rings.iter().filter_map(|v| num_val(Some(v))).collect(); }
    st.since = num_val(m.get("since"));
    st.last = num_val(m.get("last"));
    st.unrung = parse_events(m, "unrung");
    st.owed = parse_events(m, "owed");
    st.closed = parse_timed(m, "closed");
    st.orphaned = parse_timed(m, "orphaned");
    if let Some(offers) = m.get("offers").and_then(Value::as_object) {
        st.offers = offers.iter()
            .filter_map(|(k, v)| v.as_object().filter(|o| o.get("keys").and_then(Value::as_array).is_some()).map(|o| (k.clone(), o.clone())))
            .collect();
    }
    if let Some(fyi) = m.get("fyi_rung").and_then(Value::as_object) {
        st.fyi_rung = fyi.iter().filter_map(|(k, v)| num_val(Some(v)).map(|n| (k.clone(), n))).collect();
    }
    st
}

pub fn to_value(st: &DoorbellState) -> Value {
    let offers: Map<String, Value> = st.offers.iter().map(|(k, v)| (k.clone(), Value::Object(v.clone()))).collect();
    let fyi: Map<String, Value> = st.fyi_rung.iter().map(|(k, v)| (k.clone(), json!(v))).collect();
    json!({
        "rings": st.rings, "since": st.since, "last": st.last, "unrung": st.unrung,
        "owed": st.owed, "closed": st.closed, "orphaned": st.orphaned, "offers": offers, "fyi_rung": fyi,
    })
}

fn doorbell_cache() -> &'static crate::statkey::StatCache<DoorbellState> {
    static CACHE: OnceLock<crate::statkey::StatCache<DoorbellState>> = OnceLock::new();
    CACHE.get_or_init(crate::statkey::StatCache::new)
}

/// Load a seat's persisted doorbell state through a racy-clean stat cache (gen3 9201abecc6a0). Missing, unreadable or
/// corrupt -> fresh, as gen3 `doorbell.load`'s lenient `pk.read_json(..., None)` answers its default for any file it
/// cannot read.
pub fn load(store: &ChatStore, seat: &str) -> Result<DoorbellState> {
    let path = state_path(store, seat);
    let mut held_key = None;
    if let Ok(st) = fs::symlink_metadata(&path) {
        if st.file_type().is_file() {
            let stamp = crate::statkey::stamp_of(&st);
            let settled = crate::statkey::is_settled(stamp);
            if let Some(hit) = doorbell_cache().get(&path, stamp, settled) {
                return Ok(hit);
            }
            held_key = Some((stamp, settled));
        }
    }
    let val = read_regular(&path).ok().and_then(|b| serde_json::from_slice::<Value>(&b).ok());
    let parsed = parse_state(val.as_ref());
    if let Some((stamp, true)) = held_key {
        if val.is_some() {
            doorbell_cache().put_settled(path, stamp, parsed.clone());
        }
    }
    Ok(parsed)
}

/// Persist a seat's doorbell state atomically (0700 dir, 0600 file), writing through on matching inode.
pub fn save(store: &ChatStore, seat: &str, st: &DoorbellState) -> Result<()> {
    let dir = store.global_dir.join(".state").join("beacon-doorbell");
    fs::create_dir_all(&dir)?;
    let _ = fs::set_permissions(&dir, fs::Permissions::from_mode(0o700));
    let mut bytes = serde_json::to_vec(&to_value(st))?;
    bytes.push(b'\n');
    let path = state_path(store, seat);
    let ino = replace_atomic_ino(&path, &bytes, ReplaceOptions { mode: 0o600 })
        .map_err(|e| ChatError::UnknownStorage(format!("doorbell save failed: {e}")))?;
    doorbell_cache().put_written(&path, st.clone(), ino, bytes.len() as u64);
    Ok(())
}

fn pull_id_ok(rid: &str) -> bool {
    (1..=64).contains(&rid.len()) && rid.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
}

fn strip_tail(mut s: &str) -> &str {
    const TAILS: [&str; 3] = [" waiting \u{2014} ", " broadcast row held back \u{2014} ", " broadcast rows held back \u{2014} "];
    loop {
        let trimmed = s.trim_end();
        let Some(open) = trimmed.strip_suffix(')').and_then(|_| trimmed.rfind("(+")) else { return s };
        let inner = &trimmed[open + 2..trimmed.len() - 1];
        let digits_end = inner.bytes().take_while(|b| b.is_ascii_digit()).count();
        let rest = &inner[digits_end..];
        if digits_end == 0 || !rest.contains("fleet chat read") || !TAILS.iter().any(|p| rest.starts_with(p)) { return s; }
        s = trimmed[..open].trim_end();
    }
}

fn chars_cut(text: &str, rid: Option<&str>) -> String {
    let text = text.trim();
    let chars: Vec<char> = text.chars().collect();
    if chars.len() <= FIRST_LINE_CHARS { return text.to_string(); }
    let rid = launder(rid.unwrap_or(""));
    let suffix = if pull_id_ok(&rid) { format!(" [{}]", whole_command(&rid)) } else { " [cut]".into() };
    let room = FIRST_LINE_CHARS.saturating_sub(suffix.chars().count());
    let head = if room > 0 { chars[..room].iter().collect::<String>().trim_end().to_string() } else { String::new() };
    format!("{head}{suffix}")
}

fn join_body(text: &str) -> String {
    text.split('\n').map(|p| launder(p).trim().to_string()).filter(|p| !p.is_empty()).collect::<Vec<_>>().join(BREAK)
}

fn body_cut(settings: &Settings, text: &str, rid: Option<&str>) -> (String, bool) {
    let joined = join_body(text);
    let chars: Vec<char> = joined.chars().collect();
    let cap = knob_usize(settings, "lead_chars");
    if chars.len() <= cap { return (joined, true); }
    let rid = launder(rid.unwrap_or(""));
    let pull = if pull_id_ok(&rid) { format!(": {}", whole_command(&rid)) } else { String::new() };
    let prefix: String = chars[..cap].iter().collect();
    (format!("{} (cut, {} more chars{pull})", prefix.trim_end(), chars.len() - cap), false)
}

/// `(lead_line, shows_row_whole)` (`doorbell._headline`).
pub fn headline(settings: &Settings, line: &str, rows: &[Row]) -> (String, bool) {
    let Some(row) = rows.first() else { return (line.trim().to_string(), false) };
    let (head_len, text, rid) = (line.find("] ").map_or(0, |i| i + 2), mstr_or(row, "text", ""), mstr(row, "id"));
    let rendered = if !text.is_empty() && !truthy(row.get("react")) { scrub_cut(text, MAX_BYTES).0 } else { String::new() };
    if !rendered.is_empty() {
        for hdr in ["", PEER_HEADER, SERVICE_HEADER] {
            if let Some(rel) = line[head_len..].find(&format!(": {hdr}{rendered}")) {
                let (body, whole) = body_cut(settings, text, rid);
                return (format!("{}{body}", &line[..head_len + rel + 2 + hdr.len()]), whole);
            }
        }
    }
    (format!("{}{}", &line[..head_len], chars_cut(strip_tail(&line[head_len..]), rid)), false)
}

fn addressed(row: &Row, seat: &str, names: &[String]) -> bool {
    if let Some(dm) = row.get("dm").filter(|v| truthy(Some(v))) {
        return names_match(&py_str(dm), names.iter()) || (!seat.is_empty() && mstr(row, "room") == Some(crate::store::dm_room(seat).as_str()));
    }
    address::mentions_any(mstr_or(row, "text", ""), names) || mstr(row, "rfrom").is_some_and(|rf| names_match(rf, names.iter()))
}

fn row_kind(settings: &Settings, row: &Row, room: &str, seat: &str, names: &[String]) -> &'static str {
    if truthy(row.get("react")) { "react" }
    else if room.starts_with(DM_PREFIX) { "direct" }
    else if addressed(row, seat, names) { "addressed" }
    else if row_is_broadcast(settings, row) { "all" }
    else { "room" }
}

fn pointed(settings: &Settings, row: &Row, names: &[String]) -> bool {
    let Some(first) = row.get("addressees").and_then(Value::as_array).filter(|c| c.len() == 1).and_then(|c| c[0].as_object()) else { return false };
    !row_is_broadcast(settings, row) && ["canonical", "raw"].iter().any(|k| mstr(first, k).filter(|s| !s.is_empty()).is_some_and(|v| names_match(v, names.iter())))
}

/// Hold one wake event in `st`. Returns `false` if already held (`doorbell.record`).
pub fn record(settings: &Settings, st: &mut DoorbellState, ev: &WakeEvent, seat: &str, names: &[String], now: f64) -> bool {
    let key = format!("{}|{}|{}|{}", ev.room, ev.at[0], ev.at[1], ev.at[2]);
    if st.unrung.iter().chain(st.owed.iter()).any(|e| mstr(e, "key") == Some(key.as_str())) { return false; }
    let Some(row) = ev.rows.first() else { return false };
    let (kind, owner, (lead, whole)) = (row_kind(settings, row, &ev.room, seat, names), needs_act::owner_rail(row, settings), headline(settings, &ev.line, &ev.rows));
    let mut entry = obj(json!({
        "key": key, "room": ev.room, "at": ev.at, "kind": kind, "owner": owner,
        "id": row.get("id").cloned().unwrap_or(Value::Null), "ts": mstr_or(row, "ts", ""),
        "lead": lead, "start": ev.start, "held_at": now,
    }));
    if whole && row.get("id").is_some_and(|v| truthy(Some(v))) { entry.insert("whole".into(), json!(true)); }
    let is_fyi = !truthy(row.get("react"))
        && if pair_row(settings, row, &ev.room, names) { pair_fyi(settings, row, names) } else { !needs_act::needs_act(settings, row, names) };
    if is_fyi { entry.insert("fyi".into(), json!(true)); }
    else if kind == "addressed" && pointed(settings, row, names) { entry.insert("pointed".into(), json!(true)); }
    if hold_row(settings, row, names) { entry.insert("hold".into(), json!(true)); }
    st.unrung.push(entry);
    trim_front(&mut st.unrung, knob_usize(settings, "keep"));
    true
}

/// Does this held entry still ring a RESTING seat? The owner's rows and its leads' control rows (gen3 doorbell.py:211
/// `rest_passes`; `rest_pass` is stamped where `hold.admits` reads a seat's leads, doorbell.py:188).
pub fn rest_passes(e: &Map<String, Value>) -> bool { truthy(e.get("owner")) || truthy(e.get("rest_pass")) }

/// The entries a rest took out of a seat's state (gen3 doorbell.py:216 `rest_aside`'s `{owed, unrung}`).
#[derive(Debug, Clone, Default)]
pub struct Aside {
    pub owed: Vec<Map<String, Value>>,
    pub unrung: Vec<Map<String, Value>>,
}

impl Aside {
    /// The keys set aside: what a ring must neither offer nor step over.
    pub fn keys(&self) -> BTreeSet<String> {
        self.owed.iter().chain(self.unrung.iter()).filter_map(|e| mstr(e, "key").map(str::to_string)).collect()
    }
}

/// Under a rest: take every entry the rest holds out of `st`, so `due`, `offer` and `next_check` see only what may
/// ring (gen3 doorbell.py:216-222 `rest_aside`). -> the entries taken, for [`with_aside`] to put back in what is saved.
pub fn rest_aside(st: &mut DoorbellState) -> Aside {
    let (owed, held_owed): (Vec<_>, Vec<_>) = st.owed.drain(..).partition(rest_passes);
    let (unrung, held_unrung): (Vec<_>, Vec<_>) = st.unrung.drain(..).partition(rest_passes);
    (st.owed, st.unrung) = (owed, unrung);
    Aside { owed: held_owed, unrung: held_unrung }
}

/// `st` with the entries a rest set aside put back: what is saved, so nothing a rest held is lost when it ends (gen3
/// doorbell.py:225-232 `with_aside`).
pub fn with_aside(mut st: DoorbellState, aside: Aside) -> DoorbellState {
    st.owed.extend(aside.owed);
    st.unrung.extend(aside.unrung);
    st
}

fn entry_at(e: &Map<String, Value>) -> Option<(u64, u64, u64)> {
    let [a, b, c] = e.get("at")?.as_array()?.as_slice() else { return None };
    Some((a.as_u64()?, b.as_u64()?, c.as_u64()?))
}

fn acked_keys(store: &ChatStore, entries: &[&Map<String, Value>], seat: &str) -> BTreeSet<String> {
    let mut by_room: BTreeMap<String, Vec<&Map<String, Value>>> = BTreeMap::new();
    for &e in entries {
        if let (Some(room), Some(_)) = (mstr(e, "room"), mstr(e, "id")) { by_room.entry(room.to_string()).or_default().push(e); }
    }
    let mut out = BTreeSet::new();
    for (room, group) in by_room {
        let mut ids = delivery::recorded(store, &room, seat, &delivery::SessionKey::Every);
        // An ack row an older writer left in the room acks what `delivery._acks(row, seat)` says it does: never a
        // withdrawn one (gen3 doorbell._acked; gen3 dabfa652f2's seat-level read, delivery.rs seat_acks).
        ids.extend(ack_ids_since(store, &room, &group, seat));
        for e in group {
            if let (Some(id), Some(key)) = (mstr(e, "id"), mstr(e, "key")) {
                if ids.contains(id) { out.insert(key.to_string()); }
            }
        }
    }
    out
}

/// Legacy in-room acked row IDs for `seat` that can ack `group` (gen3 `roomindex.ack_rows`):
/// - When every entry matches the live `(dev, ino)` and sits within `SMALL_TAIL_BYTES` of EOF,
///   reads only the small tail directly without cold-indexing the room's history
///   (`tests/wait_reads_o_change.rs`).
/// - Otherwise (stale pre-rotation `(dev, ino)`, missing/out-of-range start, or large tail),
///   queries the bounded incremental room span index (O(delta) reads, zero `rows::read_checked` /
///   `Vec<Row>` clones even when the room exceeds `chat.rows_hold_bytes`).
fn ack_ids_since(store: &ChatStore, room: &str, group: &[&Map<String, Value>], seat: &str) -> BTreeSet<String> {
    use std::io::{Read, Seek, SeekFrom};
    const SMALL_TAIL_BYTES: u64 = 64 * 1024;
    let path = store.room_path(room);
    let meta = fs::metadata(&path).ok();
    let matched_from = meta.as_ref().and_then(|meta| {
        let mut min_start: Option<u64> = None;
        for e in group {
            let (Some((dev, ino, _)), Some(start)) = (entry_at(e), mu64(e, "start")) else { return None };
            if (dev, ino) != (meta.dev(), meta.ino()) || start > meta.size() { return None; }
            min_start = Some(min_start.map_or(start, |f| f.min(start)));
        }
        min_start
    });
    if let (Some(meta), Some(from)) = (meta.as_ref(), matched_from) {
        if meta.size().saturating_sub(from) <= SMALL_TAIL_BYTES {
            let mut data = Vec::new();
            // fail-open-allow: a tail read that fails or sees rotation falls through to the indexed path below.
            let read = fleetd_infra::fs::open_no_follow(&path, fs::OpenOptions::new().read(true), false).and_then(|mut fh| {
                if fh.metadata().map(|m| (m.dev(), m.ino())).ok() != Some((meta.dev(), meta.ino())) {
                    return Err(std::io::Error::other("the room moved under the read"));
                }
                fh.seek(SeekFrom::Start(from))?;
                fh.take(SMALL_TAIL_BYTES.saturating_add(1)).read_to_end(&mut data)
            });
            if read.is_ok() && (data.len() as u64) <= SMALL_TAIL_BYTES {
                let mut out = BTreeSet::new();
                for row in &crate::rows::parse(&data).rows {
                    out.extend(delivery::acks_of(row, seat, &delivery::SessionKey::Every));
                }
                return out;
            }
        }
    }
    let from = matched_from.unwrap_or(0);
    crate::span_index::ack_ids_for_seat_from_path(&path, seat, from).unwrap_or_default()
}

fn file_stat(store: &ChatStore, room: &str) -> (Option<(u64, u64)>, Option<u64>, bool) {
    match fs::metadata(store.room_path(room)) {
        Ok(st) => (Some((st.dev(), st.ino())), Some(st.size()), false),
        Err(e) if e.kind() == ErrorKind::NotFound => (None, None, true),
        Err(_) => (None, None, false),
    }
}

fn released(wake: Option<&Map<String, Value>>, e: &Map<String, Value>, at: (u64, u64, u64), size: Option<u64>) -> bool {
    let (Some(wake), Some(start)) = (wake, mu64(e, "start")) else { return false };
    let Some(off) = mu64(wake, "off") else { return false };
    if !same_dev_ino(wake, at.0, at.1) || off < at.2 || size.is_some_and(|s| off > s) { return false; }
    !wake.get("held").and_then(Value::as_array).is_some_and(|arr| {
        arr.iter().filter_map(Value::as_str).filter_map(cursor::occurrence_parts)
            .any(|p| p.0 == at.0 && p.1 == at.1 && start <= p.2 && p.2 < at.2)
    })
}

fn find_moved(store: &ChatStore, room: &str, row_id: &str, past: u64) -> std::io::Result<Option<(u64, u64, u64, u64)>> {
    crate::span_index::find_terminated_id_from_path(&store.room_path(room), row_id, past)
}

fn reanchor_entry(
    store: &ChatStore,
    room: &str,
    key: String,
    e: &mut Map<String, Value>,
    past: u64,
    f_id: Option<(u64, u64)>,
    moved: &mut BTreeMap<String, String>,
) -> Option<(u64, u64, u64)> {
    let rid = mstr(e, "id")?.to_string();
    let (dev, ino, start, end) = find_moved(store, room, &rid, past).ok()??;
    if f_id != Some((dev, ino)) { return None; }
    let new_key = format!("{room}|{dev}|{ino}|{end}");
    moved.insert(key, new_key.clone());
    e.insert("key".into(), json!(new_key));
    e.insert("at".into(), json!([dev, ino, end]));
    e.insert("start".into(), json!(start));
    Some((dev, ino, end))
}

fn cursor_obj(store: &ChatStore, room: &str, seat: &str, session: Option<&str>, wake: bool) -> Option<Map<String, Value>> {
    cursor::checked(store, room, seat, session, wake).0.and_then(|v| v.as_object().cloned())
}

/// Drop acked, cursor-crossed, or restored-orphaned entries, and remap rotated rows (`doorbell.forget_read`).
/// Returns `true` when any row's offset/key changed.
pub fn forget_read(store: &ChatStore, settings: &Settings, st: &mut DoorbellState, seat: &str, session: Option<&str>, now: f64) -> bool {
    let acked = {
        let combined: Vec<&Map<String, Value>> = st.owed.iter().chain(st.unrung.iter()).collect();
        acked_keys(store, &combined, seat)
    };
    type CursorPair = (Option<Map<String, Value>>, Option<Map<String, Value>>);
    type FileStat = (Option<(u64, u64)>, Option<u64>, bool);
    let (mut cursors, mut files): (BTreeMap<String, CursorPair>, BTreeMap<String, FileStat>) = (BTreeMap::new(), BTreeMap::new());
    let (mut orphaned, mut moved, sentinel) = (Vec::new(), BTreeMap::new(), store.restored_sentinel().exists());
    let mut check = |e: &mut Map<String, Value>| -> bool {
        let key = mstr_or(e, "key", "").to_string();
        if acked.contains(&key) { return false; }
        let room = mstr_or(e, "room", "").to_string();
        let (f_id, size, absent) = *files.entry(room.clone()).or_insert_with(|| file_stat(store, &room));
        if absent && sentinel { orphaned.push(e.clone()); return false; }
        let (cur, wake) = cursors.entry(room.clone()).or_insert_with(|| {
            (cursor_obj(store, &room, seat, session, false), cursor_obj(store, &room, seat, session, true))
        });
        let Some(at) = entry_at(e) else { return false };
        let Some(cur_obj) = cur.as_ref() else {
            if f_id.is_some() && f_id != Some((at.0, at.1)) {
                let _ = reanchor_entry(store, &room, key, e, 0, f_id, &mut moved);
            }
            return true;
        };
        let cur_size = if f_id == Some((at.0, at.1)) { size } else { None };
        if same_dev_ino(cur_obj, at.0, at.1) {
            let crossed = mu64(cur_obj, "off").is_some_and(|off| off >= at.2 && cur_size.is_none_or(|s| off <= s));
            if crossed || released(wake.as_ref(), e, at, cur_size) { return false; }
            if f_id.is_some() && f_id != Some((at.0, at.1)) {
                if let Some(new_at) = reanchor_entry(store, &room, key, e, 0, f_id, &mut moved) {
                    return !released(wake.as_ref(), e, new_at, size);
                }
            }
            return true;
        }
        if f_id.is_none() || f_id == Some((at.0, at.1)) { return true; }
        let (Some(rid), Some(cur_off)) = (mstr(e, "id").map(str::to_string), mu64(cur_obj, "off")) else { return false };
        if f_id.map(|(d, i)| (Some(d), Some(i))) != Some((mu64(cur_obj, "dev"), mu64(cur_obj, "ino"))) { return false; }
        let Ok(found) = find_moved(store, &room, &rid, cur_off) else { return true }; // a doubt keeps the row
        let Some((dev, ino, start, end)) = found.filter(|&(d, i, _, _)| f_id == Some((d, i))) else { return false };
        let new_key = format!("{room}|{dev}|{ino}|{end}");
        moved.insert(key, new_key.clone());
        e.insert("key".into(), json!(new_key));
        e.insert("at".into(), json!([dev, ino, end]));
        e.insert("start".into(), json!(start));
        !released(wake.as_ref(), e, (dev, ino, end), size)
    };
    st.owed.retain_mut(|e| check(e));
    st.unrung.retain_mut(|e| check(e));
    if !moved.is_empty() { remap_offer_keys(&mut st.offers, &moved); }
    if !orphaned.is_empty() {
        for e in orphaned {
            st.orphaned.push(obj(json!({
                "t": now, "id": e.get("id").cloned().unwrap_or(Value::Null),
                "room": e.get("room").cloned().unwrap_or(Value::Null),
                "key": e.get("key").cloned().unwrap_or(Value::Null), "orphaned": "no live room on this host",
            })));
        }
        trim_front(&mut st.orphaned, knob_usize(settings, "keep"));
    }
    if st.unrung.is_empty() { st.since = None; }
    !moved.is_empty()
}

fn recent(rings: &[f64], now: f64) -> Vec<f64> {
    rings.iter().copied().filter(|&t| { let d = now - t; d > -HOUR_S && d < HOUR_S }).collect()
}
fn unshown(owed: &[Map<String, Value>]) -> Vec<&Map<String, Value>> { owed.iter().filter(|e| !truthy(e.get("shown"))).collect() }
fn waking(unrung: &[Map<String, Value>]) -> Vec<&Map<String, Value>> { unrung.iter().filter(|e| !truthy(e.get("hold"))).collect() }

fn ripe_at(settings: &Settings, st: &DoorbellState, e: &Map<String, Value>, now: f64) -> Option<f64> {
    if !truthy(e.get("fyi")) { return None; }
    let at = crate::readop::parse_ts_epoch(mstr(e, "ts")?)? as f64;
    let skew = settings.int("chat.wake_future_skew_s") as f64;
    if at - now > skew { return None; }
    let ripe = at + settings.int("chat.wake_coalesce_s") as f64;
    if let Some(&last) = st.fyi_rung.get(mstr_or(e, "room", "")) {
        if !last.is_finite() || last > now + skew { return None; }
        return Some(ripe.max(last + settings.int("chat.pair_fyi_wake_window_s") as f64));
    }
    Some(ripe)
}

fn young(settings: &Settings, st: &DoorbellState, e: &Map<String, Value>, now: f64) -> bool {
    ripe_at(settings, st, e, now).is_some_and(|r| now < r)
}

fn debounce_since(settings: &Settings, st: &DoorbellState, now: f64) -> Option<f64> {
    let (w, since, mut min_ripe) = (waking(&st.unrung), st.since?, None::<f64>);
    for e in w {
        let Some(r) = ripe_at(settings, st, e, now) else { return Some(since) };
        min_ripe = Some(min_ripe.map_or(r, |m| m.min(r)));
    }
    Some(since.max(min_ripe.unwrap_or(since)))
}

fn held_at(st: &DoorbellState, e: &Map<String, Value>, now: f64) -> f64 { num_val(e.get("held_at")).or(st.since).unwrap_or(now) }

fn urgent_reason(settings: &Settings, w: &[&Map<String, Value>]) -> Option<&'static str> {
    if w.iter().any(|e| truthy(e.get("owner"))) { Some("owner") }
    else if w.iter().any(|e| mstr(e, "kind") == Some("direct")) { Some("direct") }
    else if knob_flag(settings, "pointed_rings_now") && w.iter().any(|e| truthy(e.get("pointed"))) { Some("pointed") }
    else { None }
}

/// Does a row held now ring immediately (`doorbell.at_once`)?
pub fn at_once(settings: &Settings, st: &DoorbellState) -> bool { urgent_reason(settings, &waking(&st.unrung)).is_some() }

/// Why a ring is owed now, or `None` (`doorbell.due`).
pub fn due(settings: &Settings, st: &DoorbellState, now: f64, catch_up: bool, busy: bool) -> Option<&'static str> {
    let w = waking(&st.unrung);
    if busy {
        let window = knob_f64(settings, "busy_hook_s");
        return w.iter().any(|e| now - held_at(st, e, now) >= window).then_some("hook-missed");
    }
    if let Some(why) = urgent_reason(settings, &w) { return Some(why); }
    if catch_up && w.iter().any(|e| !young(settings, st, e, now)) { return Some("catch-up"); }
    if recent(&st.rings, now).len() >= knob_usize(settings, "rings_per_h") { return None; }
    if !w.is_empty() { return (now - debounce_since(settings, st, now)? >= knob_f64(settings, "debounce_s")).then_some("debounce"); }
    if !unshown(&st.owed).is_empty() { return (now - st.last? >= knob_f64(settings, "backstop_s")).then_some("backstop"); }
    None
}

/// When `due` can next change with no new row (`doorbell.next_check`).
pub fn next_check(settings: &Settings, st: &DoorbellState, now: f64, busy: bool) -> Option<f64> {
    let w = waking(&st.unrung);
    if busy { return Some(w.iter().map(|e| held_at(st, e, now)).reduce(f64::min)? + knob_f64(settings, "busy_hook_s")); }
    if urgent_reason(settings, &w).is_some() { return Some(now); }
    let mut at = if !w.is_empty() {
        debounce_since(settings, st, now).unwrap_or(now) + knob_f64(settings, "debounce_s")
    } else if !unshown(&st.owed).is_empty() {
        st.last? + knob_f64(settings, "backstop_s")
    } else { return None };
    let mut rec = recent(&st.rings, now);
    rec.sort_by(|a, b| a.total_cmp(b));
    let cap = knob_usize(settings, "rings_per_h");
    if cap > 0 && rec.len() >= cap { at = at.max(rec[rec.len() - cap] + HOUR_S); }
    Some(at)
}

fn actionable(e: &Map<String, Value>) -> bool { truthy(e.get("owner")) || matches!(mstr(e, "kind"), Some("direct" | "addressed")) }

fn author_of_lead(lead: &str) -> Option<&str> {
    let rest = lead.strip_prefix("[fleet chat")?;
    let tail = &rest[rest.find("] ")? + 2..];
    let name = &tail[..tail.find(':')?];
    (!name.is_empty() && name.chars().count() <= NAME_CHARS && !name.chars().any(char::is_whitespace)).then_some(name)
}

fn class_rank(kind: &str) -> u8 { match kind { "direct" => 0, "addressed" => 1, "all" => 2, "react" => 3, _ => 4 } }

fn entry_rank(e: &Map<String, Value>) -> (u8, u8, bool, u8, bool) {
    let cls = class_rank(mstr_or(e, "kind", "room"));
    let mach = author_of_lead(mstr_or(e, "lead", "")).is_some_and(is_machine);
    (u8::from(!truthy(e.get("owner"))), cls.min(3), mach, cls, !truthy(e.get("pointed")))
}

fn pick_lead_index(st: &DoorbellState) -> Option<(bool, usize)> {
    // Returns (is_unrung, index) matching doorbell._lead pool priority.
    type RowPred = fn(&Map<String, Value>) -> bool;
    let pools: [(bool, RowPred); 5] = [
        (true, actionable), (false, |e| !truthy(e.get("shown")) && actionable(e)),
        (true, |_| true), (false, |e| !truthy(e.get("shown"))), (false, |_| true),
    ];
    for (is_u, pred) in pools {
        let bucket = if is_u { &st.unrung } else { &st.owed };
        let indices: Vec<(bool, usize)> = (0..bucket.len()).filter(|&i| pred(&bucket[i])).map(|i| (is_u, i)).collect();
        if !indices.is_empty() {
            let ranked: Vec<_> = indices.into_iter().enumerate().filter_map(|(pos, (u, idx))| {
                let e = entry_at_idx(st, u, idx);
                mstr(e, "lead").map(|_| (entry_rank(e), mstr_or(e, "ts", ""), pos, (u, idx)))
            }).collect();
            let best = ranked.iter().map(|r| r.0).min()?;
            return ranked.into_iter().filter(|r| r.0 == best).max_by(|a, b| a.1.cmp(b.1).then_with(|| a.2.cmp(&b.2))).map(|r| r.3);
        }
    }
    None
}

fn pull_start(store: &ChatStore, room: &str, ids: &BTreeSet<String>) -> Option<String> {
    if ids.is_empty() { return None; }
    if let Ok(Some(ans)) = crate::span_index::pull_start_for_ids_path(&store.room_path(room), ids) {
        return ans;
    }
    let checked = read_checked(store, room);
    let k = checked.rows.iter().position(|r| mstr(r, "id").is_some_and(|id| ids.contains(id)))?;
    if k > 0 {
        if let Some(prev) = mstr(&checked.rows[k - 1], "id").filter(|p| delivery::row_id_ok(p)) { return Some(format!("--after {prev}")); }
    }
    Some(format!("--since {k}"))
}

fn room_pulls(store: &ChatStore, settings: &Settings, unread: &[&Map<String, Value>], seat: &str) -> String {
    let mut by_room: BTreeMap<String, Vec<&Map<String, Value>>> = BTreeMap::new();
    for e in unread { by_room.entry(mstr_or(e, "room", "").to_string()).or_default().push(*e); }
    let mut order: Vec<String> = by_room.keys().cloned().collect();
    order.sort_by(|a, b| (!a.starts_with(DM_PREFIX)).cmp(&(!b.starts_with(DM_PREFIX))).then_with(|| by_room[b].len().cmp(&by_room[a].len())).then_with(|| a.cmp(b)));
    let shown = knob_usize(settings, "pull_rooms");
    let mut out: Vec<String> = order.iter().take(shown).map(|room| {
        let group = &by_room[room];
        let where_ = if room.starts_with(DM_PREFIX) { format!("--dm --seat {seat}") } else { format!("--room {room}") };
        let ids: BTreeSet<String> = group.iter().filter_map(|e| mstr(e, "id").filter(|s| !s.is_empty()).map(str::to_string)).collect();
        match pull_start(store, room, &ids) {
            Some(start) => format!("fleet chat read {where_} {start}"),
            None => format!("fleet chat read {where_} --limit {}", group.len()),
        }
    }).collect();
    if order.len() > shown { out.push(format!("and {} more rooms", order.len() - shown)); }
    out.join("; ")
}

fn pulls(store: &ChatStore, settings: &Settings, unread: &[&Map<String, Value>], seat: &str, lead_key: Option<&str>) -> String {
    let mut asked: Vec<(usize, &Map<String, Value>)> = unread.iter().enumerate().filter(|(_, e)| actionable(e)).map(|(i, e)| (i, *e)).collect();
    if asked.is_empty() { return room_pulls(store, settings, unread, seat); }
    asked.sort_by(|(i1, e1), (i2, e2)| {
        let (is_l1, is_l2) = (lead_key.is_some() && mstr(e1, "key") == lead_key, lead_key.is_some() && mstr(e2, "key") == lead_key);
        is_l2.cmp(&is_l1).then_with(|| mstr_or(e2, "ts", "").cmp(mstr_or(e1, "ts", ""))).then_with(|| i2.cmp(i1))
    });
    let named: Vec<usize> = asked.iter().enumerate().filter(|(_, (_, e))| mstr(e, "id").is_some_and(pull_id_ok))
        .take(knob_usize(settings, "pull_ids")).map(|(pos, _)| pos).collect();
    let named_set: BTreeSet<usize> = named.iter().copied().collect();
    let rest: Vec<&Map<String, Value>> = asked.iter().enumerate().filter(|(pos, _)| !named_set.contains(pos)).map(|(_, (_, e))| *e).collect();
    let mut out = if !named.is_empty() {
        let ids: Vec<&str> = named.iter().filter_map(|&pos| mstr(asked[pos].1, "id")).collect();
        format!("fleet chat read --id {}", ids.join(","))
    } else { room_pulls(store, settings, &rest, seat) };
    if !named.is_empty() && !rest.is_empty() { out.push_str(&format!("; and {} older: {}", rest.len(), room_pulls(store, settings, &rest, seat))); }
    let idle = unread.len().saturating_sub(asked.len());
    if idle > 0 { out.push_str(&format!(" \u{00b7} {idle} not addressed: read when idle")); }
    out
}

/// Format the one-clause ring line with full-text pointer (`doorbell.ring_line`).
pub fn ring_line(store: &ChatStore, settings: &Settings, st: &DoorbellState, seat: &str) -> String {
    let unread: Vec<&Map<String, Value>> = st.owed.iter().chain(st.unrung.iter()).collect();
    let first = pick_lead_index(st).map(|(is_u, idx)| entry_at_idx(st, is_u, idx));
    let lead_s = first.and_then(|e| mstr(e, "lead")).map(str::to_string)
        .unwrap_or_else(|| format!("[fleet chat \u{2192} {seat}] doorbell: the lead row could not be rendered"));
    let pull_clause = pulls(store, settings, &unread, seat, first.and_then(|e| mstr(e, "key")));
    format!("{lead_s} (+{} waiting \u{2014} {pull_clause} \u{00b7} {} new; all: {FULL_TEXT_ID})", unread.len().saturating_sub(1), st.unrung.len())
}

/// Deterministic ring offer id (`doorbell.ring_id`).
pub fn ring_id(keys: &[String], why: &str, last: Option<f64>, session: Option<&str>) -> String {
    let mut sorted = keys.to_vec();
    sorted.sort();
    let mut parts = vec![json!(sorted), json!(why), json!(last)];
    if let Some(s) = session { parts.push(json!(s)); }
    crypto::sha256_hex(&serde_json::to_vec(&parts).unwrap_or_default())[..24].to_string()
}

/// Build and record a ring offer on `st` (`doorbell.offer`).
pub fn offer(store: &ChatStore, settings: &Settings, st: &mut DoorbellState, seat: &str, why: &str, session: Option<&str>) -> (String, String) {
    let all_keys: Vec<String> = st.owed.iter().chain(st.unrung.iter()).filter_map(|e| mstr(e, "key").map(str::to_string)).collect();
    let (rid, line) = (ring_id(&all_keys, why, st.last, session), ring_line(store, settings, st, seat));
    let unrung_keys: Vec<Value> = st.unrung.iter().filter_map(|e| e.get("key").cloned()).collect();
    let mut rec = obj(json!({"keys": unrung_keys, "why": why}));
    if let (Some(sess), Some((is_u, idx))) = (session.filter(|s| !s.is_empty()), pick_lead_index(st)) {
        let first = entry_at_idx(st, is_u, idx);
        if truthy(first.get("whole")) && mstr_or(first, "lead", "").encode_utf16().count() <= knob_usize(settings, "event_whole_chars") {
            rec.insert("shown".into(), json!({
                "room": first.get("room").cloned().unwrap_or(Value::Null),
                "id": first.get("id").cloned().unwrap_or(Value::Null), "session": sess,
            }));
        }
    }
    st.offers.retain(|(k, _)| k != &rid);
    st.offers.push((rid.clone(), rec));
    trim_front(&mut st.offers, knob_usize(settings, "offers_kept"));
    (rid, line)
}

/// Narrow offer `rid` to the rows its ring carries. gen3's one-line ring announces every unrung row; a gen5 one-shot ring
/// carries at most `chat.wait_max_rows` (and none a rest set aside), so `rung` must move only those, and the rest stay
/// unrung for the next wait.
pub fn narrow_offer(st: &mut DoorbellState, rid: &str, carried: &BTreeSet<String>) {
    if let Some((_, rec)) = st.offers.iter_mut().find(|(k, _)| k == rid) {
        if let Some(keys) = rec.get_mut("keys").and_then(Value::as_array_mut) {
            keys.retain(|k| k.as_str().is_some_and(|k| carried.contains(k)));
        }
    }
}

/// Confirm the client printed offer `rid`: moves only the offered keys once (`doorbell.rung`).
pub fn rung(settings: &Settings, st: &mut DoorbellState, rid: &str, now: f64) -> bool {
    let Some(pos) = st.offers.iter().position(|(k, _)| k == rid) else { return false };
    let (_, got) = st.offers.remove(pos);
    if !UNCOUNTED.contains(&mstr_or(&got, "why", "")) {
        let mut r = recent(&st.rings, now);
        r.push(now);
        st.rings = r;
    }
    st.last = Some(now);
    if let Some((is_u, idx)) = pick_lead_index(st) {
        (if is_u { &mut st.unrung[idx] } else { &mut st.owed[idx] }).insert("shown".into(), json!(true));
    }
    let keys: BTreeSet<String> = got.get("keys").and_then(Value::as_array)
        .map(|a| a.iter().filter_map(Value::as_str).map(str::to_string).collect()).unwrap_or_default();
    let window = settings.int("chat.pair_fyi_wake_window_s") as f64;
    st.fyi_rung.retain(|_, &mut t| now - t < window);
    for e in &st.unrung {
        if mstr(e, "key").is_some_and(|k| keys.contains(k)) && truthy(e.get("fyi")) {
            if let Some(room) = mstr(e, "room") { st.fyi_rung.insert(room.to_string(), now); }
        }
    }
    let (moved, remaining): (Vec<_>, Vec<_>) = st.unrung.drain(..).partition(|e| mstr(e, "key").is_some_and(|k| keys.contains(k)));
    st.owed.extend(moved);
    trim_front(&mut st.owed, knob_usize(settings, "keep"));
    st.unrung = remaining;
    if st.unrung.is_empty() { st.since = None; }
    true
}

/// Replace any queued/owed doorbell headline for `row_id` in `room` with the tombstone headline and
/// remap offsets/keys shifted by rewriting the room log (`doorbell.redact_room`).
#[allow(clippy::too_many_arguments)]
pub fn redact_room(
    store: &ChatStore, settings: &Settings, room: &str, row_id: &str, tomb_row: &Row,
    tomb_line: &str, old_ident: (u64, u64), start_map: impl Fn(u64) -> u64, end_map: impl Fn(u64) -> u64,
) {
    let dir = state_dir(store);
    let Ok(entries) = fs::read_dir(&dir) else { return };
    let (new_dev, new_ino) = file_stat(store, room).0.unwrap_or(old_ident);
    let (new_lead, new_whole) = headline(settings, tomb_line, std::slice::from_ref(tomb_row));
    for item in entries.flatten() {
        let fname = item.file_name().to_string_lossy().into_owned();
        let Some(skey) = fname.strip_suffix(".json").filter(|_| !fname.starts_with('.')) else { continue };
        let Ok(_lock) = store.named_lock(&format!("seat.{skey}.lock")) else { continue };
        let path = dir.join(&fname);
        let Ok(bytes) = read_regular(&path) else { continue };
        let Ok(raw) = serde_json::from_slice::<Value>(&bytes) else { continue };
        if !raw.is_object() { continue; }
        let mut st = parse_state(Some(&raw));
        let (mut changed, mut key_map) = (false, BTreeMap::new());
        for bucket in [&mut st.unrung, &mut st.owed] {
            for e in bucket.iter_mut().filter(|e| mstr(e, "room") == Some(room)) {
                let old_key = mstr_or(e, "key", "").to_string();
                if let Some((_, _, end_off)) = entry_at(e).filter(|&(d, i, _)| (d, i) == old_ident) {
                    let new_end = end_map(end_off);
                    let new_key = format!("{room}|{new_dev}|{new_ino}|{new_end}");
                    e.insert("at".into(), json!([new_dev, new_ino, new_end]));
                    if let Some(ns) = mu64(e, "start").map(&start_map) { e.insert("start".into(), json!(ns)); }
                    e.insert("key".into(), json!(new_key));
                    key_map.insert(old_key, new_key);
                    changed = true;
                }
                if mstr(e, "id") == Some(row_id) {
                    e.insert("lead".into(), json!(new_lead));
                    if new_whole && e.get("id").is_some_and(|v| truthy(Some(v))) { e.insert("whole".into(), json!(true)); } else { e.remove("whole"); }
                    changed = true;
                }
            }
        }
        if !key_map.is_empty() {
            remap_offer_keys(&mut st.offers, &key_map);
            for orph in &mut st.orphaned {
                if let Some(nk) = mstr(orph, "key").and_then(|s| key_map.get(s)).cloned() { orph.insert("key".into(), json!(nk)); }
            }
        }
        if changed {
            if let Ok(mut out) = serde_json::to_vec(&to_value(&st)) {
                out.push(b'\n');
                let _ = replace_atomic(&path, &out, ReplaceOptions { mode: 0o600 });
            }
        }
    }
}

/// Summary stats for a seat's doorbell state (`wake.stats_of`).
pub fn stats_of(store: &ChatStore, seat: &str) -> Result<Value> {
    let st = load(store, seat)?;
    Ok(json!({"unrung": st.unrung.len(), "owed": st.owed.len(), "offers": st.offers.len(), "last": st.last}))
}
