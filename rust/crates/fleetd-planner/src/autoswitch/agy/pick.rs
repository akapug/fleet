//! The move is the wall's own (`super::switch`): recipe by compare-and-swap, shared store, relaunch on the same
//! conversation, undone on a failure. Unlike the wall's, it stops the seat only if its turn still reads ended at the stop: a
//! turn that starts while the move is prepared is left to run. Orca's selection is never turned for it, and no token is read.

use super::{five_hour_spent, hold_choice, left, weekly_identity, Account, Cause, Pass, Reading, Side};
use crate::agymeter::PACE_DAY_S;
use crate::autoswitch::{resting, rule};
use serde_json::Value;

/// A login's week: the fraction left over the floor, and when it resets.
#[derive(Clone, Copy, Debug, PartialEq)]
struct Week {
    left: f64,
    reset: f64,
}

/// What a choice is held to: the pace (a fraction of one login's week per day, None unmeasured) and the two settings.
#[derive(Clone, Copy, Debug)]
struct Terms {
    now: f64,
    pace: Option<f64>,
    margin: f64,
    stay: f64,
}

impl Terms {
    fn rate(&self, w: Week) -> f64 {
        w.left / ((w.reset - self.now) / PACE_DAY_S)
    }

    /// Whether `w`'s reset is so near, `ahead` seconds from now, that the pace only just uses it up before: the days its
    /// room lasts, the margin over, and one whole day more, since the pace is a whole day's mean, its idle hours included.
    fn due(&self, w: Week, ahead: f64) -> bool {
        self.pace.is_some_and(|p| w.reset - self.now - ahead <= (self.margin * w.left / p + 1.0) * PACE_DAY_S)
    }

    /// Why a seat on `cur` goes to `x`, or why it stays. `on` names the login the seat is on: a stay is read beside the
    /// other login's name, so it says which of the two it means.
    fn judge(&self, on: &str, cur: Week, x: Week) -> Result<String, String> {
        let per_day = |r: f64| format!("{:.1}%/day", 100.0 * r);
        let (mine, other) = (self.rate(cur), self.rate(x));
        let rates = format!("{} left against {}", per_day(other), per_day(mine));
        let at = self.pace.map_or_else(String::new, |p| format!(" at the measured {}", per_day(p)));
        if self.pace.is_some_and(|p| cur.left / p * PACE_DAY_S <= self.stay) {
            return Err(format!("{on}, where it is, has {:.1}% left, used up inside one minimum stay{at}", 100.0 * cur.left));
        }
        if x.reset - cur.reset > self.stay && self.due(cur, self.stay) {
            return Err(format!("{on}, where it is, has {:.1}% left and goes first: it resets sooner and is only just used up by then{at}", 100.0 * cur.left));
        }
        if cur.reset - x.reset > self.stay && self.due(x, 0.0) {
            return Ok(format!("its remainder goes first: it resets sooner and is only just used up by then{at} ({rates})"));
        }
        if other > self.margin * mine {
            return Ok(rates);
        }
        Err(format!("{rates}, not over {} times it", rule::g(self.margin)))
    }
}

/// The seat as the pass has read it: where its record runs it, that login's reading, its model's meter bucket, and
/// whether its own process was read there.
pub(super) struct Seat<'a> {
    pub name: &'a str,
    pub rec: &'a Value,
    pub binary: &'a str,
    pub bucket: &'a str,
    pub session: &'a str,
    pub runs: bool,
    pub on: &'a Side<'a>,
    pub reading: &'a Reading,
}

/// What the choice did: `acted` when it asked for the move (or would, in a dry run), and its lines.
#[derive(Default)]
pub(super) struct Picked {
    pub acted: bool,
    pub lines: Vec<String>,
}

/// `r`'s week over the floor, or None when it names no reset ahead.
fn week_of(r: &Reading, floor: f64, now: f64) -> Option<Week> {
    r.resets_at.filter(|at| *at > now).map(|reset| Week { left: (left(r) - floor).max(0.0), reset })
}

const AGY_PICK_MARGIN: f64 = 1.25;
const AGY_PICK_MIN_STAY_S: f64 = 21_600.0;

