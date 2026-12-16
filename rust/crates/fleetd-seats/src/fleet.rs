//! `fleet fleet [--json]` — who is running, each live top-level agent as seat, session, home, pane.
//! Gen3 `fleetd/seats/verbs.py` `composition` (`fleet fleet`): gen3's whole-fleet levers (`phase`, `park`, `drain`, `wake`,
//! `reboot-plan`, `furlough`, `recall`, `hold`) refuse with what fleet 0.1 does instead ([`FLEET_LEVERS`]), the census is
//! read once, and the pane host answers `(panes, pane_error)`; a failed read never becomes an empty pane list.
//!
//! Duty 1 owns the verb; [`serve`] is what [`crate::duty::SeatsDuty::fleet`] calls.

use crate::census::Row;
use crate::duty::{as_help, json_answer, not_served_flag};
use fleetd_infra::duty::CliAnswer;
use serde_json::{json, Map, Value};

// The census row a seat's own subagents are counted from is the walk's (gen3 `census["by_seat"]`), and the pane a row
// names is its record's handle only while the host lists it (gen3 `hosts.panes()`).

/// The whole-fleet levers and what does each one's job in fleet 0.1 (gen3 verbs.py `FLEET_LEVERS`).
const FLEET_LEVERS: [(&str, &str); 8] = [
    ("drain", "Whole-fleet drain has no bound seat owners in fleetd yet; a node's seats drain with `fleet seat drain --node N` and come back with `fleet seat return --node N`. `fleet seat rest <seat> --because ...` holds a seat (nothing wakes it), `fleet seat stop <seat>` ends its pane, and `fleet seat rest <seat> --end` then `fleet seat resume <seat>` bring it back."),
    ("wake", "Whole-fleet wake has no bound seat owners in fleetd yet; after a reboot fleetd's seat waker resumes each seat that reads CRASHED (seats.seat_wake). `fleet seat rest <seat> --because ...` holds a seat (nothing wakes it), `fleet seat stop <seat>` ends its pane, and `fleet seat rest <seat> --end` then `fleet seat resume <seat>` bring it back."),
    ("furlough", "A furlough was a rest with no end: `fleet seat rest <seat> --because ...` holds a seat (nothing wakes it), `fleet seat stop <seat>` ends its pane, and `fleet seat rest <seat> --end` then `fleet seat resume <seat>` bring it back."),
    ("recall", "A recall ended a furlough's rests: `fleet seat rest <seat> --end`, then `fleet seat resume <seat>`."),
    ("phase", "The maintenance phase gate is not carried. `fleet seat rest <seat> --because ...` holds a seat (nothing wakes it), `fleet seat stop <seat>` ends its pane, and `fleet seat rest <seat> --end` then `fleet seat resume <seat>` bring it back."),
    ("park", "The maintenance phase gate is not carried. `fleet seat rest <seat> --because ...` holds a seat (nothing wakes it), `fleet seat stop <seat>` ends its pane, and `fleet seat rest <seat> --end` then `fleet seat resume <seat>` bring it back."),
    ("reboot-plan", "`fleet reboot` reads and acts on the reboot plan."),
    ("hold", "The pane host's upgrade hold is not carried. `fleet seat rest <seat> --because ...` holds a seat (nothing wakes it), `fleet seat stop <seat>` ends its pane, and `fleet seat rest <seat> --end` then `fleet seat resume <seat>` bring it back."),
];

const USAGE: &str = "usage: fleet fleet [--json]";

/// The `by_seat` a seat owns, living as the census filed it (mains by their own seat; a child by its parent's).
fn seat_rows<'a>(census: &'a crate::census::Census, seat: &str) -> Vec<&'a Row> {
    let pids = census.by_seat.get(seat);
    census.rows.iter().filter(|row| pids.is_some_and(|list| list.contains(&row.pid))).collect()
}

