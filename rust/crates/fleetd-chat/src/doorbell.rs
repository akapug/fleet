//! Persisted per-seat state at `<global>/.state/beacon-doorbell/<seat_key>.json` keeps unread rows
//! across restarts, debounces non-urgent traffic under an hourly cap, offers deterministic ring
//! ids before answering, and moves only the offered keys once on `rung`.

use crate::address;
use crate::cursor;
use crate::deliverable::{hold_row, pair_fyi, pair_row};
use crate::delivery;
use crate::error::{ChatError, Result};
use crate::names::{names_match, one_line, owner_header, backed_header, scrub_cut, OWNER_HEADER, PEER_HEADER, PHONE_MARK, SERVICE_HEADER, UNPROVEN_HEADER};
use crate::needs_act;
use crate::render::{launder, py_str, truthy, whole_command, Row};
use crate::rows::read_checked_render;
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
/// Seconds a running turn's tool-boundary hook has to hand a held row to its seat before the waiter rings anyway.
pub const BUSY_HOOK_S: f64 = 300.0;
/// How long a row that only tells ([`crate::look::only_tells`]) waits for a ring to ride along with: the watch's own end wakes the seat, and its hooks or its next watch bring the row.
pub(crate) const TELLS_S: f64 = 1800.0;
/// Characters of a lead row's body a doorbell ring carries whole on its one line.
const LEAD_CHARS: usize = 1200;
/// Seconds a quiet row or standing-room FYI waits before ringing an idle seat's beacon.
pub const PAIR_FYI_WAKE_WINDOW_S: f64 = 600.0;
pub const FIRST_LINE_CHARS: usize = 160;
pub const NAME_CHARS: usize = 80;
pub const FULL_TEXT_ID: &str = "fleet store get hook:doorbell";
const UNCOUNTED: [&str; 5] = ["owner", "direct", "pointed", "catch-up", "hook-missed"];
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
    /// Ordered `(ring_id, offer_obj)` so trimming to `OFFERS_KEPT` drops the oldest.
    pub offers: Vec<(String, Map<String, Value>)>,
    pub fyi_rung: BTreeMap<String, f64>,
}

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
    address::broadcast(fleetd_infra::chat_lead::heard(row).unwrap_or_default(), settings.flag("wake.broadcast_lead_only"), needs_act::owner_message(row, settings))
}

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

// A look can be repeated from the journal until chat.rung advances the wake cursor. Keep its
// working copy beside the cursor, never in the periodic positions snapshot. The old file is
// still the authority for confirmed rows, including when stepping back to an older front.
fn draft_path(store: &ChatStore, seat: &str) -> PathBuf {
    store.state_path("doorbell", &format!("{}.json", seat_key(seat)))
}

fn base_stamp(path: &std::path::Path) -> std::io::Result<crate::statkey::Stamp> {
    match fs::symlink_metadata(path) {
        Ok(meta) if meta.is_file() => Ok(crate::statkey::stamp_of(&meta)),
        Ok(_) => Err(std::io::Error::other("not a regular doorbell file")),
        Err(e) if e.kind() == ErrorKind::NotFound => Ok(crate::statkey::ABSENT),
        Err(e) => Err(e),
    }
}

type Cached = (DoorbellState, Option<crate::statkey::Stamp>);
fn doorbell_cache() -> &'static crate::statkey::StatCache<Cached> {
    static CACHE: OnceLock<crate::statkey::StatCache<Cached>> = OnceLock::new();
    CACHE.get_or_init(crate::statkey::StatCache::new)
}

pub fn load(store: &ChatStore, seat: &str) -> Result<DoorbellState> {
    Ok(load_for_update(store, seat).unwrap_or_default().0)
}

/// Missing is a valid empty base. An unreadable base can still hold owed rows: never
/// persist a fresh state over it. The seat lock spans this read and the matching save.
pub(crate) fn load_for_update(store: &ChatStore, seat: &str) -> Result<(DoorbellState, crate::statkey::Stamp)> {
    let path = state_path(store, seat);
    let base = base_stamp(&path)?;
    let draft = draft_path(store, seat);
    if let Ok(stamp) = base_stamp(&draft) {
        if stamp != crate::statkey::ABSENT {
            if let Ok((held, Some(from))) = read_state(draft, stamp) {
                // A confirmation, redaction or an older front can have replaced the base.
                if from == base { return Ok((held, base)); }
            }
        }
    }
    let st = if base == crate::statkey::ABSENT { DoorbellState::default() } else { read_state(path, base)?.0 };
    Ok((st, base))
}

fn read_state(path: PathBuf, stamp: crate::statkey::Stamp) -> Result<Cached> {
    let settled = crate::statkey::is_settled(stamp);
    if let Some(hit) = doorbell_cache().get(&path, stamp, settled) { return Ok(hit); }
    let val: Value = serde_json::from_slice(&read_regular(&path)?)?;
    if !val.is_object() { return Err(ChatError::UnknownStorage("invalid doorbell state".into())); }
    let base = val.get("base").and_then(|s| serde_json::from_value(s.clone()).ok());
    let parsed = (parse_state(Some(&val)), base);
    if settled { doorbell_cache().put_settled(path, stamp, parsed.clone()); }
    Ok(parsed)
}

