
use super::{rule, Pass};
use crate::modes::{MainPace, Verdict};
use serde_json::{json, Value};
use std::collections::BTreeMap;
use std::path::Path;

/// The state key the pace's lane cuts are recorded under: `{seat: {lanes, until, at, burn, window, pool, why}}`. Its name
/// predates the codex arm; it is kept so a cut standing across an upgrade is still read, bound and lifted.
pub const TRIM_KEY: &str = "agy_pace_trim";

/// The state key the pace's rests are recorded under: `{seat: {until, at, burn, window, window_s, pool, rest}}` (named as
/// `TRIM_KEY` is, for the same reason).
const REST_KEY: &str = "agy_pace";

/// The codex family as its modes row names it.
const CODEX: &str = "codex";

/// What every pace rest's `because` starts with for a family's line word (`agy`, `codex`): how the pass knows a standing
/// rest is its own.
pub fn head(word: &str) -> String {
    format!("{word} pace: ")
}

pub fn codex(p: &mut Pass) -> Vec<String> {
    if !p.s.flag("autoswitch.codex_pace_enabled") {
        return vec!["codex pace: off (autoswitch.codex_pace_enabled)".into()];
    }
    let modes = match crate::reading::switch_modes_at(&p.root, p.now) {
        Ok(m) => m,
        Err(e) => return vec![format!("codex pace UNKNOWN (the modes did not read: {e}): nothing rested or cut")],
    };
    let mut lines = Vec::new();
    let shares = draw_shares(&p.root, p.bytes("autoswitch.state_max_bytes"), CODEX, p.now).unwrap_or_else(|e| {
        lines.push(format!("codex pace: the per-seat draw did not read ({e}): each pool's burn is split evenly over its seats"));
        BTreeMap::new()
    });
    let paces: Vec<MainPace> = modes.values().filter(|m| m.family == CODEX).flat_map(|m| m.paces.iter().cloned())
        .map(|mp| MainPace { shares: shares.clone(), ..mp }).collect();
    if paces.is_empty() {
        lines.push("codex pace UNKNOWN: no codex pool was judged: nothing rested or cut".into());
    }
    for mp in &paces {
        let mut seats = mp.seats.clone();
        for key in [REST_KEY, TRIM_KEY] {
            let held = p.get(key).as_object().into_iter().flatten().filter(|(_, row)| row["pool"].as_str() == Some(mp.pool.as_str()));
            seats.extend(held.map(|(name, _)| name.clone()));
        }
        seats.sort();
        seats.dedup();
        if seats.is_empty() {
            lines.push(format!("codex pace: no working seat is proven to draw {}", mp.pool));
        }
        for name in &seats {
            lines.extend(seat(p, CODEX, name, mp));
        }
    }
    lines
}

/// Each seat's share of `family`'s draw from the codex budget pass's per-seat record (codexbudget.rs `SEAT_BURN_NAME`:
/// tokens per hour by seat over the record's own window), or why it does not read. A record older than its own window speaks
/// of another window, so it does not read.
fn draw_shares(root: &Path, max: u64, family: &str, now: f64) -> Result<BTreeMap<String, f64>, String> {
    let path = root.join(".state").join(crate::codexbudget::SEAT_BURN_NAME);
    let doc = super::read_json(&path, max).map_err(|e| format!("{}: {e}", path.display()))?;
    let (Some(ts), Some(window)) = (doc["ts"].as_f64(), doc["window_s"].as_f64()) else {
        return Err(format!("{} names no ts or window_s", path.display()));
    };
    if now - ts > window {
        return Err(format!("{} was written {:.0}s ago, past its own {window:.0}s window", path.display(), now - ts));
    }
    let seats = doc["families"][family]["seats"].as_object().ok_or_else(|| format!("{} names no {family} seats", path.display()))?;
    Ok(seats.iter().filter_map(|(name, v)| Some((name.clone(), v.as_f64()?))).collect())
}

