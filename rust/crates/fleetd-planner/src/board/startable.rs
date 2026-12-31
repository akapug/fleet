use super::board::*;

/// The held rows `seat` could start now, over the open rows the board already read: owned, in the seat's project, in a ready status (`"open"`), with no open close proposal waiting on the lead and nothing `row_reason` names (another's claim, a dispatch, a lane, a blocker).
#[cfg(test)]
pub(super) fn startable_rows(rows: &[Value], seat: &str, seat_project: &str, resolver: &mut ProjectResolver<'_>, ready_statuses: &[String], finished: &fleetd_tasks::finished::Finished) -> i64 {
    startable_rows_for(rows, seat, seat_project, None, None, resolver, ready_statuses, &[], &Settings::empty(), 0.0, finished).0
}

#[allow(clippy::too_many_arguments)]
pub(super) fn startable_rows_for(
    rows: &[Value],
    seat: &str,
    seat_project: &str,
    seat_family: Option<&str>,
    seat_record: Option<&Value>,
    resolver: &mut ProjectResolver<'_>,
    ready_statuses: &[String],
    lenders: &[String],
    s: &Settings,
    now: f64,
    finished: &fleetd_tasks::finished::Finished,
) -> (i64, i64, i64) {
    let mask = startable_mask(rows, seat, seat_project, seat_family, seat_record, resolver, ready_statuses, lenders, s, now, finished);
    let (mut ready, mut free, mut held) = (0, 0, 0);
    for (row, (begin, _)) in rows.iter().zip(mask) {
        ready += i64::from(begin != Begin::No);
        free += i64::from(begin == Begin::Free);
        if row["owner"].as_str() == Some(seat) && !row.as_object().is_some_and(|m| finished.row(m)) {
            held += 1;
        }
    }
    (ready, free, held)
}

pub(crate) struct StartablePass<'a> {
    resolver: ProjectResolver<'a>,
    finished: fleetd_tasks::finished::Finished,
}

impl<'a> StartablePass<'a> {
    pub(crate) fn new(root: &'a std::path::Path, finished: fleetd_tasks::finished::Finished) -> Self {
        Self { resolver: ProjectResolver::new(root), finished }
    }

    pub(crate) fn resolve(&mut self, label: &str) -> Option<String> {
        self.resolver.resolve(label)
    }

    pub(crate) fn canonical(&mut self, label: &str) -> String {
        self.resolver.canonical(label)
    }

    pub(crate) fn seat_aliases(&mut self) -> Arc<BTreeMap<String, String>> {
        self.resolver.seat_aliases()
    }

    /// What `seat` of `seat_family` may do with `row` now, in its own project: the one answer the board's count, lane-fill and
    /// the hand line read (no row clone).
    pub(crate) fn may_begin(&mut self, row: &Map<String, Value>, seat: &str, seat_project: &str, seat_family: Option<&str>,
                            s: &Settings, now: f64) -> Begin {
        if !owns_ready(row, seat, &width_ready_statuses()) || self.resolver.canonical(project_label(row)) != seat_project {
            return Begin::No;
        }
        clear_to_begin(row, seat, seat_project, seat_family, &mut self.resolver, &self.finished, s, now).0
    }

    /// Whether a live lane claim or a living helper of any seat is on `row`.
    pub(crate) fn carried(&mut self, row: &Map<String, Value>, now: f64) -> bool {
        self.resolver.carried(row, now)
    }

    pub(crate) fn is_finished_map(&self, row: &Map<String, Value>) -> bool {
        self.finished.row(row)
    }
}

