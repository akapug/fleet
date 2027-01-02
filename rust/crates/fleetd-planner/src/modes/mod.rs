//! A mode is a hard reserve (RESERVED), a standing override word (`capacity.mode_words`), UNKNOWN (the pool did not read),
//! EMPTY (its meter reads nothing left), or the first `capacity.mode_table` row one of whose conditions holds. Its lanes
//! are the family's lane budget where a `subagent_cap.family_lanes` word governs it, else the window count the mode's pace
//! allows where admission uses it. Two holds keep a mode from flapping: a reading that fails keeps the last known mode for
//! `capacity.mode.unknown_hold_s`, and a new mode waits `capacity.mode.min_hold_s` after the last edge unless the room
//! moved more than `capacity.mode.min_hold_escape_pct`.


pub(super) use crate::pools::Pool;
pub(super) use crate::settings::Settings;
pub(super) use crate::words::{Budget, State};
pub(super) use serde_json::{json, Map, Value};
pub(super) use std::collections::{BTreeMap, BTreeSet};
pub(super) use fleetd_infra::json::truthy;


pub(super) const HOUR: f64 = 3600.0;

pub(crate) const LOUD: [&str; 3] = ["WALLED", "EMPTY", "RESERVED"];


pub use fleetd_infra::time::span_hours as hours;

/// Main-seat burn window (seconds): shortest measured fold pace window judged for main-seat pacing.
pub(crate) const MAIN_PACE_WINDOW_S: f64 = 7200.0;

pub(super) const MAIN_OVER_RATIO: f64 = 1.25;

pub(super) const MAIN_MIN_REST_S: f64 = 900.0;

pub(super) const MIN_WINDOW_H: f64 = 0.5;

pub(crate) const DEFAULT_BURN_PCT_PER_LANE_H: f64 = 0.4;


/// One family's mode, as the spawn line and the board read it.
#[derive(Clone, Debug, PartialEq)]
pub struct Mode {
    pub family: String,
    pub pool: String,
    /// Account meters that share one overspend judgement, including an unread week.
    pub weekly_group: Option<String>,
    pub unspent: Vec<String>,
    pub mode: String,
    pub why: String,
    pub auto: bool,
    pub lanes: Option<i64>,
    pub lanes_why: String,
    pub used: Option<i64>,
    pub members: Vec<String>,
    pub project: Option<String>,
    pub not_projects: Vec<String>,
    pub held: bool,
    pub pending: Option<String>,
    /// When the mode began (the ledger's `since`, else now) and when it was judged.
    pub since: f64,
    pub at: f64,
    /// The binding pool's room as read, the promised resets and aged base-load draw the conditions judged beside it.
    pub read_pct: Option<f64>,
    pub promised_pct: f64,
    pub promised_notes: Vec<String>,
    /// Every debit the conditions judged the pool under (the base load's aged draw, a usage multiplier's planned drop), and
    /// what each was (`Seen::drawn_why`).
    pub aged_drawn_pct: f64,
    pub aged_drawn_why: Option<String>,
    pub events: Vec<(String, String)>,
    pub applied: Map<String, Value>,
    /// Snapshot of the binding pool's sensor state (`sense_state`).
    pub state: Value,
    pub lead_model: Option<String>,
    pub until: Option<f64>,
    pub pools: Vec<String>,
    pub states: Map<String, Value>,
    pub basis: String,
    pub pace: Option<f64>,
    pub window_lanes: Option<i64>,
    pub per_lane: Option<f64>,
    /// A free meter's measured share of the last hour ([`free_meter_share`]): what a free limit really gives, in minutes of
    /// work, beside the place count. None on a paid pool, or when the wall record did not read.
    pub free_share: Option<FreeShare>,
    pub reading: Option<f64>,
    pub source: Option<String>,
    pub read_at: Option<f64>,
    pub burn_pct_h: Option<f64>,
    pub capacity_pct: Option<f64>,
    pub dry_at: Option<f64>,
    pub dry_known: bool,
    pub reset_at: Option<f64>,
    pub by_pool: BTreeMap<String, PoolView>,
    /// The family roster's seats whose own record names no family, so no meter of a several-pool family is proven theirs:
    /// listed as UNKNOWN on their own line ([`Mode::pool_lines`]), never on a meter and never bound by the binding pool's
    /// verdict. Empty whenever `by_pool` is.
    pub unproven: Vec<String>,
    /// Each judged pool's main-seat pace (`MainPace`): what the switch pass rests a lone main seat on.
    pub paces: Vec<MainPace>,
    /// Set on the row one seat reads (`seat_mode_row`): the pool view it was taken from, so the family's split clause never
    /// speaks for a pool's own view.
    pub pool_view: Option<String>,
    /// When the reading first said `pending` (the dwell's clock, capacity.mode_min_dwell_s), and when `lanes` last moved
    /// (the lane step's clock, `LANE_STEP_MAX`): both ride the ledger row, so a restart and every reader hold the
    /// same clocks.
    pub pending_since: Option<f64>,
    pub lanes_since: Option<f64>,
    /// Which way the readings ask the lanes to move (1 up, -1 down) and since when: a step waits for a second reading at
    /// least a dwell after the first one asking the same way. On the ledger row like the two clocks above.
    pub lanes_asking: Option<i64>,
    pub lanes_asking_since: Option<f64>,
    /// What the binding pool's dated walk strands at its soonest refill: (points of the pool, when, whose refill). The
    /// other end from `dry_at`: a pool paced too slow wastes this at that refill, as one paced too fast walls; near that
    /// refill it lifts the lanes toward spending it (`refill_waste`).
    pub waste: Option<(f64, f64, String)>,
    /// What the pool's accounts lost held against what we ran on them (`crate::looptest`); None with the setting off.
    pub loop_test: Option<crate::looptest::LoopTest>,
}


#[derive(Clone, Debug, PartialEq, Default)]
pub struct PoolView {
    pub pool: String,
    pub mode: String,
    pub why: String,
    pub lanes: Option<i64>,
    pub lanes_why: String,
    pub used: Option<i64>,
    pub window_lanes: Option<i64>,
    /// Evidence for the board's ceiling, independent of any family budget overriding `lanes`.
    pub window_basis: String,
    pub read_at: Option<f64>,
    /// The seats proven to draw this pool alone.
    pub seats: Vec<String>,
    pub binds: Vec<String>,
    /// The pool's `capacity.pool_accounts` account, None when unnamed.
    pub account: Option<String>,
    /// The meter this pool is on an account split by model (`free` or `paid`, the meter catalog's pool word), None
    /// when the pool names none: the family line's `meters:` clause says it in place of the pool's name.
    pub meter: Option<String>,
    pub read_pct: Option<f64>,
    pub burn_pct_h: Option<f64>,
    pub capacity_pct: Option<f64>,
    pub dry_at: Option<f64>,
    pub dry_known: bool,
    pub reset_at: Option<f64>,
}


