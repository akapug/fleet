//! After-boot digest of asks a restored seat may never have been handed (gen3 fleetd/chatread/bootsettle.py
//! `unread_asks` + the digest cap). A reboot wipes every seat's read position; restore puts rows back above one
//! marker per room, and a seat that comes back mints its position at the room's start. Nothing survives to say a row
//! was delivered, so the rows above the marker that ask the seat an ACT are re-told ONCE, in ONE digest row per seat,
//! keyed so a second pass writes none — never one wake each (gen3: 338 positions in 30 rooms handed weeks-old rows).
//!
//! This module is the SELECTION half: given each room's rows above its marker, the seats, and the seat's own last row,
//! it returns the asks per seat, and [`digest_line`] names at most `chat.boot_digest_rows` of them, newest first, the
//! rest counted. The window is `chat.boot_digest_window_s` before a room's newest row; a row at or before the seat's
//! own last row above any marker is one its hooks ran on, so it is not listed.
//!
//! The moving of read positions (`settle_room`) is separate machinery and is not here.

use std::collections::{BTreeMap, BTreeSet};
use std::fs::{self, OpenOptions};
use std::io::{ErrorKind, Read};
use std::os::unix::fs::MetadataExt;

use crate::deliverable::{deliverable, seat_names, seat_scope, Scope};
use crate::needs_act::needs_act;
use crate::render::Row;
use crate::settings::Settings;
use crate::store::ChatStore;
use fleetd_infra::duty::CliAnswer;
use serde_json::Value;

/// The two settings the digest reads (both shipped in `fleetd-chat/src/settings.json`).
pub struct DigestSettings {
    pub window_s: i64,
    pub rows: i64,
}

impl DigestSettings {
    pub fn of(store: &ChatStore) -> Self {
        let s = store.settings();
        Self {
            window_s: s.int("chat.boot_digest_window_s"),
            rows: s.int("chat.boot_digest_rows").max(1),
        }
    }
}

/// One ask a seat may not have been handed: gen3's `(ts, room, id, from)`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Ask {
    pub ts: String,
    pub room: String,
    pub id: String,
    pub from: String,
}

/// One restored room and its rows above the marker, each with its epoch (`None` for an unparseable ts).
pub type RoomRows = Vec<(String, Vec<(Option<i64>, Row)>)>;

/// gen3 `bootsettle.unread_asks` selection: `{seat: [asks]}` newest first (by parsed epoch, descending).
///
/// `rooms` is each restored room and its rows ABOVE the marker with their epoch (`None` for an unparseable ts).
/// `last_row_ts` is, per seat, the newest row it posted above any marker (its own hooks ran on that row and after).
/// `acked` gives the ids a seat has acked in a room (gen3 `delivery.recorded`).
pub fn unread_asks(
    settings: &Settings,
    rooms: &RoomRows,
    seats: &[String],
    window_s: i64,
    last_row_ts: &BTreeMap<String, i64>,
    acked: &dyn Fn(&str, &str) -> BTreeSet<String>,
    scopes: &BTreeMap<String, Scope>,
) -> BTreeMap<String, Vec<Ask>> {
    let mut found: BTreeMap<String, Vec<(Option<i64>, Ask)>> = BTreeMap::new();
    for (room, rows) in rooms {
        let newest = rows.iter().filter_map(|(at, _)| *at).max();
        let Some(newest) = newest else { continue };
        let marker_id = crate::wake::marker_id(&crate::store::slug(room));
        for seat in seats {
            let floor = (newest - window_s).max(*last_row_ts.get(seat).unwrap_or(&0));
            let fresh: Vec<(Option<i64>, &Row)> = rows
                .iter()
                .filter(|(at, _)| at.map(|a| a > floor).unwrap_or(false))
                .map(|(at, r)| (*at, r))
                .collect();
            if fresh.is_empty() {
                continue;
            }
            let Some(scope) = scopes.get(seat) else { continue };
            let acked = acked(room, seat);
            let names = seat_names(seat, scope);
            for (at, row) in fresh {
                let id = row.get("id").and_then(Value::as_str).unwrap_or("?");
                if id == marker_id
                    && row.get("from").and_then(Value::as_str) == Some("journal")
                    && crate::render::truthy(row.get("restored"))
                {
                    continue;
                }
                if acked.contains(id) {
                    continue;
                }
                // gen3 pops `restored` before the test: the digest is about a restored row, so it is judged as live.
                let mut live = row.clone();
                live.remove("restored");
                if deliverable(settings, &live, seat, room, scope, false, true)
                    && needs_act(settings, &live, &names)
                {
                    found.entry(seat.clone()).or_default().push((
                        at,
                        Ask {
                            ts: row.get("ts").and_then(Value::as_str).unwrap_or("?").to_owned(),
                            room: room.clone(),
                            id: id.to_owned(),
                            from: row.get("from").and_then(Value::as_str).unwrap_or("?").to_owned(),
                        },
                    ));
                }
            }
        }
    }
    found
        .into_iter()
        .map(|(seat, mut asks)| {
            asks.sort_by(|(a_ep, a), (b_ep, b)| {
                b_ep.cmp(a_ep)
                    .then_with(|| b.ts.cmp(&a.ts))
                    .then_with(|| b.room.cmp(&a.room))
                    .then_with(|| b.id.cmp(&a.id))
                    .then_with(|| b.from.cmp(&a.from))
            });
            (seat, asks.into_iter().map(|(_, ask)| ask).collect())
        })
        .collect()
}