/// A draft never displaces a durable bell. Losing it leaves the wake cursor behind.
pub(crate) fn save_look(store: &ChatStore, seat: &str, st: &DoorbellState, stamp: crate::statkey::Stamp) -> Result<()> {
    let dir = store.state_family_dir("doorbell");
    fleetd_infra::fs::create_private_dirs(&dir)?;
    let mut draft = to_value(st);
    draft["base"] = json!(stamp);
    let path = draft_path(store, seat);
    let bytes = serde_json::to_vec(&draft)?;
    let ino = fleetd_infra::fs::replace_unsynced_ino(&path, &bytes, ReplaceOptions { mode: 0o600 })
        .map_err(|e| ChatError::UnknownStorage(format!("doorbell draft failed: {e}")))?;
    doorbell_cache().put_written(&path, (st.clone(), Some(stamp)), ino, bytes.len() as u64);
    Ok(())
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
    doorbell_cache().put_written(&path, (st.clone(), None), ino, bytes.len() as u64);
    // Even if stopped before this cleanup the new inode invalidates the previous draft.
    let _ = fs::remove_file(draft_path(store, seat));
    Ok(())
}

fn pull_id_ok(rid: &str) -> bool {
    (1..=64).contains(&rid.len()) && rid.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
}

pub(crate) fn strip_tail(mut s: &str) -> &str {
    const TAILS: [&str; 4] = [
        " waiting \u{2014} ",
        " waiting; scan incomplete \u{2014} ",
        " broadcast row held back \u{2014} ",
        " broadcast rows held back \u{2014} ",
    ];
    loop {
        let trimmed = s.trim_end();
        if !trimmed.ends_with(')') { return s; }
        let matched = ["(+", "(at least "].into_iter().filter_map(|prefix| {
            let open = trimmed.rfind(prefix)?;
            let inner = &trimmed[open + prefix.len()..trimmed.len() - 1];
            let digits_end = inner.bytes().take_while(|b| b.is_ascii_digit()).count();
            let rest = &inner[digits_end..];
            (digits_end > 0 && rest.contains("fleet chat read") && TAILS.iter().any(|p| rest.starts_with(p))).then_some(open)
        }).max();
        let Some(open) = matched else { return s };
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

fn body_cut(text: &str, rid: Option<&str>, byte_cap: Option<usize>) -> (String, bool) {
    let joined = one_line(text);
    if let Some(cap) = byte_cap {
        if joined.len() <= cap { return (joined, true); }
        let mut end = cap;
        while end > 0 && !joined.is_char_boundary(end) { end -= 1; }
        let rest_chars = joined[end..].chars().count();
        let rid = launder(rid.unwrap_or(""));
        let pull = if pull_id_ok(&rid) { format!(": {}", whole_command(&rid)) } else { String::new() };
        return (format!("{} (cut, {rest_chars} more chars{pull})", joined[..end].trim_end()), false);
    }
    let chars: Vec<char> = joined.chars().collect();
    if chars.len() <= LEAD_CHARS { return (joined, true); }
    let rid = launder(rid.unwrap_or(""));
    let pull = if pull_id_ok(&rid) { format!(": {}", whole_command(&rid)) } else { String::new() };
    let prefix: String = chars[..LEAD_CHARS].iter().collect();
    (format!("{} (cut, {} more chars{pull})", prefix.trim_end(), chars.len() - LEAD_CHARS), false)
}

fn headline_sources<'a>(after: &str, text: &'a str) -> Vec<std::borrow::Cow<'a, str>> {
    let mut sources = vec![std::borrow::Cow::Borrowed(text)];
    if let Some((lead, _)) = after.split_once(", named past the cut: ") {
        if lead.starts_with('@') && !lead.chars().any(char::is_whitespace) {
            sources.push(std::borrow::Cow::Owned(format!("{lead}, named past the cut: {text}")));
        }
    }
    sources
}