/// One main seat's pace on `mp`, its lines starting `{word} {seat} pace`: a rest this pass wrote is lifted when `lift` says
/// so, a standing cut when `released` does; otherwise the verdict is written (a cut, a rest) or said.
pub fn seat(p: &mut Pass, word: &str, seat: &str, mp: &MainPace) -> Vec<String> {
    let head = head(word);
    let held = p.get(REST_KEY)[seat].clone();
    let standing = match fleetd_seats::lifecycle::read_rest(&p.root, seat) {
        fleetd_seats::lifecycle::RestReading::Read(r) => r.filter(|r| !fleetd_seats::wake::rest::over(r, p.now)),
        fleetd_seats::lifecycle::RestReading::Unreadable(why) => return vec![format!("{word} {seat} pace: its rest record does not read ({why}): nothing rested or lifted")],
    };
    let ours = standing.as_ref().is_some_and(|r| r.because.starts_with(&head) && r.until.is_some() && r.until == held["until"].as_f64());
    if ours {
        let (at, b, w) = (held["at"].as_f64().unwrap_or(p.now), held["burn"].as_f64().unwrap_or_default(), held["window_s"].as_f64().unwrap_or_default());
        let Some(why) = mp.lift(seat, at, b, w, &p.s, p.now) else {
            return vec![format!("{word} {seat} pace: resting until {} (recorded: {})", rule::short(held["until"].as_f64()), held["rest"].as_str().unwrap_or_default())];
        };
        if p.dry {
            return vec![format!("{word} {seat} pace: {why}: WOULD end its rest")];
        }
        return match p.seams.unrest(seat, &format!("{head}{why}")) {
            Ok(detail) => {
                p.set_pace(seat, Value::Null);
                let text = format!("fleet-autoswitch: {seat}'s pace rest ended early: {why} ({detail}).");
                let told = p.notify(word, seat, &text, "lifted");
                vec![format!("{word} {seat} pace: {why}: rest ended ({detail}; {told})")]
            }
            Err(e) => vec![format!("{word} {seat} pace: {why}, but its rest did NOT end ({e}); it ends by itself at {}", rule::short(held["until"].as_f64()))],
        };
    }
    if standing.is_some() {
        return vec![format!("{word} {seat} pace: it rests by another hand; the pace never writes over that rest")];
    }
    let trim = p.get(TRIM_KEY)[seat].clone();
    if trim["until"].as_f64().is_some_and(|u| u > p.now) {
        let (lanes, until) = (trim["lanes"].as_i64().unwrap_or_default(), rule::short(trim["until"].as_f64()));
        let Some(why) = mp.released(seat, &p.s, p.now) else {
            return vec![format!("{word} {seat} pace: its lanes stand cut to {lanes} until {until} (recorded: {})", trim["why"].as_str().unwrap_or_default())];
        };
        if p.dry {
            return vec![format!("{word} {seat} pace: {why}: WOULD end its lane cut")];
        }
        p.set_trim(seat, Value::Null);
        let told = p.notify(word, seat, &format!("fleet-autoswitch: {seat}'s pace lane cut ended early: {why}."), "trim-lifted");
        return vec![format!("{word} {seat} pace: {why}: lane cut ended ({told})")];
    }
    if !trim.is_null() && !p.dry {
        p.set_trim(seat, Value::Null);
    }
    // The seat's lanes as authorized with no pace cut applied (its own word or share): the burn is judged against that width,
    // never against the cut this pass wrote last, so one burn judged twice cuts to the same count. A seat with no cap is
    // judged at the lanes it runs.
    let authorized = match crate::capacity::Inputs::load(&p.root, p.now).cap_before_ceilings(seat) {
        Ok(crate::capacity::Limit::Lanes(n)) => i64::try_from(n).ok(),
        Ok(crate::capacity::Limit::Uncapped) => mp.running.get(seat).copied(),
        _ => None,
    };
    match mp.verdict(seat, &p.s, p.now, authorized) {
        Verdict::Trim { lanes, why } => {
            let (window, _, w) = mp.burn.clone().unwrap_or_default();
            let b = mp.seat_burn(seat).unwrap_or_default();
            let (until, n) = (p.now + w, format!("{lanes} lane{}", if lanes == 1 { "" } else { "s" }));
            if p.dry {
                return vec![format!("{word} {seat} pace: {why}: WOULD trim it to {n} until {}", rule::short(Some(until)))];
            }
            p.set_trim(seat, json!({"lanes": lanes, "until": until, "at": p.now, "burn": b, "window": window, "pool": mp.pool, "why": why}));
            let told = p.notify(word, seat, &format!("fleet-autoswitch: {why}; it keeps working, trimmed to {n} until {}.", rule::short(Some(until))), "trim");
            vec![format!("{word} {seat} pace: {why}: trimmed to {n} until {} ({told})", rule::short(Some(until)))]
        }
        Verdict::Within(why) => vec![format!("{word} {seat} pace: {why}")],
        Verdict::Unknown(why) => vec![format!("{word} {seat} pace UNKNOWN: {why}: nothing rested")],
        Verdict::Rest { until, why } if p.dry => vec![format!("{word} {seat} pace: {why}: WOULD rest it until {}", rule::short(Some(until)))],
        Verdict::Rest { until, why } => match p.seams.park(seat, until, &format!("{head}{why}")) {
            Ok(detail) => {
                let (window, _, w) = mp.burn.clone().unwrap_or_default();
                let b = mp.seat_burn(seat).unwrap_or_default();
                p.set_pace(seat, json!({"until": until, "at": p.now, "burn": b, "window": window, "window_s": w, "pool": mp.pool, "rest": detail}));
                let told = p.notify(word, seat, &format!("fleet-autoswitch: {why}."), "rest");
                vec![format!("{word} {seat} pace: {why}: rest {detail} ({told})")]
            }
            Err(e) => vec![format!("{word} {seat} pace: {why}: rest REFUSED ({e}); nothing recorded")],
        },
    }
}

