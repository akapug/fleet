
use crate::readop::{py_exc_name, rooms};
use crate::render::ID_SHOWN;
use crate::rows::read_checked_render;
use crate::store::ChatStore;
use serde_json::Value;
use std::collections::{BTreeMap, BTreeSet};

pub fn row_by_id_for_seat(store: &ChatStore, id: &str, seat: &str) -> Option<(String, crate::render::Row)> {
    let (id, room) = locate_rows_for_seat(store, &[id.to_owned()], "read --id", seat).pop()?.ok()?;
    let room = crate::store::slug(&room);
    let path = store.room_key_path(&room);
    if let Ok(Some(Some(view))) = crate::span_index::read_single_row_for_display_path(&path, &id) {
        return Some((room, view.row));
    }
    let read = crate::rows::read_checked_path_render(store, &path);
    let row = read.rows.iter().find(|m| m.get("id").and_then(Value::as_str) == Some(id.as_str()))?.clone();
    Some((room, row))
}

/// Whether the chat ever held the row with this whole `id`: in some lane now, by the look `fleet chat read --id` takes, or in
/// one it was cut out of since ([`crate::rotate::rowhome_rooms_of`]).
/// None: it was not found, and a lane that does not read may hold it.
pub(crate) fn stood(store: &ChatStore, id: &str) -> Option<bool> {
    let (hits, faults) = scan(store, &[id.to_owned()], false);
    let stood = hits.values().flatten().any(|hit| hit.2) || crate::rotate::rowhome_rooms_of(store, id).contains_key(id);
    (stood || faults.is_empty()).then_some(stood)
}

/// pendingview.py NO_MATCH.
fn no_match(tid: &str) -> String {
    format!("no message matches id {}", py_quote(tid))
}

/// Python's `%r` of a str.
pub fn py_quote(s: &str) -> String {
    crate::render::py_str(&Value::Array(vec![Value::String(s.into())])).trim_start_matches('[').trim_end_matches(']').to_string()
}

fn is_row_number(t: &str) -> bool {
    t.bytes().all(|b| b.is_ascii_digit()) && t.len() < ID_SHOWN
}

fn could_be_a_made_up_end(t: &str) -> bool {
    t.len() > ID_SHOWN && t.bytes().all(|b| b.is_ascii_hexdigit())
}

fn scan_tails(store: &ChatStore, tids: &[String], hits: &Hits, faults: &BTreeSet<String>) -> BTreeMap<String, Option<String>> {
    let mut tails: BTreeMap<String, Option<String>> = BTreeMap::new();
    if !faults.is_empty() {
        return tails;
    }
    let stands_nowhere = |t: &str| hits.get(t).map(Vec::is_empty).unwrap_or(true);
    let prefixes: Vec<String> = tids.iter()
        .filter(|t| could_be_a_made_up_end(t) && stands_nowhere(t))
        .map(|t| t[..ID_SHOWN].to_string())
        .collect();
    if prefixes.is_empty() {
        return tails;
    }
    let (second, second_faults) = scan(store, &prefixes, false);
    if !second_faults.is_empty() {
        return tails;
    }
    for t in tids.iter().filter(|t| could_be_a_made_up_end(t) && stands_nowhere(t)) {
        let begins: BTreeSet<&String> = second.get(&t[..ID_SHOWN])
            .map(Vec::as_slice)
            .unwrap_or(&[])
            .iter()
            .map(|h| &h.0)
            .collect();
        let one: Vec<String> = begins.iter().copied().cloned().collect();
        tails.insert(t.clone(), if one.len() == 1 { one.into_iter().next() } else { None });
    }
    tails
}

/// (row id, room) or the refusal sentence, one per id in order.
pub fn locate_rows(store: &ChatStore, ids: &[String], verb: &str) -> Vec<Result<(String, String), String>> {
    let tids: Vec<String> = ids.iter().map(|t| t.trim().to_string()).collect();
    let (hits, faults) = scan(store, &tids, false);
    let tails = scan_tails(store, &tids, &hits, &faults);
    tids.iter()
        .map(|t| {
            resolve_rooms(t, hits.get(t).map(Vec::as_slice).unwrap_or(&[]), &faults, verb, &tails)
                .map(|(rid, rooms)| (rid, rooms.into_iter().next().unwrap_or_default()))
        })
        .collect()
}

