//! The DEAF-seat wake (gen3 `fleetd/seats/beacons.py` `Beacons.deaf_wake`, lane/deaf-wake-lead-1205; ruling
//! cred-steward-seat-next 12-05 8:35pm PT).
//!
//! THE CLASS. A seat takes its one-shot beacon wake, ends its turn without re-arming, and goes DEAF for hours while rows
//! addressed to it pile up; nothing wakes it and nothing tells its lead. Measured 12-05: a codex seat of another project DEAF
//! 5:53pm to 8:34pm PT with 6 queued items; a Claude Code seat on a DeepSeek proxy DEAF three times in one evening (2.1 h, 40 min,
//! 30 min), missing two assignments; `fleet beacons` counted 8 DEAF all evening and posted only an FYI to #seats
//! addressed to nobody.
//!
//! THE CURE, one episode at a time. A seat the census reads DEAF (a live agent, no beacon, not a pane-only seat) for more
//! than `beacons.deaf_wake_after_min` with addressed rows it has not read gets, ONCE per DEAF episode:
//!   * one wake line through the `fleet seat type` door (`fleetd_seats::duty::type_as`: the hold gate, the empty-box
//!     proof and the presence notice-and-stash box), telling it to re-arm its wait in the background and read the rows;
//!   * one row to its lead naming the seat, the minutes DEAF, the unread count and why the wake line did not go in: a wake
//!     that went in pages nobody (12-09 22:58Z, the lead: "page only if that also fails"). The door it types through
//!     rebinds a seat whose recorded pane Orca calls stale and types once more (`fleetd_seats::duty::seat_type_as`), so a
//!     stale handle alone no longer pages.
//!
//! An episode opens on the first sweep that reads the seat DEAF and closes on the first that reads it anything else but
//! UNPROVEN (a one-shot beacon the wake itself consumed leaves the next sample unable to prove it live, and an UNPROVEN
//! sample must not reopen the episode and wake it again). A RESTING seat is not DEAF; a held seat (frozen, resting, a
//! wall) answers Held at the door, so nothing is typed, no row is posted and nothing is latched while the hold stands.
//!
//! THE HELD SEAT (owner 12-08 1:56pm PT: "the system handles me manually stopping agent beacons and closing their panes
//! very badly"). A seat the owner holds or closes (`fleet seat close`, the console's hold switch, `fleet seat rest`) reads
//! RESTING: nothing above wakes it or nags about its beacon. Its rows are not left to pile up unseen either: while
//! `seats.rest_rows_to` is `lead` (the shipped value), a room row posted to it is routed to its lead as the post writes it
//! (postop.rs route_rested), and a sweep that finds INFLOW (owed rows stamped since its rest began, each (room, id) once)
//! posts ONE row to that lead naming the seat, its rest, the inflow and the older backlog apart, and again only when a
//! newer inflow row arrives (a DM, a machine row); a backlog the census reads further into pages nobody. `hold` leaves
//! them for its resume. The count and the newest stamp it paged are latched under `held:<seat>` and dropped when the
//! rest ends.
//!
//! The latch is `<global>/.state/beacons-deaf-wake.json`, {seat: {since, woke, paged, wake}}: the wake is spent on its
//! attempt (one line per episode, whatever the door said), the lead row only on its receipt (a lost post is retried next
//! sweep under the same key, so the chat store's keyed door refuses a duplicate). An unreadable latch acts on nothing.

use std::path::{Path, PathBuf};

use fleetd_seats::duty::TypeAs;
use serde_json::{json, Map, Value};

use crate::beaconcensus::{age, remedy};

/// The latch file under the fleet's global dir.
pub const LATCH: [&str; 2] = [".state", "beacons-deaf-wake.json"];

/// The label the door marks the wake line with and the lead row is posted under (gen3 beacons `SENDER`).
pub const SENDER: &str = crate::beaconcensus::SENDER;

/// What a sweep acts through: the door, the lead read, the keyed post.
pub trait Seams {
    /// One line into the seat's pane through the `fleet seat type` door, marked `[from beacons]`.
    fn type_wake(&self, seat: &str, text: &str) -> TypeAs;
    /// The lead a row about `seat` names: its project lead, else the escalation lead; never the seat itself.
    fn lead(&self, seat: &str) -> Option<String>;
    /// The seat's own beacon arm in words (`beaconcensus::own_arm`): the one-shot where the front reads no record.
    fn arm(&self, seat: &str) -> String {
        remedy(seat)
    }
    /// One keyed machine row into #seats; `Ok(true)` on a receipt (or a row the key already holds).
    fn post(&self, text: &str, key: &str) -> Result<bool, String>;
    /// The `fleet seat state` verdict word of each named seat, read over duty 2's one census walk a pass, keyed by the
    /// seat name as given. Empty where the front serves no seat reads (a test seam, a front without duty 2): the review
    /// rerouter then falls back to the roster's own fields, as before 12-12.
    fn seat_states(&self, _names: &[String]) -> std::collections::BTreeMap<String, String> {
        std::collections::BTreeMap::new()
    }
}

