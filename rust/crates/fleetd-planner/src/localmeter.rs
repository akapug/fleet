//! Under `capacity.local_min_lane_tps` the ceiling steps DOWN a lane per pass; at or over it, UP one lane per pass, never
//! past the authorized cap (an uncapped seat: `fleetd_infra::DECLARED_UNCAPPED_WIDTH`). A missing, stale or unread file is
//! UNKNOWN, never 0 and never unlimited.
//!
//! The previous ceiling lives between board passes in `<state root>/.state/local-meter-ceiling.json` (read by [`read_prev`],
//! written by [`write_prev`]); `apply` steps each local seat from it and stores the new ceilings back. A seat is metered
//! when the file holds a row for it or it is listed in `capacity.local_meter_seats`; every other seat keeps the fallback.

use crate::ceilings::{Ceiling, Seat};
use crate::settings::Settings;
use fleetd_infra::fs::{create_private_dirs, read_no_follow, replace_atomic, ReplaceOptions};
use fleetd_infra::time::UtcTimestamp;
use serde_json::Value;
use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

/// The shipped meter file under HOME (`capacity.local_meter_path`'s default).
const DEFAULT_METER_PATH: &str = ".fleet/_global/.state/local-engine-meter.json";
const DEFAULT_MIN_LANE_TPS: f64 = 20.0;
/// Three times the publisher's 60 s cadence (180 s).
const DEFAULT_MAX_AGE_S: f64 = 180.0;
/// The bound one meter-file read is held to (a small JSON document; past any real reading by a wide margin).
const METER_MAX_BYTES: u64 = 1 << 20;
/// The file the previous ceiling lives in between board passes, under `<state root>/.state`.
const PREV_FILE: &str = ".state/local-meter-ceiling.json";

/// One engine row of the meter file, for the seat it serves.
#[derive(Clone, Debug, PartialEq)]
pub struct EngineRow {
    pub engine: String,
    pub seat: String,
    /// `ok` or `idle` (no signal: tok/s null); an `unread` row never reads as a row.
    pub state: String,
    pub lanes_running: Option<i64>,
    /// Median per-lane decode tok/s over `window_s`; None only when `state` is `idle`.
    pub tok_s_per_lane_median: Option<f64>,
    pub window_s: Option<f64>,
    /// Unix seconds of the publisher's last /metrics read.
    pub read_at: f64,
}

/// The meter file: `capacity.local_meter_path` (`~/` is `home`; shipped `~/.fleet/_global/.state/local-engine-meter.json`).
pub fn meter_path(home: &Path, s: &Settings) -> PathBuf {
    let configured = s.text("capacity.local_meter_path");
    let configured = if configured.is_empty() { DEFAULT_METER_PATH } else { configured.as_str() };
    if configured.starts_with('/') {
        PathBuf::from(configured)
    } else if let Some(rest) = configured.strip_prefix("~/") {
        home.join(rest)
    } else {
        home.join(configured)
    }
}

/// The per-lane tok/s bar (`capacity.local_min_lane_tps`, shipped 20).
fn min_lane_tps(s: &Settings) -> f64 {
    s.number("capacity.local_min_lane_tps").unwrap_or(DEFAULT_MIN_LANE_TPS)
}

/// The authorized ceiling a measured one never passes: the seat's cap, or an uncapped seat's
/// `fleetd_infra::DECLARED_UNCAPPED_WIDTH` (12), never unlimited.
fn authorized_cap(seat: &Seat<'_>, _s: &Settings) -> Option<i64> {
    match seat.cap {
        Some(n) => Some(n),
        None if seat.uncapped => Some(fleetd_infra::DECLARED_UNCAPPED_WIDTH),
        None => None,
    }
}