/// The digest row's naming: at most `cap` asks, newest first, the rest counted as `and N more`. `cap` is
/// `chat.boot_digest_rows` (gen3 `cap = int(setting(ROWS_KEY))`, bootsettle.py:418).
pub fn digest_line(asks: &[Ask], cap: i64) -> String {
    let cap = cap.max(0) as usize;
    let named: Vec<String> =
        asks.iter().take(cap).map(|a| format!("{} {} ({}: {})", a.ts, a.from, a.room, a.id)).collect();
    let more = asks.len().saturating_sub(named.len());
    let mut line = named.join("; ");
    if more > 0 {
        if !line.is_empty() {
            line.push_str("; ");
        }
        line.push_str(&format!("and {more} more"));
    }
    line
}

/// Read only the rows above (and up to) `room`'s boot restore marker (`got.end`), reporting I/O,
/// file-replacement, truncation, and parse faults instead of silently dropping them.
fn read_rows_above_marker(
    store: &ChatStore,
    room: &str,
    got: &crate::wake::Mark,
) -> Result<Vec<(Option<i64>, Row)>, String> {
    let path = store.room_path(room);
    let mut opts = OpenOptions::new();
    opts.read(true);
    let fh = fleetd_infra::fs::open_no_follow(&path, &mut opts, true)
        .map_err(|e| format!("unreadable ({})", crate::readop::py_exc_name(&e)))?;
    let meta = fh
        .metadata()
        .map_err(|e| format!("unreadable ({})", crate::readop::py_exc_name(&e)))?;
    if !meta.file_type().is_file() {
        return Err("room log is not a regular file".to_owned());
    }
    if (meta.dev(), meta.ino()) != (got.dev, got.ino) {
        return Err("room file changed under restore marker".to_owned());
    }
    if meta.len() < got.end {
        return Err("room file truncated before restore marker".to_owned());
    }
    let mut buf = Vec::with_capacity(got.end.min(4 * 1024 * 1024) as usize);
    fh.take(got.end)
        .read_to_end(&mut buf)
        .map_err(|e| format!("unreadable ({})", crate::readop::py_exc_name(&e)))?;
    let parsed = crate::rows::parse(&buf);
    if let Some(fault) = parsed.fault {
        return Err(fault);
    }
    Ok(parsed
        .rows
        .into_iter()
        .map(|row| {
            let at = row
                .get("ts")
                .and_then(Value::as_str)
                .and_then(crate::readop::parse_ts_epoch);
            (at, row)
        })
        .collect())
}

