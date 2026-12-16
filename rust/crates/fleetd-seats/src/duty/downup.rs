//! `fleet seat down <seat> [--reason R] [--print] [--dry-run]` and `fleet seat up <seat> [--print] [--dry-run]`
//! (gen3 `fleetd/seats/verbs.py:3240 down`, `:3289 up`): the seat's desired-down mark on its record, then its own proxy
//! stopped; `up` is the one door that clears the mark and starts its proxy again.
//!
//! Every start refuses a marked seat (the `_refusal` arm reads `desired_down`), and the mark is written from a read
//! inside the seat's custody fence, so a lifecycle write that lands while a down is in flight is never reverted by the
//! mark. The proxy stop/start is an effect on another system and stays outside the fence. A plan (`--print` / `--dry-run`)
//! writes nothing and stops or starts nothing.

use super::*;
use std::sync::Arc;

const DOWN_USAGE: &str = "usage: fleet seat down <seat> [--reason R] [--print]";
const UP_USAGE: &str = "usage: fleet seat up <seat> [--print]";

/// gen3 `unchanged.said`: the one line for a writing verb whose repeat is a no-op.
fn said_noop(subject: &str, state: &str) -> String {
    format!("{subject}: already {state}: nothing was written and nobody was told")
}

/// The proxy setting lookup the down/up verbs read: through the bound fold (duty 11's shipped catalog under the host
/// override), else the raw settings file.
fn setting_lookup<'a>(duty: &'a SeatsDuty, raw: &'a Option<Map<String, Value>>) -> impl Fn(&str) -> Option<Value> + 'a {
    move |key: &str| match (&duty.fact_settings, raw.as_ref()) {
        (Some(_), _) => duty.fold_setting(key),
        (None, Some(map)) => map.get(key).cloned(),
        (None, None) => None,
    }
}

/// The record read inside the seat's custody fence, changed by `mutate`, and put back whole (gen3 `verbs.py down/up`:
/// the record read is LAST, so nothing lands between it and the put and a lifecycle write in flight is never reverted).
fn fenced_update(duty: &SeatsDuty, seat: &str, mutate: impl FnOnce(&mut Map<String, Value>)) -> Result<Map<String, Value>, CliAnswer> {
    let _fence = match duty.chat_dir.as_deref().map(|c| record::enter_custody(c, seat)).transpose() {
        Ok(fence) => fence,
        Err(e) => return Err(CliAnswer::refuse(1, format!("fleet seat: {e}; nothing was written"))),
    };
    let mut after = match duty.register().get_map(seat) {
        Ok(Some(rec)) if rec.get("error").is_none() => rec,
        Ok(Some(rec)) => return Err(CliAnswer::refuse(1, format!("fleet seat: {seat}'s record does not read ({}), and writing over it would drop every field it holds", crate::pytext::py_str(rec.get("error"))))),
        Ok(None) => return Err(CliAnswer::refuse(1, format!("fleet seat: unknown seat {}", crate::pytext::py_repr(seat)))),
        Err(e) => return Err(CliAnswer::refuse(1, format!("fleet seat: {seat}'s record did not read: {e}"))),
    };
    let before = after.clone();
    mutate(&mut after);
    if after == before { return Ok(before); }
    record::put_map(&duty.register(), seat, &mut after).map_err(|e| CliAnswer::refuse(1, format!("fleet seat: {e}; nothing was written")))?;
    Ok(before)
}

/// `fleet seat down <seat> [--reason R] [--print]` (gen3 `verbs.py:3240`).
pub(super) fn seat_down(duty: &SeatsDuty, call: &Call<'_>, rest: &[String]) -> CliAnswer {
    let units = duty.proxy_units.clone().unwrap_or_else(|| Arc::new(crate::proxy::SystemUnits::default()));
    let effects = Arc::new(crate::proxy::RealStop);
    seat_down_on(duty, call, rest, units.as_ref(), effects.as_ref())
}

