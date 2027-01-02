use super::board::*;

pub(crate) const HELD_STATUSES: &[&str] = &["open", "in_progress"];

pub(crate) fn open_status(row: &Map<String, Value>) -> bool {
    fleetd_tasks::record::status_word(row).is_some_and(|st| HELD_STATUSES.contains(&st))
}

pub struct Thresholds {
    pub own: Option<i64>,
    pub margin: Option<i64>,
    pub idle: Option<i64>,
    pub need: Option<i64>,
    pub uncapped_width: Option<i64>,
}

const SEAT_OWN_ROWS: i64 = 1;
const OVERLOAD_MARGIN: i64 = 1;
const IDLE_LANES_MIN: i64 = 1;
const NEEDS_WORK_MIN: i64 = 1;

pub fn thresholds(s: &Settings) -> Thresholds {
    let int = |k: &str| s.number(k).filter(|n| n.fract() == 0.0).map(|n| n as i64);
    Thresholds {
        own: Some(SEAT_OWN_ROWS),
        margin: Some(OVERLOAD_MARGIN),
        idle: Some(IDLE_LANES_MIN),
        need: Some(NEEDS_WORK_MIN),
        uncapped_width: int("subagent_cap.declared_uncapped_width"),
    }
}

/// Whether `capacity.burst_seats` (`FAMILY/ROLE` words) names a seat of this family and role: its helper places are a limit it
/// bursts into, never a number it owes. No line then counts them as idle; what its work needs is the seat's own judgment.
pub fn bursts(family: Option<&str>, role: Option<&str>, s: &Settings) -> bool {
    let (Some(family), Some(role)) = (family, role.map(str::trim)) else { return false };
    let family = crate::modes::family_word(family, s);
    ["claude/lead", "claude/expert"].iter().filter_map(|w| w.split_once('/'))
        .any(|(f, r)| crate::modes::family_word(f.trim(), s) == family && r.trim().eq_ignore_ascii_case(role))
}

/// The thresholds of a seat that owes no helper ([`bursts`]): no count of waiting rows makes its free places IDLE LANES.
pub fn burst_thresholds(s: &Settings) -> Thresholds {
    Thresholds { idle: Some(i64::MAX), ..thresholds(s) }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct LoadPosture {
    pub offers: bool,
    pub hand_off: bool,
}

impl LoadPosture {
    /// The posture of a seat whose traits did not resolve: what every seat read before `hand_off` existed.
    pub fn open() -> LoadPosture {
        LoadPosture { offers: true, hand_off: true }
    }
}

impl Default for LoadPosture {
    fn default() -> LoadPosture { LoadPosture::open() }
}

/// The posture one resolved [`fleetd_infra::role_traits::Traits`] gives the board's load words.
pub fn posture_of(t: &fleetd_infra::role_traits::Traits) -> LoadPosture {
    LoadPosture {
        offers: t.on(fleetd_infra::role_traits::OFFERS),
        hand_off: t.on(fleetd_infra::role_traits::HAND_OFF),
    }
}

/// [`posture_of`] over the `seats.role_traits` `rows` for `seat` of recorded `role`.
pub fn load_posture(rows: &[String], seat: &str, role: Option<&str>) -> LoadPosture {
    posture_of(&fleetd_infra::role_traits::Traits::new(rows, seat, role))
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum UsedAs {
    Advisor,
    Builder,
    None,
}

impl UsedAs {
    /// The word the memo and the board's line carry, and the one the landing door reads.
    pub fn word(self) -> &'static str {
        match self {
            UsedAs::Advisor => "advisor",
            UsedAs::Builder => "builder",
            UsedAs::None => "none",
        }
    }
}

/// [`UsedAs`] with the words that decided it. Both ride the memo and the board's line; the door reads the word alone.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Strength {
    pub used_as: UsedAs,
    pub why: String,
}

/// What [`used_as_of`] reads, gathered once by the writer: no setting, file or clock is read inside the function.
#[derive(Clone, Debug, Default)]
pub struct StrengthFacts {
    /// `Inputs::credit_gate` said this seat may start no row: the gate is shut, its pool is walled, empty or reserved,
    /// or its meter did not read. An unread meter is never room.
    pub credit_shut: bool,
    /// Its seat or family is a key of `capacity.api_credit_budgets` whose account is not draining: a dollar balance
    /// stands behind it.
    pub prepaid: bool,
    /// The seat is on "answers only": it may answer asks and has no building places. That is one thing, and having
    /// places another.
    pub answers_only: bool,
    /// Its family and mode stand in the advisory-mode rules (`codex=SIP`): an order keeps it advisory.
    pub advisory_mode: bool,
    /// The seat is on a whole rest (a parked rest, not "answers only").
    pub rested: bool,
    /// `tasks.tier_briefs` words: a family named under `none=` is named for no brief.
    pub tier_briefs: Vec<String>,
}

