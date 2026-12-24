
use crate::modes::{self, family_word, Mode};
use crate::settings::Settings;
use serde_json::{json, Value};
use std::collections::BTreeMap;

#[derive(Clone, Debug, Default)]
pub struct Seat<'a> {
    pub name: &'a str,
    pub family: Option<&'a str>,
    pub project: Option<&'a str>,
    pub role: Option<&'a str>,
    /// The authorized lanes (the door's cap); None when uncapped or unread: the water-fill does not bound it.
    pub cap: Option<i64>,
    /// Whether the authorization reads uncapped (not merely unread).
    pub uncapped: bool,
    pub running: Option<i64>,
    /// At rest, refused, or its live word reads it stopped: it keeps no constant lane (`lane_plan.seat_floor_lanes`).
    pub parked: bool,
    /// The helpers its work asks for (those it ran over the last hour and the ready rows it holds or is offered); None is
    /// unread, and the seat then takes the even share.
    pub need: Option<i64>,
    /// A standing `subagent_cap.by_family` word of its own: its share is the even one, and the split that follows its work
    /// is only printed beside it (`Ceiling::would`).
    pub word: bool,
    /// The share one `capacity.lane_step_max` cut is measured from: what the board last gave it, held for one dwell.
    pub step_from: Option<i64>,
}

impl Seat<'_> {
    fn takes_lanes(&self) -> bool {
        self.running.is_some() && !self.parked
    }
}

/// Each live working seat's constant lane count (`lane_plan.seat_floor_lanes`); a null setting restores the shipped number.
pub fn seat_floor_lanes(s: &Settings) -> i64 {
    let number = |key: &str| s.number(key).or_else(|| Settings::empty().number(key));
    number("lane_plan.seat_floor_lanes").filter(|n| *n >= 0.0 && n.fract() == 0.0).map_or(0, |n| n as i64)
}

#[derive(Clone, Debug, PartialEq, Default)]
pub struct Ceiling {
    pub cap: Option<i64>,
    pub why: Option<String>,
    pub pool_id: Option<String>,
    pub source: Option<String>,
    pub mode: Option<String>,
    pub measured_at: Option<f64>,
    pub fallback: bool,
    /// For a seat with its own word: what the split that follows the work would give it.
    pub would: Option<i64>,
}

impl Ceiling {
    fn unknown(why: String) -> Ceiling {
        Ceiling { why: Some(why), ..Ceiling::default() }
    }

    pub fn state(&self, running: Option<i64>) -> &'static str {
        match (self.cap, running) {
            (Some(c), Some(r)) if c > r => "AVAILABLE",
            (Some(_), Some(_)) => "BUSY",
            _ => "UNKNOWN",
        }
    }

    pub fn to_json(&self, running: Option<i64>) -> Value {
        let mut out = json!({"cap": self.cap, "state": self.state(running), "why": self.why, "pool_id": self.pool_id,
                             "source": self.source, "mode": self.mode, "measured_at": self.measured_at, "fallback": self.fallback});
        if let Some(would) = self.would {
            out["planner_would_give"] = json!(would);
        }
        out
    }
}

/// How many times its width a seat's working and parked helpers may reach together (`subagent_cap.waiting_ceiling_x`); 1 where a
/// parked one holds a lane (`subagent_cap.waiting_holds_lane`).
pub fn parked_x(s: &crate::settings::Settings) -> f64 {
    if s.flag("subagent_cap.waiting_holds_lane") { 1.0 } else { s.number("subagent_cap.waiting_ceiling_x").unwrap_or(1.0).max(1.0) }
}

/// The most helpers a seat of `effective` lanes may have alive, parked ones with the working (rules/subagent_cap.ts `over`).
pub fn alive_limit(effective: i64, parked_x: f64) -> i64 {
    effective.max((effective as f64 * parked_x) as i64)
}

/// AVAILABLE: the ceiling less the helpers that work, as the spawn door counts them, and never past the limit on all alive. A
/// parked helper, one that only waits for a machine, fills no lane. None when the ceiling or the count did not read.
pub fn free_of(effective: Option<i64>, running: Option<i64>, parked: Option<i64>, parked_x: f64) -> Option<i64> {
    let (effective, running) = (effective?, running?);
    let working = running - parked.unwrap_or(0);
    Some((effective - working).min(alive_limit(effective, parked_x) - running).max(0))
}

/// The places a seat's helpers take of `effective`, the other side of [`free_of`]: every one that works, and the parked ones
/// only as far as the limit on all alive leaves no place. THE judge of a helper's place for whoever counts places taken.
pub fn taken_of(effective: i64, running: i64, parked: Option<i64>, parked_x: f64) -> i64 {
    let running = running.max(0);
    if parked_x <= 1.0 {
        return running;
    }
    let parked = parked.unwrap_or(0).clamp(0, running);
    let free = free_of(Some(effective), Some(running), Some(parked), parked_x).unwrap_or(0);
    (running - parked).max(effective - free).max(0)
}