/// What the latch says of a wake line the door typed: a seat whose wake went in is not paged.
pub const WENT_IN: &str = "a wake line went into its pane (fleet seat type)";

/// One seat a sweep owes something this pass.
#[derive(Debug, Clone, PartialEq)]
pub struct Due {
    pub seat: String,
    pub since: f64,
    pub minutes: i64,
    pub unread: usize,
    pub wake: bool,
    pub page: bool,
}

fn num(v: Option<&Value>) -> Option<f64> { v.and_then(Value::as_f64).filter(|f| f.is_finite()) }
fn flag(m: &Map<String, Value>, k: &str) -> bool { m.get(k).and_then(Value::as_bool).unwrap_or(false) }
fn seat_of(row: &Value) -> Option<&str> { row.get("seat").and_then(Value::as_str).filter(|s| !s.is_empty()) }
/// The seat's unread addressed rows: each (room, id) the census saw counted once (a room the census lists under two
/// names counted 41 of fleet-rebuild-neon's 1302 twice on 12-12), else one per owed stamp when it names no rows.
fn unread_of(row: &Value) -> usize {
    owed_rows(row).len()
}

/// The owed rows the census read, one entry a row: (room, id) -> its stamp. `seen` and `owed_at` are written in step
/// (fleetd-seats backlog.rs: one pair and one stamp per owed hit), so a pair takes the stamp at its index; a row named
/// twice (a room listed under two names) keeps one entry. Evidence with no `seen`, or one out of step with its stamps,
/// keys each stamp by its index, so nothing is dropped.
fn owed_rows(row: &Value) -> std::collections::BTreeMap<String, f64> {
    let ev = row.get("undrained_evidence");
    let stamps: Vec<f64> = ev.and_then(|e| e.get("owed_at")).and_then(Value::as_array).into_iter().flatten()
        .map(|v| v.as_f64().filter(|f| f.is_finite()).unwrap_or(0.0)).collect();
    let seen = ev.and_then(|e| e.get("seen")).and_then(Value::as_array).filter(|s| !s.is_empty() && s.len() == stamps.len());
    match seen {
        Some(seen) => seen.iter().map(Value::to_string).zip(stamps).collect(),
        None => stamps.into_iter().enumerate().map(|(i, at)| (format!("#{i}"), at)).collect(),
    }
}

/// The latch key prefix a held seat's paged count is kept under.
pub const HELD: &str = "held:";

/// One held seat whose lead is owed a row this pass.
#[derive(Debug, Clone, PartialEq)]
pub struct HeldDue {
    pub seat: String,
    pub since: f64,
    pub unread: usize,
    pub why: String,
    /// The newest owed row's stamp this page names, latched so only a newer row pages again.
    pub newest: Option<f64>,
    /// Rows owed from before the rest began: the backlog, said apart and never paged on.
    pub backlog: usize,
}

/// The decision, pure: the next latch over this census's rows and what is owed now. `after_s` <= 0 is off.
pub fn plan(rows: &[Value], latch: &Map<String, Value>, now: f64, after_s: f64) -> (Map<String, Value>, Vec<Due>) {
    let (mut next, mut due) = (Map::new(), Vec::new());
    if after_s <= 0.0 {
        return (latch.iter().filter(|(k, _)| !k.starts_with(HELD)).map(|(k, v)| (k.clone(), v.clone())).collect(), due);
    }
    for row in rows {
        let Some(seat) = seat_of(row) else { continue };
        let verdict = row.get("verdict").and_then(Value::as_str).unwrap_or("");
        if verdict == "UNPROVEN" {
            if let Some(held) = latch.get(seat) { next.insert(seat.to_owned(), held.clone()); }
            continue;
        }
        if verdict != "DEAF" || row.get("pane_woken").and_then(Value::as_bool).unwrap_or(false) || row.get("agent").and_then(Value::as_bool) != Some(true) {
            continue; // the episode, if any, is over
        }
        let entry = latch.get(seat).and_then(Value::as_object).cloned()
            .unwrap_or_else(|| json!({"since": now, "woke": false, "paged": false}).as_object().cloned().unwrap_or_default());
        let (since, woke, paged) = (num(entry.get("since")).unwrap_or(now), flag(&entry, "woke"), flag(&entry, "paged"));
        next.insert(seat.to_owned(), Value::Object(entry));
        let unread = unread_of(row);
        if now - since >= after_s && unread > 0 && !(woke && paged) {
            due.push(Due { seat: seat.to_owned(), since, minutes: ((now - since) / 60.0) as i64, unread, wake: !woke, page: !paged });
        }
    }
    (next, due)
}