impl PoolView {
    fn to_json(&self) -> Value {
        json!({"pool": self.pool, "mode": self.mode, "why": self.why, "lanes": self.lanes, "lanes_why": self.lanes_why,
               "window_lanes": self.window_lanes, "seats": self.seats, "binds": self.binds, "account": self.account, "meter": self.meter,
               "read_pct": self.read_pct, "burn_pct_h": self.burn_pct_h, "capacity_pct": self.capacity_pct,
               "dry_at": self.dry_at, "dry_known": self.dry_known, "reset_at": self.reset_at})
    }
}


#[derive(Clone, Debug, PartialEq, Default)]
pub struct MainPace {
    pub pool: String,
    /// The pool's account (`pool_account`), None when unnamed.
    pub account: Option<String>,
    /// All configured account names grouped into this login pool (e.g. `["acct1", "acct2"]` when deduped).
    pub members: Vec<String>,
    /// The pool's own mode as judged on its own reading.
    pub mode: String,
    /// The working seats proven to draw this pool, and the working seats whose draw cannot be told (UNKNOWN).
    pub seats: Vec<String>,
    pub unknown: Vec<String>,
    /// The pool's burn over its shortest measured fold pace window of at least `MAIN_PACE_WINDOW_S`: (window, %/h, s).
    pub burn: Option<(String, f64, f64)>,
    /// The pool's pace over the long window (its shortest measured fold pace of at least `pace.main_stop_window_s`), the only
    /// figure a full stop rests on: (window, %/h, s). None when not measured or only a floor.
    pub day: Option<(String, f64, f64)>,
    /// The room drawable now (its own and its sibling accounts' immediate room, plus credit).
    pub room_pct: Option<f64>,
    /// Cumulative use across the pool and its distinct sibling logins at `now` (one login counted once).
    pub used_pct: Option<f64>,
    /// Cumulative even-pace use expected at `now` across the same distinct logins (`sum(cap * (1 - reset_h / window_h))`).
    pub even_used_pct: Option<f64>,
    /// The next refill of any account of the family: (at, whose).
    pub refill: Option<(f64, String)>,
    /// Why the burn or the refill did not read.
    pub why: Option<String>,
    /// The child lanes each proven seat runs now (its slots memo), where the count read. The pace cuts from a seat's
    /// authorized lanes; this stands in for a seat with no cap, and proves when a cut would lower nothing (`verdict`).
    pub running: BTreeMap<String, i64>,
    /// Whether the pool's own forecast read (a future horizon): a pool whose forecast is unread has no SIP to read, so the
    /// measured pace decides alone (a meter-read account's pool, crate::agymeter).
    pub forecast_known: bool,
    /// Each working seat's share of the pool's draw, as the switch pass read it from its family's per-seat record
    /// (crate::autoswitch::pace `draw_shares`); empty, or naming not every seat of `seats`, splits the burn evenly (`split`).
    pub shares: BTreeMap<String, f64>,
    /// The seats of this pool the pace itself put to rest, and those back from such a rest for less than the burn's window,
    /// as the switch pass reads them (crate::autoswitch::pace `paced_rests`): they share the target with the working seats.
    /// A seat down for another reason (a wall, a person's rest, gone) is never here.
    pub paced: BTreeMap<String, PacedRest>,
}


/// A pace rest as the switch pass recorded it.
#[derive(Clone, Debug, PartialEq, Default)]
pub struct PacedRest {
    /// The seat's own burn it was rested for, %/h.
    pub burn: f64,
    /// When the rest began, and when it ends or ended.
    pub at: f64,
    pub until: f64,
}


/// What `MainPace::verdict` says of one seat.
#[derive(Clone, Debug, PartialEq)]
pub enum Verdict {
    /// Rest the seat until `until` (epoch), saying why with the numbers.
    Rest { until: f64, why: String },
    /// Cut the seat's child lanes to `lanes` and let it work: the burn is past the pace, but it reaches the refill at the
    /// floor lanes, or the pool's long window bears no full stop out (`MainPace::stop`), so a rest is not owed (see
    /// `MainPace::verdict`).
    Trim { lanes: i64, why: String },
    /// The seat may work on, and why.
    Within(String),
    /// Nothing is proven: no rest is written and none is lifted on it.
    Unknown(String),
}


/// A seat's standing owner burst word (`pace.main_burst` `seat=burst:until=YYYYMMDDTHHMMZ[:because=WORDS]`): (until,
/// because) while it stands; a malformed or past word allows nothing.
pub fn main_burst(seat: &str, s: &Settings, now: f64) -> Option<(f64, Option<String>)> {
    s.words("pace.main_burst").iter().find_map(|word| {
        let (head, rest) = word.split_once('=')?;
        let mut parts = rest.split(':');
        if head.trim() != seat || !parts.next().unwrap_or_default().trim().eq_ignore_ascii_case("burst") {
            return None;
        }
        let clauses: BTreeMap<&str, &str> = parts.filter_map(|p| p.split_once('=')).collect();
        let until = clauses.get("until").and_then(|u| minute_epoch(u)).filter(|u| *u > now)?;
        Some((until, clauses.get("because").map(|b| b.replace('_', " ")).filter(|b| !b.is_empty())))
    })
}


impl MainPace {
    /// The pace that reaches the next refill: the room drawable now spread over the hours to it, or None.
    pub fn target(&self, now: f64) -> Option<f64> {
        let (room, (at, _)) = (self.room_pct?, self.refill.as_ref()?);
        (*at > now).then(|| room.max(0.0) / ((at - now) / HOUR))
    }

    /// Each sharer's draw of the pool's burn `b` (every working seat, and every seat of `paced`, whose burn before its rest
    /// is in the same window): `b` times its share (`shares`, scaled to sum to one) when every working seat's share reads and
    /// they sum above zero, else `b` split evenly, a paced seat for the part of the window it did not sleep; and how it was
    /// split.
    fn draws(&self, b: f64, now: f64) -> (Vec<(&str, f64)>, &'static str) {
        let resting = self.paced.keys().filter(|x| !self.seats.contains(x));
        let names: Vec<&str> = self.seats.iter().chain(resting).map(String::as_str).collect();
        let awake: Vec<f64> = names.iter().map(|x| self.awake(x, now)).collect();
        let read: Option<Vec<f64>> = names.iter().zip(&awake).map(|(x, awake)| match self.shares.get(*x) {
            _ if *awake <= 0.0 => Some(0.0),
            Some(v) => Some(*v).filter(|v| v.is_finite() && *v >= 0.0),
            None => self.paced.contains_key(*x).then_some(0.0),
        }).collect();
        let (weights, how) = match read.filter(|w| !self.shares.is_empty() && w.iter().sum::<f64>() > 0.0) {
            Some(w) => (w, "by each seat's own measured draw"),
            None if awake.iter().sum::<f64>() > 0.0 => (awake, "evenly, no per-seat draw read for every seat"),
            None => (vec![1.0; names.len()], "evenly, no per-seat draw read for every seat"),
        };
        let total: f64 = weights.iter().sum();
        (names.into_iter().zip(weights.into_iter().map(|w| w / total * b)).collect(), how)
    }