pub fn over_of(effective: Option<i64>, running: Option<i64>, parked: Option<i64>, parked_x: f64) -> Option<i64> {
    let (effective, running) = (effective?, running?);
    Some((running - parked.unwrap_or(0) - effective).max(running - alive_limit(effective, parked_x)).max(0))
}

#[derive(Clone, PartialEq, Eq, PartialOrd, Ord)]
enum Group {
    Key(String),
    Window(String, String),
}

/// What a group shares: a key's axes, or a window's lanes with their evidence.
enum Share<'m> {
    Key(&'m Value),
    Window { lanes: i64, admits: bool, row: Box<Mode> },
}

pub fn seat_caps(seats: &[Seat<'_>], pools: Result<(), &str>, modes: &BTreeMap<String, Mode>, budgets: &Value, s: &Settings)
                 -> BTreeMap<String, Ceiling> {
    let mut out: BTreeMap<String, Ceiling> = BTreeMap::new();
    let mut groups: BTreeMap<Group, (Vec<&Seat<'_>>, Share<'_>)> = BTreeMap::new();
    let keyed = budget_pools(budgets);
    for seat in seats {
        if let Some((label, pool)) = keyed.get(seat.name) {
            out.insert(seat.name.to_owned(), Ceiling::unknown(format!("key budget lanes UNKNOWN: a seat of {label} has no running count")));
            groups.entry(Group::Key(label.clone())).or_insert_with(|| (Vec::new(), Share::Key(pool))).0.push(seat);
            continue;
        }
        let family = seat.family.filter(|f| !f.is_empty());
        let Some((fam, row)) = family.and_then(|f| mode_row(seat, f, modes, s)) else {
            // Another layer may supply a real mode even when the publication failed. Only a fresh publication
            // and a known family can establish the absence of a meter and enable the authorized-cap fallback.
            let ceiling = match (pools, family) {
                (Err(why), _) => Ceiling::unknown(format!("pool ceiling UNKNOWN: the pool publication did not read ({why})")),
                (_, None) => Ceiling::unknown("pool ceiling UNKNOWN: the seat's family is unread".into()),
                (Ok(()), Some(f)) => fallback(seat, &format!("no pool of {} is published (no meter reads it)", family_word(f, s))),
            };
            out.insert(seat.name.to_owned(), ceiling);
            continue;
        };
        let lanes = match window_lanes(&fam, &row) {
            Ok(n) => n,
            Err(why) => {
                out.insert(seat.name.to_owned(), Ceiling { pool_id: Some(row.pool.clone()), mode: Some(row.mode.clone()),
                                                           ..Ceiling::unknown(format!("pool ceiling UNKNOWN: {why}")) });
                continue;
            }
        };
        let admits = !modes::LOUD.contains(&row.mode.as_str());
        let key = Group::Window(fam, row.pool.clone());
        groups.entry(key).or_insert_with(|| (Vec::new(), Share::Window { lanes, admits, row: Box::new(row) })).0.push(seat);
    }
    let number = |key: &str| s.number(key).or_else(|| Settings::empty().number(key));
    let floor = number("capacity.lead_lane_floor").filter(|n| *n >= 0.0 && n.fract() == 0.0).map_or(0, |n| n as i64);
    let seat_floor = seat_floor_lanes(s);
    for (key, (rows, share)) in groups {
        let (budget, evidence) = match (&key, share) {
            (Group::Key(label), Share::Key(pool)) => {
                let Some(counts) = rows.iter().map(|x| x.running).collect::<Option<Vec<i64>>>() else {
                    let unread: Vec<&str> = rows.iter().filter(|x| x.running.is_none()).map(|x| x.name).collect();
                    for x in &rows {
                        out.insert(x.name.to_owned(), Ceiling::unknown(format!(
                            "key budget lanes UNKNOWN: running unread for {} on {label}, so tokens per spender are unread", unread.join(", "))));
                    }
                    continue;
                };
                let axes = &pool["axes"];
                let shares: Vec<f64> = ["uncached_input", "output"].iter().filter_map(|a| axes[*a]["peak_share"].as_f64()).collect();
                // A null value still restores the shipped number, as the closure above does.
                let fill = s.number("planpace.headroom_cut_share")
                    .or_else(|| Settings::empty().number("planpace.headroom_cut_share"))
                    .unwrap_or_default();
                let model = pool["upstream_model"].as_str().unwrap_or("?");
                match crate::familylanes::budget_lanes(&shares, &counts, fill, model) {
                    Ok(n) => (n, Ceiling { source: Some(format!("{label} headroom over {} min of the proxy-usage ledger: {n} lanes for {} seat{} \
at planpace.headroom_cut_share {fill}", axes["minutes"], rows.len(), if rows.len() == 1 { "" } else { "s" })),
                                           pool_id: Some(label.clone()), measured_at: axes["through"].as_f64(), ..Ceiling::default() }),
                    Err(why) => {
                        for x in &rows {
                            out.insert(x.name.to_owned(), Ceiling::unknown(format!("key budget lanes UNKNOWN: {why}")));
                        }
                        continue;
                    }
                }
            }
            (Group::Window(fam, _), Share::Window { lanes, admits, row }) => {
                let lead_floor = (admits && lanes > 0).then_some(floor).filter(|f| *f > 0);
                let kept = if admits && seat_floor > 0 { format!("; each working seat keeps {seat_floor} (lane_plan.seat_floor_lanes)") } else { String::new() };
                // The window's lanes split over the seats that can use them, never over every seat that draws the pool.
                let live: Vec<&Seat<'_>> = rows.iter().copied().filter(|x| x.takes_lanes()).collect();
                let source = format!("mode {fam} {}: {lanes} lane{} for {} live seat{} (of {}){kept} ({}; {})", row.mode,
                                     if lanes == 1 { "" } else { "s" }, live.len(), if live.len() == 1 { "" } else { "s" }, rows.len(),
                                     row.basis, row.why);
                let ev = Ceiling { source: Some(source), pool_id: Some(row.pool.clone()), mode: Some(row.mode.clone()),
                                   measured_at: row.read_at, ..Ceiling::default() };
                let burst = |name: &str| modes::main_burst(name, s, row.at).is_some();
                // A family in WALLED, EMPTY or RESERVED admits no lane, and a parked seat or one with no live memo keeps none.
                let floor_of = |x: &Seat<'_>| {
                    let constant = if admits { seat_floor } else { 0 };
                    let lead = lead_floor.filter(|_| x.role == Some("lead")).unwrap_or(0);
                    let most = constant.max(lead);
                    x.cap.map_or(most, |c| c.min(most))
                };
                let mut even = water_fill(&live, lanes, burst);
                for x in &live {
                    let got = even.entry(x.name).or_default();
                    *got = (*got).max(floor_of(x));
                }
                // The even share is where each seat starts; the split then follows the work. A wall or an empty window
                // takes every share at once, so no step bounds it.
                let step = number("capacity.lane_step_max").filter(|n| *n >= 1.0).map(|n| n as i64);
                let follow = |words_stand: bool| if admits && lanes > 0 {
                    follow_work(&live, lanes, &even, &floor_of, step, words_stand, &burst)
                } else {
                    even.clone()
                };
                let alloc = follow(true);
                let would = live.iter().any(|x| x.word).then(|| follow(false));
                for x in &rows {
                    let mut c = ev.clone();
                    c.cap = Some(alloc.get(x.name).copied().unwrap_or(0));
                    c.would = would.as_ref().filter(|_| x.word).map(|w| w.get(x.name).copied().unwrap_or(0));
                    if let (Some(need), false, true) = (x.need, x.word, x.takes_lanes()) {
                        c.source = c.source.map(|said| format!("{said}; its share follows its work: need {need}"));
                    }
                    out.insert(x.name.to_owned(), c);
                }
                continue;
            }
            _ => continue,
        };
        let alloc = water_fill(&rows, budget, |_| false);
        for x in &rows {
            let mut c = evidence.clone();
            c.cap = Some(alloc.get(x.name).copied().unwrap_or(0));
            out.insert(x.name.to_owned(), c);
        }
    }
    out
}

/// The working seats the planner places on each pool by family, whatever draw a proxy log proves: the pool a seat's own
/// ceiling reads (`mode_row`, the mapping `seat_caps` uses), and, per family word, the seats of a family no published pool
/// meters (the ones `seat_caps` gives the authorized cap). A pool's own proven `seats` and its pacing are not read from here.
#[derive(Default)]
pub struct Declared {
    pub by_pool: BTreeMap<String, Vec<String>>,
    pub unmetered: BTreeMap<String, Vec<String>>,
}

pub fn declared_seats(seats: &[Seat<'_>], pools: Result<(), &str>, modes: &BTreeMap<String, Mode>, budgets: &Value, s: &Settings) -> Declared {
    let mut out = Declared::default();
    let keyed = budget_pools(budgets);
    for seat in seats.iter().filter(|x| !keyed.contains_key(x.name)) {
        let Some(family) = seat.family.filter(|f| !f.is_empty()) else { continue };
        match mode_row(seat, family, modes, s) {
            Some((_, row)) => out.by_pool.entry(row.pool).or_default().push(seat.name.to_owned()),
            None if pools.is_ok() => out.unmetered.entry(family_word(family, s)).or_default().push(seat.name.to_owned()),
            None => {}
        }
    }
    for names in out.by_pool.values_mut().chain(out.unmetered.values_mut()) {
        names.sort();
    }
    out
}

/// The room an unmetered family's declared seats sit in: no meter reads it, so every meter field is null.
pub fn unmetered_room(family: &str, seats: &[String]) -> Value {
    json!({"name": format!("{family} pool (unmetered)"), "family": family, "unmetered": true, "quota_known": false,
           "left_pct": null, "reset_h": null, "burn_pct_h": null, "capacity_pct": null, "seats": [], "declared_seats": seats,
           "says": format!("no meter reads the {family} pool; its declared seats are placed by family only")})
}

/// The window's `lanes` by need. Every live seat starts at the most of its floor and what it runs now (bounded by its
/// authorized cap, which a seat's own word is not once it is asked what it would get). Remaining `lanes` then fill:
/// first each non-follower (need unread, or standing word while `words_stand`) up to its `even` share, next each
/// follower up to one `step` under its `step_from` cushion, then each follower up to its need, and any rest goes to
/// followers that need any. Bounding both `even` and the step cushion by remaining `lanes` keeps the family sum at or
/// under `lanes` whenever floors and running lanes themselves fit.
fn follow_work<'a>(live: &[&Seat<'a>], lanes: i64, even: &BTreeMap<&'a str, i64>, floor: &dyn Fn(&Seat<'a>) -> i64,
                   step: Option<i64>, words_stand: bool, burst: &dyn Fn(&str) -> bool) -> BTreeMap<&'a str, i64> {
    let mut alloc: BTreeMap<&'a str, i64> = BTreeMap::new();
    let mut steady: Vec<Seat<'a>> = Vec::new();
    let mut follow: Vec<Seat<'a>> = Vec::new();
    for x in live {
        let is_follower = x.need.is_some() && !(words_stand && x.word);
        let cap = x.cap.filter(|_| !(is_follower && x.word));
        let bound = |n: i64| cap.map_or(n, |c| n.min(c));
        alloc.insert(x.name, floor(x).max(bound(x.running.unwrap_or(0))));
        let seat = Seat { cap, ..(*x).clone() };
        if is_follower {
            follow.push(seat);
        } else {
            steady.push(seat);
        }
    }
    let mut left = lanes - alloc.values().sum::<i64>();
    let fill = |alloc: &mut BTreeMap<&'a str, i64>, left: &mut i64, room: Vec<Seat<'a>>| {
        if *left <= 0 || room.is_empty() {
            return;
        }
        for (name, more) in water_fill(&room.iter().collect::<Vec<_>>(), *left, burst) {
            *alloc.entry(name).or_default() += more;
            *left -= more;
        }
    };
    let room: Vec<Seat<'a>> = steady.iter().map(|x| {
        let has = alloc.get(x.name).copied().unwrap_or(0);
        let want = even.get(x.name).copied().unwrap_or(0);
        Seat { cap: Some((want - has).max(0)), ..x.clone() }
    }).collect();
    fill(&mut alloc, &mut left, room);
    if let Some(s) = step {
        let room: Vec<Seat<'a>> = follow.iter().filter_map(|x| {
            let had = x.step_from?;
            let has = alloc.get(x.name).copied().unwrap_or(0);
            let top = x.cap.map_or(had - s, |c| (had - s).min(c));
            Some(Seat { cap: Some((top - has).max(0)), ..x.clone() })
        }).collect();
        fill(&mut alloc, &mut left, room);
    }
    for up_to_need in [true, false] {
        let room: Vec<Seat<'a>> = follow.iter().filter(|x| up_to_need || x.need > Some(0)).map(|x| {
            let has = alloc.get(x.name).copied().unwrap_or(0);
            let top = if up_to_need { x.need.map(|n| x.cap.map_or(n, |c| n.min(c))) } else { x.cap };
            Seat { cap: top.map(|t| (t - has).max(0)), ..x.clone() }
        }).collect();
        fill(&mut alloc, &mut left, room);
    }
    alloc
}