/// The fresh engine row for `seat`, or why it did not read (missing, malformed, a stale `written_at`, no row, `unread`, an ok row
/// with no speed).
pub fn read_meter(path: &Path, seat: &str, now: f64, _s: &Settings) -> Result<EngineRow, String> {
    let name = path.file_name().and_then(|n| n.to_str()).unwrap_or("local-engine-meter.json");
    let (bytes, _) = read_no_follow(path, METER_MAX_BYTES, false)
        .map_err(|e| format!("the local-engine meter {name} did not read ({}): its path is {}", e, path.display()))?;
    let doc: Value = fleetd_infra::json::decode(&bytes)
        .map_err(|e| format!("the local-engine meter {name} is malformed ({e})"))?;
    let written = doc.get("written_at").and_then(Value::as_str).unwrap_or_default();
    let written_at = UtcTimestamp::parse_iso_utc(written)
        .map(UtcTimestamp::as_unix_f64)
        .ok_or_else(|| format!("the local-engine meter {name} is malformed: written_at {written:?} does not read as an instant"))?;
    let age = now - written_at;
    // A `written_at` further ahead than the publisher's cadence is a clock disagreement, not a fresh reading; only a
    // reading older than the bound is stale.
    if age > DEFAULT_MAX_AGE_S {
        return Err(format!("the local-engine meter {name} is stale: written {} s ago, over {} s",
                           age as i64, DEFAULT_MAX_AGE_S as i64));
    }
    let engines = doc.get("engines").and_then(Value::as_array)
        .ok_or_else(|| format!("the local-engine meter {name} is malformed: no engines array"))?;
    let row = engines.iter().find(|e| e.get("seat").and_then(Value::as_str) == Some(seat))
        .ok_or_else(|| format!("the local-engine meter {name} holds no row for {seat}"))?;
    let state = row.get("state").and_then(Value::as_str).unwrap_or_default();
    if state == "unread" {
        return Err(format!("the local-engine meter row for {seat} is unread"));
    }
    if state != "ok" && state != "idle" {
        return Err(format!("the local-engine meter row for {seat} is malformed: state {state:?} is not ok or idle"));
    }
    let read_at = row.get("read_at").and_then(Value::as_str).and_then(UtcTimestamp::parse_iso_utc).map(UtcTimestamp::as_unix_f64);
    let tok = row.get("tok_s_per_lane_median").and_then(Value::as_f64);
    if state == "ok" {
        match tok {
            Some(t) if t > 0.0 => {}
            _ => return Err(format!("the local-engine meter row for {seat} is ok with no speed (tok_s_per_lane_median null or 0): \
                                     no reading, never a measured 0")),
        }
    }
    Ok(EngineRow {
        engine: row.get("engine").and_then(Value::as_str).unwrap_or_default().to_owned(),
        seat: seat.to_owned(),
        state: state.to_owned(),
        lanes_running: row.get("lanes_running").and_then(Value::as_i64),
        tok_s_per_lane_median: tok,
        window_s: row.get("window_s").and_then(Value::as_f64),
        read_at: read_at.unwrap_or(written_at),
    })
}

/// This pass's ceiling for a local seat from its previous ceiling (None on the first pass) and its meter.
///
/// - An unread meter is UNKNOWN: no cap, not the fallback, saying UNKNOWN and why.
/// - `idle` (no signal) holds the previous ceiling; with none, what runs, at least one lane.
/// - `ok` under the bar steps down one lane, never below 1 and never above the previous; at or over it steps up one lane,
///   never past the authorized cap. The first pass starts from what runs. The source names the tok/s, the bar setting and the
///   engine; the pool is the engine.
pub fn next_ceiling(seat: &Seat<'_>, prev: Option<i64>, meter: Result<&EngineRow, &str>, s: &Settings) -> Ceiling {
    let running = seat.running.unwrap_or(0).max(0);
    let bar = min_lane_tps(s);
    let bound = authorized_cap(seat, s);
    let row = match meter {
        Ok(row) => row,
        Err(why) => {
            return Ceiling { why: Some(format!("UNKNOWN: {why}")), ..Ceiling::default() };
        }
    };
    let ceiling = |cap: Option<i64>, source: String| Ceiling {
        cap,
        pool_id: Some(row.engine.clone()),
        source: Some(source),
        ..Ceiling::default()
    };
    if row.state == "idle" {
        let cap = prev.or(Some(running)).map(|c| c.max(1)).map(|c| bound.map_or(c, |b| c.min(b)));
        return ceiling(cap, format!("{} idle: the engine is idle (no signal), the ceiling holds {}", row.engine, row.engine));
    }
    let tps = row.tok_s_per_lane_median.unwrap_or(0.0);
    let start = prev.unwrap_or(running).max(1);
    // Under the bar the ceiling is min(previous, what runs) minus one lane, never below 1; at or over it, the previous
    // ceiling plus one, never past the authorized cap. The first pass (no previous) starts from what runs.
    let cap = if tps < bar {
        let base = prev.map(|p| p.min(running)).unwrap_or(running);
        (base - 1).max(1)
    } else {
        start + 1
    };
    let cap = bound.map_or(cap, |b| cap.min(b));
    let direction = if tps < bar { "under" } else { "over" };
    ceiling(Some(cap), format!("{} {} the bar capacity.local_min_lane_tps {} at {tps} tok/s per lane (engine {})",
                               row.engine, direction, bar as i64, row.engine))
}