/// The held-seat decision, pure: the `held:<seat>` latch entries over this census's RESTING rows and the leads owed a
/// row now. A seat's rows split at its rest's start (`rest_since` on the row, the rest record's `at`; else the time
/// this sweep first saw it resting): the rows since are its INFLOW, the rows before its BACKLOG. The lead is paged only
/// when inflow arrives: an inflow row NEWER than the one last paged. A count that grows with no inflow is the census
/// reading further back into the backlog (12-12: fleet-rebuild-neon's page went 357 to 1302 in 95 minutes with 4 rows
/// since its rest and its newest owed row 02:42:30Z throughout, paging meta every pass), and a row the census lists
/// under two room names counts once. A seat no longer RESTING drops its entry, so a later hold pages afresh.
pub fn plan_held(rows: &[Value], latch: &Map<String, Value>, now: f64) -> (Map<String, Value>, Vec<HeldDue>) {
    let (mut next, mut due) = (Map::new(), Vec::new());
    for row in rows {
        let Some(seat) = seat_of(row).filter(|_| row.get("verdict").and_then(Value::as_str) == Some("RESTING")) else { continue };
        let key = format!("{HELD}{seat}");
        let entry = latch.get(&key).and_then(Value::as_object).cloned()
            .unwrap_or_else(|| json!({"since": now, "paged": 0}).as_object().cloned().unwrap_or_default());
        let since = num(entry.get("since")).unwrap_or(now);
        let told = num(entry.get("newest"));
        next.insert(key, Value::Object(entry));
        let rest_since = num(row.get("rest_since")).unwrap_or(since);
        let owed = owed_rows(row);
        let inflow: Vec<f64> = owed.values().copied().filter(|at| *at >= rest_since).collect();
        let newest = inflow.iter().copied().reduce(f64::max);
        let fresh = match (told, newest) {
            (_, None) => false, // no inflow: nothing to page, whatever the backlog reads
            (Some(t), Some(n)) => n > t,
            (None, Some(_)) => true,
        };
        if fresh {
            let why = row.get("why").and_then(Value::as_str).unwrap_or("resting").to_owned();
            due.push(HeldDue { seat: seat.to_owned(), since, unread: inflow.len(), why, newest, backlog: owed.len() - inflow.len() });
        }
    }
    (next, due)
}

fn at_lead(lead: Option<&str>) -> String { lead.map_or_else(String::new, |l| format!("@{l} ")) }
fn rows_word(n: usize) -> &'static str { if n == 1 { "row" } else { "rows" } }

/// The held seat's lead row: the seat, its rest and the rows waiting on it. A row posted to it in a room while it rests
/// is already routed to its lead by the post (`chat.rest_routed_sender_line`); these are the ones that were not.
pub fn held_text(due: &HeldDue, lead: Option<&str>) -> String {
    format!("{}beacons: HELD SEAT {} has {} unread addressed {} since its rest began, and {} older in its backlog, while it rests ({}): nothing wakes it until `fleet seat resume {}`. A room row posted to it now is routed to its lead as it is written; these came by DM or a machine row or before the route, so take any that cannot wait.",
            at_lead(lead), due.seat, due.unread, rows_word(due.unread), due.backlog, due.why, due.seat)
}

/// The wake line (the door adds `[from beacons]`).
pub fn wake_text(due: &Due, arm: &str) -> String {
    format!("you are DEAF ({} with no live beacon) and {} {} addressed to you wait unread: re-arm {arm}, then `fleet chat read` to read the waiting rows.",
            age(due.minutes as f64 * 60.0), due.unread, rows_word(due.unread))
}

/// The lead row: the seat, the minutes DEAF, the unread count and whether the wake line went in.
pub fn lead_text(due: &Due, lead: Option<&str>, wake: &str, arm: &str) -> String {
    format!("{}beacons: DEAF SEAT {} for {} min with {} unread addressed {}; {}. It must re-arm {} to be reachable.",
            at_lead(lead), due.seat, due.minutes, due.unread, rows_word(due.unread), wake, arm)
}

/// The latch path under `global`.
pub fn latch_path(global: &Path) -> PathBuf { LATCH.iter().fold(global.to_path_buf(), |p, part| p.join(part)) }

fn read_latch(path: &Path) -> Result<Map<String, Value>, String> {
    match fleetd_infra::fs::read_regular(path) {
        Ok(bytes) => match serde_json::from_slice::<Value>(&bytes) {
            Ok(Value::Object(m)) => Ok(m),
            _ => Err(format!("the DEAF-wake latch {} does not read as an object", path.display())),
        },
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(Map::new()),
        Err(e) => Err(format!("the DEAF-wake latch {} did not read ({e})", path.display())),
    }
}