fn terms_of(p: &Pass) -> Terms {
    Terms { now: p.now, pace: crate::agymeter::joint_pace(&p.root, &p.s, p.now), margin: AGY_PICK_MARGIN, stay: AGY_PICK_MIN_STAY_S }
}

/// Why the seat is not on login `name`, which no home of its own holds: a choice never turns Orca's selection, so such a
/// login is taken at the wall of the one the seat is on.
pub(super) fn unhomed(p: &Pass, seat: &str, on: &str, reading: &Reading, name: &str, other: &Result<Reading, String>) -> String {
    let floor = p.num("autoswitch.agy_weekly_floor");
    if let Ok(r) = other {
        if r.resets_at.is_none_or(|t| t <= 0.0) && left(r) >= 1.0 {
            return format!("agy {seat} choice: {name} not taken: 100.0% of its week is left (untouched); no home of its own holds it, so it is used at {on}'s wall");
        }
    }
    let judged = other.as_ref().map_err(Clone::clone).and_then(|r| {
        let (cur, w) = week_of(reading, floor, p.now).zip(week_of(r, floor, p.now)).ok_or("one of the two names no weekly reset ahead")?;
        Ok((r.resets_at, left(r), terms_of(p).judge(on, cur, w)))
    });
    match judged {
        Ok((reset, room, why)) => format!("agy {seat} choice: {name} not taken: {:.1}% of its week is left until {}, {}; no home of its own holds it, so it is used at {on}'s wall",
            100.0 * room, rule::short(reset), why.unwrap_or_else(|stays| stays)),
        Err(why) => format!("agy {seat} choice: {name} not taken: {why}"),
    }
}

/// Move the seat to the registry home whose login should be used now, or say why it stays. `metered`: the meter's record
/// names these homes' own logins, so a fresh row of it answers without a read (the Orca source's rows are Orca's logins,
/// so there each other home is read, unless the seat works: its line then names the login of the home's own name).
/// `name_of` gives a target's login name and record key.
pub(super) fn pick(p: &mut Pass, accts: &[Account], seat: &Seat, metered: bool, name_of: &dyn Fn(&Pass, &Account, &Reading) -> (String, String)) -> Picked {
    if p.s.text("autoswitch.agy_pick") != "burn_first" {
        return Picked::default();
    }
    let hold = |why: String| Picked { acted: false, lines: vec![format!("agy {} choice: stays: {why}", seat.name)] };
    if !seat.runs || seat.session.is_empty() {
        return hold("no process of it is read on its record's home and conversation".into());
    }
    if resting(&p.root, seat.name, p.now) {
        return hold("it rests or is archived, or that record does not read".into());
    }
    let (held, stay, floor) = (p.get("agy")[seat.name].clone(), AGY_PICK_MIN_STAY_S, p.num("autoswitch.agy_weekly_floor"));
    let spent = left(seat.reading) <= floor && held["ok"] != false;
    if let Some(since) = held["at"].as_f64().filter(|at| !spent && p.now - at < stay) {
        return hold(format!("its last move was asked at {} (autoswitch.agy_pick_min_stay_s {})", rule::short(Some(since)), rule::g(stay)));
    }
    let week = |r: &Reading| week_of(r, floor, p.now);
    let Some(cur) = week(seat.reading) else { return hold("its own login names no weekly reset ahead".into()) };
    // A login taken because it resets sooner is used to its end: the pace it was judged by is a day's mean, and a busy hour
    // under it would read as time to spare.
    let finishing = held["finish"].as_f64().is_some_and(|at| (at - cur.reset).abs() <= crate::agymeter::AGY_SAME_ACCOUNT_RESET_S);
    if finishing && held["home"].as_str() == Some(&seat.on.home.name) && cur.left > 0.0 {
        return hold(format!("it was moved here to use this login up before {}", rule::short(Some(cur.reset))));
    }
    // A seat that works is not moved, and no login is read for it: it is judged on the meter's record alone, so each
    // pass still says which login it should be on and why.
    let works = hold_choice(p, seat.name);
    let terms = terms_of(p);
    let mut lines = Vec::new();
    let mut best: Option<(&Account, Reading, Week, String)> = None;
    for a in accts.iter().filter(|a| *a != seat.on.home) {
        let recorded = (metered || works.is_some()).then(|| super::cached_reading(p, &a.name, seat.bucket)).flatten().map(|c| c.0);
        let read = match recorded {
            Some(r) => Ok(r),
            None if works.is_some() => Err("no fresh reading of it is on record, and none is made while the seat works".into()),
            None => p.agy_usage(accts, a, seat.binary, seat.bucket),
        };
        let judged = read.and_then(|r| {
            if p.one_login(weekly_identity(seat.reading), weekly_identity(&r)) {
                return Err("it holds the same login".into());
            }
            let w = week(&r).ok_or("it names no weekly reset ahead")?;
            if w.left <= 0.0 {
                return Err("it is at its weekly floor".into());
            }
            match five_hour_spent(&r) {
                Some(false) => terms.judge(seat.on.name, cur, w).map(|why| (r, w, why)),
                Some(true) => Err("its 5-hour bucket is spent".into()),
                None => Err("its 5-hour bucket is UNKNOWN".into()),
            }
        });
        match judged {
            // Of several, the one that resets first: the others' weeks last longer.
            Ok((r, w, why)) if best.as_ref().is_none_or(|b| w.reset < b.2.reset) => best = Some((a, r, w, why)),
            Ok(_) => {}
            Err(why) => lines.push(format!("agy {} choice: {} not taken: {why}", seat.name, a.name)),
        }
    }
    if let Some(hold) = works {
        lines.extend(best.map(|(home, _, _, why)| format!("agy {} choice: to {} once it is between turns: {why}", seat.name, home.name)));
        lines.push(hold);
        return Picked { acted: false, lines };
    }
    let Some((home, onto, w, why)) = best else { return Picked { acted: false, lines } };
    // The reads took time: a turn may have started since.
    if let Some(why) = hold_choice(p, seat.name) {
        lines.push(why);
        return Picked { acted: false, lines };
    }
    let (name, key) = name_of(p, home, &onto);
    lines.push(format!("agy {} choice: to {name}: {why}", seat.name));
    let cause = Cause::Choice { why, finish: (cur.reset - w.reset > stay).then_some(w.reset) };
    lines.extend(super::switch(p, accts, seat.name, seat.rec, seat.on, &Side { home, name: &name, key: &key }, seat.session, seat.reading, &onto, &cause, &|_| None));
    Picked { acted: true, lines }
}