/// `(lead_line, shows_row_whole)` (`doorbell._headline`).
pub fn headline(settings: &Settings, line: &str, rows: &[Row]) -> (String, bool) {
    let Some(row) = rows.first() else { return (line.trim().to_string(), false) };
    let (head_len, text, rid) = (line.find("] ").map_or(0, |i| i + 2), mstr_or(row, "text", ""), mstr(row, "id"));
    if !text.is_empty() && !truthy(row.get("react")) {
        let his = line[head_len..].find(OWNER_HEADER).map_or("", |at| owner_header(&line[head_len + at..]));
        if !his.is_empty() {
            let cap = crate::wake::owner_row_bytes(settings);
            let marker = format!(": {his}");
            if let Some(rel) = line[head_len..].find(&marker) {
                let after = &line[head_len + rel + marker.len()..];
                for source in headline_sources(after, text) {
                    let (rendered, rendered_cut) = (scrub_cut(&source, cap).0, crate::names::row_text(&source, rid, cap));
                    if !rendered.is_empty() && (after.starts_with(rendered.as_str()) || after.starts_with(rendered_cut.as_str())) {
                        let (body, whole) = body_cut(&source, rid, Some(cap));
                        return (format!("{}{body}{}", &line[..head_len + rel + marker.len()], crate::render::shared_note(row)), whole);
                    }
                }
            }
        }
        let quoting = line[head_len..].split_once(": ").map_or("", |(_, after)| backed_header(after));
        let phone = format!("{PHONE_MARK} ");
        // What the line says around the words, as `wake::render_delivery_to` writes it, is none of them and stays.
        let shown = crate::render::shown(settings, row);
        let asked = fleetd_infra::outside::label(row).map_or(String::new(), |who| crate::wake::asked_outside(&who));
        let back = crate::wake::back_note(row);
        let note = format!("{back}{}", crate::render::shared_note(row));
        for hdr in ["", PEER_HEADER, UNPROVEN_HEADER, SERVICE_HEADER, phone.as_str(), quoting] {
            let marker = format!(": {hdr}");
            let Some(rel) = line[head_len..].find(&marker) else { continue };
            let Some(after) = line[head_len + rel + marker.len()..].strip_prefix(asked.as_str()) else { continue };
            let words_at = line.len() - after.len();
            let after_clean = strip_tail(after).trim_end();
            let after_clean = after_clean.strip_suffix(note.as_str()).unwrap_or(after_clean);
            let spent = if hdr == UNPROVEN_HEADER || !backed_header(hdr).is_empty() { PEER_HEADER.len() } else { hdr.len() };
            let act_cap = crate::wake::act_row_bytes(settings).saturating_sub(spent + back.len()).max(1);
            for source in headline_sources(after_clean, &shown) {
                let whole_rendered = one_line(&source);
                if whole_rendered.is_empty() { continue; }
                let act_cut = crate::names::row_text(&source, rid, act_cap);
                if after_clean == whole_rendered.as_str() || after_clean == act_cut.as_str() {
                    let (body, whole) = body_cut(&source, rid, None);
                    return (format!("{}{body}{note}", &line[..words_at]), whole);
                }
            }
        }
        // A cut row: this header stands beside the cut too, or it would leave none of the row's words.
        if let Some(at) = line[head_len..].find(quoting).filter(|_| !quoting.is_empty()) {
            let body = head_len + at + quoting.len();
            return (format!("{}{}", &line[..body], chars_cut(strip_tail(&line[body..]), rid)), false);
        }
    }
    (format!("{}{}", &line[..head_len], chars_cut(strip_tail(&line[head_len..]), rid)), false)
}

