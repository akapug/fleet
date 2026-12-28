//! No meter of its own. The starts are the hub look's `task births` (fleetd-bones stack_pass/births.rs, its median and its
//! bar `stack.hub.births_per_s_bar`), the wait is fabd's `land_placement` as the layers look read it (`unplaced LAND
//! jobs`): the numbers `fleet q stack` shows, handed over by the front with the time each was read.

use crate::modes::Mode;
use crate::settings::Settings;
use serde_json::{json, Value};
use std::sync::Arc;

/// One number and when it was read, or why it did not read.
pub type Read = Result<(f64, f64), String>;

/// The two numbers as their own looks hold them.
#[derive(Clone, Debug)]
pub struct HubRead {
    /// Process starts a second, threads included.
    pub starts: Read,
    pub starts_bar: f64,
    /// The hub's gauges past their bars (Some), none of them (None), or what did not read (the stack look's `pressure`).
    pub pressure: Result<Option<String>, String>,
    /// The longest wait of a landing job no computer has taken, in seconds.
    pub land_wait_s: Read,
}

pub type Reader = Arc<dyn Fn() -> HubRead + Send + Sync>;

/// One number against its bar: Some(over), or None where it is unread or too old to be a roof.
fn leg(read: Read, bar: f64, max_age_s: f64, now: f64, what: &str, unit: &str) -> (Option<bool>, Value, String) {
    match read {
        Err(why) => (None, json!({"value": null, "bar": bar, "age_s": null, "why": why}), format!("{what} not read ({why}): no roof from it")),
        Ok((v, at)) => {
            let age = (now - at).max(0.0);
            let old = age > max_age_s;
            let off = bar <= 0.0;
            let why = if off { Some(format!("has no bar ({bar:.0})")) } else { old.then(|| format!("read {age:.0} s ago, over capacity.hub_roof_max_age_s {max_age_s:.0}")) };
            let said = match &why {
                Some(why) => format!("{what} {why}: no roof from it"),
                None => format!("{what} {v:.1}{unit}, bar {bar:.0}{unit}, read {age:.0} s ago"),
            };
            ((!old && !off).then_some(v >= bar), json!({"value": v, "bar": bar, "age_s": age, "why": why}), said)
        }
    }
}

/// The board's `hub_roof`: both numbers with their bars and ages, whether growth stops (null: neither number is a roof), and
/// the families whose lanes ask to grow now, which it would hold.
pub fn judge(read: HubRead, modes: &[&Mode], _s: &Settings, now: f64) -> Value {
    const HUB_ROOF_MAX_AGE_S: f64 = 300.0;
    const HUB_ROOF_LAND_WAIT_MIN: f64 = 3.0;
    let max_age = HUB_ROOF_MAX_AGE_S;
    let (mut starts, mut starts_doc, mut starts_said) = leg(read.starts, read.starts_bar, max_age, now, "process starts", "/s");
    if starts == Some(true) {
        let with = match read.pressure {
            Ok(Some(past)) => past,
            Ok(None) => { starts = Some(false); "no roof while the hub's load and pressure are under their bars".to_owned() }
            Err(why) => { starts = None; format!("no roof from it: {why}") }
        };
        starts_said.push_str(&format!(", {with}"));
        starts_doc["with"] = json!(with);
    }
    let wait = read.land_wait_s.map(|(v, at)| (v / 60.0, at));
    let (land, land_doc, land_said) = leg(wait, HUB_ROOF_LAND_WAIT_MIN, max_age, now, "longest wait of a landing job", " min");
    let stops = match (starts, land) {
        (None, None) => None,
        (a, b) => Some(a == Some(true) || b == Some(true)),
    };
    let asking: Vec<&str> = modes.iter().filter(|m| m.lanes_asking == Some(1)).map(|m| m.family.as_str()).collect();
    let verdict = match stops {
        None => "no roof".to_owned(),
        Some(false) => "room to grow".to_owned(),
        Some(true) if asking.is_empty() => "at the roof; no pool asks to grow".to_owned(),
        Some(true) => format!("at the roof; it would hold {}", asking.join(", ")),
    };
    json!({"stops_growth": stops, "shadow": true, "would_hold": if stops == Some(true) { asking } else { Vec::new() },
           "starts_per_s": starts_doc, "land_wait_min": land_doc,
           "line": format!("  hub roof (shown only, nothing moves by it): {verdict}; {starts_said}; {land_said}")})
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A reading too old, or none, gives no roof, however far over its bar it was.
    #[test]
    fn a_reading_too_old_gives_no_roof() {
        let s = Settings::empty();
        let now = 1_800_000_000.0;
        let judged = |starts: Read, land_wait_s: Read| judge(HubRead { starts, starts_bar: 150.0, pressure: Ok(Some("load past its bar".into())), land_wait_s }, &[], &s, now);
        let fresh = judged(Ok((900.0, now - 20.0)), Ok((0.0, now - 20.0)));
        assert_eq!(fresh["stops_growth"], json!(true), "{fresh}");
        let old = judged(Ok((900.0, now - 3600.0)), Ok((900.0, now - 3600.0)));
        assert_eq!(old["stops_growth"], Value::Null, "{old}");
        assert!(old["line"].as_str().unwrap().contains("no roof"), "{old}");
        let half = judged(Err("no look yet".into()), Ok((240.0, now - 20.0)));
        assert_eq!(half["stops_growth"], json!(true), "four minutes of wait stop growth alone: {half}");
        let starts_only = |starts_bar: f64, pressure| judge(HubRead { starts: Ok((900.0, now)), starts_bar, pressure, land_wait_s: Err("no look yet".into()) }, &[], &s, now)["stops_growth"].clone();
        assert_eq!(starts_only(0.0, Ok(Some("load".into()))), Value::Null, "a bar of 0 is no bar");
        assert_eq!(starts_only(150.0, Ok(None)), json!(false), "starts on a hub that is not under pressure stop nothing");
        assert_eq!(starts_only(150.0, Err("load did not read".into())), Value::Null, "nor do they while the pressure is unread");
    }
}