/// `~` for a home: a leading home of this process's own home is spelled `~` (gen3 verbs.py `_tilde`).
fn tilde(path: Option<&str>) -> Option<String> {
    let path = path.filter(|p| !p.is_empty())?;
    let home = std::env::var("HOME").ok().filter(|h| !h.is_empty())?;
    Some(if path == home || path.starts_with(&format!("{home}/")) {
        format!("~{}", &path[home.len()..])
    } else {
        path.to_owned()
    })
}

/// `seat_src`: the seat the process's own environ named, spelled exactly as gen3 does (`"env"` when there is one).
/// [`serve`]'s helper.
fn seat_src(seat: &Option<String>) -> Value {
    seat.as_deref().map(|_| json!("env")).unwrap_or(Value::Null)
}

pub(crate) fn serve(duty: &crate::duty::SeatsDuty, rest: &[String]) -> CliAnswer {
    if let Some(first) = rest.first() {
        if *first == "reboot-plan" {
            return reboot_plan(duty);
        }
        if let Some((_, why)) = FLEET_LEVERS.iter().find(|(lever, _)| *lever == first) {
            return CliAnswer::refuse(1, format!("fleet fleet {first}: not in fleet 0.1 yet. {why}"));
        }
        if !first.starts_with('-') {
            let levers = FLEET_LEVERS.iter().map(|(l, _)| *l).collect::<Vec<_>>().join(" | ");
            return CliAnswer::refuse(2, format!("usage: fleet fleet [--json] | {levers}"));
        }
    }
    let mut json_mode = false;
    let mut positional = false;
    for word in rest {
        match word.as_str() {
            "--json" => json_mode = true,
            "--help" | "-h" => return as_help(rest, CliAnswer::refuse(2, USAGE.to_owned())),
            flag if flag.starts_with("--") => return not_served_flag(flag),
            _ => positional = true,
        }
    }
    if positional {
        return CliAnswer::refuse(2, USAGE.to_owned());
    }
    let census = duty.walk_census_cached();
    let (panes, pane_error) = match duty.read_panes() {
        Ok(panes) => (Some(panes), None),
        Err(err) => (None, Some(err)),
    };
    let panes = panes.unwrap_or_default();
    let register = duty.register();
    let mut rows: Vec<Value> = Vec::new();
    for row in census.rows.iter().filter(|row| !row.child) {
        let seat = row.seat.as_deref();
        let record = seat.and_then(|s| duty.cached_seat_record(&register, s).ok().flatten());
        let handle = record.as_ref().and_then(|r| r.get("handle")).and_then(Value::as_str).filter(|h| !h.is_empty());
        let live = handle.map(|h| panes.iter().any(|p| p.handle == h));
        let kids = seat.map(|s| seat_rows(&census, s).into_iter().filter(|r| r.child).count()).unwrap_or(0);
        let mut doc = Map::new();
        doc.insert("pid".into(), json!(row.pid));
        doc.insert("seat".into(), seat.map(|s| json!(s)).unwrap_or(Value::Null));
        doc.insert("seat_src".into(), seat_src(&row.seat));
        doc.insert("sid".into(), row.session.as_deref().map(|s| json!(s)).unwrap_or(Value::Null));
        doc.insert("candidates".into(), if row.session.as_deref().map(|s| !s.is_empty()).unwrap_or(false) {
            json!(Vec::<String>::new())
        } else {
            let cand = match (&row.kind, &row.home, &row.cwd) {
                (crate::census::Kind::Anthropic, Some(home), Some(cwd)) => crate::census::claude_sessions(home, cwd),
                _ => Vec::new(),
            };
            json!(cand)
        });
        doc.insert("double_open".into(), json!(row.session_shared));
        doc.insert("home".into(), tilde(row.home.as_deref()).map(|h| json!(h)).unwrap_or(Value::Null));
        doc.insert("cwd".into(), row.cwd.as_deref().map(|c| json!(c)).unwrap_or(Value::Null));
        doc.insert("pane".into(), live.unwrap_or(false).then(|| handle.unwrap_or("")).filter(|h| !h.is_empty()).map(|h| json!(h)).unwrap_or(Value::Null));
        doc.insert("harness".into(), record.as_ref().and_then(|r| r.get("harness")).cloned().unwrap_or(Value::Null));
        doc.insert("subagents".into(), json!(kids));
        rows.push(Value::Object(doc));
    }
    let doc = json!({
        "census_failed": listing_failed(&census),
        "census_partial": !census.complete(),
        "pane_error": pane_error.as_deref(),
        "rows": rows,
    });
    if json_mode {
        // gen3's json answer carries no notes; the pane error rides in the doc.
        return json_answer(&doc);
    }
    let mut lines = vec![format!("fleet fleet - {} live agent process(es)", rows.len())];
    for row in &rows {
        lines.push(format!(
            "  {:<8} {:<24} {:<13} {:<10} {}",
            row["pid"],
            row["seat"].as_str().unwrap_or("(no seat)"),
            row["harness"].as_str().unwrap_or("-"),
            row["sid"].as_str().map(|s| &s[..8.min(s.len())]).unwrap_or("-"),
            row["cwd"].as_str().unwrap_or("-"),
        ));
    }
    let notes = pane_error.as_deref().map(|e| vec![format!("fleet fleet: {e}")]).unwrap_or_default();
    CliAnswer { lines, notes, rc: 0 }
}