    /// The part of the burn's window a seat was not in its pace rest (1 with no pace rest in it).
    fn awake(&self, seat: &str, now: f64) -> f64 {
        let (Some(r), Some((_, _, w))) = (self.paced.get(seat), &self.burn) else { return 1.0 };
        let slept = r.until.min(now) - r.at.max(now - w);
        if *w > 0.0 { 1.0 - (slept / w).clamp(0.0, 1.0) } else { 1.0 }
    }

    /// What another sharer will ask of the target: a working seat what it draws (`drawn`); a seat back from its pace rest at
    /// least the burn it was rested for; one still resting that burn over the part of the time to the refill it will be
    /// awake, so a seat that rests to the refill asks nothing and leaves its part to the others.
    fn asks(&self, seat: &str, drawn: f64, now: f64) -> f64 {
        match (self.paced.get(seat), &self.refill) {
            (None, _) => drawn,
            (Some(r), Some((at, _))) if r.until > now && *at > now => r.burn * ((at - r.until) / (at - now)).clamp(0.0, 1.0),
            (Some(r), _) => r.burn.max(drawn),
        }
    }

    /// The part of the `target` pace offered to `seat`, which draws `own`, max-min fair among the pool's sharers (`draws`), and
    /// how many they are with it: in rising order of what each asks (`asks`), each is offered the target left over the sharers
    /// left; one asking less than its offer keeps only what it asks and leaves the rest to the heavier ones.
    fn offer(&self, seat: &str, own: f64, target: f64, b: f64, now: f64) -> (f64, usize) {
        let mut asks: Vec<(&str, f64)> = self.draws(b, now).0.into_iter().filter(|(x, _)| *x != seat)
            .map(|(x, d)| (x, self.asks(x, d, now))).chain([(seat, own)]).collect();
        asks.sort_by(|x, y| x.1.total_cmp(&y.1).then(x.0.cmp(y.0)));
        let (n, mut left) = (asks.len(), target);
        for (i, (name, d)) in asks.into_iter().enumerate() {
            let fair = left / (n - i) as f64;
            if name == seat {
                return (fair, n);
            }
            left -= d.min(fair);
        }
        (target, n)
    }

    /// The seat's part of the pool's burn `b` and of the `target` pace, and the words saying how. A seat alone on the pool
    /// (or one no longer among its seats) has the whole of both. Several sharers split the target max-min fair (`offer`). So a
    /// light seat is never braked for a heavy one's burn, and what it leaves unspent goes to the seats that would spend it,
    /// never stranded at the refill. A seat resting for pace keeps its part: its silence pays back what it overspent, and is
    /// not room for the seats still working.
    fn split(&self, seat: &str, b: f64, target: f64, now: f64) -> (f64, f64, String) {
        let (draws, how) = self.draws(b, now);
        let Some(d) = draws.iter().find(|(x, _)| *x == seat).map(|(_, d)| *d).filter(|_| draws.len() > 1 && self.seats.iter().any(|x| x == seat)) else {
            return (b, target, String::new());
        };
        let (fair, n) = self.offer(seat, d, target, b, now);
        let resting = match self.paced.iter().filter(|(x, r)| *x != seat && r.until > now).count() {
            0 => String::new(),
            k => format!(", {k} of them resting for pace"),
        };
        (d, fair, format!(" share (of the pool's {target:.2}%/h, split max-min fair over {n} seats drawing {b:.2}%/h{resting}, \
split {how})"))
    }

    /// The seat's part of the pool's burn as `split` reads it now, None when the burn did not read.
    pub fn seat_burn(&self, seat: &str, now: f64) -> Option<f64> {
        let (_, b, _) = self.burn.as_ref()?;
        Some(self.draws(*b, now).0.into_iter().find(|(x, _)| *x == seat).map_or(*b, |(_, d)| d))
    }

    /// The part of the target pace a seat resting on the burn `own` is offered now (`offer`), judged as if it returned; with
    /// the pool's burn unread, an even part of the sharers with it.
    fn seat_target(&self, seat: &str, own: f64, now: f64) -> Option<f64> {
        let target = self.target(now)?;
        Some(match &self.burn {
            Some((_, b, _)) => self.offer(seat, own, target, *b, now).0,
            None => target / (self.draws(0.0, now).0.iter().filter(|(x, _)| *x != seat).count() + 1) as f64,
        })
    }

    /// The rest the burn `b` over `window_s` is owed against `target`: the hours it takes the overspend at the target pace
    /// to pay back, within `MAIN_MIN_REST_S`..`pace.main_max_rest_s`, never past the refill.
    fn rest_s(&self, b: f64, window_s: f64, target: f64, _s: &Settings, now: f64) -> f64 {
        let (low, high) = (MAIN_MIN_REST_S, 10_800.0);
        let owed = if target > 0.0 { (b - target).max(0.0) * window_s / target } else { high };
        let to_refill = self.refill.as_ref().map_or(f64::INFINITY, |(at, _)| at - now);
        owed.clamp(low.min(high), high).min(to_refill.max(0.0))
    }

    fn stop(&self, _s: &Settings, now: f64) -> Result<(), String> {
        if LOUD.contains(&self.mode.as_str()) {
            return Ok(());
        }
        let ratio = 1.5_f64;
        let hours_long = 86_400.0 / HOUR;
        let (Some((window, d, _)), Some(target)) = (&self.day, self.target(now)) else {
            return Err(format!("{}'s pace over {} is not measured, or is only a floor", self.pool, hours(hours_long)));
        };
        if *d > target * ratio {
            return Ok(());
        }
        Err(format!("{}'s own pace over {window} is {d:.2}%/h, not past {ratio}x the {target:.2}%/h that reaches the refill", self.pool))
    }