/// The seats a meter reads for: those listed in `capacity.local_meter_seats` (default empty), or whose meter file holds a row.
fn metered<'a>(seats: &'a [Seat<'a>], path: &Path, s: &Settings) -> Vec<&'a Seat<'a>> {
    let declared = s.words("capacity.local_meter_seats");
    let file_rows: Vec<String> = fleetd_infra::json::decode::<Value>(&read_no_follow(path, METER_MAX_BYTES, false).map(|(b, _)| b).unwrap_or_default())
        .ok()
        .and_then(|d| d.get("engines").cloned())
        .and_then(|e| e.as_array().cloned())
        .map(|rows| rows.iter().filter_map(|r| r.get("seat").and_then(Value::as_str).map(str::to_owned)).collect())
        .unwrap_or_default();
    seats.iter().filter(|seat| declared.iter().any(|d| d == seat.name) || file_rows.iter().any(|f| f == seat.name)).collect()
}

/// The reading's instant as the whole-second UTC stamp written beside the ceiling it produced (`YYYY-MM-DDTHH:MM:SSZ`, the
/// bytes [`UtcTimestamp::format_utc_seconds`] writes and [`UtcTimestamp::parse_utc_seconds`] reads back): two readings
/// inside one second are one reading. A stamp outside years 0001-9999 reads as the epoch.
fn reading_stamp(read_at: f64) -> String {
    let secs = if read_at.is_finite() { read_at.floor() as i64 } else { i64::MIN };
    UtcTimestamp::from_unix_parts(secs, 0)
        .unwrap_or_else(|| UtcTimestamp::from_unix_parts(0, 0).expect("the epoch is inside years 0001-9999"))
        .format_utc_seconds()
}

/// The previous ceiling between board passes (`<state root>/.state/local-meter-ceiling.json`): the lanes last measured for
/// `seat`, and the reading (`at`) those lanes came from. An absent, malformed or unreadable file is no previous ceiling
/// (every seat starts from what runs), never an error.
pub fn read_prev(state_root: &Path, seat: &str) -> Option<(i64, String)> {
    let path = state_root.join(PREV_FILE);
    let Ok((bytes, _)) = read_no_follow(&path, METER_MAX_BYTES, false) else { return None };
    let Ok(doc) = fleetd_infra::json::decode::<Value>(&bytes) else { return None };
    let seats = doc.get("seats").and_then(Value::as_object)?;
    let entry = seats.get(seat)?;
    let lanes = entry.get("lanes").and_then(Value::as_i64)?;
    let at = entry.get("at").and_then(Value::as_str)?;
    Some((lanes, at.to_owned()))
}