/// `None` first: a seat whose credit gate is shut, or that is on a whole rest, takes no work and is no reader. Then
/// `Advisor`: a family named under `none=` in `tasks.tier_briefs` AND (prepaid, or on "answers only", or standing
/// advisory by order). Everything else is `Builder`, and an unknown family is `Builder` with why "strength not named",
/// never `Advisor`.
pub fn used_as_of(family: Option<&str>, f: &StrengthFacts) -> Strength {
    if f.credit_shut {
        return Strength { used_as: UsedAs::None, why: "credit shut: the gate says it may start no row".into() };
    }
    if f.rested {
        return Strength { used_as: UsedAs::None, why: "a whole rest".into() };
    }
    let Some(fam) = family.map(str::trim).filter(|f| !f.is_empty() && !f.eq_ignore_ascii_case("unknown")) else {
        return Strength { used_as: UsedAs::Builder, why: "strength not named".into() };
    };
    let named_for_no_brief = fleetd_tasks::brief::policy_for_family(Some(fam), &f.tier_briefs) == fleetd_tasks::brief::Policy::None;
    if named_for_no_brief && (f.prepaid || f.answers_only || f.advisory_mode) {
        let why = if f.prepaid {
            "prepaid credit, named for no brief".to_owned()
        } else if f.answers_only {
            "answers only, named for no brief".to_owned()
        } else {
            "advisory by order, named for no brief".to_owned()
        };
        return Strength { used_as: UsedAs::Advisor, why };
    }
    Strength { used_as: UsedAs::Builder, why: format!("strength {fam}: builds") }
}

pub fn load_verdict(running: Option<i64>, available: Option<i64>, held: Option<i64>, th: &Thresholds, uncapped: bool,
                    effective: Option<i64>, posture: LoadPosture) -> (String, String, Option<i64>) {
    load_verdict_ready(running, available, held, th, uncapped, effective, None, posture, false, HeldCounts::default())
}
struct RowLoad {
    running: i64,
    available: i64,
    held: i64,
    own: i64,
    idle: i64,
    need: i64,
    can_run: i64,
    /// The waiting rows that could start now, and the rest of those nobody works; None where the startable rows were not
    /// counted.
    could: Option<i64>,
    rest: i64,
    handoff: i64,
    inferred_width: Option<i64>,
}

/// The held rows that wait and could start now: nobody of the seat's works them, and the startable rows cap them. The
/// one count of the board's load word and of the lane-capacity sample.
pub(crate) fn could_start(ready: i64, held: i64, own: i64, running: i64) -> i64 {
    ready.min(held - own - running).max(0)
}

fn row_load(running: Option<i64>, available: Option<i64>, held: Option<i64>, ready: ReadyRows, th: &Thresholds,
            uncapped: bool) -> Result<RowLoad, String> {
    let inferred_width = th.uncapped_width.filter(|w| uncapped && available.is_none() && *w > 0);
    let available = available.or_else(|| Some((inferred_width? - running?).max(0)));
    let (Some(running), Some(available), Some(held), Some(own), Some(margin), Some(idle), Some(need)) =
        (running, available, held, th.own, th.margin, th.idle, th.need)
    else {
        let missing: Vec<&str> = [("running", running.is_none()), ("AVAILABLE", available.is_none()), ("held rows", held.is_none())]
            .iter().filter(|(_, m)| *m).map(|(n, _)| *n).collect();
        return Err(if missing.is_empty() { "load thresholds".to_owned() } else { missing.join(", ") });
    };
    let can_run = running + available + own;
    let could = ready.map(|r| could_start(r, held, own, running));
    let rest = ready.map_or(0, |r| (held - running - r.max(0)).max(0));
    let handoff = match could {
        Some(could) => (could - available - margin).max(0),
        None => Some(held.saturating_sub(can_run)).filter(|excess| *excess > margin).map_or(0, |excess| excess.max(0)),
    };
    Ok(RowLoad { running, available, held, own, idle, need, can_run, could, rest, handoff, inferred_width })
}

/// Rows to hand off, even when a start recommendation takes the headline: the startable ones past the free places and the margin, or raw custody where `ready` is uncounted.
pub(crate) fn handoff_rows(running: Option<i64>, available: Option<i64>, held: Option<i64>, ready: ReadyRows, th: &Thresholds,
                           uncapped: bool, posture: LoadPosture) -> i64 {
    if !posture.hand_off {
        return 0;
    }
    row_load(running, available, held, ready, th, uncapped).map_or(0, |load| load.handoff)
}