#[cfg(test)]
mod tests {
    use super::{Terms, Week, PACE_DAY_S};

    fn week(left: f64, days: f64) -> Week {
        Week { left, reset: days * PACE_DAY_S }
    }

    /// The pace decides when a remainder goes first; unmeasured, the plain rate does.
    #[test]
    fn a_remainder_goes_first_once_the_pace_only_just_uses_it_up() {
        let at = |pace| Terms { now: 0.0, pace, margin: 1.25, stay: 21_600.0 };
        let (part, full) = (week(0.147, 3.8), week(1.0, 7.0));
        assert!(at(None).judge("acct1", part, full).is_ok() && at(Some(0.143)).judge("acct1", part, full).is_ok());
        assert!(at(Some(0.05)).judge("acct1", part, full).is_err(), "at 5%/day the remainder lasts until its reset: it goes first");
        // On the full login, the same remainder a day and a half before its reset.
        let (part, full) = (week(0.147, 1.5), week(0.6, 4.7));
        assert!(at(Some(0.143)).judge("acct1", full, part).is_ok(), "due");
        assert!(at(None).judge("acct1", full, part).is_err(), "9.8%/day is no clear gain over 12.8%/day");
        assert!(at(Some(0.143)).judge("acct1", part, full).is_err(), "and it is not left again");
        assert!(at(Some(0.05)).judge("acct1", week(0.01, 3.8), full).unwrap_err().starts_with("acct1, where it is, has 1.0% left"), "the login used up inside one minimum stay");
        assert!(at(Some(0.05)).judge("acct1", part, full).unwrap_err().starts_with("acct1, where it is, has 14.7% left and goes first"), "the login that goes first");
    }
}