    /// The verdict for `seat` at `now`: see the type's doc. `authorized` is the seat's lanes as authorized with no pace
    /// cut applied (its own word or its share, read unbound by the caller), or None when they did not read. Past
    /// `MAIN_OVER_RATIO` times the target, the first answer is a lane cut, not a rest: the burn `b` was drawn at about
    /// the authorized width `W`, so the lanes that draw the `target` rate are `floor(W * target / b)`. A cut of at
    /// least the floor `F` (`SEAT_FLOOR_LANES`) is the answer (`Trim`); the seat is rested (`rest_s`) when even the
    /// floor walls before the refill, the cut being under `F`, or when the child lanes it runs (`running`) are already
    /// at or under the cut, so the cut lowers nothing: its burn is its main session's. Judged from `W` and never from
    /// the cut in force, so the same burn judged twice cuts to the same count. The assumption: the seat ran about `W`
    /// lanes in the window (a seat running fewer is cut less than its burn asks, and judged again after the window).
    /// Lanes that did not read prove nothing: UNKNOWN, never a rest. A seat that shares its pool with other working
    /// seats is judged the same way on its part of the burn and of the target (`split`). A switch that is off, an owner
    /// burst word, another mode, or a reading that does not prove the burn or the refill never rests it.
    pub fn verdict(&self, seat: &str, s: &Settings, now: f64, authorized: Option<i64>) -> Verdict {
        if !s.flag("pace.main_rest_enabled") {
            return Verdict::Within("main-seat pacing is off (pace.main_rest_enabled)".into());
        }
        if let Some((until, because)) = main_burst(seat, s, now) {
            return Verdict::Within(format!("the owner allows {seat} a burst until {} (pace.main_burst{})", stamp(until),
                                           because.map_or_else(String::new, |b| format!(": {b}"))));
        }
        if self.mode != "SIP" && self.forecast_known {
            return Verdict::Within(format!("{} reads {}, not SIP", self.pool, self.mode));
        }
        if !self.unknown.is_empty() {
            return Verdict::Unknown(format!("working seats whose pool cannot be told ({}): whose burn it is is UNKNOWN", self.unknown.join(", ")));
        }
        match self.seats.as_slice() {
            [one] if one == seat => {}
            [] => return Verdict::Unknown(format!("no working seat is proven to draw {}", self.pool)),
            many if many.iter().any(|x| x == seat) => {}
            _ => return Verdict::Unknown(format!("{seat} is not proven to draw {}", self.pool)),
        }
        let why = self.why.clone().unwrap_or_else(|| "no reading".into());
        let Some((window, b, window_s)) = self.burn.clone() else { return Verdict::Unknown(format!("its burn did not read ({why})")) };
        let (Some(used), Some(even_used)) = (self.used_pct, self.even_used_pct) else {
            return Verdict::Unknown(format!("cumulative even-pace position did not read ({why})"));
        };
        if used <= even_used {
            return Verdict::Within(format!(
                "{seat} is behind the even-pace line on {} ({used:.1}% used vs {even_used:.1}% elapsed): no pace rest despite {window} burn ({b:.2}%/h)",
                self.pool
            ));
        }
        let (Some(target), Some((at, who))) = (self.target(now), self.refill.as_ref()) else {
            return Verdict::Unknown(format!("the next refill or the room did not read ({why})"));
        };
        let (b, target, split) = self.split(seat, b, target, now);
        let ratio = MAIN_OVER_RATIO;
        let room = self.room_pct.unwrap_or_default();
        let reach = format!("{target:.2}%/h{split} reaches {who}'s refill at {} (in {}) from {}% left", stamp(*at), hours((at - now) / HOUR), pct0(room));
        if b <= target * ratio {
            return Verdict::Within(format!("{seat} burns {b:.2}%/h over {window} on {}: within {ratio}x the {reach}", self.pool));
        }
        let Some(lanes) = authorized else {
            return Verdict::Unknown(format!("{seat} burns {b:.2}%/h, past {ratio}x the {reach}, but its authorized lanes did not read: no cut and no rest"));
        };
        let floor = crate::ceilings::seat_floor_lanes(s);
        let cut = (lanes as f64 * target / b).floor() as i64;
        let idle = self.running.get(seat).copied().filter(|r| cut >= floor && *r <= cut.min(lanes));
        if cut >= floor && idle.is_none() {
            let cut = cut.min(lanes);
            return Verdict::Trim { lanes: cut, why: format!(
                "main seat {seat} burns {b:.2}%/h over {window} on {} at {lanes} authorized lanes, past {ratio}x the {reach}: its lanes are cut to {cut} \
(the {target:.2}%/h target over the burn, at the {floor}-lane floor or above)", self.pool) };
        }
        if let Err(held) = self.stop(s, now) {
            let n = floor.min(lanes);
            return Verdict::Trim { lanes: n, why: format!(
                "main seat {seat} burns {b:.2}%/h over {window} on {} at {lanes} authorized lanes, past {ratio}x the {reach}, but {held}: \
no full stop, it works on, steadily, with {n} place{} (pace.main_stop_window_s, pace.main_stop_ratio)",
                self.pool, if n == 1 { "" } else { "s" }) };
        }
        let until = now + self.rest_s(b, window_s, target, s, now);
        let mode = if self.mode == "SIP" { "in SIP".to_owned() } else { format!("(its forecast unread, mode {})", self.mode) };
        let main = idle.map_or_else(String::new, |r| format!(", and the {r} child lane{} it runs {} at or under a cut to {}, so a cut lowers \
nothing: the burn is its main session's", if r == 1 { "" } else { "s" }, if r == 1 { "is" } else { "are" }, cut.min(lanes)));
        Verdict::Rest { until, why: format!("main seat {seat} burns {b:.2}%/h over {window} on {} {mode}, past {ratio}x the {reach}{main}: \
until {} it has no lanes and answers asks only: a row put to it that names a commit or asks a question is typed into its pane within minutes (the owner lifts it per seat with pace.main_burst)", self.pool, stamp(until)) }
    }

    /// Why a standing pace rest or lane cut ends whatever the burn: an owner burst word, the switch turned off, or the pool
    /// now behind its even-pace line.
    pub fn released(&self, seat: &str, s: &Settings, now: f64) -> Option<String> {
        if let Some((until, _)) = main_burst(seat, s, now) {
            return Some(format!("the owner allows {seat} a burst until {} (pace.main_burst)", stamp(until)));
        }
        if !s.flag("pace.main_rest_enabled") {
            return Some("main-seat pacing is off (pace.main_rest_enabled)".into());
        }
        if let (Some(used), Some(even_used)) = (self.used_pct, self.even_used_pct) {
            if used <= even_used {
                return Some(format!("{} is now behind the even-pace line ({used:.1}% used vs {even_used:.1}% elapsed)", self.pool));
            }
        }
        None
    }