/// Which of `rows` the starter (lane-fill) may begin for `seat`, in their order, over the held reading's project, memos and settings.
pub fn startable(held: &crate::resident::Held, root: &std::path::Path, seat: &str, rows: &[Value], finished: &fleetd_tasks::finished::Finished, own_helpers: bool) -> Result<Vec<bool>, String> {
    let settings = held.inputs.settings.as_ref().map_err(|why| format!("settings unread: {why}"))?;
    let register = held.inputs.register.as_ref().map_err(|why| format!("the register did not read: {why}"))?;
    let own = register.get(seat).ok_or_else(|| format!("the register names no {seat}"))?;
    let memos: Vec<&reading::Memo> = held.room.memos.as_ref().map_or_else(|_| Vec::new(), |m| m.iter().collect());
    let mut resolver = ProjectResolver::new(root);
    resolver.brief_cache.seed_families(
        register.iter().filter_map(|(name, s)| s.family.as_deref().ok().map(|f| (name.as_str(), f))),
    );
    resolver.brief_cache.seed_families(
        memos.iter().filter_map(|m| m.family.as_deref().map(|f| (m.name.as_str(), f))),
    );
    let project = resolver.place(own, &memos);
    let memo_fam = memos.iter().find(|m| m.name.eq_ignore_ascii_case(seat)).and_then(|m| m.family.as_deref());
    let family = memo_fam.or_else(|| own.family.as_deref().ok());
    let lenders = crate::lend::move_seats(root, None, Some(register), settings, finished.now(), false).0;
    let mask = startable_mask(rows, seat, &project, family, own.record.as_ref(), &mut resolver, &width_ready_statuses(), &lenders, settings, finished.now(), finished);
    Ok(mask.into_iter().map(|(b, _)| b == Begin::Free || (own_helpers && b != Begin::No)).collect())
}

pub(super) fn width_ready_statuses() -> Vec<String> {
    vec!["open".to_owned()]
}

fn owns_ready(row: &Map<String, Value>, seat: &str, ready_statuses: &[String]) -> bool {
    row.get("owner").and_then(Value::as_str).is_some_and(|o| o.eq_ignore_ascii_case(seat))
        && fleetd_tasks::record::work_status(row).is_some_and(|st| ready_statuses.iter().any(|w| w == st))
}

/// Whether a row may be begun. The starter begins every row but `No`, and a load or a hand-off is judged on the same
/// rows; only a `Free` one is said to stand beside a free place, or handed to another agent.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Begin {
    No,
    Free,
    InHand,
    Look,
}

/// Seconds after its owner's last comment that a row stays in hand.
const IN_HAND_S: f64 = 7200.0;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Held {
    /// Landed: its work is on main and only the live version or the lead's close is left ([`Finished`](fleetd_tasks::finished::Finished)).
    OnMain,
    /// A date still ahead: the row states what it waits for until a due (or recheck) in the future
    /// ([`waits_until_ahead`](fleetd_tasks::resident::offer::waits_until_ahead)).
    Date,
    NoBrief,
    /// Anything else holds it: a claim, a dispatch, a lane, a BLOCKED, a stand-down, another project's.
    Other,
}

/// The counts of [`Held`] over the rows `seat` holds and which do not start.
#[derive(Clone, Copy, Debug, Default)]
pub(crate) struct HeldCounts {
    pub(crate) on_main: i64,
    pub(crate) date: i64,
    pub(crate) no_brief: i64,
}

impl HeldCounts {
    pub(crate) fn add(&mut self, held: Held) {
        match held {
            Held::OnMain => self.on_main += 1,
            Held::Date => self.date += 1,
            Held::NoBrief => self.no_brief += 1,
            Held::Other => {}
        }
    }
    pub(crate) fn said(&self) -> String {
        let part = |n: i64, words: &str| if n == 0 { String::new() } else { format!("{n} {words}; ") };
        let mut out = part(self.on_main, "landed and wait for the live version or a close")
            + &part(self.date, "have a date")
            + &part(self.no_brief, "have no brief the starter can read");
        if out.is_empty() { out = "the other held tasks hold them; ".to_owned(); }
        out.push_str("none of them is free to begin");
        out
    }
}