/// Discover seats to check for after-boot digests: all roster seats (so silent roster addressees who
/// never posted still get their digest) plus direct addressees in restored rows (in case a seat has
/// not re-joined `.roster.json` after a reboot), deduplicated by canonical name with roster spelling
/// winning and live rename aliases folded onto their roster seat.
fn discover_seats(
    settings: &Settings,
    roster_rows: &serde_json::Map<String, Value>,
    room_rows: &RoomRows,
    now: i64,
) -> Vec<String> {
    let reserved: Vec<String> = settings.words("chat.join_reserved_names");
    let mut by_canon: BTreeMap<String, String> = BTreeMap::new();
    let mut alias_canons: BTreeSet<String> = BTreeSet::new();

    for key in roster_rows.keys() {
        if key.is_empty() {
            continue;
        }
        if let Some(canon) = crate::names::canonical(key) {
            by_canon.entry(canon).or_insert_with(|| key.clone());
        }
        for alias in crate::roster::alias_names(key, roster_rows, now) {
            if let Some(canon) = crate::names::canonical(&alias) {
                alias_canons.insert(canon);
            }
        }
    }

    let mut maybe_add_addressee = |raw: &str| {
        let trimmed = raw.trim().trim_start_matches('@').trim_end_matches('.');
        if trimmed.is_empty() || crate::address::broadcast_token(&format!("@{trimmed}")) {
            return;
        }
        let Some(canon) = crate::names::canonical(trimmed) else { return };
        if alias_canons.contains(&canon)
            || crate::store::is_machine(&canon)
            || reserved.iter().any(|r| r.eq_ignore_ascii_case(&canon))
        {
            return;
        }
        by_canon.entry(canon).or_insert_with(|| trimmed.to_owned());
    };

    for (_room, rows) in room_rows {
        for (_at, row) in rows {
            if crate::render::truthy(row.get("ack"))
                || crate::render::truthy(row.get("react"))
                || crate::render::truthy(row.get("ambient"))
            {
                continue;
            }
            if let Some(rf) = row.get("rfrom").and_then(Value::as_str) {
                maybe_add_addressee(rf);
            }
            if let Some(text) = row.get("text").and_then(Value::as_str) {
                for tok in crate::address::addressed_tokens(text) {
                    maybe_add_addressee(&tok);
                }
            }
            if let Some(items) = crate::tags::form(row) {
                for item in items {
                    if item.get("tag").and_then(Value::as_str) == Some("ask") {
                        if let Some(of) = item
                            .get("attrs")
                            .and_then(Value::as_object)
                            .and_then(|a| a.get("of"))
                            .and_then(Value::as_str)
                        {
                            maybe_add_addressee(crate::tags::bare(of));
                        }
                    }
                }
            }
        }
    }

    let mut seats: Vec<String> = by_canon.into_values().collect();
    seats.sort();
    seats
}

/// gen3 `bootsettle.unread_asks` lines 202-212: each seat's newest posted row timestamp above any
/// room's restore marker (matching canonical name and live rename aliases).
fn last_post_ts(
    rooms: &RoomRows,
    seats: &[String],
    scopes: &BTreeMap<String, Scope>,
) -> BTreeMap<String, i64> {
    let mut last: BTreeMap<String, i64> = BTreeMap::new();
    let seat_name_sets: Vec<(&String, Vec<String>)> = seats
        .iter()
        .map(|s| {
            let names = scopes
                .get(s)
                .map(|sc| seat_names(s, sc))
                .unwrap_or_else(|| vec![s.clone()]);
            (s, names)
        })
        .collect();
    for (_room, rows) in rooms {
        for (at, row) in rows {
            let Some(at) = *at else { continue };
            let Some(frm) = row.get("from").and_then(Value::as_str) else { continue };
            for (seat, names) in &seat_name_sets {
                if crate::names::names_match(frm, names.iter()) {
                    let entry = last.entry((*seat).clone()).or_insert(0);
                    if at > *entry {
                        *entry = at;
                    }
                    break;
                }
            }
        }
    }
    last
}