fn addressed(row: &Row, seat: &str, names: &[String]) -> bool {
    if let Some(dm) = row.get("dm").filter(|v| truthy(Some(v))) {
        return names_match(&py_str(dm), names.iter()) || mstr(row, "room").is_some_and(|room| crate::store::is_lane_of(room, seat));
    }
    address::mentions_any(fleetd_infra::chat_lead::heard(row).unwrap_or_default(), names) || mstr(row, "rfrom").is_some_and(|rf| names_match(rf, names.iter()))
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

/// A row the post door sends ahead of a question: the opening of the pair's room, or the pointer to it.
fn sent_ahead(row: &Row) -> bool {
    let text = fleetd_infra::chat_lead::heard(row).unwrap_or_default();
    address::has_tag(text, "STANDING-OPEN") || text.split_once(' ').is_some_and(|(_, said)| said.starts_with("I asked you something in meld-0-standing-"))
}

/// Hold one wake event in `st`. Returns `false` if already held (`doorbell.record`).
pub fn record(settings: &Settings, st: &mut DoorbellState, ev: &WakeEvent, seat: &str, names: &[String], now: f64) -> bool {
    record_row(settings, st, ev, seat, names, now, None)
}

/// [`record`]. `own_turn`: the row came from outside and is shown in no turn that runs, so it rings whatever it says of the
/// seat: the tool boundary, which hands over what does not ring, leaves it here. Some(true): a member asks in it, and an agent
/// that ends its turn for him is not kept waiting ([`crate::delivery::member_asks`]).
pub(crate) fn record_row(settings: &Settings, st: &mut DoorbellState, ev: &WakeEvent, seat: &str, names: &[String], now: f64, own_turn: Option<bool>) -> bool {
    let key = format!("{}|{}|{}|{}", ev.room, ev.at[0], ev.at[1], ev.at[2]);
    let Some(row) = ev.rows.first() else { return false };
    let same_place = |e: &Row| mstr(e, "key") == Some(key.as_str());
    let mut displaced = false;
    for old in st.unrung.iter().chain(&st.owed).filter(|e| same_place(e)) {
        match (mstr(old, "id"), mstr(row, "id")) {
            (Some(a), Some(b)) if !a.is_empty() && !b.is_empty() && a != b => displaced = true,
            _ => return false,
        }
    }
    if own_turn.is_none() && !crate::store::is_lane_of(&ev.room, seat) && !pair_row(settings, row, &ev.room, names) && needs_act::named_only_below(settings, row, names) {
        return false;
    }
    let (kind, owner, (lead, whole)) = (row_kind(settings, row, &ev.room, seat, names), needs_act::owner_message(row, settings), headline(settings, &ev.line, &ev.rows));
    let mut entry = obj(json!({
        "key": key, "room": ev.room, "at": ev.at, "kind": kind, "owner": owner,
        "id": row.get("id").cloned().unwrap_or(Value::Null), "ts": mstr_or(row, "ts", ""),
        "lead": lead, "start": ev.start, "held_at": now,
    }));
    if whole && row.get("id").is_some_and(|v| truthy(Some(v))) { entry.insert("whole".into(), json!(true)); }
    let pair_q = pair_row(settings, row, &ev.room, names) && needs_act::has_question_or_ask(fleetd_infra::chat_lead::heard(row).unwrap_or_default());
    let at_once = pair_q || needs_act::from_fleet(settings, row, "OWNER");
    let quiet = !at_once && settings.int("chat.wake_coalesce_s") > 0 && needs_act::asks_nothing(settings, row, &ev.room, names);
    let is_fyi = quiet || (!at_once && !truthy(row.get("react"))
        && (if pair_row(settings, row, &ev.room, names) { pair_fyi(settings, row, names) } else { !needs_act::needs_act(settings, row, names) }
            || needs_act::named_report(settings, row, &ev.room, names)));
    if quiet { entry.insert("quiet".into(), json!(true)); }
    if is_fyi { entry.insert("fyi".into(), json!(true)); }
    else if kind == "addressed" && (pointed(settings, row, names) || crate::post::brings_a_person(row) && crate::pending::names_seat(row, fleetd_infra::chat_lead::heard(row).unwrap_or_default(), names)) { entry.insert("pointed".into(), json!(true)); }
    if sent_ahead(row) { entry.insert("ahead".into(), json!(true)); }
    if own_turn.is_some() { entry.insert("outside".into(), json!(true)); }
    else if hold_row(settings, row, &ev.room, names) { entry.insert("hold".into(), json!(true)); }
    if needs_act::never_waits(row, &ev.room) { entry.insert("nowait".into(), json!(true)); }
    if own_turn == Some(true) {
        for flag in ["asks", "pointed", "nowait"] { entry.insert(flag.into(), json!(true)); }
        for flag in ["fyi", "quiet", "ahead"] { entry.remove(flag); }
    }
    if displaced {
        // As for a vanished room, keep evidence of the displaced occurrence. A late confirmation
        // of an old offer must not move the replacement to owed, even if the seat resumed.
        for bucket in [&mut st.unrung, &mut st.owed] {
            bucket.retain(|old| {
                if !same_place(old) { return true; }
                st.orphaned.push(obj(json!({"t": now, "room": ev.room, "key": key, "id": old.get("id"), "orphaned": "position reused"})));
                false
            });
        }
        trim_front(&mut st.orphaned, DOORBELL_KEEP);
        st.offers.retain(|(_, offer)| !offer.get("keys").and_then(Value::as_array).is_some_and(|keys| keys.iter().any(|k| k.as_str() == Some(&key))));
        if st.unrung.is_empty() { st.since = None; }
    }
    st.unrung.push(entry);
    trim_front(&mut st.unrung, DOORBELL_KEEP);
    true
}

/// Does this held entry still ring a RESTING seat?
pub fn rest_passes(e: &Map<String, Value>) -> bool { truthy(e.get("owner")) || truthy(e.get("rest_pass")) }

pub fn order_passes(e: &Map<String, Value>, allow_rest_pass: bool) -> bool {
    truthy(e.get("owner")) || truthy(e.get("order_pass")) || (allow_rest_pass && truthy(e.get("rest_pass")))
}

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

    pub fn is_empty(&self) -> bool {
        self.owed.is_empty() && self.unrung.is_empty()
    }

    pub fn extend(&mut self, other: Aside) {
        self.owed.extend(other.owed);
        self.unrung.extend(other.unrung);
    }
}

pub fn rest_aside(st: &mut DoorbellState) -> Aside {
    let (owed, held_owed): (Vec<_>, Vec<_>) = st.owed.drain(..).partition(rest_passes);
    let (unrung, held_unrung): (Vec<_>, Vec<_>) = st.unrung.drain(..).partition(rest_passes);
    (st.owed, st.unrung) = (owed, unrung);
    Aside { owed: held_owed, unrung: held_unrung }
}

pub fn restart_aside(st: &mut DoorbellState, allow_rest_pass: bool, moving: bool) -> Aside {
    let passes = |e: &Map<String, Value>| if moving { truthy(e.get("stop_pass")) } else { order_passes(e, allow_rest_pass) };
    let (owed, held_owed): (Vec<_>, Vec<_>) = st.owed.drain(..).partition(passes);
    let (unrung, held_unrung): (Vec<_>, Vec<_>) = st.unrung.drain(..).partition(passes);
    (st.owed, st.unrung) = (owed, unrung);
    Aside { owed: held_owed, unrung: held_unrung }
}