/// `fleet seat down` over the user manager `units` and stop effects `effects` (`seat_fold_undo_on`'s shape): the router
/// arm binds the duty's own, a test its fake.
pub fn seat_down_on(duty: &SeatsDuty, call: &Call<'_>, rest: &[String], units: &dyn crate::proxy::Units, effects: &dyn crate::proxy::StopEffects) -> CliAnswer {
    let usage = |why: &str| CliAnswer::refuse(2, format!("fleet seat down: {why}\n{DOWN_USAGE}"));
    let (mut words, mut reason, mut plan): (Vec<String>, Option<String>, bool) = (Vec::new(), None, false);
    let mut i = 0;
    while i < rest.len() {
        match rest[i].as_str() {
            "--reason" => {
                let Some(value) = rest.get(i + 1) else { return usage("--reason wants one value") };
                reason = Some(value.clone());
                i += 2;
            }
            "--print" | "--dry-run" => { plan = true; i += 1; }
            w if w.starts_with('-') => return usage(&format!("unknown flag {w}")),
            w => { words.push(w.to_owned()); i += 1; }
        }
    }
    if words.len() != 1 { return usage("one seat"); }
    let seat = words[0].clone();
    if let Some(denied) = may_act(duty, call, "down", &seat) { return denied; }
    let mark_reason: Option<String> = reason.map(|r: String| r.chars().take(400).collect::<String>()).filter(|r: &String| !r.is_empty());
    let record = match duty.register().get_map(&seat) {
        Ok(Some(rec)) if rec.get("error").is_none() => rec,
        Ok(Some(rec)) => {
            return CliAnswer::refuse(1, format!("fleet seat down: unknown seat {}{}", crate::pytext::py_repr(&seat),
                rec.get("error").map(|e| format!(" ({})", crate::pytext::py_str(Some(e)))).unwrap_or_default()));
        }
        Ok(None) => return CliAnswer::refuse(1, format!("fleet seat down: unknown seat {}", crate::pytext::py_repr(&seat))),
        Err(e) => return CliAnswer::refuse(1, format!("fleet seat down: {seat}'s record did not read: {e}")),
    };
    let why_none = crate::proxy::own(&record);
    let held = crate::wake::rest::down_of(&record);
    let by = call.caller_text("name").unwrap_or("owner").to_owned();
    let mark = json!({"by": by, "at": record::now_ts(), "reason": mark_reason});
    let held_reason = held.as_ref().and_then(|h| h.get("reason")).and_then(Value::as_str).map(str::to_owned);
    if plan {
        let mark_line = match &held {
            Some(h) => {
                let why = mark_reason.as_deref().map(|r| format!(" (reason: {r})")).unwrap_or_default();
                format!("  mark:  desired-down{why}; it is already: {}", crate::wake::rest::describe_down(h))
            }
            None => {
                let why = mark_reason.as_deref().map(|r| format!(" (reason: {r})")).unwrap_or_default();
                format!("  mark:  desired-down{why}")
            }
        };
        let proxy_line = format!("  proxy: {}", why_none.clone().unwrap_or_else(|| "stop its own proxy".to_owned()));
        return CliAnswer::out(0, vec![format!("fleet seat down {seat} - plan (nothing changed):"), mark_line, proxy_line]);
    }
    let same_mark = held_reason == mark_reason;
    if held.is_none() || !same_mark {
        if let Err(answer) = fenced_update(duty, &seat, |rec| { rec.insert("desired_down".into(), mark.clone()); }) { return answer; }
    }
    if let Some(why_none) = why_none {
        return CliAnswer::out(0, vec![format!("fleet seat down: {seat} is marked desired-down; {why_none}")]);
    }
    let raw = if duty.fact_settings.is_some() { None } else { read_settings_map(&duty.global_dir).ok() };
    let setting = setting_lookup(duty, &raw);
    let wait_s = setting("seats.exit_wait_s").and_then(|v| v.as_f64()).unwrap_or(30.0);
    let setting_fn: crate::proxy::Setting<'_> = &setting;
    match crate::proxy::stop(&record, setting_fn, wait_s, &duty.proc_root, units, effects) {
        Err(exc) => CliAnswer::refuse(1, format!("fleet seat down: {seat} is marked desired-down, and its proxy did not stop: {exc}")),
        Ok(had) => match held.as_ref().filter(|_| same_mark).filter(|_| had == 0) {
            Some(h) => CliAnswer::out(0, vec![said_noop(&format!("fleet seat down {seat}"), &format!("down ({}; no proxy running)", crate::wake::rest::describe_down(h)))]),
            None => CliAnswer::out(0, vec![format!("fleet seat down: {seat} is marked desired-down and its proxy is {}", if had > 0 { "stopped" } else { "not running" })]),
        },
    }
}