fn water_fill<'a>(rows: &[&Seat<'a>], budget: i64, burst: impl Fn(&str) -> bool) -> BTreeMap<&'a str, i64> {
    let mut alloc: BTreeMap<&str, i64> = rows.iter().map(|x| (x.name, 0)).collect();
    let mut pending: Vec<&Seat<'a>> = rows.to_vec();
    let mut budget = budget.max(0);
    while !pending.is_empty() && budget > 0 {
        let n = pending.len() as i64;
        let (share, extra) = (budget / n, budget % n);
        let capped: Vec<&str> = pending.iter().filter(|x| x.cap.is_some_and(|c| c <= share)).map(|x| x.name).collect();
        if capped.is_empty() {
            if extra > 0 {
                pending.sort_by_cached_key(|x| (!burst(x.name), x.name));
            }
            for (i, x) in pending.iter().enumerate() {
                alloc.insert(x.name, share + i64::from((i as i64) < extra));
            }
            break;
        }
        for x in pending.iter().filter(|x| capped.contains(&x.name)) {
            let c = x.cap.unwrap_or_default().max(0);
            alloc.insert(x.name, c);
            budget -= c;
        }
        pending.retain(|x| !capped.contains(&x.name));
    }
    alloc
}

/// The mode row `seat` lives under (crate::modes `seat_mode_row` over the row its family spends, as `family_budget` finds it),
/// keyed by the family row's name.
fn mode_row(seat: &Seat<'_>, family: &str, modes: &BTreeMap<String, Mode>, s: &Settings) -> Option<(String, Mode)> {
    let want = family_word(family, s);
    modes.iter().find_map(|(fam, row)| {
        let base = fam.split('@').next().unwrap_or(fam);
        if !modes::spends_parts(Some(&want), seat.project, base, &row.members, row.project.as_deref(), &row.not_projects, s, false) {
            return None;
        }
        let mut row = modes::seat_mode_row(row, Some(seat.name)).into_owned();
        // The binding pool's `binds` includes unassigned seats; its own window counts only `seats`.
        // When seat_mode_row kept the family line, narrow it only for a fully assigned binding, so
        // mixed seats share the same window in either order. An explicit pool view keeps its own mode
        // and window, never `lanes` (possibly a family declaration).
        if let Some(view) = row.by_pool.get(&row.pool).filter(|v| {
            v.mode == row.mode && v.seats.iter().any(|n| n == seat.name)
                && (row.pool_view.is_some() || v.binds.iter().all(|n| v.seats.contains(n)))
        }) {
            row.window_lanes = view.window_lanes;
            row.basis.clone_from(&view.window_basis);
            row.read_at = view.read_at;
        }
        Some((fam.clone(), row))
    })
}