impl Pass<'_> {
    fn set_trim(&mut self, seat: &str, entry: Value) {
        self.set_entry(TRIM_KEY, seat, entry);
    }

    fn set_pace(&mut self, seat: &str, entry: Value) {
        self.set_entry(REST_KEY, seat, entry);
    }

    fn set_entry(&mut self, key: &str, seat: &str, entry: Value) {
        let mut doc = self.get(key).as_object().cloned().unwrap_or_default();
        if entry.is_null() {
            doc.remove(seat);
        } else {
            doc.insert(seat.into(), entry);
        }
        self.set(key, Value::Object(doc));
    }

    /// One keyed row to the seat and one to each registered lead of its project (the register's `role`), as the mode edges
    /// tell (crate::modetell): what was told, or why not.
    fn notify(&self, word: &str, seat: &str, text: &str, kind: &str) -> String {
        let room = self.s.text("autoswitch.chat_room");
        let project = |r: &Value| r["project"].as_str().filter(|x| !x.is_empty()).map(str::to_owned);
        let (leads, why) = match self.seams.records() {
            Ok(recs) => {
                let mine = recs.iter().find(|(s, _)| s == seat).and_then(|(_, r)| project(r));
                (recs.iter().filter(|(s, r)| s != seat && r["role"] == "lead" && mine.is_some() && project(r) == mine)
                    .map(|(s, _)| s.clone()).collect::<Vec<_>>(), None)
            }
            Err(e) => (Vec::new(), Some(format!("its lead UNKNOWN ({e})"))),
        };
        let key = format!("{word}-pace/{seat}/{kind}@{}", self.now as i64);
        let said: Vec<String> = std::iter::once(seat.to_owned()).chain(leads).map(|to| match self.seams.say(&room, text, Some(&to), Some(&key)) {
            Ok(()) => format!("told {to}"),
            Err(e) => format!("{to} NOT told ({e})"),
        }).collect();
        said.into_iter().chain(why).collect::<Vec<_>>().join(", ")
    }
}