fn write_latch(path: &Path, latch: &Map<String, Value>) -> Result<(), String> {
    use fleetd_infra::fs::{create_private_dirs, replace_atomic, ReplaceOptions};
    if let Some(dir) = path.parent() { create_private_dirs(dir).map_err(|e| format!("{}: {e}", dir.display()))?; }
    let body = serde_json::to_vec_pretty(&Value::Object(latch.clone())).map_err(|e| e.to_string())?;
    replace_atomic(path, &body, ReplaceOptions { mode: 0o600 }).map_err(|e| format!("the DEAF-wake latch {}: {e:?}", path.display()))
}

fn save_latch(path: &Path, next: &mut Map<String, Value>, key: String, val: Value) -> Result<(), String> {
    next.insert(key, val);
    write_latch(path, next)
}

/// What one sweep did: the seats a wake line went in for and the seats whose lead row posted.
#[derive(Debug, Default, Clone, PartialEq)]
pub struct Swept {
    pub woke: Vec<String>,
    pub paged: Vec<String>,
    pub held: Vec<String>,
    /// The held seats whose lead was posted their waiting rows this sweep.
    pub held_paged: Vec<String>,
}

/// One sweep over a census's seat rows: plan, then act through `seams`, the latch written after each seat. `held_to_lead`
/// is `seats.rest_rows_to` reading `lead`: a held seat's waiting rows are posted to its lead.
pub fn sweep(global: &Path, rows: &[Value], now: f64, after_s: f64, held_to_lead: bool, seams: &dyn Seams) -> Result<Swept, String> {
    let path = latch_path(global);
    let latch = read_latch(&path)?;
    let (mut next, due) = plan(rows, &latch, now, after_s);
    let held_due = if held_to_lead {
        // Each RESTING row learns when its rest began (the rest record's `at`), so the plan splits inflow from backlog.
        let rows: Vec<Value> = rows.iter().cloned().map(|mut r| {
            if r.get("verdict").and_then(Value::as_str) == Some("RESTING") && r.get("rest_since").is_none() {
                if let (Some(seat), Some(obj)) = (seat_of(&r).map(str::to_owned), r.as_object_mut()) {
                    if let fleetd_seats::wake::Reader::Read(rec) = fleetd_seats::wake::read::rest_record(global, &seat) {
                        obj.insert("rest_since".into(), json!(rec.at));
                    }
                }
            }
            r
        }).collect();
        let (held_next, held_due) = plan_held(&rows, &latch, now);
        next.extend(held_next);
        held_due
    } else { Vec::new() };
    if next != latch { write_latch(&path, &next)?; }
    let mut out = Swept::default();
    for d in due {
        let mut entry = next.get(&d.seat).and_then(Value::as_object).cloned().unwrap_or_default();
        if d.wake {
            match seams.type_wake(&d.seat, &wake_text(&d, &seams.arm(&d.seat))) {
                TypeAs::Held(_) => { out.held.push(d.seat.clone()); continue; } // held seat: nothing spent while the hold stands
                TypeAs::Sent(_) => {
                    entry.insert("wake".into(), json!(WENT_IN));
                    // A wake that went in owes its lead nothing (12-09 22:58Z, the lead: "page only if that also fails").
                    entry.insert("paged".into(), json!(true));
                    out.woke.push(d.seat.clone());
                }
                TypeAs::Refused(why) => { entry.insert("wake".into(), json!(format!("no wake line went in: {why}"))); }
                TypeAs::Usage => { entry.insert("wake".into(), json!("no wake line went in: the line was empty")); }
            }
            entry.insert("woke".into(), json!(true));
            save_latch(&path, &mut next, d.seat.clone(), Value::Object(entry.clone()))?;
        }
        if d.page && entry.get("wake").and_then(Value::as_str) != Some(WENT_IN) {
            let wake = entry.get("wake").and_then(Value::as_str).unwrap_or("no wake line went in this episode").to_owned();
            let text = lead_text(&d, seams.lead(&d.seat).as_deref(), &wake, &seams.arm(&d.seat));
            let key = format!("deaf-wake:{}:{}", d.seat, d.since as i64);
            if let Ok(true) = seams.post(&text, &key) {
                entry.insert("paged".into(), json!(true));
                save_latch(&path, &mut next, d.seat.clone(), Value::Object(entry))?;
                out.paged.push(d.seat.clone());
            }
        }
    }
    for d in held_due {
        let key = format!("held-rows:{}:{}:{}", d.seat, d.since as i64, d.newest.map_or(d.unread as i64, |n| n as i64));
        if let Ok(true) = seams.post(&held_text(&d, seams.lead(&d.seat).as_deref()), &key) {
            save_latch(&path, &mut next, format!("{HELD}{}", d.seat), json!({"since": d.since, "paged": d.unread, "newest": d.newest}))?;
            out.held_paged.push(d.seat);
        }
    }
    Ok(out)
}