fn window_lanes(fam: &str, row: &Mode) -> Result<i64, String> {
    if row.mode == "UNKNOWN" {
        return Err(format!("mode {fam} UNKNOWN ({})", row.why));
    }
    if modes::LOUD.contains(&row.mode.as_str()) {
        return Ok(row.window_lanes.unwrap_or(0).max(0));
    }
    let stated = row.basis.starts_with("measured") || row.basis.starts_with("word:");
    match row.window_lanes {
        Some(n) if stated => Ok(n.max(0)),
        Some(_) => Err(format!("mode {fam} {}: its pace per lane is unmeasured ({}), so its lanes are no ceiling", row.mode,
                               Some(row.basis.as_str()).filter(|b| !b.is_empty()).unwrap_or("no basis"))),
        // A free meter at full room states no pace, but its vendor plan states a count (crate::modes `plan_filled`). A
        // refusal walls the meter above, so an unread pace never silences a seat's declared width.
        None if row.lanes_why.starts_with("plan constant ") => Ok(row.lanes.unwrap_or(0).max(0)),
        None => Err(format!("mode {fam} {} states no lane count ({})", row.mode, row.lanes_why)),
    }
}

fn fallback(seat: &Seat<'_>, missing: &str) -> Ceiling {
    let why = match seat.cap {
        Some(n) => format!("{missing}: the authorized cap {n} is the ceiling; missing: a pool meter for it"),
        None if seat.uncapped => format!("{missing}: the authorization is uncapped, so no ceiling; missing: a pool meter for it"),
        None => format!("{missing}, and the authorized cap is unread"),
    };
    Ceiling { cap: seat.cap, why: Some(why), source: seat.cap.map(|_| "the authorized cap (no pool meters this seat)".to_owned()),
              fallback: true, ..Ceiling::default() }
}