/// Locate every id in one scan and read each matching row via `span_index::find_first_obj_by_id_path`
/// (with a per-room `read_checked_render` fallback so an unindexed room is read at most once per batch,
/// and indexed lookups never pollute the hot `chat.rows.hold` cache).
pub fn locate_and_read_rows(
    store: &ChatStore,
    ids: &[String],
    verb: &str,
) -> Vec<Result<(String, String, crate::render::Row), String>> {
    let mut fallback_rooms = BTreeMap::new();
    locate_rows(store, ids, verb)
        .into_iter()
        .map(|found| {
            let (id, room) = found?;
            let room_key = crate::store::slug(&room);
            if let Ok(Some(row)) = crate::span_index::find_first_obj_by_id_fast(store, &room_key, &id) {
                return Ok((id, room, row));
            }
            let checked = fallback_rooms
                .entry(room.clone())
                .or_insert_with(|| read_checked_render(store, &room));
            let Some(index) = checked.matching(&id).first().copied() else {
                return Err(format!("no message matches id {id} in room {room} (fleet chat read)"));
            };
            Ok((id, room, checked.rows[index].clone()))
        })
        .collect()
}

fn pick_room_for_seat(
    store: &ChatStore,
    rid: &str,
    rooms: &[String],
    aliases: &BTreeSet<String>,
    my_lanes: &BTreeSet<String>,
) -> String {
    if let Some(own) = rooms.iter().find(|r| {
        r.starts_with(crate::store::DM_PREFIX) && crate::readop::dm_lane_allowed_for(store, my_lanes, r)
    }) {
        return own.clone();
    }
    if let Some(public) = rooms.iter().find(|r| !r.starts_with(crate::store::DM_PREFIX)) {
        return public.clone();
    }
    if let Some(party) = rooms.iter().find(|r| {
        let room_key = crate::store::slug(r);
        crate::span_index::find_first_obj_by_id_fast(store, &room_key, rid)
            .ok()
            .flatten()
            .is_some_and(|row| {
                crate::readop::is_dm_sender(aliases, &row) || crate::readop::is_dm_recipient(aliases, &row)
            })
    }) {
        return party.clone();
    }
    rooms.first().cloned().unwrap_or_default()
}

pub(crate) fn locate_rows_for_seat(
    store: &ChatStore,
    ids: &[String],
    verb: &str,
    seat: &str,
) -> Vec<Result<(String, String), String>> {
    let tids: Vec<String> = ids.iter().map(|t| t.trim().to_string()).collect();
    let (hits, faults) = scan(store, &tids, false);
    let tails = scan_tails(store, &tids, &hits, &faults);
    let mut scope: Option<(BTreeSet<String>, BTreeSet<String>)> = None;
    tids.iter()
        .map(|t| {
            let (rid, rooms) = resolve_rooms(t, hits.get(t).map(Vec::as_slice).unwrap_or(&[]), &faults, verb, &tails)?;
            if rooms.len() <= 1 || seat.trim().is_empty() {
                return Ok((rid, rooms.into_iter().next().unwrap_or_default()));
            }
            let (aliases, my_lanes) = scope.get_or_insert_with(|| {
                let aliases = crate::roster::aliases_for(store, seat);
                let my_lanes = aliases.iter().map(|n| crate::store::dm_room(n)).collect();
                (aliases, my_lanes)
            });
            Ok((rid.clone(), pick_room_for_seat(store, &rid, &rooms, aliases, my_lanes)))
        })
        .collect()
}

