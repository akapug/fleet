//! `wallstate` — THE ONE WALL READER.

use crate::lifecycle::{Episode, FreezeRecord, PARK_FIELD, PARK_TERMINAL};
use crate::wake::{read, rest, Reader};
use serde_json::{Map, Value};
use std::path::Path;

/// What holds a seat now.
#[derive(Debug, Clone, PartialEq)]
pub enum Hold {
    /// Its rest record, not ended and not past its `until` (an owner's pause, a hand's or the wall door's wall rest).
    Rest(rest::RestRecord),
    /// Its record's wall park, in a phase that holds.
    Park(Episode),
    /// Its freeze record, not past its `until`.
    Freeze(FreezeRecord),
}

/// A seat's wall at one instant.
#[derive(Debug, Clone, PartialEq)]
pub enum WallState {
    /// Held now, until `resume_at` (None: open-ended or UNKNOWN).
    Open { resume_at: Option<f64>, hold: Hold },
    /// Its rest's date has passed and no hand ended it: the wall's close is owed. `confirmed`: the wall door dated that
    /// rest from a reading (its page or its pool's meter, `wall-door.json`), so the door's own tick resumes it. Unconfirmed
    /// (a hand's date, which may be a guess): the seat is read again from its pane or meter before anything resumes it,
    /// never resumed blind.
    Due { confirmed: bool, rest: rest::RestRecord },
    /// No rest, park or freeze stands.
    Closed,
}

/// The records [`wall_state`] reads. `record`: the seat's register record (its wall park), None where the caller holds
/// none (lanefill, the review reroute: the record lives under the front's state root, which they do not hold).
/// `freeze_dir`: the freeze record's directory (`proxy.freeze_record_dir`), None where the caller reads freezes its own
/// stricter way (`pane_freeze_hold`). `rest_dir`: the rest directory a hot caller resolved once from its own cached
/// settings (`lifecycle::rest_dir_at`), None to resolve it here. `passes`: a rest the caller wrote itself and types
/// through (a node drain's maintenance rest).
#[derive(Clone, Copy)]
pub struct Records<'a> {
    pub global: &'a Path,
    pub record: Option<&'a Map<String, Value>>,
    pub freeze_dir: Option<&'a str>,
    pub rest_dir: Option<&'a Path>,
    pub passes: Option<&'a dyn Fn(&rest::RestRecord) -> bool>,
}