/// Store the ceilings this pass measured, each with the reading's instant, so the next pass steps from them. A write that
/// does not land leaves the previous file whole (the next pass then starts from what runs); the read side never errors on it.
/// Entries this call did not measure (a filtered `--project`/`--all` board, a seat whose meter did not read) stay as they
/// were: the file merges this call's seats into the stored ones, never replaces them.
fn write_prev(state_root: &Path, ceilings: &BTreeMap<String, (i64, String)>, roster: &[Seat<'_>], fresh: &BTreeSet<&str>) {
    let path = state_root.join(PREV_FILE);
    let mut seats: serde_json::Map<String, Value> = read_no_follow(&path, METER_MAX_BYTES, false)
        .ok()
        .and_then(|(bytes, _)| fleetd_infra::json::decode::<Value>(&bytes).ok())
        .and_then(|doc| doc.get("seats").and_then(Value::as_object).cloned())
        .unwrap_or_default()
        .into_iter()
        .filter(|(_, v)| v.get("lanes").and_then(Value::as_i64).is_some() && v.get("at").and_then(Value::as_str).is_some())
        .collect();
    // The board includes every spender even under --project. Replace only the card shares
    // of freshly measured families, including holders that disappeared from that roster.
    let families: BTreeMap<_, _> = roster.iter().filter_map(|x| Some((x.name, x.family?))).collect();
    seats.retain(|k, v| {
        let Some(name) = k.strip_prefix("card:") else { return true };
        // Older entries had no family. Retire them only for a seat we can place.
        !v["family"].as_str().or_else(|| families.get(name).copied()).is_some_and(|f| fresh.contains(f))
    });
    for (k, (lanes, at)) in ceilings {
        let mut entry = serde_json::json!({"lanes": lanes, "at": at});
        if let Some(family) = k.strip_prefix("card:").and_then(|name| families.get(name)) {
            entry["family"] = Value::from(*family);
        }
        seats.insert(k.clone(), entry);
    }
    let doc = serde_json::json!({"v": 1, "seats": seats});
    let Ok(encoded) = fleetd_infra::json::encode(&doc) else { return };
    if let Some(parent) = path.parent() { let _ = create_private_dirs(parent); }
    let _ = replace_atomic(&path, &encoded, ReplaceOptions { mode: 0o644 });
}

/// The ceiling a pass over a reading already stepped holds: the stored lane count, bounded by the seat's authorized cap
/// and at least one lane, never stepped a second time from the same reading.
fn hold_ceiling(seat: &Seat<'_>, lanes: i64, row: &EngineRow, s: &Settings) -> Ceiling {
    let cap = lanes.max(1).min(authorized_cap(seat, s).unwrap_or(i64::MAX));
    let why = match row.tok_s_per_lane_median {
        Some(tps) => format!("{} holds the ceiling {cap} on the same reading ({tps} tok/s per lane; engine {})", row.engine, row.engine),
        None => format!("{} holds the ceiling {cap} on the same idle reading (engine {})", row.engine, row.engine),
    };
    Ceiling {
        cap: Some(cap),
        pool_id: Some(row.engine.clone()),
        source: Some(why),
        ..Ceiling::default()
    }
}

/// Where the store keeps the share of an agent with no word; the door reads it back (crate::capacity).
fn card_key(seat: &str) -> String {
    format!("card:{seat}")
}

/// Zero with a reading binds; the old off-card marker (0, "") does not.
pub(crate) fn card_share(root: &Path, seat: &str) -> Option<(i64, String)> {
    read_prev(root, &card_key(seat)).filter(|(n, at)| *n >= 0 && !at.is_empty())
}

fn share_cards<'a>(ceilings: &mut BTreeMap<String, Ceiling>, next: &mut BTreeMap<String, (i64, String)>, seats: &[Seat<'a>],
               path: &Path, state_root: &Path, now: f64, s: &Settings) -> BTreeSet<&'a str> {
    let mut fresh = BTreeSet::new();
    let doc = read_no_follow(path, METER_MAX_BYTES, false).ok().and_then(|(b, _)| fleetd_infra::json::decode::<Value>(&b).ok());
    let rows: Vec<&str> = doc.iter().filter_map(|d| d.get("engines")?.as_array()).flatten().filter_map(|r| r.get("seat")?.as_str()).collect();
    let held = |name: &str| card_share(state_root, name);
    // With no meter file at all, the shares held say who is on a card.
    let on_card = |x: &&Seat<'_>| if rows.is_empty() { held(x.name).is_some() } else { rows.contains(&x.name) };
    let families: BTreeSet<&str> = seats.iter().filter(on_card).filter_map(|x| x.family).collect();
    let step = s.number("capacity.lane_step_max").or_else(|| Settings::empty().number("capacity.lane_step_max"))
        .filter(|n| *n >= 1.0).map(|n| n as i64);
    for family in families {
        let users: Vec<&Seat<'_>> = seats.iter().filter(|x| x.family == Some(family)).collect();
        let (sharers, others): (Vec<&Seat<'_>>, Vec<&Seat<'_>>) =
            users.iter().copied().partition(|x| !x.word && !x.parked && x.running.is_some() && x.need.is_some());
        let cards: Vec<&str> = users.iter().map(|x| x.name).filter(|n| rows.contains(n)).collect();
        if sharers.is_empty() {
            // Retire the last holder without stepping an engine nobody is sharing. Unread free-slot memos (no seat at all
            // has a runner count) or an unread task fold (a live seat with no queue) are not an empty card: keep the shares.
            let unread = seats.iter().all(|x| x.running.is_none())
                || users.iter().any(|x| !x.word && !x.parked && x.running.is_some() && x.need.is_none());
            if !unread && !cards.is_empty() && cards.iter().all(|name| read_meter(path, name, now, s).is_ok()) {
                fresh.insert(family);
            }
            continue;
        }
        let total: i64 = users.iter().filter_map(|x| x.running).sum();
        let mut card = if cards.is_empty() { Err("the local-engine meter holds no row for this card".to_owned()) }
                       else { Ok((0, String::new(), String::new())) };
        for name in &cards {
            card = card.and_then(|(sum, engines, _)| {
                let row = read_meter(path, name, now, s)?;
                let (key, stamp) = (format!("engine:{}", row.engine), reading_stamp(row.read_at));
                let prev = read_prev(state_root, &key);
                let running = total / cards.len() as i64;
                let lanes = match &prev {
                    Some((lanes, at)) if *at == stamp => *lanes,
                    _ => {
                        let all = Seat { running: Some(running), ..Seat::default() };
                        let got = next_ceiling(&all, prev.as_ref().map(|p| p.0), Ok(&row), s).cap.unwrap_or(1);
                        prev.map_or(got, |(had, _)| got.min(had.max(running + step.unwrap_or(1))))
                    }
                };
                next.insert(key, (lanes, stamp.clone()));
                Ok((sum + lanes, format!("{engines} {}", row.engine), stamp))
            });
        }
        match card {
            Ok((lanes, engines, stamp)) => {
                fresh.insert(family);
                // Several promises can exceed i64 even though each fits. Keep the exact shortfall.
                let mut words = Vec::new();
                let mut reserved = 0_i128;
                for x in others {
                    let mut held = x.running.unwrap_or(0).max(0);
                    if x.word {
                        let width = authorized_cap(x, s).unwrap_or(0);
                        words.push(format!("{}={width}", x.name));
                        held = held.max(width);
                    }
                    reserved += i128::from(held);
                }
                let balance = i128::from(lanes) - reserved;
                let room = balance.max(0) as i64;
                let shortage = if balance < 0 && !words.is_empty() {
                    format!("; shortfall {} after reserving words ({}) and runners", -balance, words.join(", "))
                } else { String::new() };
                // Bound growth before filling. A repeated reading cannot grow a share at all.
                let open: Vec<Seat<'_>> = sharers.iter().map(|x| {
                    let before = held(x.name);
                    let from = before.as_ref().map_or(x.running.unwrap_or(0).max(1), |b| b.0);
                    let same = before.is_some_and(|(_, at)| at == stamp);
                    // With no queue, leave one place. follow_work still charges any draining runners.
                    let ready = x.need.unwrap_or(0);
                    let demand = if ready > 0 { x.running.unwrap_or(0).saturating_add(ready) } else { 1 };
                    let top = if same { from } else { step.map_or(demand, |k| from.saturating_add(k)) };
                    // Even when not every seat fits a cushion, fill up to one for an idle seat, never beyond it.
                    Seat { need: Some(demand), cap: Some(top.min(demand)), step_from: Some(from), ..(*x).clone() }
                }).collect();
                // A spare lane per seat must not force a larger cut elsewhere. Keep the
                // step alone if that fits; only a tighter budget forces a faster drop.
                let minimum = |x: &Seat<'_>| {
                    step.map_or(0, |k| (x.step_from.unwrap_or(0) - k).max(0)).min(x.cap.unwrap_or(0))
                };
                let cushion = |x: &Seat<'_>| {
                    if x.cap == x.step_from { x.step_from.unwrap_or(0) } else { minimum(x).max(1) }
                };
                // follow_work can defer a refill, but not a floor. Test the floor alongside
                // runners that still occupy the card even when their new target is smaller.
                let fits = |floor: &dyn Fn(&Seat<'_>) -> i64| {
                    open.iter().map(|x| floor(x).max(x.running.unwrap_or(0))).sum::<i64>() <= room
                };
                let start: &dyn Fn(&Seat<'_>) -> i64 = if fits(&cushion) {
                    &cushion
                } else if fits(&minimum) {
                    &minimum
                } else {
                    &|_| 0
                };
                // When even one each will not fit, a real row beats an idle seat's single place.
                let active: BTreeSet<_> = sharers.iter().filter(|x| x.need > Some(0) || x.running > Some(0)).map(|x| x.name).collect();
                let split = crate::ceilings::follow_work(&open.iter().collect::<Vec<_>>(), room, &BTreeMap::new(), start, step, &|name| active.contains(name));
                for x in &sharers {
                    let share = split[x.name];
                    next.insert(card_key(x.name), (share, stamp.clone()));
                    // The row's own seat keeps one stored number, which the lead's plan reads under its name.
                    if rows.contains(&x.name) {
                        next.insert(x.name.to_owned(), (share, stamp.clone()));
                    }
                    let source = format!("{share} of the {lanes} places the local card{engines} carries, shared by waiting work (read {stamp}){shortage}");
                    ceilings.insert(x.name.to_owned(), Ceiling { cap: Some(share), pool_id: Some(engines.trim().to_owned()),
                                                                 source: Some(source), ..Ceiling::default() });
                }
            }
            Err(why) => {
                for x in &sharers {
                    let c = match held(x.name) {
                        Some((share, at)) => Ceiling { cap: Some(share), source: Some(format!("no fresh card reading ({why}): the last share {share} stands, read {at}")),
                                                       ..Ceiling::default() },
                        None if cards.is_empty() => continue,
                        None => Ceiling { why: Some(format!("UNKNOWN: {why}; the default place stands")), ..Ceiling::default() },
                    };
                    ceilings.insert(x.name.to_owned(), c);
                }
            }
        }
    }
    fresh
}