#[allow(clippy::too_many_arguments)]
fn clear_to_begin(row: &Map<String, Value>, seat: &str, seat_project: &str, seat_family: Option<&str>,
                  resolver: &mut ProjectResolver<'_>, finished: &fleetd_tasks::finished::Finished, s: &Settings, now: f64) -> (Begin, Option<Held>) {
    let seat_aliases = resolver.seat_aliases();
    // The same short circuit as the `clear` it answers: the first hold that fires names the class, and no reader runs twice.
    // A date is asked before the hold judge, because [`Finished::held`] and [`Holds::reason`] both answer it through the
    // offer judge and would name it "other" rather than the class the sentence counts.
    let held = if finished.row(row) {
        Some(Held::OnMain)
    } else if fleetd_tasks::resident::offer::wait_end(row, now).is_some() {
        Some(Held::Date)
    } else if finished.held(row)
        || crate::width::Holds::new(resolver.root, seat_project, seat_aliases, s, now).reason("", row, seat).is_some() {
        Some(Held::Other)
    } else if brief_blocks(row, seat_family, s, now, resolver, finished) {
        Some(Held::NoBrief)
    } else {
        None
    };
    let clear = held.is_none();
    let said_lately = || row.get("comments").and_then(Value::as_array).into_iter().flatten().any(|c| {
        c.get("by").and_then(Value::as_str).is_some_and(|by| by.eq_ignore_ascii_case(seat))
            && c.get("at").and_then(Value::as_f64).is_some_and(|at| now - at < IN_HAND_S)
    });
    let begin = if !clear {
        Begin::No
    } else if said_lately() || resolver.carried(row, now) {
        Begin::InHand
    } else if fleetd_tasks::resident::liveseen::awaits_look(row, now) {
        Begin::Look
    } else {
        Begin::Free
    };
    (begin, held)
}

fn brief_blocks(row: &Map<String, Value>, seat_family: Option<&str>, s: &Settings, now: f64, resolver: &mut ProjectResolver<'_>,
                finished: &fleetd_tasks::finished::Finished) -> bool {
    if row.get("kind").and_then(Value::as_str).is_some_and(|k| !k.is_empty() && k != "task") {
        return false;
    }
    let tier_words = s.words(fleetd_tasks::brief::TIER_BRIEFS_KEY);
    if fleetd_tasks::brief::policy_for_family(seat_family, &tier_words) != fleetd_tasks::brief::Policy::Brief {
        return false;
    }
    let grace_h = fleetd_tasks::brief::DEFAULT_GRACE_H;
    fleetd_tasks::brief::gate_row_cached(resolver.root, row, seat_family, &tier_words, grace_h, now, finished, &mut resolver.brief_cache)
        .1
        .blocks_start()
}

#[allow(clippy::too_many_arguments)]
pub(super) fn startable_mask(
    rows: &[Value],
    seat: &str,
    seat_project: &str,
    seat_family: Option<&str>,
    seat_record: Option<&Value>,
    resolver: &mut ProjectResolver<'_>,
    ready_statuses: &[String],
    lenders: &[String],
    s: &Settings,
    now: f64,
    finished: &fleetd_tasks::finished::Finished,
) -> Vec<(Begin, Option<Held>)> {
    let lend_rules = crate::lend::parse_rules(resolver.root, s);
    rows.iter()
        .map(|r| {
            let Some(row) = r.as_object() else { return (Begin::No, None) };
            if !owns_ready(row, seat, ready_statuses) {
                return (Begin::No, None);
            }
            let row_project = resolver.canonical(project_label(row));
            let project_ok = row_project == seat_project
                || (!row_project.is_empty()
                    && crate::lend::not_lent_why(resolver.root, r, &row_project, seat, seat_family, seat_record, &lend_rules, lenders, s).is_none());
            if project_ok { clear_to_begin(row, seat, seat_project, seat_family, resolver, finished, s, now) } else { (Begin::No, None) }
        })
        .collect()
}