fn listing_failed(census: &crate::census::Census) -> bool {
    matches!(census.sources.get(&crate::census::Source::ProcListing), Some(crate::census::SourceState::Unreadable(_)))
}

/// gen3 `reboot.py:129-130` reads `fleet_reboot.command` (and the timeout beside it,
/// `fleet_reboot.command_timeout_s`) from the typed catalog and validates both: a non-empty list of
/// non-empty strings, and a finite number above 0. Empty or malformed refuses the verb. gen5 reads the
/// same settings here and mirrors the validation, so the settings are wired and the refusal names them.
fn reboot_plan(duty: &crate::duty::SeatsDuty) -> CliAnswer {
    let key = "fleet_reboot.command";
    let timeout_key = "fleet_reboot.command_timeout_s";
    let settings = crate::duty::read_settings_map(duty.global()).unwrap_or_default();
    let cmd = settings.get(key).cloned().unwrap_or_else(|| json!(["systemctl", "reboot"]));
    // gen3 validation: must be a non-empty list of non-empty strings
    let words = match cmd.as_array() {
        Some(arr) if !arr.is_empty() => {
            let all_valid = arr.iter().all(|v| v.as_str().is_some_and(|s| !s.is_empty()));
            if all_valid {
                arr.iter().filter_map(|v| v.as_str()).map(str::to_owned).collect::<Vec<_>>()
            } else {
                return CliAnswer::refuse(1, format!("fleet fleet reboot-plan: not in fleet 0.1 yet. {key} is empty or malformed"));
            }
        }
        _ => {
            return CliAnswer::refuse(1, format!("fleet fleet reboot-plan: not in fleet 0.1 yet. {key} is empty or malformed"));
        }
    };
    // gen3 `reboot.py:130` reads the timeout beside the command and refuses it UNKNOWN unless a finite number above 0
    let timeout = settings.get(timeout_key).cloned().unwrap_or_else(|| json!(60.0));
    let seconds = match timeout.as_f64() {
        Some(t) if t.is_finite() && t > 0.0 => t,
        _ => {
            return CliAnswer::refuse(1, format!("fleet fleet reboot-plan: not in fleet 0.1 yet. {timeout_key} is UNKNOWN"));
        }
    };
    // gen3 would proceed with the reboot; gen5 refuses but names the command it would run
    CliAnswer::refuse(1, format!("fleet fleet reboot-plan: not in fleet 0.1 yet. The command `fleet reboot --apply` would run \"{}\" ({}, up to {}s per {}).", words.join(" "), key, seconds, timeout_key))
}