/// Like [`locate_rows_for_seat`], but for `fleet chat ack`: when the same exact row id lives in more than one lane, prefer a lane whose row `gate.allows(room, &row)` accepts (own DM lane first, then public room, then party DM lane) before falling back to [`pick_room_for_seat`].
pub(crate) fn locate_rows_for_ack(
    store: &ChatStore,
    ids: &[String],
    verb: &str,
    seat: &str,
    gate: &crate::ackop::AckGate<'_>,
) -> Vec<Result<(String, String), String>> {
    let tids: Vec<String> = ids.iter().map(|t| t.trim().to_string()).collect();
    let (hits, faults) = scan(store, &tids, false);
    let tails = scan_tails(store, &tids, &hits, &faults);
    tids.iter()
        .map(|t| {
            let (rid, rooms) = resolve_rooms(t, hits.get(t).map(Vec::as_slice).unwrap_or(&[]), &faults, verb, &tails)?;
            if rooms.len() <= 1 || seat.trim().is_empty() {
                return Ok((rid, rooms.into_iter().next().unwrap_or_default()));
            }
            let allows_in = |r: &String| {
                let room_key = crate::store::slug(r);
                crate::span_index::find_first_obj_by_id_fast(store, &room_key, &rid)
                    .ok()
                    .flatten()
                    .is_some_and(|row| gate.allows(r, &row))
            };
            if let Some(own) = rooms.iter().find(|r| {
                r.starts_with(crate::store::DM_PREFIX)
                    && crate::readop::dm_lane_allowed_for(store, &gate.my_lanes, r)
                    && allows_in(r)
            }) {
                return Ok((rid, own.clone()));
            }
            if let Some(public) = rooms.iter().find(|r| !r.starts_with(crate::store::DM_PREFIX) && allows_in(r)) {
                return Ok((rid, public.clone()));
            }
            if let Some(party) = rooms.iter().find(|r| r.starts_with(crate::store::DM_PREFIX) && allows_in(r)) {
                return Ok((rid, party.clone()));
            }
            Ok((rid.clone(), pick_room_for_seat(store, &rid, &rooms, &gate.aliases, &gate.my_lanes)))
        })
        .collect()
}

/// A directive slug can be all digits. Prove that no chat id starts with it, even then;
/// ordinary locate still treats short numbers as row numbers, not prefixes.
pub(crate) fn prefix_absent(store: &ChatStore, prefix: &str) -> bool {
    let (hits, faults) = scan(store, &[prefix.to_string()], true);
    faults.is_empty() && hits.get(prefix).is_some_and(Vec::is_empty)
}

type Hits = BTreeMap<String, Vec<(String, String, bool)>>;

fn scan(store: &ChatStore, tids: &[String], numeric_prefixes: bool) -> (Hits, BTreeSet<String>) {
    let mut hits: Hits = tids.iter().filter(|t| !t.is_empty()).map(|t| (t.clone(), Vec::new())).collect();
    let mut faults: BTreeSet<String> = BTreeSet::new();
    if !hits.is_empty() {
        let mut lanes = Vec::new();
        for (dm, kind) in [(false, "room-namespace"), (true, "dm-namespace")] {
            match rooms(store, dm) {
                Ok(mut got) => lanes.append(&mut got),
                Err(e) => {
                    let _ = py_exc_name(&e);
                    faults.insert(kind.into());
                }
            }
        }
        let prefixes: Vec<String> = hits.keys().filter(|t| t.len() >= 4 && (numeric_prefixes || !is_row_number(t))).cloned().collect();
        let asked: BTreeSet<String> = hits.keys().cloned().collect();
        for room in lanes {
            match crate::rowindex::scan_room(store, &room, &asked, &prefixes) {
                crate::rowindex::RoomScan::Covered { found, fault } => {
                    faults.extend(fault);
                    for (tid, rid, exact) in found {
                        if let Some(list) = hits.get_mut(&tid) {
                            list.push((rid, room.clone(), exact));
                        }
                    }
                }
                crate::rowindex::RoomScan::Suspect => {
                    let got = read_checked_render(store, &room);
                    faults.extend(got.fault.clone());
                    crate::rowindex::build(store, &room, &got);
                    for rid in got.rows.iter().filter_map(|m| m.get("id").map(crate::render::py_str).filter(|s| !s.is_empty() && s != "None")) {
                        if let Some(list) = hits.get_mut(&rid) {
                            list.push((rid.clone(), room.clone(), true));
                        }
                        for t in prefixes.iter().filter(|t| t.as_str() != rid.as_str() && rid.starts_with(t.as_str())) {
                            hits.get_mut(t).unwrap().push((rid.clone(), room.clone(), false));
                        }
                    }
                }
            }
        }
    }
    (hits, faults)
}