impl<'a> Records<'a> {
    pub fn global(global: &'a Path) -> Records<'a> {
        Records { global, record: None, freeze_dir: Some(crate::lifecycle::FREEZE_RECORD_DIR), rest_dir: None, passes: None }
    }
}

/// THE ONE WALL READER: `seat`'s wall at `now`, from its rest record, `wall-door.json`, its wall park and its freeze record, in that order (the first that holds answers).
pub fn wall_state(at: &Records<'_>, seat: &str, now: f64) -> Result<WallState, String> {
    let mut due = None;
    let rested = match at.rest_dir {
        Some(dir) => read::rest_record_in(dir, seat),
        None => read::rest_record(at.global, seat),
    };
    match rested {
        Reader::Unknown(why) => return Err(format!("its rest record does not read: {why}")),
        Reader::Read(r) if r.ended.is_none() && at.passes.is_none_or(|passes| !passes(&r)) => {
            if !rest::over(&r, now) {
                return Ok(WallState::Open { resume_at: r.until, hold: Hold::Rest(r) });
            }
            due = Some(r);
        }
        _ => {}
    }
    if let Some(record) = at.record.filter(|record| record.contains_key(PARK_FIELD)) {
        let doc = Value::Object(record.clone());
        if let Some(held) = crate::lifecycle::episode(&doc)?.filter(|e| !PARK_TERMINAL.contains(&e.phase.as_str())) {
            let resume_at = record.get(PARK_FIELD).and_then(|p| p.get("reset_at")).and_then(Value::as_f64);
            return Ok(WallState::Open { resume_at, hold: Hold::Park(held) });
        }
    }
    if let Some(dir) = at.freeze_dir {
        match crate::lifecycle::read_freeze(at.global, dir, seat) {
            (_, Some(why)) => return Err(format!("its freeze record does not read: {why}")),
            (Some(f), None) if !f.until.is_some_and(|u| u <= now) => {
                return Ok(WallState::Open { resume_at: f.until, hold: Hold::Freeze(f) });
            }
            _ => {}
        }
    }
    Ok(match due {
        Some(rest) => WallState::Due { confirmed: dated_by_door(at.global, seat, &rest), rest },
        None => WallState::Closed,
    })
}

/// Whether the wall door's open entry for `seat` holds this very rest, its date read from a page or a pool's meter. A
/// record that does not read confirms nothing.
fn dated_by_door(global: &Path, seat: &str, rested: &rest::RestRecord) -> bool {
    crate::walldoor::Door::new(global).held().and_then(|held| held.get(seat).and_then(Value::as_object).cloned()).is_some_and(|entry| {
        let num = |k: &str| entry.get(k).and_then(Value::as_f64);
        entry.get("resumed").is_none_or(Value::is_null) && entry.get("released").is_none_or(Value::is_null)
            && num("rest_at") == Some(rested.at)
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn home(tag: &str) -> std::path::PathBuf {
        let dir = std::env::temp_dir().join(format!("wallstate-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join(".state")).unwrap();
        dir
    }

    #[test]
    fn a_rest_is_open_until_its_date_then_due_and_confirmed_only_by_the_door() {
        let global = home("rest");
        let at = Records::global(&global);
        assert_eq!(wall_state(&at, "s1", 1000.0).unwrap(), WallState::Closed);
        let rested = rest::mark(&global, "s1", "walled; date a guess", "a-lead", "owner", Some(2000.0), 900.0).unwrap();
        assert!(matches!(wall_state(&at, "s1", 1000.0).unwrap(), WallState::Open { resume_at: Some(r), hold: Hold::Rest(_) } if r == 2000.0));
        assert!(matches!(wall_state(&at, "s1", 2001.0).unwrap(), WallState::Due { confirmed: false, .. }));
        crate::walldoor::Door::new(&global).adopt("s1", &rested).unwrap();
        assert!(matches!(wall_state(&at, "s1", 2001.0).unwrap(), WallState::Due { confirmed: true, .. }));
        rest::end(&global, "s1", "a-lead", "owner", None, 2002.0).unwrap();
        assert_eq!(wall_state(&at, "s1", 2003.0).unwrap(), WallState::Closed, "an ended rest closes the wall");
        let passes = |_: &rest::RestRecord| true;
        rest::mark(&global, "s1", "maintenance", "drain", "derived", Some(5000.0), 2004.0).unwrap();
        assert_eq!(wall_state(&Records { passes: Some(&passes), ..at }, "s1", 2005.0).unwrap(), WallState::Closed, "a rest the caller passes holds nothing");
        let _ = std::fs::remove_dir_all(&global);
    }

    #[test]
    fn a_park_or_freeze_holds_even_when_the_only_rest_evidence_is_global_or_lapsed() {
        let global = home("parkfreeze");
        let at = Records::global(&global);
        let freeze = crate::lifecycle::freeze_path(&global, crate::lifecycle::FREEZE_RECORD_DIR, "s4");
        std::fs::create_dir_all(freeze.parent().unwrap()).unwrap();
        std::fs::write(&freeze, json!({"seat": "s4", "frozen_at": 900.0, "until": 5000.0, "reason": "wall"}).to_string()).unwrap();
        assert!(matches!(wall_state(&at, "s4", 1000.0).unwrap(), WallState::Open { resume_at: Some(r), hold: Hold::Freeze(_) } if r == 5000.0),
            "a standalone freeze holds over the global records");
        rest::mark(&global, "s4", "walled", "a-lead", "owner", Some(950.0), 900.0).unwrap();
        assert!(matches!(wall_state(&at, "s4", 1000.0).unwrap(), WallState::Open { hold: Hold::Freeze(_), .. }), "a lapsed rest does not hide the freeze");
        assert_eq!(wall_state(&at, "s4", 5001.0).unwrap(), WallState::Due { confirmed: false, rest: crate::wake::read::rest_record(&global, "s4").value().cloned().unwrap() },
            "past the freeze, the lapsed rest is due");
        let mut record = json!({"seat": "s5", "harness": "vendor-cli", "cli": "opencode", "agent_cmd": "opencode", "worktree": "/w", "pane_host": "headless", "handle": "pane_1"});
        let binding = Value::Object(crate::lifecycle::park_binding(&record));
        let process = json!({"pid": 4242, "starttime": 777});
        let id = crate::lifecycle::episode_id(&binding, &process, &json!(4000.0)).unwrap();
        record["wall_park"] = json!({"phase": "parked", "id": id, "binding": binding, "process": process, "reset_at": 4000.0, "hold": "watch"});
        rest::mark(&global, "s5", "walled", "a-lead", "owner", Some(950.0), 900.0).unwrap();
        let parked = Records { record: record.as_object(), ..at };
        let got = wall_state(&parked, "s5", 1000.0);
        assert!(matches!(got, Ok(WallState::Open { resume_at: Some(r), hold: Hold::Park(_) }) if r == 4000.0),
            "a standing park holds over a lapsed rest: {got:?}");
        let _ = std::fs::remove_dir_all(&global);
    }

    #[test]
    fn an_unreadable_rest_or_park_is_err_never_closed() {
        let global = home("unread");
        std::fs::create_dir_all(crate::lifecycle::rest_path(&global, "s2").parent().unwrap()).unwrap();
        std::fs::write(crate::lifecycle::rest_path(&global, "s2"), "{").unwrap();
        assert!(wall_state(&Records::global(&global), "s2", 1.0).is_err());
        let record = json!({"seat": "s3", "wall_park": {"phase": "parked"}});
        let at = Records { record: record.as_object(), ..Records::global(&global) };
        assert!(wall_state(&at, "s3", 1.0).is_err(), "custody that does not validate holds as UNKNOWN");
        let _ = std::fs::remove_dir_all(&global);
    }
}