/// Take the entries recorded for a turn of their own ([`record_row`]) out of `st`, or those of a member who asks (`asks`).
pub(crate) fn outside_aside(st: &mut DoorbellState, asks: bool) -> Aside {
    let theirs = |e: &Map<String, Value>| truthy(e.get(if asks { "asks" } else { "outside" }));
    let (held_owed, owed): (Vec<_>, Vec<_>) = st.owed.drain(..).partition(theirs);
    let (held_unrung, unrung): (Vec<_>, Vec<_>) = st.unrung.drain(..).partition(theirs);
    (st.owed, st.unrung) = (owed, unrung);
    Aside { owed: held_owed, unrung: held_unrung }
}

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
    let seat_canon = crate::names::canonical(seat);
    let mut out = BTreeSet::new();
    for (room, group) in by_room {
        let (ack_map, _) = crate::pending::ack_map_shared(store, &room);
        for e in group {
            if let (Some(id), Some(key)) = (mstr(e, "id"), mstr(e, "key")) {
                let acked = seat_canon
                    .as_deref()
                    .is_some_and(|c| ack_map.get(id).is_some_and(|s| s.contains_str(c)));
                if acked { out.insert(key.to_string()); }
            }
        }
    }
    out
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
pub fn forget_read(store: &ChatStore, _settings: &Settings, st: &mut DoorbellState, seat: &str, session: Option<&str>, now: f64) -> bool {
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
        trim_front(&mut st.orphaned, DOORBELL_KEEP);
    }
    if st.unrung.is_empty() { st.since = None; }
    !moved.is_empty()
}

fn recent(rings: &[f64], now: f64) -> Vec<f64> {
    rings.iter().copied().filter(|&t| { let d = now - t; d > -HOUR_S && d < HOUR_S }).collect()
}
fn unshown(owed: &[Map<String, Value>]) -> Vec<&Map<String, Value>> { owed.iter().filter(|e| !truthy(e.get("shown")) && !truthy(e.get("uncarried"))).collect() }
fn waking(unrung: &[Map<String, Value>]) -> Vec<&Map<String, Value>> { unrung.iter().filter(|e| !truthy(e.get("hold"))).collect() }

fn ripe_at(settings: &Settings, st: &DoorbellState, e: &Map<String, Value>, now: f64) -> Option<f64> {
    let ahead = truthy(e.get("ahead"));
    if !ahead && !truthy(e.get("fyi")) { return None; }
    let at = crate::readop::parse_ts_epoch(mstr(e, "ts")?)? as f64;
    const WAKE_FUTURE_SKEW_S: f64 = 5.0;
    let skew = WAKE_FUTURE_SKEW_S;
    if at - now > skew { return None; }
    /// The question of rows sent ahead of it is there well within these seconds.
    const AHEAD_S: f64 = 10.0;
    if ahead { return Some(at + AHEAD_S); }
    let mut window = settings.int("chat.wake_coalesce_s") as f64;
    // A row that asks nothing waits the longer window, its debounce inside it, so it rings no later than that.
    if truthy(e.get("quiet")) {
        window = window.max(PAIR_FYI_WAKE_WINDOW_S - settings.number("beacon_doorbell.debounce_s"));
    }
    let ripe = at + window;
    if let Some(&last) = st.fyi_rung.get(mstr_or(e, "room", "")) {
        if !last.is_finite() || last > now + skew { return None; }
        return Some(ripe.max(last + PAIR_FYI_WAKE_WINDOW_S));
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

fn urgent_reason(_settings: &Settings, w: &[&Map<String, Value>]) -> Option<&'static str> {
    let w: Vec<_> = w.iter().filter(|e| !truthy(e.get("ahead"))).collect();
    if w.iter().any(|e| truthy(e.get("owner"))) { Some("owner") }
    else if w.iter().any(|e| mstr(e, "kind") == Some("direct") && !truthy(e.get("quiet"))) { Some("direct") }
    else if w.iter().any(|e| truthy(e.get("pointed"))) { Some("pointed") }
    else { None }
}

/// Does a row held now ring immediately (`doorbell.at_once`)?
pub fn at_once(settings: &Settings, st: &DoorbellState) -> bool { urgent_reason(settings, &waking(&st.unrung)).is_some() }

fn gap_end(settings: &Settings, st: &DoorbellState) -> Option<f64> {
    let gap = settings.number("beacon_doorbell.min_gap_s");
    st.last.filter(|_| gap > 0.0).map(|last| last + gap)
}

/// The gap's end while it holds every row of `w` back: inside it, with no row that never waits.
fn held_by_gap(settings: &Settings, st: &DoorbellState, w: &[&Map<String, Value>], now: f64) -> Option<f64> {
    gap_end(settings, st).filter(|&end| now < end && !w.iter().any(|e| truthy(e.get("owner")) || truthy(e.get("nowait"))))
}

/// The gap's end when a row of `w` came inside it and is ripe by then: it rings there, not debounced again.
fn gap_waited(settings: &Settings, st: &DoorbellState, w: &[&Map<String, Value>], now: f64) -> Option<f64> {
    let end = gap_end(settings, st)?;
    w.iter().any(|e| held_at(st, e, now) < end && ripe_at(settings, st, e, now).is_none_or(|r| r <= end)).then_some(end)
}

/// Why a ring is owed now, or `None` (`doorbell.due`).
pub fn due(settings: &Settings, st: &DoorbellState, now: f64, catch_up: bool, busy: bool) -> Option<&'static str> {
    let w = waking(&st.unrung);
    if busy {
        return w.iter().any(|e| now - held_at(st, e, now) >= BUSY_HOOK_S).then_some("hook-missed");
    }
    if held_by_gap(settings, st, &w, now).is_some() { return None; }
    if let Some(why) = urgent_reason(settings, &w) { return Some(why); }
    if catch_up && w.iter().any(|e| !young(settings, st, e, now)) { return Some("catch-up"); }
    const RINGS_PER_H: usize = 12;
    if recent(&st.rings, now).len() >= RINGS_PER_H { return None; }
    if gap_waited(settings, st, &w, now).is_some_and(|end| now >= end) { return Some("debounce"); }
    if !w.is_empty() { return (now - debounce_since(settings, st, now)? >= settings.number("beacon_doorbell.debounce_s")).then_some("debounce"); }
    if !unshown(&st.owed).is_empty() { return (now - st.last? >= BACKSTOP_S).then_some("backstop"); }
    None
}