fn resolve_rooms(
    tid: &str,
    hits: &[(String, String, bool)],
    faults: &BTreeSet<String>,
    verb: &str,
    tails: &BTreeMap<String, Option<String>>,
) -> Result<(String, Vec<String>), String> {
    if tid.is_empty() {
        return Err(format!("{verb} needs a message id (fleet chat read shows ids)"));
    }
    let exact: Vec<&(String, String, bool)> = hits.iter().filter(|h| h.2).collect();
    if is_row_number(tid) && exact.is_empty() {
        return Err(format!("{} is a row number, not a message id \u{2014} {verb} takes the id `fleet chat read` prints beside the row's [n] ({ID_SHOWN} characters)", py_quote(tid)));
    }
    let kinds = || faults.iter().cloned().collect::<Vec<_>>().join(", ");
    if exact.is_empty() && !hits.is_empty() && !faults.is_empty() {
        return Err(format!("{} resolves by PREFIX and uniqueness cannot be proven \u{2014} {} could not be read, which is where a second match would hide. Use the full id, or repair that and retry", py_quote(tid), kinds()));
    }
    let chosen: Vec<&(String, String, bool)> = if exact.is_empty() { hits.iter().collect() } else { exact };
    if chosen.is_empty() {
        return Err(if faults.is_empty() {
            match tails.get(tid).and_then(Option::as_ref) {
                Some(full) => format!("{}; the row that begins so is {}", no_match(tid), full),
                None => format!("{} (fleet chat read)", no_match(tid)),
            }
        } else {
            format!("cannot prove {} is absent \u{2014} {} could not be read; repair that and retry rather than re-typing the id", py_quote(tid), kinds())
        });
    }
    if chosen.iter().map(|h| &h.0).collect::<BTreeSet<_>>().len() > 1 {
        return Err(format!("id {} is ambiguous \u{2014} use more of it", py_quote(tid)));
    }
    let mut rooms = Vec::new();
    for h in &chosen {
        if !rooms.iter().any(|r| r == &h.1) {
            rooms.push(h.1.clone());
        }
    }
    Ok((chosen[0].0.clone(), rooms))
}

#[cfg(all(test, target_os = "linux"))]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn locate_and_read_rows_uses_rowindex_pread_without_full_room_scan() {
        let dir = std::env::temp_dir().join(format!("g5-locate-pread-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let chat_dir = dir.join("chat");
        std::fs::create_dir_all(&chat_dir).unwrap();
        let store = ChatStore::new(&chat_dir, &dir);
        let room = "big-locate";
        let path = store.room_path(room);
        let pad = "p".repeat(1800);
        let mut body = String::new();
        let target_id = "beef00001234";
        for i in 0..1000u32 {
            let id = if i == 999 { target_id.to_owned() } else { format!("{i:012x}") };
            body.push_str(&json!({"id": id, "ts": "2026-12-25T10:00:00Z", "from": "ann", "text": pad}).to_string());
            body.push('\n');
        }
        std::fs::write(&path, &body).unwrap();
        assert!(body.len() > 1_800_000, "fixture must exceed 1.8 MB, got {}", body.len());

        // Build rowindex via read_checked_render + rowindex::build, then drop hot caches by locating from a fresh store path?
        // Instead, read_checked_render populates rowindex; clear span_index via a second room or cold path without warming span_index!
        let checked = crate::rows::read_checked_render(&store, room);
        crate::rowindex::build(&store, room, &checked);

        let r0 = fleetd_infra::proc::thread_read_bytes().expect("rchar");
        let got = locate_and_read_rows(&store, &[target_id.to_owned()], "read");
        let delta = fleetd_infra::proc::thread_read_bytes().expect("rchar").saturating_sub(r0);
        let (id, found_room, row) = got.into_iter().next().unwrap().expect("row located");
        assert_eq!((id.as_str(), found_room.as_str()), (target_id, room));
        assert_eq!(row.get("from").and_then(Value::as_str), Some("ann"));
        assert!(
            delta < 256 * 1024,
            "locate_and_read_rows read {delta} B over {} B indexed room (expected < 256 KiB via rowindex pread)",
            body.len()
        );
        let _ = std::fs::remove_dir_all(&dir);
    }
}
