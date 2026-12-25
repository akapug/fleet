
use crate::readop::{py_exc_name, rooms};
use crate::render::ID_SHOWN;
use crate::rows::read_checked;
use crate::store::ChatStore;
use serde_json::Value;
use std::collections::{BTreeMap, BTreeSet};

/// The row `id` names and the key of the room that holds it, for a caller that quotes it whole. None when no one row
/// answers to the id or its lane does not read.
pub fn row_by_id(store: &ChatStore, id: &str) -> Option<(String, crate::render::Row)> {
    let (id, room) = locate_rows(store, &[id.to_owned()], "read --id").pop()?.ok()?;
    let room = crate::store::slug(&room);
    let path = store.room_key_path(&room);
    if let Ok(Some(Some(view))) = crate::span_index::read_single_row_for_display_path(&path, &id) {
        return Some((room, view.row));
    }
    let read = crate::rows::read_checked_path(store, &path);
    let row = read.rows.iter().find(|m| m.get("id").and_then(Value::as_str) == Some(id.as_str()))?.clone();
    Some((room, row))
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

/// (row id, room) or the refusal sentence, one per id in order.
pub fn locate_rows(store: &ChatStore, ids: &[String], verb: &str) -> Vec<Result<(String, String), String>> {
    let tids: Vec<String> = ids.iter().map(|t| t.trim().to_string()).collect();
    let (hits, faults) = scan(store, &tids, false);
    tids.iter()
        .map(|t| {
            resolve_rooms(t, hits.get(t).map(Vec::as_slice).unwrap_or(&[]), &faults, verb)
                .map(|(rid, rooms)| (rid, rooms.into_iter().next().unwrap_or_default()))
        })
        .collect()
}

pub(crate) fn locate_rows_for_seat(
    store: &ChatStore,
    ids: &[String],
    verb: &str,
    seat: &str,
) -> Vec<Result<(String, String), String>> {
    let tids: Vec<String> = ids.iter().map(|t| t.trim().to_string()).collect();
    let (hits, faults) = scan(store, &tids, false);
    let mut scope: Option<(BTreeSet<String>, BTreeSet<String>)> = None;
    tids.iter()
        .map(|t| {
            let (rid, rooms) = resolve_rooms(t, hits.get(t).map(Vec::as_slice).unwrap_or(&[]), &faults, verb)?;
            if rooms.len() <= 1 || seat.trim().is_empty() {
                return Ok((rid, rooms.into_iter().next().unwrap_or_default()));
            }
            let (aliases, my_lanes) = scope.get_or_insert_with(|| {
                let aliases = crate::roster::aliases_for(store, seat);
                let my_lanes = aliases.iter().map(|n| crate::store::dm_room(n)).collect();
                (aliases, my_lanes)
            });
            if let Some(own) = rooms.iter().find(|r| {
                r.starts_with(crate::store::DM_PREFIX) && crate::readop::dm_lane_allowed_for(store, my_lanes, r)
            }) {
                return Ok((rid, own.clone()));
            }
            if let Some(public) = rooms.iter().find(|r| !r.starts_with(crate::store::DM_PREFIX)) {
                return Ok((rid, public.clone()));
            }
            if let Some(party) = rooms.iter().find(|r| {
                let path = store.room_key_path(&crate::store::slug(r));
                crate::span_index::find_first_obj_by_id_path(&path, &rid)
                    .ok()
                    .flatten()
                    .is_some_and(|row| {
                        crate::readop::is_dm_sender(aliases, &row) || crate::readop::is_dm_recipient(aliases, &row)
                    })
            }) {
                return Ok((rid, party.clone()));
            }
            Ok((rid, rooms.into_iter().next().unwrap_or_default()))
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
                    let got = read_checked(store, &room);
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
            no_match(tid)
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