/// When `due` can next change with no new row (`doorbell.next_check`).
pub fn next_check(settings: &Settings, st: &DoorbellState, now: f64, busy: bool) -> Option<f64> {
    let w = waking(&st.unrung);
    if busy { return Some(w.iter().map(|e| held_at(st, e, now)).reduce(f64::min)? + BUSY_HOOK_S); }
    let held = held_by_gap(settings, st, &w, now);
    if urgent_reason(settings, &w).is_some() { return Some(held.unwrap_or(now)); }
    let mut at = if !w.is_empty() {
        let debounced = debounce_since(settings, st, now).unwrap_or(now) + settings.number("beacon_doorbell.debounce_s");
        gap_waited(settings, st, &w, now).map_or(debounced, |end| debounced.min(end))
    } else if !unshown(&st.owed).is_empty() {
        st.last? + BACKSTOP_S
    } else { return None };
    let mut rec = recent(&st.rings, now);
    rec.sort_by(|a, b| a.total_cmp(b));
    const RINGS_PER_H: usize = 12;
    let cap = RINGS_PER_H;
    if cap > 0 && rec.len() >= cap { at = at.max(rec[rec.len() - cap] + HOUR_S); }
    Some(held.map_or(at, |end| at.max(end)))
}

/// [`due`] and [`next_check`] of a watch that bundles (`--bundle`): a row whose key is in `at_once` rings now, the others
/// together once the first was held `every` seconds, or at `flush`, just before the watch ends. One in `tells` only tells
/// ([`crate::look::only_tells`]): it rides along with the next ring, or rings after half an hour; the watch's own end wakes the
/// seat, and its hooks or its next watch bring the row. A running turn's hook still hands its rows over first. `idle`: no turn
/// runs, so a row that asks something rings now: nothing is interrupted, and who asked would only wait.
#[allow(clippy::too_many_arguments)]
pub fn bundle_due(settings: &Settings, st: &DoorbellState, now: f64, busy: bool, at_once: &BTreeSet<String>, tells: &BTreeSet<String>, every: f64, flush: Option<f64>, idle: bool)
                  -> (Option<&'static str>, Option<f64>) {
    let w = waking(&st.unrung);
    if w.is_empty() { return (due(settings, st, now, false, busy), next_check(settings, st, now, busy)); }
    let of = |e: &Map<String, Value>, keys: &BTreeSet<String>| mstr(e, "key").is_some_and(|k| keys.contains(k));
    let first = |urgent: bool, at: &dyn Fn(&Map<String, Value>) -> f64| w.iter()
        .filter(|e| (truthy(e.get("asks")) || of(e, at_once)) == urgent).map(|e| at(e)).reduce(f64::min);
    let hook = if busy { BUSY_HOOK_S } else { 0.0 };
    let urgent = first(true, &|e| held_at(st, e, now) + hook);
    let rest = first(false, &|e| {
        let held = held_at(st, e, now);
        if idle && !of(e, tells) { return held; }
        // An answer this seat waits for is no mere telling.
        if every > 0.0 && of(e, tells) && !truthy(e.get("nowait")) { return held + every.max(TELLS_S); }
        flush.map_or(held + every, |end| end.min(held + every))
    });
    let why = if urgent.is_some_and(|t| t <= now) { Some(if busy { "hook-missed" } else { "direct" }) }
        else { rest.is_some_and(|t| t <= now).then_some("debounce") };
    (why, urgent.into_iter().chain(rest).reduce(f64::min))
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
    let checked = read_checked_render(store, room);
    let k = checked.rows.iter().position(|r| mstr(r, "id").is_some_and(|id| ids.contains(id)))?;
    if k > 0 {
        if let Some(prev) = mstr(&checked.rows[k - 1], "id").filter(|p| delivery::row_id_ok(p)) { return Some(format!("--after {prev}")); }
    }
    Some(format!("--since {k}"))
}