/// `fleet chat restore-journal --positions`: after a reboot, one line per seat that may hold asks it was never
/// handed (gen3 `fleet chat restore-journal --positions`, bootsettle.settle). This serves the DIGEST half; the
/// position moving and `--apply` are gen3's other half and are not here, so only `--positions` is accepted.
///
/// The production caller the reach check needs: front -> duty 9 `chat restore-journal` -> this.
pub fn serve_restore_journal(store: &ChatStore, args: &[String]) -> CliAnswer {
    const USAGE: &str = "usage: fleet chat restore-journal --positions  (dry run: one line per seat with asks a \
reboot may have hidden; moving positions and --apply are not served here yet)";
    if crate::chat_verbs::asks_help(args) {
        return CliAnswer::out(0, vec![USAGE.to_owned()]);
    }
    if !args.iter().any(|a| a == "--positions") {
        let why = match args.first() {
            None => "fleet chat restore-journal: missing required --positions flag (dry-run digest only; journal restore runs via chat.restore_journal)".to_owned(),
            Some(bad) => format!(
                "fleet chat restore-journal: unknown argument {} — takes --positions",
                crate::names::sentence_safe(bad)
            ),
        };
        return CliAnswer {
            lines: Vec::new(),
            notes: vec![why, USAGE.to_owned()],
            rc: 2,
        };
    }
    if let Some(bad) = args.iter().find(|a| a.as_str() != "--positions") {
        return CliAnswer {
            lines: Vec::new(),
            notes: vec![
                format!(
                    "fleet chat restore-journal --positions: unsupported or unknown argument {} — only dry-run --positions is served here",
                    crate::names::sentence_safe(bad)
                ),
                USAGE.to_owned(),
            ],
            rc: 2,
        };
    }

    let d = DigestSettings::of(store);
    let settings = store.settings();
    // gen3 bootsettle.py:398 (`paths.rooms("room")`): DM lanes are never put back from the journal and hold no marker.
    let rooms = match crate::readop::rooms(store, false) {
        Ok(r) => r,
        Err(e) => {
            return CliAnswer::refuse(
                1,
                format!("fleet chat: rooms could not be listed ({})", crate::readop::py_exc_name(&e)),
            );
        }
    };

    let (roster_rows, roster_failed) = crate::roster::roster_checked_shared(store);
    let mut room_rows: RoomRows = Vec::new();
    let mut failed: Vec<(String, String)> = Vec::new();

    for room in &rooms {
        let path = store.room_path(room);
        match fs::symlink_metadata(&path) {
            Err(e) if e.kind() == ErrorKind::NotFound => continue,
            Err(e) => {
                failed.push((room.clone(), format!("unreadable ({})", crate::readop::py_exc_name(&e))));
                continue;
            }
            Ok(meta) if !meta.file_type().is_file() => {
                failed.push((room.clone(), "room log is not a regular file".to_owned()));
                continue;
            }
            Ok(_) => {}
        }
        match crate::wake::mark(store, room) {
            Some(got) => match read_rows_above_marker(store, room, &got) {
                Ok(rows) => room_rows.push((room.clone(), rows)),
                Err(why) => failed.push((room.clone(), why)),
            },
            None => {
                // Distinguish a readable un-restored room from an unreadable file that `wake::mark` returned None on.
                let mut opts = OpenOptions::new();
                opts.read(true);
                match fleetd_infra::fs::open_no_follow(&path, &mut opts, true) {
                    Ok(_) => {}
                    Err(e) if e.kind() == ErrorKind::NotFound => {}
                    Err(e) => failed.push((room.clone(), format!("unreadable ({})", crate::readop::py_exc_name(&e)))),
                }
            }
        }
    }

    let mut notes: Vec<String> = failed
        .iter()
        .map(|(where_, why)| format!("fleet chat: {where_} NOT settled: {why}"))
        .collect();
    if roster_failed {
        notes.push("fleet chat: the roster did not read; no digest was looked for".to_owned());
    }

    let mut lines = Vec::new();
    if !roster_failed && !room_rows.is_empty() {
        let now = crate::readop::now_epoch();
        let seats = discover_seats(&settings, &roster_rows, &room_rows, now);
        if !seats.is_empty() {
            let scopes: BTreeMap<String, Scope> =
                seats.iter().map(|s| (s.clone(), seat_scope(store, s, now))).collect();
            let last = last_post_ts(&room_rows, &seats, &scopes);
            let acked = |room: &str, seat: &str| {
                crate::delivery::recorded(store, room, seat, &crate::delivery::SessionKey::Every)
            };
            let found = unread_asks(&settings, &room_rows, &seats, d.window_s, &last, &acked, &scopes);
            for (seat, asks) in &found {
                lines.push(format!("{seat}: {}", digest_line(asks, d.rows)));
            }
        }
    }

    if lines.is_empty() && failed.is_empty() && !roster_failed {
        lines.push("restore-journal --positions: no seat has an ask a reboot may have hidden".to_owned());
    }
    let rc = if failed.is_empty() && !roster_failed { 0 } else { 1 };
    CliAnswer { lines, notes, rc }
}