/// The board's local seats (board.rs, over crate::ceilings::seat_caps): a seat whose meter row reads takes the stepped
/// ceiling in place of the no-pool fallback. A seat listed in `capacity.local_meter_seats` whose meter did not read is
/// UNKNOWN (never the fallback), and a seat whose row is stale reads UNKNOWN too. Each pass steps from the previous ceiling
/// ([`read_prev`]) and stores the new ones back with the instant of the reading they came from ([`write_prev`]): a pass over
/// the same reading holds that ceiling instead of stepping a second time from it. A pass that measured nothing metered
/// leaves the file as it found it. Here `Seat::need` is `could_start`: waiting rows only, without runners or past usage.
pub fn apply(mut ceilings: BTreeMap<String, Ceiling>, seats: &[Seat<'_>], state_root: &Path, home: &Path, now: f64, s: &Settings)
             -> BTreeMap<String, Ceiling> {
    let path = meter_path(home, s);
    let mut next = BTreeMap::new();
    for seat in metered(seats, &path, s) {
        let meter = read_meter(&path, seat.name, now, s);
        let viewed = match &meter {
            Ok(row) => Ok(row),
            Err(why) => Err(why.as_str()),
        };
        // The previous ceiling is the one the last READING produced: a pass over the same reading (the publisher rewrites
        // the file every minute, a board may be drawn twice inside one) holds it instead of stepping a second time from it.
        // An unread meter steps from nothing, and leaves the file as it found it, so the next pass that reads still steps
        // from the last measured ceiling.
        let prev = match &meter {
            Ok(_) => read_prev(state_root, seat.name),
            Err(_) => None,
        };
        let stamp = meter.as_ref().ok().map(|row| reading_stamp(row.read_at));
        let c = match (&meter, &prev, &stamp) {
            // A pass over the reading the stored ceiling came from holds that ceiling; it never steps twice from one
            // reading (a board drawn twice inside one publisher minute).
            (Ok(row), Some((lanes, at)), Some(now_stamp)) if at == now_stamp => hold_ceiling(seat, *lanes, row, s),
            _ => next_ceiling(seat, prev.as_ref().map(|(lanes, _)| *lanes), viewed, s),
        };
        if let (Some(cap), Ok(_), Some(now_stamp)) = (c.cap, &meter, stamp) {
            next.insert(seat.name.to_owned(), (cap, now_stamp));
        }
        ceilings.insert(seat.name.to_owned(), c);
    }
    let fresh = share_cards(&mut ceilings, &mut next, seats, &path, state_root, now, s);
    if !next.is_empty() {
        write_prev(state_root, &next, seats, &fresh);
    }
    ceilings
}