    /// Why a pace rest written at `at` on burn `b` over `window_s` may end now, or None: an owner burst word, a long window
    /// that bears no full stop out (`stop`, on a pass that read the pool's burn), or a target
    /// that moved (an account refilled, room arrived) so that the rest the same burn is owed has already run. A resting
    /// seat's own burn is never the reason (it reads zero while it rests).
    pub fn lift(&self, seat: &str, at: f64, b: f64, window_s: f64, s: &Settings, now: f64) -> Option<String> {
        if let Some(why) = self.released(seat, s, now) {
            return Some(why);
        }
        if self.burn.is_some() && self.unknown.is_empty() && self.target(now).is_some() {
            if let Err(held) = self.stop(s, now) {
                return Some(format!("no full stop is owed: {held}"));
            }
        }
        let target = self.seat_target(seat, b, now)?;
        let whole = self.target(now).filter(|w| *w > target).map_or_else(String::new, |w| format!(" (its part of the pool's {w:.2}%/h)"));
        let ratio = MAIN_OVER_RATIO;
        let owed = if b <= target * ratio { 0.0 } else { self.rest_s(b, window_s, target, s, now) };
        (at + owed <= now).then(|| format!("{target:.2}%/h{whole} now reaches {}'s refill: the {b:.2}%/h it burned is paid back",
                                           self.refill.as_ref().map_or("the next", |r| r.1.as_str())))
    }

    fn to_json(&self) -> Value {
        json!({"pool": self.pool, "account": self.account, "members": self.members, "mode": self.mode, "seats": self.seats, "unknown": self.unknown,
               "burn": self.burn.as_ref().map(|(w, b, sec)| json!({"window": w, "pct_per_h": b, "seconds": sec})),
               "day": self.day.as_ref().map(|(w, b, sec)| json!({"window": w, "pct_per_h": b, "seconds": sec})),
               "running": self.running, "room_pct": self.room_pct, "used_pct": self.used_pct, "even_used_pct": self.even_used_pct,
               "refill": self.refill.as_ref().map(|(at, who)| json!({"at": at, "who": who})),
               "why": self.why})
    }
}


pub fn seat_mode_row<'a>(row: &'a Mode, seat: Option<&str>) -> std::borrow::Cow<'a, Mode> {
    use std::borrow::Cow;
    let Some(seat) = seat.filter(|s| !s.is_empty()) else { return Cow::Borrowed(row) };
    for (name, view) in &row.by_pool {
        if view.seats.iter().any(|s| s == seat) {
            if *name == row.pool && view.mode == row.mode {
                return Cow::Borrowed(row);
            }
            return Cow::Owned(Mode {
                pool: name.clone(), mode: view.mode.clone(), lanes: view.lanes, lanes_why: view.lanes_why.clone(),
                read_pct: view.read_pct, burn_pct_h: view.burn_pct_h, capacity_pct: view.capacity_pct,
                dry_at: view.dry_at, dry_known: view.dry_known, reset_at: view.reset_at,
                pool_view: Some(name.clone()), held: false, pending: None,
                why: format!("{} (the pool this seat draws; the family's line: {} {} on {})", view.why, row.family, row.mode, row.pool),
                ..row.clone()
            });
        }
    }
    Cow::Borrowed(row)
}


impl Mode {
    pub fn line(&self) -> String {
        let lanes = self.lanes.map_or_else(|| "UNKNOWN".to_owned(), |n| n.to_string());
        let stated = if self.lanes_why.is_empty() { String::new() } else { format!(" ({})", self.lanes_why) };
        let used = self.used.map_or_else(|| "?".to_owned(), |n| n.to_string());
        let last = self.events.last().map_or("none", |e| e.0.as_str());
        let mut room = String::new();
        if self.promised_pct != 0.0 || !self.promised_notes.is_empty() || self.aged_drawn_pct != 0.0 || self.aged_drawn_why.is_some() {
            let read = self.read_pct.map_or_else(|| "UNKNOWN".to_owned(), |r| format!("{}%", pct0(r)));
            let mut parts = vec![format!("{read} read")];
            if self.aged_drawn_pct != 0.0 || self.aged_drawn_why.is_some() {
                parts.push(format!("- {}", self.aged_drawn_why.as_deref().unwrap_or("None")));
            }
            parts.extend(self.promised_notes.iter().map(|n| format!("+ {n}")));
            let left = self.read_pct.map_or_else(|| "UNKNOWN".to_owned(),
                                                 |r| format!("{}%", pct0((r - self.aged_drawn_pct + self.promised_pct).max(0.0))));
            room = format!("  room {left} ({})", parts.join(" "));
        }
        let lead = self.lead_model.as_deref().map_or_else(String::new, |m| format!("  lead model {m}"));
        let free = self.free_share.as_ref().map_or_else(String::new, FreeShare::said);
        format!("  mode {:<10} {:<7} {} since {}{}  why: {}{room}{}  lanes {lanes}/{used}{stated}{lead}{free}  last: {last}{}",
                self.family, self.mode, if self.auto { "auto" } else { "override" }, stamp(self.since), self.meters_clause(),
                self.why, self.ends(), self.split_clause())
    }

    /// The family's meters side by side on its own line, when its pools are judged apart (`by_pool`): one account with
    /// two meters reads `meters: paid WALLED until <reset> | free MIDDLE 100% left`, never the walled one's verdict for
    /// the whole account. Each meter says its catalog pool word (`meter`), else its pool's name. '' for one pool.
    pub fn meters_clause(&self) -> String {
        if self.by_pool.len() < 2 {
            return String::new();
        }
        let said: Vec<String> = self.by_pool.values().map(|v| {
            let label = v.meter.as_deref().unwrap_or(&v.pool);
            let state = match (v.mode.as_str(), v.reset_at) {
                ("WALLED" | "EMPTY", Some(at)) => format!(" until {}", stamp(at)),
                _ => v.read_pct.map_or_else(|| " room UNKNOWN".to_owned(), |l| format!(" {}% left", pct0(l.max(0.0) + 0.0))),
            };
            format!("{label} {}{state}", v.mode)
        }).collect();
        format!("  meters: {}", said.join(" | "))
    }

    /// Every line the family prints: its own line, then one per meter of a several-pool family ([`Mode::pool_lines`]). The
    /// board and `fleet creds` both render this, so a meter shown on one shows on the other.
    pub fn lines(&self) -> Vec<String> {
        std::iter::once(self.line()).chain(self.pool_lines()).chain(self.loop_line()).collect()
    }

    /// The loop test's line where its verdict holds the family's size, or would: silent on a closed loop, and on a family
    /// with no size to hold.
    fn loop_line(&self) -> Option<String> {
        let t = self.loop_test.as_ref().filter(|t| t.verdict != "closed")?;
        (self.lanes.is_some() && self.mode != "UNKNOWN" && !LOUD.contains(&self.mode.as_str()))
            .then(|| format!("    loop {} {}", self.family, t.said()))
    }