/// [`load_verdict`] capped by what the seat can start: a waiting row that is BLOCKED, another project's, or waiting on a close is no reason to start a helper.
#[allow(clippy::too_many_arguments)] // the raw counts, the caps and the seat's load posture
pub(crate) fn load_verdict_ready(running: Option<i64>, available: Option<i64>, held: Option<i64>, th: &Thresholds, uncapped: bool,
                          effective: Option<i64>, ready: ReadyRows, posture: LoadPosture,
                          starter_unread: bool, held_why: HeldCounts) -> (String, String, Option<i64>) {
    let RowLoad { running, available, held, own, idle, need, can_run, could, rest, handoff, inferred_width } =
        match row_load(running, available, held, ready, th, uncapped) {
            Ok(load) => load,
            Err(names) => return ("UNKNOWN".into(), format!("{names} unread"), None),
        };
    let basis = inferred_width.map(|w| format!(" (uncapped, judged at subagent_cap.declared_uncapped_width {w})")).unwrap_or_default();
    let (room, waiting) = (can_run - held, held - own - running);
    let more = (posture.offers && room >= need).then_some(room);
    let s = |n: i64| if n == 1 { "" } else { "s" };
    // What may be started: never more than the free lanes, the waiting rows, or the ready rows (when counted). The
    // waiting count stays raw in its words; only the start offer is capped, and the cap says why.
    let startable = ready.map(|r| r.max(0).min(available).min(waiting.max(0)));
    // Both numbers, where the startable rows were counted: what could start, and what only waits.
    let counted = could
        .map(|c| format!("holds {held} tasks: {running} at work, {c} could start now with {available} place{} free",
                         s(available)));
    let others = match rest {
        0 => String::new(),
        n => format!(" (the other {n} wait{} for a date, an event or another task)", if n == 1 { "s" } else { "" }),
    };
    let uncounted = " (startable tasks were not counted)";
    if available > 0 && waiting >= idle {
        let tail = if handoff > 0 && posture.hand_off {
            match could {
                Some(could) => format!("; {could} could start now; hand off {handoff}"),
                None => format!("; hand off {handoff}{uncounted}"),
            }
        } else if more.is_some() { format!("; room for {room} more rows") } else { String::new() };
        let rows = if waiting != 1 { "rows wait" } else { "row waits" };
        match startable {
            Some(0) => return ("OK".into(), format!("0 could start now with {available} subagent{} free, nothing to start by hand; {waiting} held {rows}: {}; nothing is blocked{basis}{tail}",
                                                  s(available), held_why.said()), None),
            Some(n) => {
                let raw = if tail.contains("could start now") { String::new() } else { format!("{waiting} held {rows} with ") };
                let capped = if n < available.min(waiting.max(0)) { format!(" (capped by {n} startable rows)") } else { String::new() };
                return ("IDLE LANES".into(), format!("{raw}{available} subagent{} free; start {n}{capped}{tail}{basis}", s(available)), more);
            }
            None if starter_unread => return ("OK".into(), format!("{waiting} held {rows} with {available} subagent{} free; could not count what may start; fleet starts them by itself{tail}{basis}",
                                                          s(available)), None),
            None => return ("IDLE LANES".into(), format!("{waiting} held {rows} with {available} subagent{} free; start {}{tail}{basis}", s(available),
                                                         available.min(waiting)), more),
        }
    }
    if handoff > 0 {
        let (held_said, unsaid) = match &counted {
            Some(said) => (said.clone(), ""),
            None => (format!("holds {held} rows, runs at most {can_run}"), uncounted),
        };
        let said = if posture.hand_off {
            format!("{held_said}; hand off {handoff}{others}{unsaid}{basis}")
        } else {
            format!("{held_said}; its rows wait, or its own helpers take them{others}{unsaid}{basis}")
        };
        return ("OVERLOADED".into(), said, None);
    }
    if let Some(said) = counted.filter(|_| room < 0) {
        return ("OK".into(), format!("{said}; nothing to hand off{others}{basis}"), None);
    }
    // Own rows cover work already held, not fresh demand at a zero ceiling. AVAILABLE
    // alone cannot distinguish a full seat from one still draining a now-zero allocation.
    if effective == Some(0) {
        return ("OK".into(), format!("holds {held}; measured ceiling 0, no more work"), None);
    }
    if (available > 0 || held < own) && more.is_some() {
        return ("NEEDS WORK".into(), format!("holds {held} of {} it could run; give it {room} more{basis}", held + room), Some(room));
    }
    if !posture.offers && (available > 0 || held < own) {
        return ("OK".into(), format!("holds {held} of {} it could run; it takes no offers — fleet asks it for nothing{basis}", held + room), None);
    }
    if available == 0 {
        return ("OK".into(), format!("lanes full; holds {held}, runs at most {can_run}{basis}"), None);
    }
    ("OK".into(), format!("holds {held}, runs at most {can_run}{basis}"), None)
}

/// What a seat hears in place of a free-lane verdict while its helpers mostly wait for a machine: at least
/// `capacity.finish_first_waiting` of them and that share of all. Its next piece of work is to end those waits; another helper
/// would add one. None: under the line, or no count of them.
pub fn finish_first(running: Option<i64>, waiting: Option<i64>, _s: &Settings) -> Option<String> {
    const FINISH_FIRST_WAITING: f64 = 3.0;
    const FINISH_FIRST_SHARE: f64 = 0.5;
    let (running, waiting) = (running?, waiting?);
    (waiting as f64 >= FINISH_FIRST_WAITING && waiting as f64 >= FINISH_FIRST_SHARE * running as f64).then(|| format!(
        "{waiting} of {running} helpers only wait for a machine: FINISH FIRST. Give their job ids to one helper that keeps them all \
         and end the rest; new work comes after that"
    ))
}