/// Maximum entries kept per doorbell bucket (`unrung`, `owed`, `orphaned`).
const DOORBELL_KEEP: usize = 500;
/// Seconds after the last ring before unshown owed rows trigger a backstop ring.
const BACKSTOP_S: f64 = 720.0;
/// Maximum rooms shown in a doorbell pull clause.
const PULL_ROOMS: usize = 3;
/// Maximum UTF-16 character width of a whole event line in a doorbell offer.
const EVENT_WHOLE_CHARS: usize = 500;
/// Maximum recent doorbell offers retained in state.
const OFFERS_KEPT: usize = 8;

fn room_pulls(store: &ChatStore, settings: &Settings, unread: &[&Map<String, Value>], seat: &str) -> String {
    let mut by_room: BTreeMap<String, Vec<&Map<String, Value>>> = BTreeMap::new();
    for e in unread { by_room.entry(mstr_or(e, "room", "").to_string()).or_default().push(*e); }
    let mut order: Vec<String> = by_room.keys().cloned().collect();
    order.sort_by(|a, b| (!a.starts_with(DM_PREFIX)).cmp(&(!b.starts_with(DM_PREFIX))).then_with(|| by_room[b].len().cmp(&by_room[a].len())).then_with(|| a.cmp(b)));
    let shown = PULL_ROOMS;
    let mut out: Vec<String> = order.iter().take(shown).map(|room| {
        let group = &by_room[room];
        let where_ = if room.starts_with(DM_PREFIX) { format!("--dm --seat {seat}") } else { format!("--room {}", crate::roomname::shown(settings, room)) };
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
        .take(24).map(|(pos, _)| pos).collect();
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
    // Bind the offer id, not just its positions, to the rows the client can confirm.
    let all_keys: Vec<String> = st.owed.iter().chain(&st.unrung)
        .filter_map(|e| Some(format!("{}|{}", mstr(e, "key")?, mstr_or(e, "id", "")))).collect();
    let (rid, line) = (ring_id(&all_keys, why, st.last, session), ring_line(store, settings, st, seat));
    let unrung_keys: Vec<Value> = st.unrung.iter().filter_map(|e| e.get("key").cloned()).collect();
    let mut rec = obj(json!({"keys": unrung_keys, "why": why}));
    if let (Some(sess), Some((is_u, idx))) = (session.filter(|s| !s.is_empty()), pick_lead_index(st)) {
        let first = entry_at_idx(st, is_u, idx);
        if truthy(first.get("whole")) && mstr_or(first, "lead", "").encode_utf16().count() <= EVENT_WHOLE_CHARS {
            rec.insert("shown".into(), json!({
                "room": first.get("room").cloned().unwrap_or(Value::Null),
                "id": first.get("id").cloned().unwrap_or(Value::Null), "session": sess,
            }));
        }
    }
    st.offers.retain(|(k, _)| k != &rid);
    st.offers.push((rid.clone(), rec));
    trim_front(&mut st.offers, OFFERS_KEPT);
    (rid, line)
}

/// Narrow offer `rid` to the rows its ring carries.
pub fn narrow_offer(st: &mut DoorbellState, rid: &str, carried: &BTreeSet<String>) {
    if let Some((_, rec)) = st.offers.iter_mut().find(|(k, _)| k == rid) {
        if let Some(keys) = rec.get_mut("keys").and_then(Value::as_array_mut) {
            keys.retain(|k| k.as_str().is_some_and(|k| carried.contains(k)));
        }
    }
}

/// Confirm the client printed offer `rid`: moves only the offered keys once (`doorbell.rung`).
pub fn rung(_settings: &Settings, st: &mut DoorbellState, rid: &str, now: f64) -> bool {
    let Some(pos) = st.offers.iter().position(|(k, _)| k == rid) else { return false };
    let (_, got) = st.offers.remove(pos);
    if !UNCOUNTED.contains(&mstr_or(&got, "why", "")) {
        let mut r = recent(&st.rings, now);
        r.push(now);
        st.rings = r;
    }
    st.last = Some(now);
    let keys: BTreeSet<String> = got.get("keys").and_then(Value::as_array)
        .map(|a| a.iter().filter_map(Value::as_str).map(str::to_string).collect()).unwrap_or_default();
    // One that waits for a turn of its own was in no ring of ours: it is not the one shown.
    let (waiting, rest): (Vec<_>, Vec<_>) = st.unrung.drain(..).partition(|e| truthy(e.get("outside")) && !mstr(e, "key").is_some_and(|k| keys.contains(k)));
    st.unrung = rest;
    if let Some((is_u, idx)) = pick_lead_index(st) {
        (if is_u { &mut st.unrung[idx] } else { &mut st.owed[idx] }).insert("shown".into(), json!(true));
    }
    st.unrung.extend(waiting);
    move_owed(st, &keys, now);
    true
}

/// An earlier event finished these rooms. Keep only their offered keys before their
/// cursors move. The last event still spends the offer and counts the one ring.
pub(crate) fn rung_rooms(st: &mut DoorbellState, rid: &str, rooms: &BTreeSet<&str>, now: f64) -> bool {
    let Some((_, rec)) = st.offers.iter().find(|(id, _)| id == rid) else { return false };
    let offered: BTreeSet<_> = rec.get("keys").and_then(Value::as_array).into_iter().flatten().filter_map(Value::as_str).collect();
    let keys = st.unrung.iter().filter(|e| rooms.contains(mstr_or(e, "room", "")))
        .filter_map(|e| mstr(e, "key")).filter(|key| offered.contains(key)).map(str::to_owned).collect();
    move_owed(st, &keys, now);
    true
}

fn move_owed(st: &mut DoorbellState, keys: &BTreeSet<String>, now: f64) {
    let window = PAIR_FYI_WAKE_WINDOW_S;
    st.fyi_rung.retain(|_, &mut t| now - t < window);
    for e in &st.unrung {
        if mstr(e, "key").is_some_and(|k| keys.contains(k)) && truthy(e.get("fyi")) {
            if let Some(room) = mstr(e, "room") { st.fyi_rung.insert(room.to_string(), now); }
        }
    }
    let (moved, remaining): (Vec<_>, Vec<_>) = st.unrung.drain(..).partition(|e| mstr(e, "key").is_some_and(|k| keys.contains(k)));
    st.owed.extend(moved);
    trim_front(&mut st.owed, DOORBELL_KEEP);
    st.unrung = remaining;
    if st.unrung.is_empty() { st.since = None; }
}

pub fn settle_uncarried(store: &ChatStore, _settings: &Settings, st: &mut DoorbellState, carried: &BTreeSet<String>, whole: bool) -> bool {
    let found = |e: &Map<String, Value>| mstr(e, "key").is_some_and(|k| carried.contains(k));
    let unreadable = |e: &Map<String, Value>| {
        // fail-open-allow: nothing is read here, and an open that fails keeps the row where it rings
        fs::File::open(store.room_path(mstr_or(e, "room", ""))).is_err_and(|why| why.kind() != ErrorKind::NotFound)
    };
    let (back, owed): (Vec<_>, Vec<_>) = st.owed.drain(..).partition(|e| truthy(e.get("uncarried")) && found(e));
    let (gone, unrung): (Vec<_>, Vec<_>) = st.unrung.drain(..).partition(|e| {
        let shown = truthy(e.get("shown"));
        !truthy(e.get("hold")) && !found(e) && (shown || whole && !truthy(e.get("owner"))) && !unreadable(e)
    });
    (st.owed, st.unrung) = (owed, unrung);
    if back.is_empty() && gone.is_empty() { return false; }
    st.owed.extend(gone.into_iter().map(|mut e| { e.insert("uncarried".into(), json!(true)); e }));
    trim_front(&mut st.owed, DOORBELL_KEEP);
    st.unrung.extend(back.into_iter().map(|mut e| { e.remove("uncarried"); e }));
    // The wait's `since` is that of the oldest row still unrung, never of one that left.
    let oldest = waking(&st.unrung).iter().filter_map(|e| num_val(e.get("held_at"))).reduce(f64::min);
    st.since = match oldest {
        Some(at) => Some(st.since.map_or(at, |since| since.max(at))),
        None => st.since.filter(|_| !st.unrung.is_empty()),
    };
    true
}

/// Replace any queued/owed doorbell headline for `row_id` in `room` with the tombstone headline and
/// remap offsets/keys shifted by rewriting the room log (`doorbell.redact_room`).
#[allow(clippy::too_many_arguments)]
pub fn redact_room(
    store: &ChatStore, settings: &Settings, room: &str, row_id: &str, tomb_row: &Row,
    tomb_line: &str, old_ident: (u64, u64), start_map: impl Fn(u64) -> u64, end_map: impl Fn(u64) -> u64,
) {
    let dirs = [state_dir(store), store.state_family_dir("doorbell")];
    let entries = dirs.iter().filter_map(|dir| fs::read_dir(dir).ok()).flatten();
    let (new_dev, new_ino) = file_stat(store, room).0.unwrap_or(old_ident);
    let (new_lead, new_whole) = headline(settings, tomb_line, std::slice::from_ref(tomb_row));
    for item in entries.flatten() {
        let fname = item.file_name().to_string_lossy().into_owned();
        let Some(skey) = fname.strip_suffix(".json").filter(|_| !fname.starts_with('.')) else { continue };
        let Ok(_lock) = store.named_lock(&format!("seat.{skey}.lock")) else { continue };
        let path = item.path();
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
            let mut value = to_value(&st);
            if let Some(base) = raw.get("base") { value["base"] = base.clone(); }
            if let Ok(mut out) = serde_json::to_vec(&value) {
                out.push(b'\n');
                let _ = replace_atomic(&path, &out, ReplaceOptions { mode: 0o600 });
            }
        }
    }
}