    /// One line per meter of a several-pool family (`by_pool`), each with its own verdict, lanes and the seats proven to
    /// draw it: one account with two meters (Devin's paid week and its free limit) reads as two verdicts, never one fold.
    /// The seats whose record names no family (`unproven`) follow on one line of their own, UNKNOWN. Empty for one pool,
    /// the switch off, or an unread roster.
    pub fn pool_lines(&self) -> Vec<String> {
        if self.by_pool.len() < 2 {
            return Vec::new();
        }
        let mut out: Vec<String> = self.by_pool.values().map(|v| {
            let lanes = v.lanes.map_or_else(|| "UNKNOWN".to_owned(), |n| n.to_string());
            let seats = if v.seats.is_empty() { "none proven to draw it".to_owned() } else { v.seats.join(", ") };
            format!("    mode {} [{}] {}  why: {}  lanes {lanes}  seats: {seats}", self.family, v.pool, v.mode, v.why)
        }).collect();
        if !self.unproven.is_empty() {
            out.push(format!("    mode {} meter UNKNOWN for {}: no family on its record, so no meter is proven its own",
                             self.family, self.unproven.join(", ")));
        }
        out
    }

    /// Both ends of the pace, side by side, when the binding pool walks a dated refill: the wall (where its room runs dry
    /// at its pace) and the waste (what the soonest refill strands). '' when the walk strands nothing it can date.
    pub fn ends(&self) -> String {
        let Some((pct, at, who)) = &self.waste else { return String::new() };
        let wall = match (self.dry_known, self.dry_at) {
            (false, _) => "wall UNKNOWN".to_owned(),
            (true, Some(d)) if d > self.at => format!("wall: dry in {}", hours((d - self.at) / HOUR)),
            (true, _) => "wall: none before the walk's last refill".to_owned(),
        };
        format!("  ends: {wall}; waste: {}% at {who}'s refill in {}", pct0(*pct), hours(((at - self.at) / HOUR).max(0.0)))
    }

    pub fn split_clause(&self) -> String {
        if self.pool_view.is_some() {
            return String::new();
        }
        let Some(view) = self.by_pool.get(&self.pool) else { return String::new() };
        let others: BTreeSet<&str> = self.by_pool.iter().filter(|(n, _)| **n != self.pool)
            .flat_map(|(_, v)| v.seats.iter().map(String::as_str)).collect();
        if view.binds.is_empty() || others.is_empty() {
            return String::new();
        }
        let left = view.read_pct.map_or_else(|| "UNKNOWN".to_owned(), |l| format!("{}%", pct0(l)));
        let lanes = self.lanes.map_or_else(|| "lanes UNKNOWN".to_owned(), |n| format!("lanes {n}"));
        let (place, inner) = match &view.account {
            Some(a) => (format!("account {a}"), format!("{} {}", self.pool, self.mode)),
            None => (format!("pool {}", self.pool), self.mode.clone()),
        };
        format!("; the seats on {place} ({inner}, {left} left) only: {lanes} for {}", view.binds.join(", "))
    }

    pub fn to_json(&self) -> Value {
        let mut row = json!({"family": self.family, "pool": self.pool, "unspent": self.unspent, "mode": self.mode, "why": self.why,
               "auto": self.auto, "lanes": self.lanes, "lanes_why": self.lanes_why, "used": self.used,
               "members": self.members, "project": self.project, "not_projects": self.not_projects,
               "held": self.held.then_some(true), "pending_mode": self.pending, "since": self.since, "at": self.at,
               "read_pct": self.read_pct, "promised_pct": self.promised_pct, "promised_notes": self.promised_notes,
               "aged_drawn_pct": self.aged_drawn_pct, "aged_drawn_why": self.aged_drawn_why, "lead_model": self.lead_model,
               "events": self.events.iter().map(|(k, w)| json!({"kind": k, "why": w})).collect::<Vec<_>>(),
               "loop_test": self.loop_test,
               "by_pool": self.by_pool.iter().map(|(n, v)| (n.clone(), v.to_json())).collect::<Map<String, Value>>(),
               "free_share": self.free_share.as_ref().map(|f| json!({"worked_min": f.worked_min, "win_s": f.win_s, "walls": f.walls, "walls_at": f.walls_at})),
               "unproven": self.unproven,
               "main_pace": self.paces.iter().map(MainPace::to_json).collect::<Vec<_>>(), "pool_view": self.pool_view,
               "pending_since": self.pending_since, "lanes_since": self.lanes_since,
               "lanes_asking": self.lanes_asking, "lanes_asking_since": self.lanes_asking_since,
               "waste": self.waste.as_ref().map(|(pct, at, who)| json!({"pct": pct, "at": at, "who": who}))});
        if self.family == "antigravity" {
            row["pace_pct_h"] = json!(self.pace);
            row["burn_pct_h"] = json!(self.burn_pct_h);
            row["capacity_pct"] = json!(self.capacity_pct);
        }
        row
    }
}


pub fn modes(root: &std::path::Path, pools: &[Pool], seats: &[Spender], prev: Result<&BTreeMap<String, Value>, &str>,
             budgets: &BTreeMap<String, Budget>, s: &Settings, now: f64) -> BTreeMap<String, Mode> {
    modes_with_roster(root, pools, seats, None, prev, budgets, s, now)
}


#[allow(clippy::too_many_arguments)]
pub fn modes_with_roster(root: &std::path::Path, pools: &[Pool], seats: &[Spender], roster: Option<&[RosterSeat]>,
                         prev: Result<&BTreeMap<String, Value>, &str>, budgets: &BTreeMap<String, Budget>,
                         s: &Settings, now: f64) -> BTreeMap<String, Mode> {
    modes_with_lanes(root, pools, seats, roster, prev, budgets, None, s, now)
}


#[allow(clippy::too_many_arguments)]
pub(crate) fn modes_with_lanes(root: &std::path::Path, pools: &[Pool], seats: &[Spender], roster: Option<&[RosterSeat]>,
                               prev: Result<&BTreeMap<String, Value>, &str>, budgets: &BTreeMap<String, Budget>,
                               lane_samples: Option<&crate::reading::FamilyLaneSamples>,
                               s: &Settings, now: f64) -> BTreeMap<String, Mode> {
    EVALUATIONS.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let next = thread_evaluations() + 1;
    THREAD_EVALUATIONS.with(|n| n.set(next));
    judge_with_lanes(root, pools, seats, roster, prev, budgets, lane_samples, s, now, None)
}


/// The measured room baseline held at the last mode edge (`hold_room`), or `None` when absent or synthetic.
/// Legacy ledger rows written on `UNKNOWN` defaulted an absent room to `0.0`; rejecting any `hold_room` on `UNKNOWN`
/// prevents a fictional `0% -> X%` numeric escape on recovery after reload.
pub(crate) fn edge_hold_room(row: &Value) -> Option<f64> {
    if row["mode"].as_str() == Some("UNKNOWN") {
        return None;
    }
    row["hold_room"].as_f64()
}