/// The start count the board offers, and what its sentence adds: lane-fill's answer
/// ([`starter_offer`](fleetd_tasks::resident::lanefill::starter_offer)), with how many of them wait for the agent. No
/// number, and said so, where it did not read.
pub(super) fn starter_ready(global: &std::path::Path, ready: ReadyRows, sample: &Value) -> (ReadyRows, String) {
    match fleetd_tasks::resident::lanefill::starter_offer(global, sample) {
        Ok((starts, waits)) => {
            let said = if waits > 0 { format!("; {waits} wait for a close or a new step of the agent") } else { String::new() };
            (ready.map(|_| starts as i64), said)
        }
        Err(why) => {
            let by = if sample["headless_helpers"] == true { "; fleet starts them by itself" } else { "" };
            (None, format!("; could not count what may start ({why}){by}"))
        }
    }
}

/// The eligible rows a seat could actually start, when the caller counted them: owned, same project, in a ready status, with no blocker and no open close proposal waiting on the lead (`width.rs` counts the same rows).
pub type ReadyRows = Option<i64>;

/// What holds a resting seat's places, and until when, from its rest record.
pub(super) fn rest_hold(rest: &fleetd_seats::wake::rest::RestRecord) -> (&'static str, Option<f64>) {
    let why = if rest.kind.as_deref() == Some("wall") { "empty" } else if fleetd_seats::wake::rest::answers_only(rest) && !fleetd_seats::wake::rest::any_word(rest) { "past-pace" } else { "rest" };
    (why, rest.until)
}

/// Why a seat does not use its free helper places, as facts for a reader that draws words (the console's Agents page): the
/// verdict's own numbers (`row`'s `load` and [`free_of`](crate::ceilings::free_of)), never a judgement beside them.
/// `parked` of its `running` helpers only wait for a machine and take no place; `free` places it may fill now; `tasks` that wait with no helper and how many of them could `start`; `idle`, whether the
/// verdict asks it for more helpers; `held`, the places of its limit it may not fill now, with why. `{unread}` names what
/// did not read. None: no place of its limit is free, or it has no limit.
pub(super) fn free_places(row: &Value, allowed: Option<i64>, ceiling: &crate::ceilings::Ceiling, parked_x: f64, ready: ReadyRows, own: Option<i64>, hold: Option<(&str, Option<f64>)>) -> Option<Value> {
    let limit = allowed?;
    let (running, parked) = (row["running"].as_i64(), row["parked"].as_i64());
    let Some(run) = running else { return Some(json!({"unread": "its helpers"})) };
    let of_limit = crate::ceilings::free_of(Some(limit), running, parked, parked_x).filter(|n| *n > 0)?;
    let held = |places: i64, why: &str, until: Option<f64>, most: Option<i64>| json!({"places": places, "why": why, "until": until, "most": most});
    let parked = parked.unwrap_or(0);
    if let Some((why, until)) = hold {
        return Some(json!({"running": run, "parked": parked, "free": 0, "held": held(of_limit, why, until, None)}));
    }
    let Some(free) = row["available"].as_i64().map(|n| n.min(of_limit)) else { return Some(json!({"unread": "the pace of its account"})) };
    let why = match ceiling.mode.as_deref() { Some("WALLED") => "walled", Some("EMPTY") => "empty", Some("RESERVED") => "reserve", Some(_) => "pace", None => "speed" };
    let held = (free < of_limit).then(|| held(of_limit - free, why, ceiling.until, ceiling.cap));
    let (Some(rows), Some(own), Some(ready)) = (row["held_rows"].as_i64(), own, ready) else { return Some(json!({"unread": "its tasks"})) };
    let tasks = (rows - own - run).max(0);
    Some(json!({"running": run, "parked": parked, "free": free, "tasks": tasks, "start": ready.clamp(0, tasks), "idle": row["load"] == "IDLE LANES", "held": held}))
}