/// `fleet seat up <seat> [--print]` (gen3 `verbs.py:3289`): clears the desired-down mark (the one door that does), then
/// starts the seat's own proxy.
pub(super) fn seat_up(duty: &SeatsDuty, call: &Call<'_>, rest: &[String]) -> CliAnswer {
    let units = duty.proxy_units.clone().unwrap_or_else(|| Arc::new(crate::proxy::SystemUnits::default()));
    seat_up_on(duty, call, rest, units.as_ref())
}

/// `fleet seat up` over the user manager `units` (the router arm binds the duty's own; a test its fake).
pub fn seat_up_on(duty: &SeatsDuty, call: &Call<'_>, rest: &[String], units: &dyn crate::proxy::Units) -> CliAnswer {
    let usage = |why: &str| CliAnswer::refuse(2, format!("fleet seat up: {why}\n{UP_USAGE}"));
    let (mut words, mut plan, mut i) = (Vec::new(), false, 0);
    while i < rest.len() {
        match rest[i].as_str() {
            "--print" | "--dry-run" => { plan = true; i += 1; }
            w if w.starts_with('-') => return usage(&format!("unknown flag {w}")),
            w => { words.push(w.to_owned()); i += 1; }
        }
    }
    if words.len() != 1 { return usage("one seat"); }
    let seat = words[0].clone();
    if let Some(denied) = may_act(duty, call, "up", &seat) { return denied; }
    let record = match duty.register().get_map(&seat) {
        Ok(Some(rec)) if rec.get("error").is_none() => rec,
        Ok(Some(_)) | Ok(None) => return CliAnswer::refuse(1, format!("fleet seat up: unknown seat {}", crate::pytext::py_repr(&seat))),
        Err(e) => return CliAnswer::refuse(1, format!("fleet seat up: {seat}'s record did not read: {e}")),
    };
    let why_none = crate::proxy::own(&record);
    let held = crate::wake::rest::down_of(&record);
    if plan {
        let mark_line = match &held {
            Some(h) => format!("  mark:  clear {}", crate::wake::rest::describe_down(h)),
            None => "  mark:  none to clear".to_owned(),
        };
        let proxy_line = format!("  proxy: {}", why_none.clone().unwrap_or_else(|| "start its own proxy unless one runs".to_owned()));
        return CliAnswer::out(0, vec![format!("fleet seat up {seat} - plan (nothing changed):"), mark_line, proxy_line]);
    }
    if held.is_some() {
        if let Err(answer) = fenced_update(duty, &seat, |rec| { rec.remove("desired_down"); }) { return answer; }
    }
    let cleared = if held.is_some() { "its desired-down mark cleared" } else { "no desired-down mark" };
    if let Some(why_none) = why_none {
        return if held.is_none() {
            CliAnswer::out(0, vec![said_noop(&format!("fleet seat up {seat}"), &format!("up (no desired-down mark; {why_none})"))])
        } else {
            CliAnswer::out(0, vec![format!("fleet seat up: {seat}: {cleared}; {why_none}")])
        };
    }
    let raw = if duty.fact_settings.is_some() { None } else { read_settings_map(&duty.global_dir).ok() };
    let setting = setting_lookup(duty, &raw);
    let setting_fn: crate::proxy::Setting<'_> = &setting;
    let done = match crate::proxy::start(&record, setting_fn, &duty.proc_root, units) {
        Ok(done) => done,
        Err(exc) => return CliAnswer::refuse(1, format!("fleet seat up: {seat}: {cleared}; its proxy did not start: {exc}")),
    };
    if held.is_none() && done == "already running" {
        return CliAnswer::out(0, vec![said_noop(&format!("fleet seat up {seat}"), "up (its proxy is running)")]);
    }
    // gen3 sends its resident start event here (`started.sent(seat)`); gen5 has no listener bound to it, and gen3's own
    // `started.sent` is a no-op with nothing bound.
    CliAnswer::out(0, vec![format!("fleet seat up: {seat}: {cleared}; proxy {done}")])
}