#[cfg(test)]
#[allow(clippy::too_many_arguments)]
fn judge(root: &std::path::Path, pools: &[Pool], seats: &[Spender], roster: Option<&[RosterSeat]>,
         prev: Result<&BTreeMap<String, Value>, &str>, budgets: &BTreeMap<String, Budget>,
         s: &Settings, now: f64, unread: Option<&mut BTreeMap<String, f64>>) -> BTreeMap<String, Mode> {
    judge_with_lanes(root, pools, seats, roster, prev, budgets, None, s, now, unread)
}


pub fn clause(modes: &BTreeMap<String, Mode>, family: &str, project: Option<&str>, seat: Option<&str>, s: &Settings) -> Option<String> {
    let want = family_word(family, s);
    let rows = table(s);
    let who = seat;
    let seat = Spender { name: "", family: Some(&want), project, running: None, refused: None };
    modes.iter().find_map(|(fam, row)| {
        let row = seat_mode_row(row, who);
        let loud = LOUD.contains(&row.mode.as_str()) || row_of(&rows, &row.mode).is_some_and(|r| !r.quiet);
        let base = fam.split('@').next().unwrap_or(fam);
        (loud && spends(&seat, base, &row.members, row.project.as_deref(), &row.not_projects, s)).then(|| {
            let lanes = row.lanes.map_or_else(String::new, |n| format!(" {n} lanes"));
            format!("{want} {}{lanes} ({})", row.mode, row.why)
        })
    })
}


/// The mode rows of the pools `seat` of the family `want` ([`family_word`]) draws, each as that seat reads it.
fn drawn<'m>(modes: &'m BTreeMap<String, Mode>, want: &str, project: Option<&str>, seat: &str, s: &Settings) -> Vec<std::borrow::Cow<'m, Mode>> {
    let spender = Spender { name: "", family: Some(want), project, running: None, refused: None };
    modes.iter().map(|(fam, row)| (fam, seat_mode_row(row, Some(seat))))
        .filter(|(fam, row)| spends(&spender, fam.split('@').next().unwrap_or(fam), &row.members, row.project.as_deref(), &row.not_projects, s))
        .map(|(_, row)| row).collect()
}


/// The most constrained mode row among the pools `seat` of `family` draws, or None when no mode row reads its family.
pub fn seat_mode_drawn<'m>(modes: &'m BTreeMap<String, Mode>, family: &str, project: Option<&str>, seat: &str, s: &Settings) -> Option<std::borrow::Cow<'m, Mode>> {
    let table = table(s);
    let rank = |row: &Mode| match row.mode.as_str() {
        m if LOUD.contains(&m) => 0,
        "UNKNOWN" => 1,
        m if row_of(&table, m).is_some_and(|r| r.share < 1.0 || r.pace == "zero") => 2,
        _ => 3,
    };
    drawn(modes, &family_word(family, s), project, seat, s).into_iter().min_by_key(|row| rank(row))
}


/// The mode `seat` runs in now, the most constrained of the pools it draws, and why the pool is out of quota when that mode is one that spends nothing (WALLED, EMPTY, RESERVED).
pub fn seat_mode(modes: &BTreeMap<String, Mode>, family: &str, project: Option<&str>, seat: &str, s: &Settings) -> Option<(String, Option<String>)> {
    let row = seat_mode_drawn(modes, family, project, seat, s)?;
    let spent = LOUD.contains(&row.mode.as_str()).then(|| format!("{} is {} ({})", row.family, row.mode, row.why));
    Some((row.mode.clone(), spent))
}


/// Why `seat`'s family has no quota for work nobody asked for: the pool it draws is WALLED, EMPTY or RESERVED, or in a table
/// mode that runs under break-even (the shipped `sip`: `share` under 1, or `pace=zero`). None: a mode that spends to the
/// reset, or no mode row at all (no meter reads the family, so nothing paid is drawn). Err: its mode reads UNKNOWN. The
/// answer is the mode row itself: a routine review pick says its mode alone ("SIP").
pub fn rationed(modes: &BTreeMap<String, Mode>, family: &str, project: Option<&str>, seat: &str, s: &Settings) -> Result<Option<Mode>, String> {
    let want = family_word(family, s);
    let rows = table(s);
    let mut unread = None;
    for row in drawn(modes, &want, project, seat, s) {
        if LOUD.contains(&row.mode.as_str()) || row_of(&rows, &row.mode).is_some_and(|r| r.share < 1.0 || r.pace == "zero") {
            return Ok(Some(row.into_owned()));
        }
        if row.mode == "UNKNOWN" {
            unread = Some(format!("{want}'s mode is UNKNOWN ({})", row.why));
        }
    }
    unread.map_or(Ok(None), Err)
}


#[allow(clippy::too_many_arguments)]
pub fn family_budget(family: &str, project: Option<&str>, seat_name: Option<&str>, in_budget: impl Fn(&Budget) -> bool,
                     budgets: &BTreeMap<String, Budget>, modes: &BTreeMap<String, Mode>, s: &Settings) -> (Option<i64>, String) {
    let (n, why, _) = family_width(family, project, seat_name, in_budget, budgets, modes, s);
    (n, why)
}


#[allow(clippy::too_many_arguments)]
pub fn family_width(family: &str, project: Option<&str>, seat_name: Option<&str>, in_budget: impl Fn(&Budget) -> bool,
                    budgets: &BTreeMap<String, Budget>, modes: &BTreeMap<String, Mode>, s: &Settings)
                    -> (Option<i64>, String, Option<String>) {
    let want = family_word(family, s);
    for (name, b) in budgets {
        if let (State::Active, Some(n)) = (b.state, b.budget) {
            if in_budget(b) || family_word(name, s) == want {
                return (Some(n as i64), format!("family budget {name}={n} in subagent_cap.family_lanes"), None);
            }
        }
    }
    let seat = Spender { name: "", family: Some(&want), project, running: None, refused: None };
    for (fam, row) in modes {
        let row = seat_mode_row(row, seat_name);
        if spends(&seat, fam.split('@').next().unwrap_or(fam), &row.members, row.project.as_deref(), &row.not_projects, s) {
            let over = spend_override(fam, &row);
            return match row.lanes {
                None => (None, format!("mode {fam} {} states no lane count ({})", row.mode, row.lanes_why), over),
                Some(n) => (Some(n), format!("mode {fam} {}: {n} child lanes for the family ({})", row.mode, row.lanes_why), over),
            };
        }
    }
    (None, format!("no family budget names the seat and no pool of {want} read"), None)
}


pub fn spend_override(fam: &str, row: &Mode) -> Option<String> {
    let until = row.until.filter(|u| !row.auto && *u > row.at)?;
    if !matches!(row.mode.as_str(), "BURN" | "RUNAHEAD") {
        return None;
    }
    let pace = match (row.dry_known, row.dry_at) {
        (true, Some(d)) if d > row.at && d < until => return None,
        (true, _) => "its pace reads no dry time before then",
        (false, _) => "its dry time UNKNOWN, so no meter says dry",
    };
    Some(format!("{fam} {} override until {}, {pace}", row.mode, stamp(until)))
}


