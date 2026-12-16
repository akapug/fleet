//! The gc loop's `seat-archive` step: set aside seat records nobody retired (owner 12-08 12:18 PT: "always clear dead
//! records but also fix how they piled up").
//!
//! HOW THEY PILED UP. A seat's record outlives the seat: test seats, numbered instances and one-off families were minted,
//! stopped and never archived, because archiving was a hand act (`fleet seat archive`, the console's owner door) and the
//! only automatic archive was a TEST seat's end date (fleetd-console seat_card::archive_if_ended). On 11-26 a lead culled
//! "idle 7+ days" seats by hand; by 12-08 the register held ~100 again. This step is that cull as a scheduled sweep.
//!
//! WHAT IT ARCHIVES. A seat with an own record in the register (an old-tree name no record imported yet is left: reading
//! it would import it, and a report writes nothing) when ALL of these read:
//! - no archive record stands or ended (an unarchived seat is the owner's decision and stands; an unreadable book acts on
//!   nothing);
//! - it is not `seats.integrator_seat`, and no owner rest stands on it (a rest that will not read holds it);
//! - its state verdict proves it stopped (`fleetd_seats::state::proven_stopped`: Gone, Asleep, Saved only, Crashed); a
//!   running, custody or Unknown verdict (an incomplete process census included) keeps it;
//! - nothing about it moved for `seats.archive_sweep.idle_days`: the newest of its record file's mtime, the record's
//!   `updated` and `ts`, and its session transcript's mtime.
//!
//! ARCHIVE MOVES, NEVER DELETES. The act is the archive book's record (`fleetd_seats::record::archive_mark`, under the
//! book's one lock): the seat leaves Seats, and its record, session and settings stay, so `fleet seat archive <seat>
//! --unarchive` undoes it whole. `seats.archive_sweep.report_only` (on for the first release) keeps a scheduled pass to
//! the would-archive list; `fleet gc --step seat-archive --apply` applies.

use crate::settings::Settings;
use fleetd_seats::record::{self, Register};
use serde_json::{Map, Value};
use std::path::Path;

pub const STEP: &str = "seat-archive";
/// Days a seat shows no movement before the sweep archives it.
pub const IDLE_DAYS: &str = "seats.archive_sweep.idle_days";
/// On, a scheduled pass only lists what it would archive.
pub const REPORT_ONLY: &str = "seats.archive_sweep.report_only";
/// The integrator seat is never archived by the sweep.
pub const INTEGRATOR: &str = "seats.integrator_seat";
/// The writer the archive book names for a sweep's archive (by, role).
pub const BY: (&str, &str) = ("fleet-gc", "seat-archive-sweep");
const DAY_S: f64 = 86_400.0;

/// A seat's state verdict word (`Gone`, `Working`, ...), or why it did not read.
pub type VerdictFn<'a> = dyn Fn(&str) -> Result<String, String> + 'a;

/// One sweep's outcome: archived (`acts`), would archive (`would`), each as (seat, why); `kept` counts the seats left
/// by reason; `errors` counts the books that would not read.
#[derive(Debug, Default)]
pub struct Got {
    pub acts: Vec<(String, String)>,
    pub would: Vec<(String, String)>,
    pub kept: std::collections::BTreeMap<String, usize>,
    pub lines: Vec<String>,
    pub errors: usize,
}

fn mtime(path: &Path) -> Option<f64> {
    let meta = std::fs::symlink_metadata(path).ok()?;
    if !meta.file_type().is_file() {
        return None;
    }
    let modified = meta.modified().ok()?;
    modified.duration_since(std::time::UNIX_EPOCH).ok().map(|d| d.as_secs_f64())
}

/// The newest moment anything about the seat moved: its record file, the record's `updated` and `ts`, its transcript.
pub fn last_activity(register: &Register, seat: &str, rec: &Map<String, Value>) -> Option<f64> {
    let text = |key: &str| rec.get(key).and_then(Value::as_str).filter(|s| !s.is_empty());
    let stamped = text("ts").and_then(fleetd_infra::time::UtcTimestamp::parse_iso_utc).map(|t| t.unix_parts().0 as f64);
    let transcript = text("config_home")
        .zip(text("session"))
        .and_then(|(home, session)| fleetd_seats::facts::newest_transcript(home, session))
        .and_then(|path| mtime(&path));
    [mtime(&register.own_path(seat)), rec.get("updated").and_then(Value::as_f64), stamped, transcript]
        .into_iter()
        .flatten()
        .filter(|t| t.is_finite())
        .reduce(f64::max)
}