fn budget_pools(budgets: &Value) -> BTreeMap<&str, (String, &Value)> {
    let mut out = BTreeMap::new();
    for pool in budgets["pools"].as_array().into_iter().flatten().filter(|p| p["axes"]["state"] == "measured") {
        let creds: Vec<&str> = pool["credentials"].as_array().into_iter().flatten().filter_map(Value::as_str).collect();
        let label = format!("key {} on {}", creds.join("+"), pool["upstream_model"].as_str().unwrap_or("?"));
        for seat in pool["seats"].as_array().into_iter().flatten().filter_map(Value::as_str) {
            out.insert(seat, (label.clone(), pool));
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn seat<'a>(name: &'a str, cap: Option<i64>, role: Option<&'a str>) -> Seat<'a> {
        // Live seats, so the window splits over them; the teeth that read the split alone set lane_plan.seat_floor_lanes 0
        // (no_floor), so their seats keep no constant lane (seat_floor reads the floor).
        Seat { name, family: Some("codex"), project: Some("p"), role, cap, running: Some(0), ..Default::default() }
    }

    /// `doc` with the constant lane off: the split alone.
    fn no_floor(mut doc: serde_json::Map<String, Value>) -> Settings {
        doc.insert("lane_plan.seat_floor_lanes".into(), json!(0));
        Settings::from_doc(doc)
    }

    #[test]
    fn water_fill_gives_a_capped_seat_its_cap_and_the_rest_to_the_others() {
        let (a, b, c) = (seat("a", Some(1), None), seat("b", None, None), seat("c", Some(9), None));
        let got = water_fill(&[&a, &b, &c], 8, |_| false);
        assert_eq!(got["a"], 1);
        assert_eq!(got["b"] + got["c"], 7);
        assert_eq!((got["b"], got["c"]), (4, 3), "the remainder goes in name order: {got:?}");
        assert_eq!(water_fill(&[&a, &b], 0, |_| false)["b"], 0);
    }

    #[test]
    fn an_owner_burst_only_prioritizes_the_window_remainder_at_decision_time() {
        let now = 1_735_689_600.0;
        let s = no_floor(serde_json::Map::from_iter([("pace.main_burst".into(), json!([
            "a=burst:until=20250101T0001Z", "b=burst:until=20250101T0002Z"
        ]))]));
        let pool = crate::pools::from_room(&json!({"name": "pool", "family": "codex", "scope": "shared", "left_pct": 0}), now).unwrap();
        let mut modes = modes::modes(&[pool], &[], Ok(&BTreeMap::new()), &BTreeMap::new(), &s, now);
        let mut split = |elapsed, lanes, cap| {
            let row = modes.get_mut("codex").unwrap();
            row.at = now + elapsed;
            row.mode = "MIDDLE".into();
            row.basis = "measured over 1 running".into();
            row.window_lanes = Some(lanes);
            let seats = [seat("b", Some(cap), None), seat("a", None, None)];
            let got = seat_caps(&seats, Ok(()), &modes, &Value::Null, &s);
            (got["a"].cap, got["b"].cap)
        };
        assert_eq!(split(0.0, 1, 4), (Some(1), Some(0)), "both active: name order");
        assert_eq!(split(60.0, 1, 4), (Some(0), Some(1)), "only b active");
        assert_eq!(split(60.0, 3, 4), (Some(1), Some(2)), "only the spare lane moves");
        assert_eq!(split(60.0, 3, 1), (Some(2), Some(1)), "b is capped");
        assert_eq!(split(120.0, 1, 4), (Some(1), Some(0)), "both expired: name order");
    }

    #[test]
    fn a_measured_key_precedes_the_window_but_requires_every_running_count() {
        let mut rows = [seat("a", Some(1), None), seat("b", Some(4), None)];
        rows[0].running = Some(1);
        let budgets = json!({"pools": [{"credentials": ["fixture"], "upstream_model": "fixture", "seats": ["a", "b"],
            "axes": {"state": "measured", "minutes": 3, "uncached_input": {"peak_share": 0.5}, "output": {"peak_share": 0.25}}}]});
        let read = |seats: &[Seat<'_>]| seat_caps(seats, Err("no window"), &BTreeMap::new(), &budgets, &Settings::empty());
        // Three spenders at half the limit: floor(3 * 0.85 / 0.5) minus two parents leaves three child lanes.
        let got = read(&rows);
        assert_eq!((got["a"].cap, got["b"].cap), (Some(1), Some(2)));
        rows[0].running = None;
        let unread = read(&rows);
        assert_eq!((unread["a"].cap, unread["b"].cap), (None, None));
        assert!(unread["b"].why.as_deref().unwrap().contains("running unread for a"));
    }

    #[test]
    fn a_family_budget_is_never_the_measured_ceiling_of_an_individual_pool() {
        let now = 1_800_000_000.0;
        let s = Settings::empty();
        let pools = ["a", "b"].map(|name| crate::pools::from_room(&json!({
            "name": name, "family": "codex", "scope": "shared", "left_pct": 0, "capacity_pct": 100,
            "reset_at": now + 3600.0, "drawn_by": [name], "age_s": if name == "a" { 10 } else { 20 }
        }), now).unwrap());
        let roster = ["a", "b"].map(|n| modes::RosterSeat { name: n.into(), family: Some("codex".into()), ..Default::default() });
        let budgets = crate::words::budgets(&["codex=8:split=a/1+b/1:override=owner-1203:valid_until=2099-12-31".into()],
                                           &crate::clock::Clock::utc(now));
        let modes = modes::modes_with_roster(&pools, &[], Some(&roster), Ok(&BTreeMap::new()), &budgets, &s, now);
        let view = &modes["codex"].by_pool["b"];
        assert_eq!((view.mode.as_str(), view.window_lanes, view.lanes), ("EMPTY", Some(1), Some(8)));
        let got = seat_caps(&[seat("a", Some(4), None), seat("b", Some(4), None)], Ok(()), &modes, &Value::Null, &s);
        assert_eq!((got["a"].cap, got["b"].cap), (Some(1), Some(1)));
        assert_eq!(got["b"].measured_at, Some(now - 20.0));
    }

    fn check_unassigned_binding(mixed: bool) {
        let now = 1_735_689_600.0;
        let s = Settings::from_doc(serde_json::Map::from_iter([
            ("capacity.mode_words".into(), json!(["codex=BURN:until=20250101T0100Z"])),
        ]));
        let pools = [("a", 12), ("b", 24)].map(|(name, left)| crate::pools::from_room(&json!({
            "name": name, "family": "codex", "scope": "shared", "left_pct": left, "burn_pct_h": 6,
            "capacity_pct": 100, "drawn_by": [name], "age_s": 10
        }), now).unwrap());
        let mut seats = vec![Seat { running: Some(2), ..seat("z", None, None) }];
        if mixed {
            seats.push(Seat { running: Some(1), ..seat("a", None, None) });
        }
        let roster: Vec<_> = seats.iter().map(|x| modes::RosterSeat {
            name: x.name.into(), family: Some("codex".into()), ..Default::default()
        }).collect();
        let spenders: Vec<_> = seats.iter().map(|x| modes::Spender {
            name: x.name, family: x.family, project: x.project, running: x.running, refused: None
        }).collect();
        let modes = modes::modes_with_roster(&pools, &spenders, Some(&roster), Ok(&BTreeMap::new()), &BTreeMap::new(), &s, now);
        let family = &modes["codex"];
        let view = &family.by_pool["a"];
        assert_eq!(family.pool, "a");
        assert!(view.binds.iter().any(|n| n == "z") && !view.seats.iter().any(|n| n == "z"));
        // 12%/h divided by 6%/h over two or three running lanes. The narrow view omits z's two lanes.
        assert_eq!(family.window_lanes, Some(if mixed { 6 } else { 4 }));
        assert_eq!(view.window_lanes, Some(if mixed { 2 } else { 1 }));
        for _ in 0..2 {
            let got = seat_caps(&seats, Ok(()), &modes, &Value::Null, &s);
            assert_eq!(got["z"].cap, Some(if mixed { 3 } else { 4 }));
            if mixed {
                assert_eq!(got["a"].cap, Some(3));
            }
            seats.reverse(); // the first seat in the water-fill group must not choose its evidence
        }
    }

    #[test]
    fn unassigned_only_keeps_the_family_window() {
        check_unassigned_binding(false);
    }

    #[test]
    fn unassigned_and_assigned_share_one_binding_window_in_either_order() {
        check_unassigned_binding(true);
    }

    #[test]
    fn a_lead_keeps_the_default_floor_only_on_a_stated_positive_window() {
        let now = 1_800_000_000.0;
        let pool = crate::pools::from_room(&json!({"name": "pool", "family": "codex", "scope": "shared", "left_pct": 0}), now).unwrap();
        let mut modes = modes::modes(&[pool], &[], Ok(&BTreeMap::new()), &BTreeMap::new(), &Settings::empty(), now);
        let row = modes.get_mut("codex").unwrap();
        row.mode = "MIDDLE".into();
        row.window_lanes = Some(1);
        row.basis = "measured over 1 running".into();
        let seats = [seat("a", Some(4), None), seat("b", Some(3), Some("lead"))];
        let read = |modes: &BTreeMap<String, Mode>, floor| {
            let s = no_floor(serde_json::Map::from_iter([("capacity.lead_lane_floor".into(), floor)]));
            seat_caps(&seats, Ok(()), modes, &Value::Null, &s)["b"].cap
        };
        assert_eq!(read(&modes, Value::Null), Some(2)); // null restores the shipped floor
        assert_eq!(read(&modes, json!(0)), Some(0));
        assert_eq!(read(&modes, json!(8)), Some(3));
        // The lead floor cannot put a sleeping or parked lead back into the allocation.
        let leads = [seat("a", Some(4), Some("lead")),
                     Seat { running: None, ..seat("b", Some(4), Some("lead")) },
                     Seat { parked: true, ..seat("c", Some(4), Some("lead")) }];
        let got = seat_caps(&leads, Ok(()), &modes, &Value::Null, &Settings::empty());
        assert_eq!([got["a"].cap, got["b"].cap, got["c"].cap], [Some(2), Some(0), Some(0)]);
        modes.get_mut("codex").unwrap().basis = "default rate".into();
        assert_eq!(read(&modes, json!(2)), None);
    }

    #[test]
    fn an_unread_cut_share_uses_the_same_default_as_the_family_budget() {
        let s = Settings::from_doc(serde_json::Map::from_iter([("planpace.headroom_cut_share".into(), Value::Null)]));
        let budgets = json!({"pools": [{"upstream_model": "fixture", "seats": ["a"],
            "axes": {"state": "measured", "minutes": 3, "uncached_input": {"peak_share": 0.1}, "output": {"peak_share": 0.25}}}]});
        let got = seat_caps(&[seat("a", Some(4), None)], Ok(()), &BTreeMap::new(), &budgets, &s);
        assert_eq!(got["a"].cap, Some(2)); // floor(1 * 0.85 / 0.25) minus the parent
        let s = Settings::from_doc(serde_json::Map::from_iter([("planpace.headroom_cut_share".into(), json!(0.5))]));
        let read = |b: &Value| seat_caps(&[seat("a", Some(4), None)], Ok(()), &BTreeMap::new(), b, &s)["a"].cap;
        assert_eq!(read(&budgets), Some(1));
        let mut partial = budgets;
        partial["pools"][0]["axes"]["output"]["peak_share"] = Value::Null;
        assert_eq!(read(&partial), None, "a missing limit is not zero usage or a cap fallback");
    }

    #[test]
    fn an_unread_family_cannot_establish_that_no_pool_meters_a_seat() {
        let a = Seat { family: None, ..seat("a", Some(4), None) };
        let got = seat_caps(&[a], Ok(()), &BTreeMap::new(), &Value::Null, &Settings::empty());
        assert_eq!(got["a"].cap, None, "{:?}", got["a"]);
        assert!(!got["a"].fallback);
        assert!(got["a"].why.as_deref().unwrap().contains("family"));
    }

    #[test]
    fn a_seat_no_pool_meters_reads_its_authorized_cap_and_names_the_missing_meter() {
        let s = Settings::empty();
        let a = seat("a", Some(4), None);
        let got = seat_caps(std::slice::from_ref(&a), Ok(()), &BTreeMap::new(), &Value::Null, &s);
        assert_eq!(got["a"].cap, Some(4));
        assert!(got["a"].fallback);
        assert!(got["a"].why.as_deref().unwrap().contains("missing: a pool meter"), "{:?}", got["a"]);
        assert_eq!(free_of(got["a"].cap, Some(1), None, 2.0), Some(3));
        assert_eq!(over_of(Some(2), Some(5), None, 2.0), Some(3));
        assert_eq!(free_of(None, Some(1), None, 2.0), None);
        // 19 alive of a width of 16, 12 of them parked: 7 work, so 9 lanes are free; the 32 alive at most bound the rest.
        assert_eq!((free_of(Some(16), Some(19), Some(12), 2.0), over_of(Some(16), Some(19), Some(12), 2.0)), (Some(9), Some(0)));
        assert_eq!((free_of(Some(16), Some(30), Some(28), 2.0), over_of(Some(16), Some(19), Some(12), 1.0)), (Some(2), Some(3)));
        let unread = seat_caps(&[a], Err("no record"), &BTreeMap::new(), &Value::Null, &s);
        assert_eq!(unread["a"].cap, None, "an unread pool publication proves no seat unmetered: {:?}", unread["a"]);
        assert!(!unread["a"].fallback);
    }

    #[test]
    fn taken_of_respects_alive_limit_parked_x_one_over_cap_and_edge_cases() {
        // alive_limit binding under parked_x > 1.0: taken + free == effective.
        assert_eq!(taken_of(3, 5, Some(4), 2.0), 2);
        assert_eq!(taken_of(3, 6, Some(5), 2.0), 3);
        assert_eq!(taken_of(16, 30, Some(28), 2.0), 14);
        // Normal working + parked under alive_limit: parked takes no lane.
        assert_eq!(taken_of(4, 4, Some(3), 2.0), 1);
        assert_eq!(taken_of(4, 4, Some(4), 2.0), 0);
        // Rollback switch (parked_x == 1.0, waiting_holds_lane = true): every helper holds a lane even over cap.
        assert_eq!(taken_of(3, 5, Some(2), 1.0), 5);
        assert_eq!(taken_of(3, 2, Some(2), 1.0), 2);
        assert_eq!(taken_of(0, 2, Some(2), 1.0), 2);
        // waiting > running clamps cleanly.
        assert_eq!(taken_of(4, 2, Some(5), 2.0), 0);
        assert_eq!(taken_of(4, 2, Some(5), 1.0), 2);
        // effective == 0: working helpers still take lanes; under parked_x == 1.0 all alive helpers take lanes.
        assert_eq!(taken_of(0, 3, Some(2), 2.0), 1);
        assert_eq!(taken_of(0, 3, Some(3), 2.0), 0);
        assert_eq!(taken_of(0, 3, Some(2), 1.0), 3);
    }
}

#[cfg(test)]
#[path = "ceilings_seat_floor_tests.rs"]
mod seat_floor;