#[cfg(test)]
#[path = "reserve_at_walk_end_tests.rs"]
mod reserve_at_walk_end;


#[cfg(test)]
#[path = "land_at_reset_tests.rs"]
mod land_at_reset;


#[cfg(test)]
#[path = "usage_multiplier_tests.rs"]
mod usage_multiplier;


#[cfg(test)]
#[path = "lapse_join_tests.rs"]
mod lapse_join;




#[cfg(test)]
mod reserve_unread_holds_tests;



#[cfg(test)]
mod floor_holds_tests;


/// The first look after it, with no word standing, read SIP off the burn of the week before.
#[cfg(test)]
mod refill_tests;


/// The lanes a free meter offers move with its walls: one lane back at each wall of the last hour, one lane back for each
/// full hour a wall let go (`free_lanes_step`). RED BEFORE: the offered count came from the mode judge (window_lanes / pace
/// cuts) and the wall record was read for the minutes only.
#[cfg(test)]
mod free_lanes_tests;


/// The pace answers a burn past its ratio with a lane cut first, and rests only when the wall lands before the refill even
/// at the floor lanes (`MainPace::verdict`).
#[cfg(test)]
mod pace_trim_tests;


/// The width a family's spawn reads (`family_width`): a spend override in force names itself beside the mode's
/// paced lanes, so a reader states over-width and never holds on it while the pace meter does not say dry. RED
/// BEFORE: the reading carried only the pace's number.
#[cfg(test)]
mod spend_override_width_tests;

pub use crate::modes_agy::AGY_UNBOUND_WHY;
pub use crate::modes_agy::agy_pool;
pub use crate::modes_agy::agy_seat_bound_pool;
pub use crate::modes_agy::agy_pool_takeability_ok;
pub(super) use crate::modes_agy::pace_window;
pub(super) use crate::modes_agy::measured;
pub(super) use crate::modes_agy::spent_pools;
pub(super) use crate::modes_agy::UNSPENT_WHY;
pub(super) use crate::modes_agy::unbound_said;

pub(super) use crate::modes_burn::sibling_accounts;
pub(super) use crate::modes_burn::weekly_marginal_burn;
pub(super) use crate::modes_burn::marginal_burn;
pub(super) use crate::modes_burn::family_lane_series;
pub(super) use crate::modes_burn::lane_burn;
pub(super) use crate::modes_burn::window_avg_lanes;

pub use crate::modes_free::FREE_METER;
pub(super) use crate::modes_free::FREE_WALL_WINDOW_S;
pub(super) use crate::modes_free::FREE_WORKED_WINDOW_S;
pub use crate::modes_free::FreeShare;
pub use crate::modes_free::free_meter_share;
pub use crate::modes_free::free_lanes_step;
pub(super) use crate::modes_free::fold_matches_weekly_meter;

pub(crate) use crate::modes_judge::MODE_SHORT_WALL_H;
pub(crate) use crate::modes_judge::MODE_MIN_DWELL_S;
pub(crate) use crate::modes_judge::LANE_STEP_MAX;
pub(crate) use crate::modes_judge::REFILL_WASTE_PCT;
pub(crate) use crate::modes_judge::REFILL_WASTE_WITHIN_H;
#[cfg(test)]
pub(super) use crate::modes_judge::MODE_UNKNOWN_HOLD_S;
#[cfg(test)]
pub(super) use crate::modes_judge::MODE_FLOOR_HOLD_S;
pub(crate) use crate::modes_judge::stamp;
pub(super) use crate::modes_judge::pct0;
#[cfg(test)]
pub(super) use crate::modes_judge::Ctx;
pub(crate) use crate::modes_judge::minute_epoch;
pub use crate::modes_judge::sense_with_prev;
pub use crate::modes_judge::counted;
pub use crate::modes_judge::sense;
pub use crate::modes_judge::has_multi_pool;
pub(crate) use crate::modes_judge::judge_with_lanes;

pub(super) use crate::modes_members::PROMISE_UNMATCHED;
pub(super) use crate::modes_members::PROMISE_UNSIZED;
pub use crate::modes_members::owes_promise_event;
pub(super) use crate::modes_members::pool_member;
pub(super) use crate::modes_members::PastRefill;
pub(super) use crate::modes_members::member_meters;
pub(super) use crate::modes_members::past_refill;
pub(super) use crate::modes_members::WEEK_S;
pub(super) use crate::modes_members::member_refill;
pub(super) use crate::modes_members::WEEKLY_RESET_POINTS;
pub(super) use crate::modes_members::LAPSE_COND;
pub(super) use crate::modes_members::Lapse;
pub(crate) use crate::modes_members::reset_declarations;
pub(super) use crate::modes_members::member_key;
pub(super) use crate::modes_members::Share;
pub(super) use crate::modes_members::member_share;
pub(super) use crate::modes_members::earned_resets;
pub(super) use crate::modes_members::aged_draw;
pub(super) use crate::modes_members::num;

pub(super) use crate::modes_multiplier::USAGE_MULTIPLIER_LEAD_H;
pub(crate) use crate::modes_multiplier::usage_multipliers;
pub(crate) use crate::modes_multiplier::multiplier_ends;

pub(super) use crate::modes_sense::walled_count;
pub use crate::modes_sense::sense_state;
pub use crate::modes_sense::carried_state;
pub(super) use crate::modes_sense::reset_moves;
pub(super) use crate::modes_sense::refilled_members;

pub use crate::modes_spend::Spender;
pub use crate::modes_spend::RosterSeat;
pub(crate) use crate::modes_spend::spends_parts;
pub(super) use crate::modes_spend::spends;
pub(super) use crate::modes_spend::EVALUATIONS;
pub(super) use crate::modes_spend::THREAD_EVALUATIONS;
pub use crate::modes_spend::thread_evaluations;
pub(crate) use crate::modes_spend::pool_accounts;
pub(super) use crate::modes_spend::pool_account;
pub(crate) use crate::modes_spend::draws;

pub use crate::modes_table::PLAN_KEY;
pub use crate::modes_table::plan_lanes;
pub use crate::modes_table::Row;
pub use crate::modes_table::table;
#[cfg(test)]
pub(crate) use crate::modes_table::parse_table;
pub(crate) use crate::modes_table::row_of;
pub use crate::modes_table::family_word;
pub use crate::modes_table::hard_reserve;
pub use crate::modes_table::land_margin;

pub(crate) use crate::modes_weekly::weekly_budget;
pub(super) use crate::modes_weekly::five_hour_note;
pub(super) use crate::modes_weekly::next_refill;
pub use crate::modes_weekly::soonest_waste;
pub(super) use crate::modes_weekly::cumulative_even_pace;