fn keep(got: &mut Got, why: &str) {
    *got.kept.entry(why.to_owned()).or_default() += 1;
}

/// One sweep over the register's own records. `live` archives; otherwise the same judgement only lists.
pub fn run(global: &Path, register: &Register, settings: &Settings, now: f64, live: bool, verdict: &VerdictFn) -> Got {
    let mut got = Got::default();
    let idle_days = settings.number(IDLE_DAYS);
    if !idle_days.is_finite() || idle_days < 1.0 {
        got.errors += 1;
        got.lines.push(format!("{STEP}: {IDLE_DAYS} = {idle_days} is not a number of days of at least 1; nothing judged"));
        return got;
    }
    let integrator = settings.text(INTEGRATOR);
    let seats = match register.own_names() {
        Ok(seats) => seats,
        Err(err) => {
            got.errors += 1;
            got.lines.push(format!("{STEP}: the register did not list ({err}); nothing judged"));
            return got;
        }
    };
    for seat in seats.iter().filter(|s| record::valid_name(s)) {
        match record::archive_read(global, seat) {
            Ok(None) => {}
            Ok(Some(rec)) if record::archive_over(&rec) => { keep(&mut got, "unarchived by its owner"); continue }
            Ok(Some(_)) => { keep(&mut got, "already archived"); continue }
            Err(_) => { got.errors += 1; keep(&mut got, "archive book unreadable"); continue }
        }
        if !integrator.is_empty() && seat.eq_ignore_ascii_case(&integrator) {
            keep(&mut got, "the integrator seat");
            continue;
        }
        match fleetd_seats::wake::read::rest_record(global, seat) {
            fleetd_seats::wake::Reader::Read(rest) if !fleetd_seats::wake::rest::over(&rest, now) => { keep(&mut got, "an owner rest stands"); continue }
            fleetd_seats::wake::Reader::Unknown(_) => { got.errors += 1; keep(&mut got, "rest record unreadable"); continue }
            _ => {}
        }
        let rec = match register.get_map(seat) {
            Ok(Some(rec)) => rec,
            Ok(None) => { keep(&mut got, "no record"); continue }
            Err(_) => { got.errors += 1; keep(&mut got, "record unreadable"); continue }
        };
        let state = match verdict(seat) {
            Ok(state) if fleetd_seats::state::proven_stopped(&state) => state,
            Ok(_) => { keep(&mut got, "running or held (not proven stopped)"); continue }
            Err(_) => { keep(&mut got, "state Unknown"); continue }
        };
        let Some(last) = last_activity(register, seat, &rec) else { keep(&mut got, "no activity reading"); continue };
        let idle = (now - last) / DAY_S;
        if idle < idle_days {
            keep(&mut got, "active inside the idle window");
            continue;
        }
        let because = format!(
            "no live process ({state}), nothing moved for {idle:.0} days ({IDLE_DAYS} = {idle_days}), no rest or owner hold: \
             the gc seat-archive sweep set it aside. Undo: fleet seat archive {seat} --unarchive"
        );
        if !live {
            got.would.push((seat.clone(), because));
            continue;
        }
        let guard = match record::archive_lock(global) {
            Ok(guard) => guard,
            Err(why) => { got.errors += 1; got.lines.push(format!("{STEP}: {seat}: {why}")); continue }
        };
        match record::archive_read(global, seat) {
            Ok(None) => {}
            Ok(Some(_)) => {
                keep(&mut got, "archived while the sweep read");
                continue;
            }
            Err(_) => {
                got.errors += 1;
                keep(&mut got, "archive book unreadable");
                continue;
            }
        }
        match record::archive_mark(global, seat, &because, BY.0, BY.1, now) {
            Ok(_) => got.acts.push((seat.clone(), because)),
            Err(err) => { got.errors += 1; got.lines.push(format!("{STEP}: {seat}: {err}")) }
        }
        drop(guard);
    }
    let kept: Vec<String> = got.kept.iter().map(|(why, n)| format!("{n} {why}")).collect();
    got.lines.push(format!(
        "{STEP}: {} archived, {} would archive, {} records judged; kept: {}",
        got.acts.len(),
        got.would.len(),
        seats.len(),
        if kept.is_empty() { "none".to_owned() } else { kept.join(", ") }
    ));
    got
}
