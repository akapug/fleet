//! Native handoffs revise the owner under the custody fence, then the record CAS. Returning a forced claim can move
//! custody even when the nominal owner never changed. Notices run after both locks have been released.

mod rename;
pub use rename::{plan_seat_rename, SeatRenamePlan, SeatRenameUndo};

use crate::custody::Store;
use crate::legacy::{self, Home};
use crate::record::{closed, owner_of, s, state_word, Expect, Row};
use crate::settings::{self, Settings};
use crate::text;
use crate::verbs::{self, Say, CLAIM_REF};
use crate::Caller;
use crate::Tasks;
use fleetd_infra::duty::Roster;
use serde_json::{json, Map, Value};
use std::collections::{btree_map::Entry, BTreeMap, BTreeSet};
use std::path::Path;

pub(crate) fn may_move(root: &Path, st: &Settings, row: &Row, by: &str) -> bool {
    let me = by.trim().to_lowercase();
    if me.is_empty() {
        return false;
    }
    if owner_of(row).to_lowercase() == me {
        return true;
    }
    if !st.integrator_seat.is_empty() && st.integrator_seat.to_lowercase() == me {
        return true;
    }
    let Ok(pop) = crate::lanes::projects(root) else {
        return false;
    };
    let read = |project: &str| crate::lanes::lead_of(root, project, &pop, &st.lanes);
    match verbs::tagged_project(row).map(read) {
        // The tagged word reads a lead: that lead alone moves the row, whoever the row's other project word names.
        Some(Ok(lead)) => lead.to_lowercase() == me,
        // The tagged word reads NO lead (no project at all, one the registry does not hold, a malformed team): ask the
        // row's other project word, when it is not the same word. A word that DOES read keeps its own lead alone.
        _ => {
            let other = s(row, "project");
            other != verbs::tagged_project(row).unwrap_or("") && read(other).is_ok_and(|lead| lead.to_lowercase() == me)
        }
    }
}

/// The setting whose `task/N=PATH` words open protected files to a lane claimed for that task (rules/file_write.ts).
const WRITE_GRANTS: &str = "judge.authorized_write_paths";

fn write_granted(root: &Path, id: &str) -> bool {
    use fleetd_store::settings::{catalog::Catalog, products::Product};
    let grants = Product::fleet(root, None, Catalog::shipped_fleet_arc()).lookup(WRITE_GRANTS, None)
        .and_then(|(v, _)| serde_json::from_str::<Value>(&fleetd_infra::pyjson::dumps(&v)).ok());
    let words = grants.as_ref().and_then(Value::as_array).into_iter().flatten().filter_map(Value::as_str);
    words.filter_map(|w| w.split_once('=')).any(|(task, _)| task.trim() == id)
}

/// Why `by` may not put `row` in `to`'s hands, or None. A write grant opens protected files to who may move its task
/// (`work::task_shut`), so a move of such a row, by any verb, is asked of [`may_move`]: else a seat hands itself the task
/// and then claims it. A row no grant names moves as freely as ever.
pub(crate) fn grant_refusal(root: &Path, st: &Settings, row: &Row, by: &str, to: &str) -> Option<String> {
    let id = s(row, "id");
    if may_move(root, st, row, by) || !write_granted(root, id) {
        return None;
    }
    let owner = Some(owner_of(row)).filter(|o| !o.is_empty()).unwrap_or("nobody");
    Some(format!("{id} carries a write grant ({WRITE_GRANTS}), so only its owner ({owner}), its project's lead or the integrator may \
                  move it, and {by} is none of them. Nothing was written: ask one of them to run `fab task handoff {id} {to}`"))
}

const SENDER: &str = "goal-steps";

pub const UNTAKEN_STATES: [&str; 5] = ["Paused", "Cut off", "Parked", "Retired", "Archived"];

pub const DEAD_SEAT_STATES: [&str; 2] = ["Gone", "Archived"];

/// The sweep's author in the record (`may_move` lets the author lead every row); no notice is sent to it.
const SWEEP_BY: &str = "fleetd";
/// The notice's author the sweep's bulk handoff posts in its own name.
const SWEEP_NOTICED_BY: &str = "the daily sweep";

fn recipient_refusal(t: &Tasks, to: &str) -> Option<String> {
    refusal_of(to, t.seat_state(to).as_deref())
}

/// [`recipient_refusal`] over a verdict already read.
fn refusal_of(to: &str, state: Option<&str>) -> Option<String> {
    if to.eq_ignore_ascii_case("unowned") {
        return None;
    }
    let state = state?;
    UNTAKEN_STATES.contains(&state).then(|| {
        format!("{to} reads {state} (`fleet seat state {to}` says why): a resting, walled or parked seat takes no handed \
                 work. Hand it to a seat with room, or end its rest first")
    })
}

/// Why `seat` is held now and until when: an open wall at its account, else its standing rest.
fn held_now(root: &Path, seat: &str, now: f64) -> Option<(&'static str, Option<f64>)> {
    use fleetd_seats::{lifecycle::{read_rest, RestReading}, walldoor::Door, wake::rest};
    if let Some((end, ..)) = Door::new(root).held_shared().and_then(|held| Door::open_wall_in(&held, seat, now)) {
        return Some(("is WALLED", Some(end)));
    }
    match read_rest(root, seat) {
        RestReading::Read(Some(rec)) if !rest::over(&rec, now) => Some(("is resting", rec.until)),
        _ => None,
    }
}

/// The one line the sender reads when `to`, given a row, cannot start now, or None. `state` is `fleet seat state`'s word;
/// a seat at work, or a word that did not read, says nothing. The line never refuses anything.
pub(crate) fn start_note(t: &Tasks, to: &str, by: &str, state: Option<&str>) -> Option<String> {
    use fleetd_seats::state as word;
    let state = state?;
    if to.eq_ignore_ascii_case("unowned") || to.eq_ignore_ascii_case(by) || state == word::WORKING {
        return None;
    }
    let now = crate::clock::now();
    let (why, until) = match held_now(t.root(), to, now) {
        Some((w, end)) => (w.to_owned(), end),
        None => match state {
            word::PAUSED => ("is resting".to_owned(), None),
            word::ASLEEP => ("is asleep".to_owned(), None),
            word::SAVED_ONLY | word::CRASHED => ("has ended".to_owned(), None),
            // Only GONE asks not_started_past: a seat that reads Gone with a young record and no memo has not
            // started yet, but a Saved-only or Crashed seat has run and ended.
            word::GONE => match not_started_past(t, to, now) {
                Some(why) => (why, None),
                None => ("has ended".to_owned(), None),
            },
            word::CUT_OFF => ("is cut off".to_owned(), None),
            word::PARKED => ("is parked".to_owned(), None),
            word::RETIRED => ("is retired".to_owned(), None),
            word::ARCHIVED => ("is archived".to_owned(), None),
            _ => return None,
        },
    };
    let clock = fleetd_chat::ownerclock::OwnerClock::of(&fleetd_chat::settings::Settings::new(t.root()));
    let until = until.map(|end| format!(" until {}", clock.when_epoch(end as i64))).unwrap_or_default();
    let others = match awake_same_strength(t, to, now) {
        Some(seats) if seats.is_empty() => "; nobody of that strength is awake".to_owned(),
        Some(seats) => format!("; awake with room, same strength: {}", seats.join(", ")),
        None => String::new(),
    };
    Some(format!("NOTE: {to} {why}{until}{others}"))
}

/// When `seat`'s holds end: the LATER of its open wall and its standing rest, the time it can take work again.
fn held_end(root: &Path, seat: &str, now: f64) -> Option<f64> {
    use fleetd_seats::{lifecycle::{read_rest, RestReading}, walldoor::Door, wake::rest};
    let wall = Door::new(root).held_shared().and_then(|held| Door::open_wall_in(&held, seat, now)).map(|(end, ..)| end);
    let resting = match read_rest(root, seat) {
        RestReading::Read(Some(rec)) if !rest::over(&rec, now) => Some(rec.until),
        RestReading::Unreadable(_) => return None,
        _ => None,
    };
    match (wall, resting) {
        (None, None) => None,
        (_, Some(None)) => None,
        (wall, rest) => [wall, rest.flatten()].into_iter().flatten().reduce(f64::max),
    }
}

fn owner_back_note(t: &Tasks, id: &str, owner: &str) -> Option<String> {
    let now = crate::clock::now();
    let end = held_end(t.root(), owner, now).filter(|end| *end - now <= 86_400.0)?;
    let clock = fleetd_chat::ownerclock::OwnerClock::of(&fleetd_chat::settings::Settings::new(t.root()));
    let when = clock.when_epoch(end as i64);
    Some(format!(
        "its owner {owner} is back at {when}; if nobody waits for this row, give it back after {when}: fab task handoff {id} {owner}"
    ))
}

/// The owner a native row had before this hand-off, off `handoff`'s pre-move `native_snapshot`.
fn owner_before<'a>(snapshot: &'a [(String, Option<Row>)], rid: &str) -> Option<&'a str> {
    snapshot
        .iter()
        .find(|(i, _)| i.as_str() == rid)
        .and_then(|(_, r)| r.as_ref())
        .map(|r| s(r, "owner"))
}

/// Up to two seats that could take `to`'s row now: a worker of its project and brief tier (`tasks.tier_briefs`), Listening
/// or Working, not held, its family not rationed by the capacity mode; idle ones first. None where the register or `to`'s
/// family does not read: nothing is claimed about who is awake.
fn awake_same_strength(t: &Tasks, to: &str, now: f64) -> Option<Vec<String>> {
    use crate::brief::{policy_for_family, tier_brief_words, PassCache};
    use fleetd_seats::{keycheck, state as word};
    let (root, state_root) = (t.root(), t.seat_domain().state_root);
    let words = tier_brief_words(&crate::resident::values_arc(root));
    let mut families = PassCache::default();
    let strength = policy_for_family(Some(&families.family(root, &state_root, to)?), &words);
    let project = |seat: &str| keycheck::recorded_lending_facts(root, &state_root, seat).ok().flatten().and_then(|f| f.0);
    let own = project(to);
    let register = fleetd_seats::record::Register::new(state_root.join("seats"), root.join("seats"));
    let names = register.names().ok()?;
    let peers: Vec<String> = names.into_iter().filter(|seat| {
        !seat.eq_ignore_ascii_case(to)
            && families.family(root, &state_root, seat).is_some_and(|f| policy_for_family(Some(&f), &words) == strength)
            && project(seat) == own
            // An expert is excluded on the record (an expert is not a lead); whether a seat leads is asked of its
            // project's team (fleetd_seats::duty::leads), the record's role answering only where there is no team.
            && matches!(keycheck::recorded_role(root, &state_root, seat), Ok(role) if role.as_deref() != Some("expert"))
            && !fleetd_seats::duty::leads(root, seat, &register.peek_map(seat).ok().flatten().unwrap_or_default())
    }).collect();
    let states = t.seat_states_batch(&peers);
    let at = |seat: &String| states.get(seat).and_then(Option::as_deref);
    let awake: Vec<String> = peers.iter()
        .filter(|seat| matches!(at(seat), Some(word::LISTENING | word::WORKING)) && held_now(root, seat, now).is_none())
        .cloned().collect();
    let rationed = t.seat_rations(&awake);
    let mut with_room: Vec<String> = awake.into_iter().filter(|seat| !matches!(rationed.get(seat), Some(Ok(Some(_))))).collect();
    with_room.sort_by_key(|seat| at(seat) != Some(word::LISTENING));
    with_room.truncate(2);
    Some(with_room)
}

/// What `add` tells the seat that filed a row for itself and now holds `tasks.load_note_min` or more (0 turns it off): at
/// most two lines, its own count and who could take `id` now. It moves nothing and refuses nothing, and says nothing
/// where a source did not read or the filer has no seat.
pub(crate) fn load_note(t: &Tasks, owner: &str, id: &str, routed: &crate::union::Rows) -> Vec<String> {
    use crate::health::{tally, Tallies};
    let (root, state_root) = (t.root(), t.seat_domain().state_root);
    let now = crate::clock::now();
    let Ok((min, seats, project)) = t.with_record(|record| {
        let mut seats = Tallies::new();
        for row in crate::health::listed(record, routed) {
            // Another seat's ended rows say nothing here.
            if !crate::record::closed(row) || crate::record::owner_of(row) == owner {
                tally(row, now, &mut seats);
            }
        }
        let project = record.get(id).and_then(|row| crate::verbs::tagged_project(row)).map(str::to_owned);
        Ok((record.settings.load_note_min, seats, project))
    }) else {
        return Vec::new();
    };
    let mine = seats.get(owner).copied().unwrap_or_default();
    let register = fleetd_seats::record::Register::new(state_root.join("seats"), root.join("seats"));
    let record_of = |seat: &str| register.peek_map(seat).ok().flatten();
    let Some(own) = record_of(owner).filter(|_| min > 0 && mine.open >= min) else {
        return Vec::new();
    };
    let mut lines = vec![format!("  you hold {} open rows, {} of them late; in 24 h: {} opened, {} closed", mine.open, mine.late, mine.opened_24h, mine.ended_24h)];
    let (Ok(names), Some(project)) = (register.names(), project.or_else(|| own.get("project").and_then(Value::as_str).map(str::to_owned))) else {
        return lines;
    };
    let ours = crate::health::known(root, &project);
    let values = crate::resident::values_arc(root);
    let memo_s = values.get("stopguard.slots_memo_s").and_then(Value::as_f64).unwrap_or(300.0);
    let traits: Vec<String> = values.get(fleetd_infra::role_traits::KEY).and_then(Value::as_array).into_iter().flatten()
        .filter_map(Value::as_str).map(str::to_owned).collect();
    let (mut peers, mut experts, mut company) = (Vec::new(), Vec::new(), false);
    for seat in names.into_iter().filter(|seat| !seat.eq_ignore_ascii_case(owner)) {
        // Only a seat whose count of free places is fresh is an agent at work now; the count leaves running helpers out.
        let Some(free) = crate::custodyserve::slots_memo(root, &seat, now, memo_s).0.and_then(|m| m["free"].as_i64()) else { continue };
        let Some(record) = record_of(&seat) else { continue };
        let same = record.get("project").and_then(Value::as_str).is_some_and(|p| crate::health::known(root, p) == ours);
        company |= same;
        let Ok(role) = fleetd_seats::keycheck::recorded_role(root, &state_root, &seat) else { continue };
        let role = role.as_deref();
        if free <= 0
            || role == Some("representative")
            || !fleetd_infra::role_traits::Traits::new(&traits, &seat, role).on(fleetd_infra::role_traits::OFFERS)
            || fleetd_seats::duty::leads(root, &seat, &record)
            || held_now(root, &seat, now).is_some()
        {
            continue;
        }
        if role == Some("expert") {
            experts.push(seat);
        } else if same {
            peers.push(seat);
        }
    }
    let mut room = if !company { Vec::new() } else if peers.is_empty() { experts } else { peers };
    let rationed = t.seat_rations(&room);
    room.retain(|seat| !matches!(rationed.get(seat), Some(Ok(Some(_)))));
    let open = |seat: &String| seats.get(seat).map_or(0, |held| held.open);
    room.sort_by_key(|seat| (open(seat), seat.clone()));
    room.truncate(3);
    lines.push(match room.first() {
        Some(first) => format!(
            "  with room: {}; to hand it over: fab task handoff {id} {first} --because TEXT",
            room.iter().map(|seat| format!("{seat} ({} open)", open(seat))).collect::<Vec<_>>().join(", ")
        ),
        None => format!("  no other agent of {project} has room: give {id} to a helper of your own now (the row stays yours)"),
    });
    lines
}

/// Whether `seat`'s record names the role expert. A record that does not read says nothing here.
fn is_expert(t: &Tasks, seat: &str) -> bool {
    let role = fleetd_seats::keycheck::recorded_role(t.root(), &t.seat_domain().state_root, seat);
    role.ok().flatten().as_deref() == Some("expert")
}

pub(crate) fn whose_note<'r>(root: &Path, state_root: &Path, by: &str, to: &str, rows: impl IntoIterator<Item = &'r Row>) -> Option<String> {
    let settings = fleetd_chat::settings::Settings::new(root);
    let chat_dir = state_root.join("chat");
    let whose = fleetd_chat::whose::Whose { global: root, state_root, chat_dir: &chat_dir, settings: &settings, rows: None };
    Some(format!("note: {}", whose.of_rows(by, to, rows)?))
}

fn brief_note_for(t: &Tasks, row: &Row, to: &str) -> Option<String> {
    if to.eq_ignore_ascii_case("unowned") {
        return None;
    }
    let state_root = &t.seat_domain().state_root;
    let mut cache = crate::brief::PassCache::default();
    let family = cache.family(t.root(), state_root, to);
    let values = crate::resident::values_arc(t.root());
    let words = crate::brief::tier_brief_words(&values);
    let pol = crate::brief::policy_for_family(family.as_deref(), &words);
    if matches!(pol, crate::brief::Policy::Off | crate::brief::Policy::None) {
        return None;
    }
    let id = s(row, "id");
    let maker = t.makers(&[id.to_owned()]).ok().and_then(|mut m| m.remove(id));
    let maker_family = maker.as_deref().and_then(|m| cache.family(t.root(), state_root, m));
    let project_lead = verbs::tagged_project(row).and_then(|p| t.lead_now(p).ok());
    let owed = crate::brief::owed_by(
        maker.as_deref(),
        project_lead.as_deref(),
        maker_family.as_deref(),
        &words,
        to,
    );
    crate::brief::handoff_note_with(id, row, to, family.as_deref(), &words, &owed, &mut |who| {
        cache.family(t.root(), state_root, who)
    })
}

pub(crate) fn unstarted_note(root: &Path, state_root: &Path, row: &Row, to: &str) -> Option<String> {
    use crate::brief::{policy_for_family, GateVerdict, PassCache, Policy};
    let values = crate::resident::values_arc(root);
    let words = crate::brief::tier_brief_words(&values);
    let family = PassCache::default().family(root, state_root, to);
    if policy_for_family(family.as_deref(), &words) != Policy::Brief || crate::finished::trunk_commit(row).is_some() {
        return None;
    }
    let (check, verdict) = crate::brief::gate_row(root, row, family.as_deref(), &words, crate::brief::DEFAULT_GRACE_H, crate::clock::now());
    let id = s(row, "id");
    let (mut missing, mut calls) = (Vec::new(), Vec::new());
    if !crate::resident::offer::has_done_criterion(row) {
        missing.push("a criterion");
        calls.push(format!("fab task update {id} --criterion TEXT --because TEXT"));
    }
    if let GateVerdict::Stop { missing: brief, .. } = verdict {
        let takes_away = brief.contains(&crate::brief::TAKES_AWAY_HOLD);
        missing.extend(brief);
        if takes_away {
            calls.push(format!("fab task comment {id} \"may-delete: yes\" (the owner, or the project's lead by name; a later may-delete: no takes it back)"));
        } else {
            let lines = if check.read_only { "INPUT:, DONE WHEN:, STUCK:" } else { "wrong:, cause: file:line, change:, keep:, test:, ask:" };
            calls.push(format!("fab task comment {id} --stdin (lines {lines})"));
        }
    }
    (!missing.is_empty()).then(|| format!("not started until it has {}{}: {}", missing.join(", "), check.self_brief_note(), calls.join("; ")))
}

/// [`unstarted_note`] for each row a hand-over moved, its answer's last lines.
fn say_unstarted<'r>(t: &Tasks, say: &mut Say, to: &str, rows: impl IntoIterator<Item = &'r Row>) {
    for row in rows {
        if let Some(note) = unstarted_note(t.root(), &t.seat_domain().state_root, row, to) {
            say.out(&format!("{}: {note}", s(row, "id")));
        }
    }
}

fn headless_seat(values: &Map<String, Value>, seat: &str) -> bool {
    words_seat_on(values.get("lanefill.headless_seats"), seat)
}

/// Whether `seat` is named `on` in a `<seat>=on|off` words list (last matching word wins, exact name, any case).
/// The one reading of `lanefill.headless_seats`: hooks' start line (fleetd-hooks `sessionstart.rs`), the front's
/// lane-fill `names`/`lane_fill_read` and second-try mount (fleetd-front `lib.rs`), and lane-fill's own `headless_seat`.
/// A setting that does not read names nobody.
pub fn words_seat_on(value: Option<&Value>, seat: &str) -> bool {
    let Some(words) = value.and_then(Value::as_array) else { return false };
    let mut on = false;
    for word in words.iter().filter_map(Value::as_str) {
        if let Some((name, flag)) = word.split_once('=') {
            if name.trim().eq_ignore_ascii_case(seat.trim()) {
                on = flag.trim().eq_ignore_ascii_case("on");
            }
        }
    }
    on
}

/// Whether `row` carries the `lend` label, the one word that says another project's helper may take it
/// (fleetd-planner/src/plan/lend.rs `LEND_LABEL`).
fn row_allows_lend(row: &Row) -> bool {
    row.get("labels")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .any(|l| l.as_str() == Some("lend"))
}

/// The words of a settings key, read as `crate::settings::words` reads them: a list of non-empty words, or none.
fn words(values: &Map<String, Value>, key: &str) -> Vec<String> {
    values
        .get(key)
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
        .filter(|w| !w.is_empty())
        .map(str::to_owned)
        .collect()
}

/// Whether `seat` is named in `runnext.move_seats`, so that it lends where a `runnext.lend_projects` word names its
/// family (fleetd-planner/src/plan/lend.rs `is_lender_seat`).
fn is_lender_seat(values: &Map<String, Value>, seat: &str) -> bool {
    let want = seat.trim();
    !want.is_empty() && words(values, "runnext.move_seats").iter().any(|w| w.trim().eq_ignore_ascii_case(want))
}

/// Whether the row never leaves its project whatever its labels say: private by the row, by the `private` label, or
/// by `capacity.private_projects` naming its project (fleetd-planner/src/plan/lend.rs `row_is_private`). The project
/// is read from the row's `project` then `about` and canonicalised through the registry, and each private name is
/// canonicalised too, so a private row whose project is named by an alias or an older spelling still reads private
/// (fleet-demobd-claude's (4)).
fn row_is_private(root: &Path, values: &Map<String, Value>, row: &Row) -> bool {
    if row.get("private").and_then(Value::as_bool) == Some(true) {
        return true;
    }
    let labelled = row
        .get("labels")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
        .any(|l| l.trim().eq_ignore_ascii_case("private"));
    if labelled {
        return true;
    }
    // The project is read `project` then `about`, as the planner's `row_is_private` reads it (not `tagged_project`,
    // which reads `about` first).
    let named = s(row, "project").trim();
    let named = if named.is_empty() { s(row, "about").trim() } else { named };
    let project = if named.is_empty() {
        String::new()
    } else {
        crate::custodyserve::project_key(root, Some(named)).unwrap_or_else(|| named.to_owned())
    };
    !project.is_empty()
        && words(values, "capacity.private_projects")
            .iter()
            .filter_map(|p| crate::custodyserve::project_key(root, Some(p)).or_else(|| Some(p.trim().to_owned())))
            .any(|p| p.eq_ignore_ascii_case(&project))
}

/// The family word of `word` as `seats.name_families` reads it: exact match, then the longest prefix, else the word
/// itself (fleetd-planner/src/plan/lend.rs `name_family`).
fn family_word(values: &Map<String, Value>, word: &str) -> String {
    let low = word.trim().to_ascii_lowercase();
    if low.is_empty() {
        return low;
    }
    let configured = words(values, fleetd_seats::record::NAME_FAMILIES_KEY);
    let pairs: Vec<(String, String)> = if configured.is_empty() {
        fleetd_seats::record::DEFAULT_NAME_FAMILIES
            .iter()
            .filter_map(|w| w.split_once('=').map(|(k, v)| (k.trim().to_owned(), v.trim().to_owned())))
            .collect()
    } else {
        configured
            .iter()
            .filter_map(|w| w.split_once('='))
            .filter(|(k, v)| !k.trim().is_empty() && !v.trim().is_empty() && !k.starts_with("project:"))
            .map(|(k, v)| (k.trim().to_lowercase(), v.trim().to_lowercase()))
            .collect()
    };
    pairs
        .iter()
        .rev()
        .find(|(k, _)| *k == low)
        .or_else(|| pairs.iter().filter(|(k, _)| low.starts_with(k.as_str())).max_by_key(|(k, _)| k.len()))
        .map_or(low, |(_, v)| v.clone())
}

/// The family word of `word` as `capacity.provider_families` reads it: the last `word=FAMILY` whose key is `word`,
/// else `word` itself (fleetd-planner/src/modes/table.rs `family_word`). The pairs come from `st`, whose `get` answers
/// the shipped default when the key is absent from settings.json — the flat `resident::values` applies no default, so a
/// missing key would name no provider and drop the loan the planner admits (fleet-demobd-claude's (3)).
fn provider_family_word(st: &Settings, word: &str) -> String {
    st.capacity_provider_families
        .iter()
        .filter_map(|w| w.split_once('='))
        .rfind(|(p, f)| p.trim() == word && !p.trim().is_empty() && !f.trim().is_empty())
        .map(|(_, f)| f.trim().to_owned())
        .unwrap_or_else(|| word.to_owned())
}

/// Whether the rule's family word matches the seat's family: exact, `capacity.provider_families` (both sides
/// canonical, as the planner's `modes::family_word` arm reads them), or `seats.name_families`
/// (fleetd-planner/src/plan/lend.rs `family_matches`, read through the flat settings so the row mover's rule stays one
/// parser and the crate cycle stays closed).
fn family_matches(st: &Settings, values: &Map<String, Value>, want: &str, seat_family: &str) -> bool {
    let want = want.trim().to_ascii_lowercase();
    let seat = seat_family.trim().to_ascii_lowercase();
    if want.is_empty() || seat.is_empty() {
        return false;
    }
    if want == seat {
        return true;
    }
    provider_family_word(st, &want).eq_ignore_ascii_case(&provider_family_word(st, &seat))
        || family_word(values, &want) == family_word(values, &seat)
}

/// Whether `runnext.lend_projects` names a word that lends `project` to `seat_family` with a limit above 0
/// (fleetd-planner/src/plan/lend.rs `parse_rules`/`limit_for`: the last word per (project, family) wins, and a rule
/// whose final limit is 0 is dropped — an earlier word's limit never survives a later `:0`).
fn has_loan(root: &Path, st: &Settings, values: &Map<String, Value>, project: &str, seat_family: &str) -> bool {
    let project = project.trim();
    // The last word per (project, family) wins: fold the words into each pair's final limit, then read it. The pair's
    // project is canonicalised as `parse_rules` does, so an alias of the same project folds with its spellings.
    let mut last: std::collections::BTreeMap<(String, String), usize> = std::collections::BTreeMap::new();
    for w in words(values, "runnext.lend_projects") {
        let Some((proj_raw, rest)) = w.split_once('=') else { continue };
        let Some((fam_raw, count_raw)) = rest.split_once(':') else { continue };
        let Ok(limit) = count_raw.trim().parse::<usize>() else { continue };
        let fam = fam_raw.trim().to_ascii_lowercase();
        let proj = crate::custodyserve::project_key(root, Some(proj_raw)).unwrap_or_else(|| proj_raw.trim().to_owned());
        if proj.is_empty() || fam.is_empty() {
            continue;
        }
        last.insert((proj, fam), limit);
    }
    last.iter().any(|((proj, fam), limit)| {
        *limit > 0 && proj == project && family_matches(st, values, fam, seat_family)
    })
}

fn lends_itself(t: &Tasks, st: &Settings, row: &Row, by: &str, to: &str) -> Option<String> {
    let (project, key, _) = abroad(t, row, to)?;
    let lead = t.project_lead(project).ok()?;
    let integrator = !st.integrator_seat.is_empty() && seat_matches(&st.integrator_seat, by, t.root());
    let owner = owner_of(row).eq_ignore_ascii_case(by) && home_of(t, by).as_deref() == Some(key.as_str());
    (by != to && (lead.eq_ignore_ascii_case(by) || integrator || owner)).then_some(key)
}

fn lend_label_by_hand(t: &Tasks, st: &Settings, rec: &Row, by: &str, to: &str) -> bool {
    let values = crate::resident::values(t.root());
    if !headless_seat(&values, to) {
        return false;
    }
    if abroad(t, row_abroad_probe(t, rec), to).is_none() {
        return false;
    }
    if row_is_private(t.root(), &values, rec) {
        return false;
    }
    // The seat's `chats_to_training` mark is the one thing that keeps a lent row out (fleetd-planner/src/plan/lend.rs
    // `not_lent_why`), so a hand-off to such a seat sets no label (fleet-demobd-claude's (2)).
    if seat_trains(t, to).is_some() {
        return false;
    }
    lends_itself(t, st, rec, by, to).is_some()
}

/// Why the seat `to`'s record marks `chats_to_training` — the one mark that keeps a lent row out of its hands
/// (fleetd-planner/src/plan/lend.rs `not_lent_why`). None where the record reads clean or does not read.
fn seat_trains(t: &Tasks, to: &str) -> Option<String> {
    fleetd_seats::keycheck::recorded_lending_facts(t.root(), &t.seat_domain().state_root, to)
        .ok()
        .flatten()
        .and_then(|facts| facts.1)
}

/// The row `abroad` reads — `rec` itself, kept apart so `lend_label_by_hand` reads the same row the write closure
/// will mutate without borrowing it twice.
fn row_abroad_probe<'r>(t: &Tasks, rec: &'r Row) -> &'r Row {
    let _ = t;
    rec
}

fn lend_note(t: &Tasks, st: &Settings, row: &Row, to: &str, set_by_hand: bool) -> Option<String> {
    let root = t.root();
    let values = crate::resident::values(root);
    if !headless_seat(&values, to) {
        return None;
    }
    let (project, key, _) = abroad(t, row, to)?;
    let id = s(row, "id");
    let family = fleetd_seats::keycheck::recorded_family(root, &t.seat_domain().state_root, to)
        .ok()
        .flatten()
        .unwrap_or_else(|| "UNKNOWN".to_owned());
    // The seat's `chats_to_training` mark keeps a lent row out whatever the loan says (fleetd-planner/src/plan/lend.rs
    // `not_lent_why`), so the row never starts here: the hand-off says so instead of naming a loan the seat cannot use
    // (fleet-demobd-claude's (2)).
    if let Some(why) = seat_trains(t, to) {
        return Some(format!("{id}: {to} cannot begin it: {why}"));
    }
    let lent = s(row, "lent") == format!("{to}@{key}");
    if lent {
        return set_by_hand.then(|| format!("{id}: {project} is lent to {to}; the lend label is set by this handoff"));
    }
    let loan = has_loan(root, st, &values, &key, &family);
    let label = row_allows_lend(row) || set_by_hand;
    let lender = is_lender_seat(&values, to);
    if !loan {
        let set = set_by_hand.then_some("; the lend label is set by this handoff").unwrap_or_default();
        return Some(format!(
            "{id}: {project} has no loan for {family}: runnext.lend_projects, ask its lead{set}"
        ));
    }
    if !lender {
        return Some(format!("{id}: {to} is not named in runnext.move_seats, so it does not lend; ask its lead"));
    }
    if !label {
        return Some(format!("{id}: it starts only with: fab task update {id} --add-label lend"));
    }
    // The loan, the lender seat and the label all hold, and this handoff set the label: the row is lent.
    if set_by_hand {
        return Some(format!("{id}: {project} is lent to {to}; the lend label is set by this handoff"));
    }
    None
}

fn say_lend<'r>(t: &Tasks, st: &Settings, say: &mut Say, to: &str, rows: impl IntoIterator<Item = &'r Row>, set_by_hand: bool) {
    for row in rows {
        if let Some(note) = lend_note(t, st, row, to, set_by_hand) {
            say.out(&note);
        }
    }
}

pub(crate) fn helper_note(t: &Tasks, rid: &str, old: &str) -> Option<String> {
    let old = old.trim();
    if old.is_empty() {
        return None;
    }
    let (global, state_root) = (t.root().to_path_buf(), t.state_root());
    let owners = crate::resident::lanefill::active_helper_owners_for_row_in(
        &global, &state_root, old, None, crate::clock::now(), None, None,
    )
    .ok()?;
    let who = owners
        .iter()
        .find(|(key, who)| fleetd_infra::helperplaces::split_row_key(key).0 == rid && names_seat(who, old))
        .map(|(_, who)| who.clone())?;
    let tail = headless_tail(&global, &state_root, &who).map(|tail| format!(" ({tail})")).unwrap_or_default();
    Some(format!("{rid}: {who} is on it{tail}: let it finish, or tell it to stop first"))
}

/// `who` is `<kind> helper <id> of <seat>` (the words the census writes): true when the seat it names is `seat`.
fn names_seat(who: &str, seat: &str) -> bool {
    who.rsplit_once(" of ")
        .is_some_and(|(_, tail)| tail.trim().eq_ignore_ascii_case(seat))
}

/// The `running since …, lane …` detail a headless helper's own pane record gives the note; None for an in-agent
/// helper or a record that does not read — the clause is left out, never guessed.
fn headless_tail(global: &Path, state_root: &Path, who: &str) -> Option<String> {
    let helper = fleetd_seats::duty::headless_helpers(global, state_root, None)
        .ok()?
        .into_iter()
        .find(|h| h.words() == who)?;
    let mut parts = Vec::new();
    if let Some(at) = helper
        .pid
        .and_then(|pid| u32::try_from(pid).ok())
        .and_then(fleetd_infra::proc::process_starttime)
        .and_then(|ticks| {
            let stat = std::fs::read_to_string("/proc/stat").ok()?; // fail-open-allow: words only, the clause is left out
            let boot: u64 = stat.lines().find_map(|l| l.strip_prefix("btime "))?.trim().parse().ok()?;
            Some(boot + u64::try_from(ticks).ok()? / fleetd_infra::proc::clock_ticks()?)
        })
    {
        parts.push(format!("running since {}", fleetd_bones::health_passes::clock_hm(at as f64)));
    }
    if let Some(lane) = fleetd_seats::duty::helper_lane(&helper.seat, &helper.row) {
        parts.push(format!("lane {lane}"));
    }
    (!parts.is_empty()).then(|| parts.join(", "))
}

pub(crate) const READS: [&str; 2] = ["because", "project"];

/// `fab task handoff ID [ID...] SEAT [--because TEXT]` over the native record.
pub fn handoff(
    t: &Tasks,
    args: &[String],
    caller: &Caller,
    roster: &dyn Roster,
) -> Result<Say, String> {
    let say = Say::default();
    let (fields, words) = match crate::argv::take(args, &crate::argv::TASK_FLAGS) {
        Ok(taken) => taken,
        Err(e) => return Ok(say.fail(2, &format!("fab task handoff: {e}"))),
    };
    let mut foreign: Vec<&String> = fields.keys().filter(|k| !READS.contains(&k.as_str())).collect();
    foreign.sort();
    if !foreign.is_empty() {
        let named: Vec<String> = foreign
            .iter()
            .map(|k| format!("--{}", k.replace('_', "-")))
            .collect();
        let be = if foreign.len() == 1 { "is" } else { "are" };
        return Ok(say.fail(
            2,
            &format!(
                "fab task handoff: {} {be} not read by this verb\n{}",
                named.join(", "),
                crate::argv::task_usage()
            ),
        ));
    }
    if let Some(stray) = words.iter().find(|w| w.starts_with('-')) {
        return Ok(say.fail(
            2,
            &format!("fab task handoff: unknown flag {stray}\n{}", crate::argv::task_usage()),
        ));
    }
    if words.len() < 2 {
        return Ok(say.fail(
            2,
            &format!("fab task handoff: name the ID and the seat to hand it to\n{}", crate::argv::task_usage()),
        ));
    }
    let Some(by) = caller.name else {
        return Ok(say.fail(
            2,
            "fab task handoff: author UNKNOWN: no seat key was proved on this call. Nothing was written",
        ));
    };
    let because = crate::verbs::flag(&fields, "because").map(|b| b.trim()).filter(|b| !b.is_empty());
    let to = words.last().expect("two words checked").clone();
    let tokens = &words[..words.len() - 1];
    let mut say = say;
    let to = match routed_name(t, &to) {
        Ok((to, note)) => {
            if let Some(note) = note {
                say.out(&note);
            }
            to
        }
        Err(why) => return Ok(say.fail(2, &format!("fab task handoff: {why}"))),
    };
    let to = match resolve_owner(roster, &to) {
        Ok(to) => to,
        Err(why) => return Ok(say.fail(2, &format!("fab task handoff: {why}"))),
    };

    let seat_word = t.seat_state(&to);
    let refused = refusal_of(&to, seat_word.as_deref());
    let st = Settings::load(t.root())?;
    // Resolve every id against one read of the native record, and capture which ids are live native rows.
    let (rids, native_snapshot) = t.with_record(|record| {
        record.refresh()?;
        let mut rids: Vec<String> = Vec::new();
        for token in tokens {
            let rid = match crate::verbs::resolve_task_id(token, record, &crate::verbs::Asker { root: t.root(), state: t.root(), seat: None, cwd: None }) {
                Ok(rid) => rid,
                Err(why) => return Ok((Err(why), Vec::new())),
            };
            if !rids.contains(&rid) {
                rids.push(rid);
            }
        }
        let mut snap: Vec<(String, Option<Row>)> = Vec::with_capacity(rids.len());
        for rid in &rids {
            snap.push((rid.clone(), record.full(rid)?));
        }
        Ok((Ok(rids), snap))
    })?;
    let rids = match rids {
        Ok(rids) => rids,
        Err(why) => return Ok(say.fail(2, &format!("fab task handoff: {why}"))),
    };
    if let Some(why) = &refused {
        let read_back = native_snapshot
            .iter()
            .filter_map(|(rid, row)| row.as_ref().map(|row| (rid, row)))
            .map(|(rid, row)| format!("{rid}: {}", state_word(row).unwrap_or("unknown")))
            .collect::<Vec<_>>()
            .join("; ");
        let state = if read_back.is_empty() { String::new() } else { format!("; the record reads back: {read_back}") };
        for rid in &rids {
            say.err(&format!("fab task handoff: {rid} did NOT move to {to}: {why}{state}"));
        }
        if let Some(note) = start_note(t, &to, by, seat_word.as_deref()) {
            say.err(&note);
        }
        say.code = 3;
        return Ok(say);
    }
    let need_union = native_snapshot
        .iter()
        .any(|(_, row)| row.as_ref().is_none_or(closed));
    let union_rows = if need_union {
        match t.union_rows(&st) {
            Ok(rows) => Some(rows),
            Err(why) => {
                return Ok(say.fail(
                    2,
                    &format!("fab task handoff: the canonical task fold is UNKNOWN: {why}"),
                ));
            }
        }
    } else {
        None
    };
    let mut legacy_ids: Vec<String> = Vec::new();
    let mut native_ids: Vec<String> = Vec::new();
    for (rid, native_row) in &native_snapshot {
        let legacy_row = union_rows.as_ref().and_then(|u| u.get(rid));
        if legacy::pick(native_row.as_ref(), legacy_row) == Home::Legacy {
            legacy_ids.push(rid.clone());
        } else {
            native_ids.push(rid.clone());
        }
    }
    if rids.len() == 1 && legacy_ids.len() == 1 {
        let rows = union_rows.as_ref().expect("union read for legacy id");
        let rid = &legacy_ids[0];
        return Ok(match legacy_handoff(t, &st, rows, rid, &to, by, because, Authority::Caller) {
            Ok(LegacyMoved::Unchanged(line)) => {
                say.out(&line);
                say
            }
            Ok(LegacyMoved::Moved { status, title, set_by_hand }) => {
                say.out(&format!("{rid} handoff [{status}]"));
                let brief_note = rows.get(rid).and_then(|r| brief_note_for(t, r, &to));
                let listed = match &brief_note {
                    Some(n) => format!("{rid} ({title}) {n}"),
                    None => format!("{rid} ({title})"),
                };
                let carried = rows.get(rid).and_then(|r| helper_note(t, rid, s(r, "owner")));
                say.out(&format!("  {}", tell_new_owner(t, &to, by, because, &[rid.as_str()], &listed, carried.as_deref())));
                if let Some(note) = &carried {
                    say.out(note);
                }
                if let Some(note) = brief_note {
                    say.out(&note);
                }
                if let Some(note) = whose_note(t.root(), &t.seat_domain().state_root, by, &to, rows.get(rid)) {
                    say.out(&note);
                }
                if let Some(note) = start_note(t, &to, by, seat_word.as_deref()) {
                    say.out(&note);
                }
                if let Some(note) = rows.get(rid).and_then(|r| owner_back_note(t, rid, s(r, "owner"))) {
                    say.out(&note);
                }
                say_lend(t, &st, &mut say, &to, rows.get(rid), set_by_hand);
                say_unstarted(t, &mut say, &to, rows.get(rid));
                say
            }
            Err(why) => say.fail(2, &format!("fab task handoff: {why}")),
        });
    }
    if legacy_ids.is_empty() {
        let notice = Notice { because, why: &BTreeMap::new(), act: true };
        if rids.len() == 1 {
            let (rid, rec) = &native_snapshot[0];
            let Some(rec) = rec else {
                return Ok(say.fail(2, &format!("fab task handoff: no follow-through record {rid}")));
            };
            let falling = claims_falling(rec, &to, t.root());
            match move_native(t, &st, rec, &to, by, Authority::Caller, notice.of(rid, &to), crate::clock::now()) {
                Ok(Some(row)) => {
                    let _ = crate::automeld::after_native(t, &st, rid, "handoff", by);
                    say.out(&format!("{} {} [{}]", s(&row, "id"), s(&row, "ev"), s(&row, "state")));
                    let brief_note = brief_note_for(t, &row, &to);
                    let carried = helper_note(t, rid, s(rec, "owner"));
                    let extra = [brief_note.as_deref(), carried.as_deref()]
                        .into_iter()
                        .flatten()
                        .collect::<Vec<_>>()
                        .join(" ");
                    let extra = (!extra.is_empty()).then_some(extra);
                    say.out(&format!("  {}", tell_with_note(t, &row, by, because, extra.as_deref())));
                    if let Some(note) = &carried {
                        say.out(note);
                    }
                    if let Some(note) = brief_note {
                        say.out(&note);
                    }
                    if let Some(note) = whose_note(t.root(), &t.seat_domain().state_root, by, &to, [&row]) {
                        say.out(&note);
                    }
                    if let Some(note) = start_note(t, &to, by, seat_word.as_deref()) {
                        say.out(&note);
                    }
                    if let Some(note) = owner_back_note(t, rid, s(rec, "owner")) {
                        say.out(&note);
                    }
                    say_lend(t, &st, &mut say, &to, [&row], lend_label_by_hand(t, &st, rec, by, &to));
                    if !falling.is_empty() {
                        for line in claim_answer_lines(&[(rid.clone(), falling.clone())]) {
                            say.out(&line);
                        }
                        say_claim_falls(&mut say, t, &[(rid.clone(), falling)], &to);
                    }
                    say_unstarted(t, &mut say, &to, [&row]);
                }
                Ok(None) => say.out(&verbs::said(&format!("fab task handoff {rid}"), &format!("{to}'s"))),
                Err(why) => return Ok(say.fail(2, &format!("fab task handoff: {why}"))),
            }
            return Ok(say);
        }
        let (mut say, moved, set_by_hand) = many(t, &st, &rids, &to, by, Authority::Caller, &notice)?;
        for row in &moved {
            if let Some(note) = brief_note_for(t, row, &to) {
                say.out(&note);
            }
        }
        if let Some(note) = whose_note(t.root(), &t.seat_domain().state_root, by, &to, &moved) {
            say.out(&note);
        }
        if let Some(note) = start_note(t, &to, by, seat_word.as_deref()) {
            say.out(&note);
        }
        for row in &moved {
            let rid = s(row, "id");
            if let Some(note) = owner_before(&native_snapshot, rid).and_then(|owner| owner_back_note(t, rid, owner)) {
                say.out(&note);
            }
        }
        for (row, set) in moved.iter().zip(&set_by_hand) {
            if let Some(note) = lend_note(t, &st, row, &to, *set) {
                say.out(&note);
            }
        }
        say_unstarted(t, &mut say, &to, &moved);
        return Ok(say);
    }
    let rows = union_rows.as_ref().expect("union read for legacy ids");
    let mut moved_legacy: Vec<(String, String, bool)> = Vec::new();
    let mut err_ids: Vec<String> = Vec::new();
    for rid in &legacy_ids {
        match legacy_handoff(t, &st, rows, rid, &to, by, because, Authority::Caller) {
            Ok(LegacyMoved::Moved { status, title, set_by_hand }) => {
                say.out(&format!("{rid} handoff [{status}]"));
                moved_legacy.push((rid.clone(), title, set_by_hand));
            }
            Ok(LegacyMoved::Unchanged(line)) => {
                err_ids.push(rid.clone());
                say.err(&format!("fab task handoff: {rid} did NOT move to {to}: {line}"));
            }
            Err(why) => {
                err_ids.push(rid.clone());
                say.err(&format!("fab task handoff: {rid} did NOT move to {to}: {why}"));
            }
        }
    }
    let mut moved_native: Vec<Row> = Vec::new();
    let mut moved_native_set: Vec<bool> = Vec::new();
    if !native_ids.is_empty() {
        let notice = Notice { because, why: &BTreeMap::new(), act: false };
        let (nat, moved, set_by_hand) = many(t, &st, &native_ids, &to, by, Authority::Caller, &notice)?;
        moved_native = moved;
        moved_native_set = set_by_hand;
        for line in nat.lines() {
            say.out(line);
        }
        for note in nat.notes() {
            say.err(note);
        }
        if nat.code != 0 {
            say.code = 3;
        }
    }
    if !moved_legacy.is_empty() || !moved_native.is_empty() {
        let ids: Vec<&str> = moved_legacy.iter().map(|(id, _, _)| id.as_str()).chain(moved_native.iter().map(|r| s(r, "id"))).collect();
        let entries: Vec<String> = moved_legacy.iter().map(|(id, title, _)| format!("{id} ({title})")).collect();
        let listed = [entries.join("; "), listing(&moved_native)].into_iter().filter(|l| !l.is_empty()).collect::<Vec<_>>().join("; ");
        let carried: Vec<(String, String)> = moved_legacy
            .iter()
            .filter_map(|(id, _, _)| rows.get(id).map(|r| (id.clone(), s(r, "owner").to_owned())))
            .chain(moved_native.iter().filter_map(|row| {
                let rid = s(row, "id");
                native_snapshot
                    .iter()
                    .find(|(i, _)| i.as_str() == rid)
                    .and_then(|(_, r)| r.as_ref())
                    .map(|r| (rid.to_owned(), s(r, "owner").to_owned()))
            }))
            .collect();
        let carried_notes: Vec<String> = crate::resident::lanefill::with_pass_scope(|| {
            carried.iter().filter_map(|(rid, old)| helper_note(t, rid, old)).collect()
        });
        let carried_text = (!carried_notes.is_empty()).then(|| carried_notes.join(" "));
        say.out(&format!("  {}", tell_new_owner(t, &to, by, because, &ids, &listed, carried_text.as_deref())));
        for note in &carried_notes {
            say.out(note);
        }
        let moved = moved_legacy.iter().filter_map(|(id, _, _)| rows.get(id)).chain(&moved_native);
        if let Some(note) = whose_note(t.root(), &t.seat_domain().state_root, by, &to, moved) {
            say.out(&note);
        }
        if let Some(note) = start_note(t, &to, by, seat_word.as_deref()) {
            say.out(&note);
        }
        let back = moved_legacy
            .iter()
            .filter_map(|(id, _, _)| rows.get(id).and_then(|r| owner_back_note(t, id, s(r, "owner"))))
            .chain(moved_native.iter().filter_map(|row| {
                let rid = s(row, "id");
                owner_before(&native_snapshot, rid).and_then(|owner| owner_back_note(t, rid, owner))
            }));
        for note in back {
            say.out(&note);
        }
        let lend_rows = moved_legacy.iter().filter_map(|(id, _, set)| rows.get(id).map(|r| (r, *set)));
        let lend_rows = lend_rows.chain(moved_native.iter().zip(moved_native_set.iter()).map(|(r, set)| (r, *set)));
        for (row, set) in lend_rows {
            if let Some(note) = lend_note(t, &st, row, &to, set) {
                say.out(&note);
            }
        }
        let moved = moved_legacy.iter().filter_map(|(id, _, _)| rows.get(id)).chain(&moved_native);
        say_unstarted(t, &mut say, &to, moved);
    }
    if !err_ids.is_empty() {
        say.code = 3;
        if moved_legacy.is_empty() && native_ids.is_empty() {
            say.err(&format!(
                "fab task handoff: nothing moved; {} of {} ids did not",
                err_ids.len(),
                rids.len()
            ));
        }
    }
    Ok(say)
}

enum LegacyMoved {
    Moved { status: String, title: String, set_by_hand: bool },
    Unchanged(String),
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Authority {
    Caller,
    Sweep,
}

#[allow(clippy::too_many_arguments)] // the record, settings, union, row, recipient, actor, reason and authority
fn legacy_handoff(
    t: &Tasks,
    st: &Settings,
    rows: &crate::union::Rows,
    rid: &str,
    to: &str,
    by: &str,
    because: Option<&str>,
    authority: Authority,
) -> Result<LegacyMoved, String> {
    let paths = crate::union::Paths::of(st)?;
    let (ledger, held) = legacy::home(rows, &paths, rid)?;
    let now = crate::clock::now();
    let note = because
        .map(|b| b.split_whitespace().collect::<Vec<_>>().join(" "))
        .unwrap_or_default();
    let mut unchanged = false;
    let mut out_status = String::new();
    let mut out_title = String::new();
    let mut out_set_by_hand = false;
    let mut committed_row: Option<Row> = None;
    let wrote = t.legacy_amend(st, &ledger, &held, |prev| {
        if !legacy::open(prev) {
            return Err(format!("{rid} is {}; nothing to hand off", s(prev, "status")));
        }
        let old = s(prev, "owner").trim().to_owned();
        if old.eq_ignore_ascii_case(to) {
            unchanged = true;
            return Ok(None);
        }
        // The sweep chose a recipient from the owner's state and the project's lead before it took
        // the ledger lock. A later assignment or project change belongs to the next pass.
        if authority == Authority::Sweep && !rows.rows.get(rid).is_some_and(|seen| {
            owner_of(seen) == owner_of(prev) && verbs::tagged_project(seen) == verbs::tagged_project(prev)
        }) {
            return Err(format!("{rid} owner or project changed since the sweep read it"));
        }
        if authority == Authority::Caller && !may_move(t.root(), st, prev, by) {
            let shown_old = if old.is_empty() { "none" } else { old.as_str() };
            return Err(format!(
                "only the row owner ({shown_old}), project lead or integrator may hand {rid} off"
            ));
        }
        if let Some(why) = private_abroad_refusal(t, prev, to) {
            return Err(why);
        }
        let text = format!(
            "handed from {} to {to}{}",
            if old.is_empty() { "nobody" } else { old.as_str() },
            if note.is_empty() { String::new() } else { format!(": {note}") }
        );
        let refs: Vec<Value> = prev
            .get("refs")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
            .filter(|r| !r.as_str().is_some_and(|s| s.starts_with(CLAIM_REF)))
            .cloned()
            .collect();
        let mut comments: Vec<Value> = prev
            .get("comments")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default();
        comments.push(json!({"ts": now, "by": by, "text": text, "door": null}));
        let mut new = legacy::derived(prev, now);
        new.insert("owner".into(), Value::from(to));
        new.insert("custody_updated".into(), Value::from(now));
        new.insert("refs".into(), Value::Array(refs));
        new.insert("comments".into(), Value::Array(comments));
        if authority == Authority::Caller && lend_label_by_hand(t, st, prev, by, to) {
            out_set_by_hand = true;
            let labels = new.entry("labels").or_insert_with(|| Value::Array(Vec::new()));
            if let Some(items) = labels.as_array_mut() {
                if !items.iter().any(|l| l.as_str() == Some("lend")) {
                    items.push(Value::from("lend"));
                }
            }
        }
        crate::automeld::prepare(&mut new, "handoff", by, st);
        out_status = s(&new, "status").to_owned();
        out_title = s(&new, "title").to_owned();
        committed_row = Some(new.clone());
        Ok(Some(new))
    })?;
    if unchanged || !wrote {
        return Ok(LegacyMoved::Unchanged(verbs::said(
            &format!("fab task handoff {rid}"),
            &format!("{to}'s"),
        )));
    }
    if let Some(committed) = committed_row.as_ref() {
        let target = crate::automeld::LegacyTarget { ledger: &ledger, held: &held, rid };
        let _ = crate::automeld::after_legacy(t, st, &target, committed, "handoff", by);
    }
    Ok(LegacyMoved::Moved { status: out_status, title: out_title, set_by_hand: out_set_by_hand })
}

/// The one `[ACT]` notice a handoff call sends its new owner, naming every row it took (`listed`), and the line the caller
/// prints about it; nobody is told when the actor hands rows to itself.
fn tell_new_owner(t: &Tasks, to: &str, by: &str, because: Option<&str>, ids: &[&str], listed: &str, extra: Option<&str>) -> String {
    if to.eq_ignore_ascii_case(by) {
        return "you hold it yourself, so nobody is told".to_owned();
    }
    let because = because.map(|b| b.split_whitespace().collect::<Vec<_>>().join(" ")).filter(|b| !b.is_empty());
    let tail = extra.map(str::trim).filter(|e| !e.is_empty()).map(|e| format!(" {e}")).unwrap_or_default();
    post_with(t, to, &format!("{}{}", act_text(ids, by, because.as_deref(), listed), tail))
}

pub(crate) fn post_with(t: &Tasks, owner: &str, text: &str) -> String {
    post_dm(t, owner, text, None, None)
}

pub(crate) fn post_keyed_next(t: &Tasks, owner: &str, text: &str, key: &str, next: Option<&str>) -> String {
    post_dm(t, owner, text, Some(key), next)
}

fn post_dm(t: &Tasks, owner: &str, text: &str, key: Option<&str>, next: Option<&str>) -> String {
    let store = t.chat_store();
    let seed = fleetd_chat::agreement::load_machine_seed(&store).ok().flatten();
    let raw_room = fleetd_chat::store::dm_room(owner);
    let room = store.resolve_dm_target(&raw_room).unwrap_or(raw_room);
    // A machine row in a DM room reaches a seat's conversation only when it names the seat (fleetd_chat deliverable.rs).
    let addressed = fleetd_chat::store::address_dm_text(owner, text);
    match fleetd_chat::post::machine_row_next(&store, &room, SENDER, &addressed, seed.as_ref(), key, next) {
        Ok(row) => format!(
            "{owner} is told in its inbox (`fleet chat read --dm`), DM {}",
            row.id.unwrap_or_default()
        ),
        Err(fleetd_chat::error::ChatError::KeyReused(_)) => {
            format!("{owner} was already told in its inbox (`fleet chat read --dm`)")
        }
        Err(why) => format!("{owner} is NOT told: the DM did not leave (ChatError: {why}); tell it yourself"),
    }
}

/// The name a handoff routes to, and the line saying so when it is not the name typed: the seat's current name after a
/// rename, or its cover while it rests, is walled or is gone and the setting names one (`who_is_now`). A name no record
/// knows stays as typed for the roster check to refuse by name; a record that does not read refuses, naming what.
fn routed_name(t: &Tasks, to: &str) -> Result<(String, Option<String>), String> {
    let to = to.trim();
    if to.eq_ignore_ascii_case("unowned") {
        return Ok((to.to_owned(), None));
    }
    match t.who_is_now(to) {
        Err(why) => Err(format!("who {} is now is UNKNOWN, so nothing was written: {why}", text::repr(to))),
        Ok(fleetd_seats::duty::Resolved::Unknown) => Ok((to.to_owned(), None)),
        Ok(fleetd_seats::duty::Resolved::Known(now)) => {
            let target = now.route_to().to_owned();
            let note = (!target.eq_ignore_ascii_case(to)).then(|| {
                if now.renamed() && target == now.current {
                    format!("{to} is now {target}: routed there")
                } else {
                    format!("{to} is now {} ({:?}): routed to its cover {target}", now.current, now.state)
                }
            });
            Ok((target, note))
        }
    }
}

fn resolve_owner(roster: &dyn Roster, to: &str) -> Result<String, String> {
    let to = to.trim();
    if to.to_lowercase() == "unowned" {
        return Ok(to.to_owned());
    }
    match roster.known(to) {
        None => Err(format!(
            "the seat roster is UNKNOWN, so owner {} can't be checked — nothing was written",
            text::repr(to)
        )),
        Some(false) => Err(format!(
            "owner {} is not a seat on the roster — name the seat that takes this",
            text::repr(to)
        )),
        Some(true) => Ok(to.to_owned()),
    }
}

fn lends(t: &Tasks, st: &Settings, row: &Row, by: &str, to: &str) -> Option<(String, String)> {
    let state_root = t.seat_domain().state_root;
    let (project, key_of_row, theirs) = abroad(t, row, to)?;
    if row_is_private(t.root(), &crate::resident::values(t.root()), row) {
        return None;
    }
    let lead = t.project_lead(project).ok()?;
    let integrator = !st.integrator_seat.is_empty() && seat_matches(&st.integrator_seat, by, t.root());
    let seats_lead = || {
        let role = fleetd_seats::keycheck::recorded_role(t.root(), &state_root, by).ok().flatten()?;
        let words = crate::resident::values(t.root()).get("seats.role_grants").cloned();
        let gives = fleetd_seats::identity::role_grants(words.as_ref(), &role).ok()?;
        (gives.contains(&fleetd_seats::identity::DELEGATE_BY) && home_of(t, by) == Some(theirs)).then_some(())
    };
    (by != to && (by.eq_ignore_ascii_case(&lead) || integrator || seats_lead().is_some())).then_some((lead, key_of_row))
}

pub const HANDED_LAND: &str = "handed_land";

fn seat_matches(a: &str, b: &str, root: &Path) -> bool {
    let (a, b) = (a.trim(), b.trim());
    if a.is_empty() || b.is_empty() {
        return false;
    }
    if a.eq_ignore_ascii_case(b) {
        return true;
    }
    let names = fleetd_seats::record::current_names(root);
    let a_now = names.get(&a.to_ascii_lowercase()).map(String::as_str).unwrap_or(a);
    let b_now = names.get(&b.to_ascii_lowercase()).map(String::as_str).unwrap_or(b);
    a_now.eq_ignore_ascii_case(b_now)
}

fn on_project_team(root: &Path, key: &str, seat: &str) -> bool {
    let team = fleetd_seats::team::home_policy(root).and_then(|p| fleetd_seats::team::team_of(root, key, &p));
    team.ok().flatten().is_some_and(|t| {
        t.members.iter().any(|m| m["seat"].as_str().is_some_and(|s| seat_matches(s, seat, root)))
    })
}

fn is_lead_or_integrator(root: &Path, st: &Settings, project_key: &str, seat: &str) -> bool {
    if seat.trim().is_empty() {
        return false;
    }
    if !st.integrator_seat.is_empty() && seat_matches(&st.integrator_seat, seat, root) {
        return true;
    }
    let team = fleetd_seats::team::home_policy(root).and_then(|p| fleetd_seats::team::team_of(root, project_key, &p));
    team.ok().flatten().and_then(|t| t.lead()).is_some_and(|lead| seat_matches(&lead, seat, root))
}

fn grants_land_for(t: &Tasks, st: &Settings, row: &Row, by: &str, to: &str) -> Option<(String, String, String)> {
    if to.eq_ignore_ascii_case("unowned") || seat_matches(by, to, t.root()) {
        return None;
    }
    let project = verbs::tagged_project(row)?;
    let key = crate::custodyserve::project_key(t.root(), Some(project)).unwrap_or_else(|| project.to_owned());
    if !is_lead_or_integrator(t.root(), st, &key, by) || on_project_team(t.root(), &key, to) {
        return None;
    }
    Some((to.to_owned(), by.to_owned(), key))
}

pub fn project_lead_for(root: &Path, project: &str) -> Option<String> {
    let key = crate::custodyserve::project_key(root, Some(project)).unwrap_or_else(|| project.trim().to_owned());
    let team = fleetd_seats::team::home_policy(root).and_then(|p| fleetd_seats::team::team_of(root, &key, &p));
    team.ok().flatten().and_then(|t| t.lead())
}

/// Whether `row` carries a genuine cross-project landing handoff from `project`'s lead or integrator to `seat`
/// (checked even after the row closes so post-land notifications still reach `project`'s lead). Returns the granter.
pub fn row_handed_land_by(root: &Path, row: &Row, project: &str, seat: &str) -> Option<String> {
    let grant = row.get(HANDED_LAND)?.as_object()?;
    let h_to = grant.get("to")?.as_str()?.trim();
    let h_by = grant.get("by")?.as_str()?.trim();
    let h_proj = grant.get("project")?.as_str()?.trim();
    if h_to.is_empty() || h_by.is_empty() || h_proj.is_empty() || seat_matches(h_by, h_to, root) {
        return None;
    }
    let canon = |raw: &str| crate::custodyserve::project_key(root, Some(raw)).unwrap_or_else(|| raw.trim().to_owned());
    let target = canon(project);
    let tagged = verbs::tagged_project(row).map(canon)?;
    if target.is_empty() || tagged != target || canon(h_proj) != target {
        return None;
    }
    if !seat_matches(h_to, seat, root) {
        return None;
    }
    let st = Settings::load(root).ok()?;
    is_lead_or_integrator(root, &st, &target, h_by).then(|| h_by.to_owned())
}

pub fn row_grants_land(root: &Path, row: &Row, project: &str, seat: &str) -> bool {
    if closed(row) || !seat_matches(owner_of(row), seat, root) {
        return false;
    }
    let claimed_by_other = row.get("refs").and_then(Value::as_array).is_some_and(|refs| {
        refs.iter()
            .filter_map(Value::as_str)
            .filter_map(|r| r.strip_prefix(CLAIM_REF))
            .any(|holder| !seat_matches(holder, seat, root))
    });
    if claimed_by_other {
        return false;
    }
    row_handed_land_by(root, row, project, seat).is_some()
}

/// The key of the project `seat`'s record names.
fn home_of(t: &Tasks, seat: &str) -> Option<String> {
    let home = fleetd_seats::keycheck::recorded_lending_facts(t.root(), &t.seat_domain().state_root, seat).ok().flatten()?.0?;
    Some(crate::custodyserve::project_key(t.root(), Some(&home)).unwrap_or(home))
}

/// Where `to` is an agent of another project than `row`'s: the row's project, its key and the agent's project's key.
fn abroad<'r>(t: &Tasks, row: &'r Row, to: &str) -> Option<(&'r str, String, String)> {
    let project = verbs::tagged_project(row)?;
    let key = crate::custodyserve::project_key(t.root(), Some(project)).unwrap_or_else(|| project.to_owned());
    let theirs = home_of(t, to).filter(|p| *p != key)?;
    Some((project, key, theirs))
}

fn private_abroad_refusal(t: &Tasks, row: &Row, to: &str) -> Option<String> {
    let (project, ..) = abroad(t, row, to)?;
    if !row_is_private(t.root(), &crate::resident::values(t.root()), row) {
        return None;
    }
    let id = s(row, "id");
    Some(format!(
        "{id}: {project} is private, so it is never lent; {to} cannot begin it here. Hand it to an agent of {project}, or its lead takes it"
    ))
}

/// One line to the lead of the row's project when its row goes to an agent of another one by somebody else's hand.
fn tell_lead(t: &Tasks, row: &Row, by: &str, to: &str) {
    let Some((project, ..)) = abroad(t, row, to) else { return };
    let Ok(lead) = t.project_lead(project) else { return };
    if lead.eq_ignore_ascii_case(by) || lead.eq_ignore_ascii_case(to) {
        return;
    }
    let lander = Some(s(row, "lander")).filter(|l| !l.is_empty()).map_or_else(|| "nobody is named to land it".to_owned(), |l| format!("{l} is its lander"));
    post_with(t, &lead, &format!("[FYI] {} of your project {project} is {to}'s now, handed by {by}; {lander}.", s(row, "id")));
}

/// Single, bulk, mixed and sweep writes all take custody before the record. The snapshot used for routing or
/// batch admission is also the CAS expectation: a later claim or owner change must not be overwritten.
#[allow(clippy::too_many_arguments)] // the record, settings, row, recipient, actor, authority, note and clock
fn move_native(
    t: &Tasks,
    st: &Settings,
    rec: &Row,
    to: &str,
    by: &str,
    authority: Authority,
    note: String,
    now: f64,
) -> Result<Option<Row>, String> {
    move_native_with_lander(t, st, rec, to, by, authority, note, None, None, now)
}

#[allow(clippy::too_many_arguments)]
fn move_native_with_lander(
    t: &Tasks,
    st: &Settings,
    rec: &Row,
    to: &str,
    by: &str,
    authority: Authority,
    note: String,
    lander: Option<&str>,
    reader: Option<&str>,
    now: f64,
) -> Result<Option<Row>, String> {
    let rid = s(rec, "id");
    if closed(rec) {
        return Err(format!("{rid} is {} — add it again to reopen", s(rec, "state")));
    }
    if let Some(why) = private_abroad_refusal(t, rec, to) {
        return Err(why);
    }
    if let Some(why) = (authority == Authority::Caller).then(|| grant_refusal(t.root(), st, rec, by, to)).flatten() {
        return Err(why);
    }
    let lent = (authority == Authority::Caller).then(|| lends(t, st, rec, by, to)).flatten();
    let land_grant = (authority == Authority::Caller).then(|| grants_land_for(t, st, rec, by, to)).flatten();
    let lend_label = (authority == Authority::Caller).then(|| lend_label_by_hand(t, st, rec, by, to)).unwrap_or(false);
    let moved = Store::open(t.root(), st).task_handoff(rid, by, to, || {
        let mut new = rec.clone();
        // A forced claim changes the exclusive mark, not `owner`. Returning it to the nominal owner is
        // therefore a real move. Retire its witness with the mark so a later plain claim stays ordinary.
        let mut released = false;
        if !s(rec, "force_receipt").is_empty() {
            if let Some(refs) = new.get_mut("refs").and_then(Value::as_array_mut) {
                let before = refs.len();
                refs.retain(|r| {
                    r.as_str().and_then(|r| r.strip_prefix(CLAIM_REF))
                        .is_none_or(|holder| holder.eq_ignore_ascii_case(to))
                });
                released = refs.len() != before;
            }
            if released {
                new.remove("force_receipt");
            }
        }
        // A row already the agent's is written again only to mark a loan or landing grant it does not carry yet.
        let grant_doc = land_grant.as_ref().map(|(gt, gb, gp)| json!({"to": gt, "by": gb, "project": gp}));
        let unmarked = lent.as_ref().is_some_and(|(_, project)| s(rec, "lent") != format!("{to}@{project}"))
            || grant_doc.as_ref().is_some_and(|g| rec.get(HANDED_LAND) != Some(g))
            || (lend_label && !row_allows_lend(rec));
        if s(rec, "owner") == to && !released && !unmarked {
            // No publish CAS on this path: don't report "already yours" if a force won the lock first.
            return t.with_record(|record| {
                record.refresh()?;
                if record.full(rid)?.as_ref() != Some(rec) {
                    return Err(format!("{rid} changed under this write; read it again"));
                }
                Ok((None, false))
            });
        }
        if let Some(refs) = new.get_mut("refs").and_then(Value::as_array_mut) {
            refs.retain(|r| {
                r.as_str().and_then(|r| r.strip_prefix(CLAIM_REF))
                    .is_none_or(|holder| seat_matches(holder, to, t.root()))
            });
        }
        revise_owner(&mut new, to, by, note, now)?;
        match &lent {
            Some((_, project)) => { new.insert("lent".into(), Value::from(format!("{to}@{project}"))); }
            None => { new.remove("lent"); }
        }
        if lend_label {
            let labels = new.entry("labels").or_insert_with(|| Value::Array(Vec::new()));
            if let Some(items) = labels.as_array_mut() {
                if !items.iter().any(|l| l.as_str() == Some("lend")) {
                    items.push(Value::from("lend"));
                }
            }
        }
        match grant_doc {
            Some(doc) => { new.insert(HANDED_LAND.into(), doc); }
            None => { new.remove(HANDED_LAND); }
        }
        match lent.as_ref().map(|(lead, _)| lead.as_str()).or(lander).map(str::trim).filter(|l| !l.is_empty()) {
            Some(lead) => { new.insert("lander".into(), Value::from(lead)); }
            None => { new.remove("lander"); }
        }
        if let Some(keeper) = reader {
            if let Some(refs) = new.entry("refs").or_insert_with(|| Value::Array(Vec::new())).as_array_mut() {
                if !refs.iter().any(|r| r.as_str().is_some_and(|r| r.starts_with(crate::places::READER))) {
                    refs.push(Value::from(format!("{}{keeper}", crate::places::READER)));
                }
            }
        }
        new.insert("custody_updated".into(), Value::from(now));
        // Only a real handoff starts a fresh reminder clock, not a seat rename or its undo.
        for key in ["told", "led", "paged"] {
            new.insert(key.into(), Value::Null);
        }
        crate::automeld::prepare(&mut new, "handoff", by, st);
        let row = t.with_record(|record| record.locked(|r| r.publish(new, Expect::Row(rec))))?;
        Ok((Some(row), true))
    })?;
    if let Some(row) = &moved {
        tell_lead(t, row, by, to);
    }
    Ok(moved)
}

fn claims_falling(row: &Row, to: &str, root: &Path) -> Vec<String> {
    row.get("refs")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
        .filter_map(|r| r.strip_prefix(CLAIM_REF))
        .map(str::trim)
        .filter(|holder| !holder.is_empty() && !seat_matches(holder, to, root))
        .map(str::to_owned)
        .collect()
}

fn claim_tell_text(ids: &[&str], to: &str) -> String {
    format!("{} went to {to}, stop there", ids.join(", "))
}

fn claim_answer_lines(falls: &[(String, Vec<String>)]) -> Vec<String> {
    let mut by_seat: BTreeMap<String, Vec<String>> = BTreeMap::new();
    for (rid, holders) in falls {
        for holder in holders {
            by_seat.entry(holder.clone()).or_default().push(rid.clone());
        }
    }
    by_seat
        .into_iter()
        .map(|(seat, rids)| {
            let many = rids.len() > 1;
            format!("  {} {} claimed by {seat}, told", rids.join(", "), if many { "were" } else { "was" })
        })
        .collect()
}

fn tell_claim_falls(t: &Tasks, claims: &[(String, Vec<String>)], to: &str) -> Vec<String> {
    let mut by_seat: BTreeMap<String, Vec<String>> = BTreeMap::new();
    for (rid, holders) in claims {
        for holder in holders {
            by_seat.entry(holder.clone()).or_default().push(rid.clone());
        }
    }
    by_seat
        .into_iter()
        .map(|(seat, rids)| {
            let ids: Vec<&str> = rids.iter().map(String::as_str).collect();
            format!("  {}", post_with(t, &seat, &claim_tell_text(&ids, to)))
        })
        .collect()
}

fn say_claim_falls(say: &mut Say, t: &Tasks, claims: &[(String, Vec<String>)], to: &str) {
    for line in tell_claim_falls(t, claims, to) {
        say.out(&line);
    }
}

/// Shared owner revision: the state stays put, `rev` rises, `touched` moves.
fn revise_owner(row: &mut Row, to: &str, by: &str, note: String, now: f64) -> Result<(), String> {
    invariants(row)?;
    let rev = row.get("rev").and_then(Value::as_u64).unwrap_or(1);
    for (k, v) in [
        ("owner", Value::from(to)),
        ("touched", Value::from(now)),
        ("rev", Value::from(rev.checked_add(1).ok_or("task revision exhausted")?)),
    ] {
        row.insert(k.into(), v);
    }
    verbs::stamp(row, "handoff", by, Value::from(note), now);
    Ok(())
}

/// What a bulk handoff says about its rows: the batch's `--because`, a reason per row where the caller named one (the
/// daily sweep's dead-seat notice names each row's seat and verdict), and whether the [ACT] notice to the new owner is
/// posted here (the sweep posts its own notice in its own name, so it passes `act: false`).
struct Notice<'a> {
    because: Option<&'a str>,
    why: &'a BTreeMap<String, String>,
    act: bool,
}

impl Notice<'_> {
    fn of(&self, id: &str, to: &str) -> String {
        self.why
            .get(id)
            .cloned()
            .or_else(|| self.because.map(str::to_owned))
            .unwrap_or_else(|| format!("handed to {to}"))
    }
}

fn many(t: &Tasks, st: &Settings, rids: &[String], to: &str, by: &str, authority: Authority, notice: &Notice<'_>) -> Result<(Say, Vec<Row>, Vec<bool>), String> {
    let mut say = Say::default();
    // Release the snapshot lock before taking custody for any row.
    let rows = t.with_record(|record| {
        record.refresh()?;
        rids.iter().map(|rid| record.full(rid)).collect::<Result<Vec<_>, _>>()
    })?;
    let now = crate::clock::now();
    let mut errs: Vec<(String, String)> = Vec::new();
    let mut moved: Vec<Row> = Vec::new();
    let mut set_by_hand: Vec<bool> = Vec::new();
    let mut prev: Vec<(String, Vec<Row>)> = Vec::new();
    let mut carried: Vec<(String, String)> = Vec::new();
    let mut claims: Vec<(String, Vec<String>)> = Vec::new();
    let read_rows: Vec<Option<Row>> = rows.clone();
    for (rid, rec) in rids.iter().zip(rows) {
        let Some(rec) = rec else {
            errs.push((rid.clone(), format!("no follow-through record {rid}")));
            continue;
        };
        let this_set_by_hand = (authority == Authority::Caller).then(|| lend_label_by_hand(t, st, &rec, by, to)).unwrap_or(false);
        let falling = claims_falling(&rec, to, t.root());
        match move_native(t, st, &rec, to, by, authority, notice.of(rid, to), now) {
            Ok(None) => errs.push((rid.clone(), format!("{to}'s already"))),
            Ok(Some(row)) => {
                let _ = crate::automeld::after_native(t, st, s(&row, "id"), "handoff", by);
                let old = s(&rec, "owner").to_owned();
                carried.push((s(&row, "id").to_owned(), old.clone()));
                if !old.is_empty() && old != by && old != to {
                    match prev.iter_mut().find(|(o, _)| *o == old) {
                        Some((_, rows)) => rows.push(row.clone()),
                        None => prev.push((old, vec![row.clone()])),
                    }
                }
                if !falling.is_empty() {
                    claims.push((s(&row, "id").to_owned(), falling));
                }
                set_by_hand.push(this_set_by_hand);
                moved.push(row);
            }
            Err(why) => errs.push((s(&rec, "id").to_owned(), why)),
        }
    }
    for row in &moved {
        say.out(&format!("{} {} [{}]", s(row, "id"), s(row, "ev"), s(row, "state")));
    }
    let carried_notes: Vec<String> = if notice.act && authority == Authority::Caller {
        crate::resident::lanefill::with_pass_scope(|| {
            carried.iter().filter_map(|(rid, old)| helper_note(t, rid, old)).collect()
        })
    } else {
        Vec::new()
    };
    for note in &carried_notes {
        say.out(note);
    }
    for (rid, why) in &errs {
        say.err(&format!("fab task handoff: {rid} did NOT move to {to}: {why}"));
    }
    // ONE notice to the new owner, naming every row it took (the single-id [ACT], batched); a call that also moved legacy
    // rows (`act` false) sends that one notice itself, naming both. The `listing`'s "due" part is a row's reason when the
    // caller named one (the sweep's: the seat it left and the verdict that seat reads).
    if notice.act && !moved.is_empty() && to != by {
        let ids: Vec<&str> = moved.iter().map(|r| s(r, "id")).collect();
        let listed: Vec<String> = moved.iter().map(|r| listing_for(r, notice.why)).collect();
        let mut text = act_text(&ids, by, notice.because, &listed.join("; "));
        let bnotes: Vec<String> = moved.iter().filter_map(|r| brief_note_for(t, r, to)).collect();
        if !bnotes.is_empty() {
            text.push(' ');
            text.push_str(&bnotes.join(" "));
        }
        if !carried_notes.is_empty() {
            text.push(' ');
            text.push_str(&carried_notes.join(" "));
        }
        say.out(&format!("  {}", post_with(t, to, &text)));
    }
    if !claims.is_empty() {
        for line in claim_answer_lines(&claims) {
            say.out(&line);
        }
        say_claim_falls(&mut say, t, &claims, to);
    }
    // ONE notice per previous holder, naming every row it gave up.
    for (owner, rows) in &prev {
        let ids: Vec<&str> = rows.iter().map(|r| s(r, "id")).collect();
        let listed: Vec<String> = rows.iter().map(|r| listing_for(r, notice.why)).collect();
        let text = fyi_text(&ids, to, notice.because, &listed.join("; "));
        say.out(&format!("  {}", post_with(t, owner, &text)));
    }
    if !errs.is_empty() && moved.is_empty() {
        let read_back = read_rows
            .iter()
            .filter_map(|row| row.as_ref())
            .map(|row| format!("{}: {}", s(row, "id"), state_word(row).unwrap_or("unknown")))
            .collect::<Vec<_>>()
            .join("; ");
        let state = if read_back.is_empty() { String::new() } else { format!("; the record reads back: {read_back}") };
        say.err(&format!(
            "fab task handoff: nothing moved; {} of {} id{} did not{state}",
            errs.len(),
            rids.len(),
            if rids.len() == 1 { "" } else { "s" }
        ));
        say.code = 3;
    } else if !errs.is_empty() {
        let mut names: Vec<&str> = errs.iter().map(|(r, _)| r.as_str()).collect();
        names.sort_unstable();
        say.err(&format!(
            "fab task handoff: {} of {} moved; {} did not: {}",
            moved.len(),
            rids.len(),
            errs.len(),
            names.join(", ")
        ));
        say.code = 3;
    }
    Ok((say, moved, set_by_hand))
}

fn act_text(ids: &[&str], by: &str, because: Option<&str>, listed: &str) -> String {
    let many = ids.len() > 1;
    let head = format!(
        "[ACT] {} {} yours now: {} handed {} to you{}.",
        ids.join(", "),
        if many { "are" } else { "is" },
        by,
        if many { "them" } else { "it" },
        because.map(|b| format!(" ({b})")).unwrap_or_default()
    );
    format!("{head} {listed}")
}

fn fyi_text(ids: &[&str], to: &str, because: Option<&str>, listed: &str) -> String {
    let many = ids.len() > 1;
    let head = format!(
        "[FYI] {} {} no longer yours: {} took {} over{}.",
        ids.join(", "),
        if many { "are" } else { "is" },
        to,
        if many { "them" } else { "it" },
        because.map(|b| format!(" ({b})")).unwrap_or_default()
    );
    format!("{head} {listed}")
}

fn listing(rows: &[Row]) -> String {
    rows.iter()
        .map(|r| format!("{} ({})", s(r, "id"), sentence(r)))
        .collect::<Vec<_>>()
        .join("; ")
}

/// One row's `ID (...)` inside a notice: its reason where the caller named one (the sweep's dead-seat notice), else its
/// next step and due.
fn listing_for(row: &Row, why: &BTreeMap<String, String>) -> String {
    let tail = match why.get(s(row, "id")) {
        Some(w) => w.clone(),
        None => sentence(row),
    };
    format!("{} ({})", s(row, "id"), tail)
}

pub(crate) fn sentence(row: &Row) -> String {
    let step = verbs::label(row);
    let due = row.get("due").filter(|v| !v.is_null());
    match due {
        Some(v) => format!("{step}; due {}", clock_due(v)),
        None => {
            let recheck = row.get("recheck_s").and_then(Value::as_f64).unwrap_or(0.0);
            format!(
                "{step}; due none, recheck every {}",
                crate::clock::ago(-recheck).replace(" from now", "")
            )
        }
    }
}

fn clock_due(v: &Value) -> String {
    match v {
        Value::String(s) => s.clone(),
        Value::Number(n) => n.as_f64().map(crate::clock::iso).unwrap_or_default(),
        _ => String::new(),
    }
}

fn invariants(rec: &Row) -> Result<(), String> {
    let rid = s(rec, "id");
    let has_due = rec.get("due").is_some_and(|v| !v.is_null());
    let has_recheck = rec.get("recheck_s").is_some_and(|v| !v.is_null());
    if !has_due && !has_recheck {
        return Err(format!(
            "refused: that would leave {rid} with no due time and no recheck time"
        ));
    }
    if rec.get("check").is_some_and(|v| !v.is_null()) && !has_recheck {
        return Err("a check reruns on --recheck DUR; give one".to_owned());
    }
    if s(rec, "kind") == "task" && s(rec, "next").is_empty() {
        return Err("refused: a task needs its next act".to_owned());
    }
    Ok(())
}

fn tell(t: &Tasks, row: &Row, by: &str, because: Option<&str>) -> String {
    tell_with_note(t, row, by, because, None)
}

fn tell_with_note(t: &Tasks, row: &Row, by: &str, because: Option<&str>, extra: Option<&str>) -> String {
    let rid = s(row, "id");
    if s(row, "owner") == by {
        return "you hold it yourself, so nobody is told".to_owned();
    }
    let tail = extra.map(|e| format!(" {e}")).unwrap_or_default();
    let text = format!(
        "[ACT] {rid} is yours now: {by} handed it to you{}. {}.{tail}",
        because.map(|b| format!(" ({b})")).unwrap_or_default(),
        sentence(row)
    );
    post_with(t, s(row, "owner"), &text)
}

pub fn lies_in(row: &Value, realm: &fleetd_seats::realms::Claim) -> bool {
    let mut paths = paths_of(row).peekable();
    paths.peek().is_some() && paths.all(|p| realm.covers(p).is_some())
}

/// The paths the refs of `row` name.
fn paths_of(row: &Value) -> impl Iterator<Item = &str> {
    row["refs"].as_array().into_iter().flatten().filter_map(Value::as_str).map(str::trim)
        .filter(|r| !r.starts_with("task/"))
        .map(|r| r.rsplit_once(':').filter(|(_, at)| at.bytes().all(|b| b.is_ascii_digit() || b == b'-')).map_or(r, |(p, _)| p))
        .filter(|p| crate::commitproof::path_ref(p) || names_dir(p))
}

/// The awake seat other than `to` whose area holds a path of `row`, the longest claim first; None where `to` holds them all.
fn keeper_of_row(t: &Tasks, row: &Value, to: &str) -> Option<String> {
    let state_root = t.seat_domain().state_root.clone();
    let chat = state_root.join("chat");
    let now = crate::clock::now();
    let claims = fleetd_seats::realms::Realms { global: t.root(), state_root: &state_root, chat_dir: Some(&chat), setting: &|_| None, now }.claims();
    if claims.iter().any(|c| c.seat == to && lies_in(row, c)) {
        return None;
    }
    let found = keepers(row, &claims, to).find_map(|seat| fleetd_seats::lead::reached(t.root(), Some(&chat), seat, now));
    found
}

/// The seats other than `not` whose areas hold a path of `row`, the longest claim first.
fn keepers<'a>(row: &'a Value, claims: &'a [fleetd_seats::realms::Claim], not: &str) -> impl Iterator<Item = &'a str> {
    let mut held: Vec<(usize, &str)> = paths_of(row)
        .flat_map(|p| claims.iter().filter(|c| c.seat != not).filter_map(move |c| Some((c.covers(p)?, c.seat.as_str()))))
        .collect();
    held.sort_by(|a, b| b.0.cmp(&a.0).then_with(|| a.1.cmp(b.1)));
    held.into_iter().map(|(_, seat)| seat)
}

/// Who of the area takes `rid` from `owner`, put to rest by order: an awake agent of the row's project or of the owner's
/// whose area holds a path of the row and that takes handed work. None, the row's project lead: a row with a write grant
/// follows the authored lead alone.
fn area_taker(t: &Tasks, rid: &str, owner: &str) -> Option<String> {
    if write_granted(t.root(), rid) {
        return None;
    }
    let row = Value::Object(t.with_record(|record| {
        record.refresh()?;
        record.full(rid)
    }).ok()??);
    let state_root = t.seat_domain().state_root;
    let chat = state_root.join("chat");
    let now = crate::clock::now();
    let claims = fleetd_seats::realms::Realms { global: t.root(), state_root: &state_root, chat_dir: Some(&chat), setting: &|_| None, now }.claims();
    let key = |p: &str| crate::custodyserve::project_key(t.root(), Some(p)).unwrap_or_else(|| p.to_owned());
    let home = |seat: &str| fleetd_seats::keycheck::recorded_lending_facts(t.root(), &state_root, seat).ok().flatten()?.0.map(|p| key(&p));
    let of = [row.as_object().and_then(verbs::tagged_project).map(key), home(owner)];
    let found = keepers(&row, &claims, owner)
        .filter_map(|seat| fleetd_seats::lead::reached(t.root(), Some(&chat), seat, now))
        .find(|seat| !seat.eq_ignore_ascii_case(owner) && home(seat).is_some_and(|p| of.contains(&Some(p))) && recipient_refusal(t, seat).is_none());
    found
}

/// A directory inside a checkout: three plain segments or more, which no branch name of a lane has.
pub fn names_dir(r: &str) -> bool {
    let segs: Vec<&str> = r.trim_end_matches('/').split('/').collect();
    segs.len() >= 3 && !matches!(segs[0], "lane" | "helper" | "origin" | "refs")
        && segs.iter().all(|s| !matches!(*s, "" | "." | "..") && s.bytes().all(|c| c.is_ascii_alphanumeric() || matches!(c, b'_' | b'-' | b'.')))
}

pub fn hand_on(t: &Tasks, roster: &dyn Roster, measured: Option<&Path>, seen: &Value, to: &str, because: &str) -> Result<(), String> {
    let rid = seen["id"].as_str().unwrap_or_default();
    let from = seen.as_object().map_or("", crate::record::owner_of);
    match routed_name(t, to)? {
        (_, None) => {}
        (_, Some(note)) => return Err(note),
    }
    let to = resolve_owner(roster, to)?;
    if is_expert(t, &to) {
        match fleetd_seats::keycheck::recorded_area(t.root(), &t.seat_domain().state_root, &to).ok().flatten() {
            Some(area) if lies_in(seen, &fleetd_seats::realms::Claim::of(&to, &area)) => {}
            Some(area) => return Err(format!("{to} is an expert of {area:?}: the mover hands it no row outside it")),
            None => return Err(format!("{to} is an expert: the mover hands it no row")),
        }
    }
    if let Some(why) = recipient_refusal(t, &to) {
        return Err(why);
    }
    let row_project_raw = seen.get("project").and_then(Value::as_str)
        .or_else(|| seen.get("about").and_then(Value::as_str))
        .map(str::trim)
        .filter(|p| !p.is_empty());
    let row_project = row_project_raw.map(|p| crate::custodyserve::project_key(t.root(), Some(p)).unwrap_or_else(|| p.to_owned()));
    let lending_facts = fleetd_seats::keycheck::recorded_lending_facts(t.root(), &t.seat_domain().state_root, &to)?;
    let to_project = lending_facts.as_ref().and_then(|(proj, _)| proj.as_deref())
        .map(|p| crate::custodyserve::project_key(t.root(), Some(p)).unwrap_or_else(|| p.to_owned()));
    let cross_project = match (&row_project, &to_project) {
        (Some(rp), Some(tp)) => rp != tp,
        _ => false,
    };
    let lander = if cross_project {
        if let Some(why) = lending_facts.as_ref().and_then(|(_, training)| training.as_deref()) {
            let proj = row_project_raw.unwrap_or("another project");
            return Err(format!("{to} cannot take {rid} of {proj}: {why} (record marks chats_to_training)"));
        }
        let proj = row_project_raw.unwrap_or_default();
        Some(t.project_lead(proj)?)
    } else {
        None
    };
    let cutoff = crate::resident::rowclock::began_cutoff(&crate::resident::values(t.root()), seen["priority"].as_str(), crate::clock::now());
    let because = match crate::resident::rowclock::started(t.root(), measured, seen.as_object().ok_or("the row did not read")?, cutoff)? {
        crate::resident::rowclock::Began::Stands(why) => return Err(format!("it was started: {why}")),
        crate::resident::rowclock::Began::Left(left) if left.is_empty() => because.to_owned(),
        crate::resident::rowclock::Began::Left(left) => {
            let who = if from.is_empty() { "somebody" } else { from };
            format!("{because}; {who} began it and left {}: look there before building", left.join(", "))
        }
    };
    let reader = keeper_of_row(t, seen, &to);
    let because = match &reader {
        Some(keeper) => format!("{because}; {keeper} keeps that area and reads it"),
        None => because,
    };
    let because = because.as_str();
    let st = Settings::load(t.root())?;
    let rec = t.with_record(|record| {
        record.refresh()?;
        record.full(rid)
    })?;
    let rec = rec.ok_or("it lives in its project's own ledger, not in this record")?;
    if Some(&rec) != seen.as_object() {
        return Err("it changed since the tick read it".to_owned());
    }
    let note = format!("{} to {to}: {because}", if from.is_empty() { "nobody" } else { from });
    let falling = claims_falling(&rec, &to, t.root());
    let row = move_native_with_lander(t, &st, &rec, &to, SWEEP_BY, Authority::Sweep, note, lander.as_deref(), reader.as_deref(), crate::clock::now())?.ok_or("it is that seat's already")?;
    let _ = crate::automeld::after_native(t, &st, rid, "handoff", SWEEP_BY);
    tell(t, &row, SWEEP_BY, Some(because));
    // A row nobody held has nobody to tell.
    if !from.is_empty() {
        post_with(t, from, &fyi_text(&[rid], &to, Some(because), &listing(std::slice::from_ref(&row))));
    }
    if !falling.is_empty() {
        tell_claim_falls(t, &[(rid.to_owned(), falling)], &to);
    }
    Ok(())
}

// ---- the daily dead-seat sweep ---------------------------------------------------------------------------------------

/// What one sweep pass did: the rows it moved and why each other row stayed (a dead seat's project lead is dead,
/// unresolvable or not on the roster), what the handoff said about them, and what the pass could not do (a lead not on
/// the roster, a resting lead, and what the writes refused).
#[derive(Debug, Default)]
pub struct SweepReport {
    pub moved: usize,
    /// The rows handed back to their seat because the rest that sent them to its lead has ended (`return_rested_rows`).
    pub returned: usize,
    /// Each row that stayed, with the reason its lead was not taken: a dead, unread or unresolvable lead, or the
    /// handoff door's refusal (a resting lead, a roster that did not read).
    pub stayed: Vec<(String, String)>,
    /// What the handoff's notice said (its [ACT] line and the line about the DM that left), and what it could not do.
    pub said: Vec<String>,
    pub why: Vec<String>,
}

/// LEDGER FOLLOW-ON ITEM (2): the daily sweep of rows a dead seat holds. Every open row whose owner reads Gone or
/// Archived (DEAD_SEAT_STATES), or rests on a person's order (`ordered_rest`: the owner's or a lead's rest, never a
/// derived one, a lifted one or one past its `until`; `seats.rest_rows_to` hold leaves those rows for its resume, and
/// `return_rested_rows` hands them back when the rest ends), is
/// handed to that row's project lead (the lead `may_move` resolves) through the bulk
/// handoff `many`, ONE notice per recipient, and the notice names the reason for every row: the seat it leaves and the
/// verdict that seat reads.
///
/// A seat proven stopped but not dead (Asleep, Crashed or Saved only) whose last live harness is older than
/// `tasks.stopped_seat_rows_h` is swept the same way, its carried-over rows too, and is handed nothing as a lead
/// (`stopped_past`): it takes no work, so the rows it holds otherwise wait on capacity nobody reads.
///
/// A CARRIED-OVER row (one that lives only in its own ledger of the routed union, `legacy::pick`) held by a Gone or
/// Archived seat goes to the same lead the same way, written in its own ledger as `fab task handoff` writes one
/// (`legacy_handoff`), never copied into the native record. A carried-over row whose dead owner has a rest standing
/// (or one that does not read) stays, and says why in `stayed`: only native rows are handed back when a rest ends
/// (`return_rested_rows`). A live or rested seat's carried-over rows are never moved. The land meter's pass
/// (fleetd-gates land/lander/meter.rs `dead_seat_sweep`) runs this through duty 8's task door on duty 5's clock,
/// with no land bound.
///
/// The row stays where no lead can be resolved (no `about`/`project` tag, no registry entry, no authored lead): a
/// guessed recipient is worse than a stale row. A lead that reads Gone/Archived, no verdict or is not on the roster is
/// left holding nothing new (`recipient_refusal`, `resolve_owner`). The record is read once and written per recipient
/// under its lock; a row whose write is refused stays and is reported, never retried within the pass.
/// native-only: with `legacy::routed_open` beside it
pub fn dead_seat_sweep(t: &Tasks, roster: &dyn Roster) -> Result<SweepReport, String> {
    let st = Settings::load(t.root())?;
    let mut report = SweepReport::default();
    // The rows an ended rest sent to a lead go home first, so the hand-off below reads the record as they left it.
    return_rested_rows(t, &st, roster, &mut report)?;
    // One read of the record's open rows (each its id, owner and project tag). The record answers its rows newest first;
    // the sweep sorts them by id, so a lead is told of its rows in id order.
    let swept = |id: &str, r: &Row| (id.to_owned(), owner_of(r).to_owned(), verbs::tagged_project(r).unwrap_or_default().to_owned());
    let mut open = t.with_record(|record| {
        record.refresh()?;
        Ok(record.records().filter(|r| !closed(r) && !owner_of(r).is_empty()).map(|r| swept(s(r, "id"), r)).collect::<Vec<(String, String, String)>>())
    })?;
    // The carried-over rows: each open row that lives only in its own ledger of the routed union (`legacy::pick` reads it
    // Legacy), read with the record's lock free, as the handoff verb reads it. A union that does not read sweeps the
    // native record alone and says why.
    let carried = match t.union_rows(&st) {
        Ok(rows) => Some(rows),
        Err(why) => {
            report.why.push(format!("no carried-over row was swept: the routed task union is UNKNOWN ({why})"));
            None
        }
    };
    let mut carried_ids: BTreeSet<String> = BTreeSet::new();
    if let Some(rows) = &carried {
        let routed = t.with_record(|record| Ok(legacy::routed_open(rows, record).filter(|(_, r)| !owner_of(r).is_empty()).map(|(id, r)| swept(id, r)).collect::<Vec<_>>()))?;
        carried_ids.extend(routed.iter().map(|(id, _, _)| id.clone()));
        open.extend(routed);
    }
    open.sort_by(|a, b| a.0.cmp(&b.0));
    // Every seat verdict the sweep reads is the task door's own (`Tasks::seat_state`, the word `fleet seat state` reads):
    // the owners' here, each lead's below, one read per seat, never under the record's lock.
    let owners: Vec<String> = open.iter().map(|(_, owner, _)| owner.clone()).collect();
    let seats = seat_states(t, owners);
    // Each owner not read dead is asked once whether it rests on a person's order (one rest record read per seat).
    let mut rests: BTreeMap<String, Option<String>> = BTreeMap::new();
    // Each dead owner of a carried-over row is asked once whether a rest stands on it (any rest, or one that does not
    // read): its carried-over rows wait for it, since only native rows are handed back when a rest ends.
    let mut standing: BTreeMap<String, Option<String>> = BTreeMap::new();
    let now = crate::clock::now();
    // Each owner and lead whose verdict reads stopped but not dead is asked once whether it has been stopped past
    // tasks.stopped_seat_rows_h (one slots memo and one rest record read per seat).
    let mut stopped: BTreeMap<String, Option<String>> = BTreeMap::new();
    // Each project's lead is read once (the authored team is a read per project), as is each lead's verdict.
    let mut leads: BTreeMap<String, Result<String, String>> = BTreeMap::new();
    let mut lead_verdicts: BTreeMap<String, Option<String>> = BTreeMap::new();
    let mut recipients: BTreeMap<String, Vec<(String, String)>> = BTreeMap::new();
    // Resolve candidate project leads first so any lead verdicts not already in `seats` are read in ONE batch walk.
    struct SweepRow<'a> {
        id: &'a str,
        owner: &'a str,
        project: &'a str,
        state: String,
        lead: Result<String, String>,
        tail: &'static str,
    }
    let mut resolved_rows: Vec<SweepRow<'_>> = Vec::new();
    let mut missing_leads: BTreeSet<String> = BTreeSet::new();
    for (id, owner, project) in &open {
        // A verdict that did not read is UNKNOWN, never dead; an ordered rest is read from its own record either way.
        let carried_row = carried_ids.contains(id);
        // A seat stopped past tasks.stopped_seat_rows_h takes no work, so it is swept like a dead one, its carried-over rows
        // too (`stopped_past`, which leaves a rested seat to its rest).
        let long_stopped = match seats.get(owner) {
            Some(Some(state)) if !dead(state) => {
                stopped.entry(owner.clone()).or_insert_with(|| stopped_past(t, &st, owner, state, now)).clone()
            }
            _ => None,
        };
        let state = if let Some(phrase) = long_stopped {
            phrase
        } else {
            match seats.get(owner) {
                Some(Some(state)) if dead(state) => {
                    if carried_row {
                        let rest = standing.entry(owner.clone()).or_insert_with(|| {
                            let read = fleetd_seats::wake::read::rest_record(t.root(), owner);
                            fleetd_seats::wake::policy::standing_rest(&read, owner, now, false, &fleetd_seats::wake::rest::owner_names(t.root()))
                        });
                        if let Some(why) = rest {
                            report.stayed.push((id.to_owned(), format!("its owner {owner} is {state}, and {why}")));
                            continue;
                        }
                    }
                    // A seat added less than NEW_SEAT_ROWS_H ago that never ran is new, not dead: it keeps its rows
                    // and the report says why (`not_started_past`).
                    if state.eq_ignore_ascii_case(fleetd_seats::state::GONE) {
                        if let Some(phrase) = not_started_past(t, owner, now) {
                            report.stayed.push((id.to_owned(), format!("its owner {owner} {phrase}")));
                            continue;
                        }
                    }
                    format!("is {state}")
                }
                // A live or rested seat's carried-over rows stay put: the rest hand-off and its return read the native record.
                _ if carried_row => continue,
                _ => match rests.entry(owner.clone()).or_insert_with(|| ordered_rest(t, &st, owner)) {
                    Some(rest) => rest.clone(),
                    None => continue,
                },
            }
        };
        // The sweep transfers ownership (including any write grant), not a page. Use only the authored lead.
        let lead = match project.is_empty() {
            true => Err("the row names no project".to_owned()),
            false => match leads.entry(project.clone()) {
                Entry::Occupied(hit) => hit.get().clone(),
                Entry::Vacant(slot) => slot.insert(
                    crate::lanes::projects(t.root()).and_then(|pop| crate::lanes::lead_of(t.root(), project, &pop, &st.lanes)),
                ).clone(),
            },
        };
        if let Ok(ref lead_name) = lead {
            if !lead_name.eq_ignore_ascii_case(owner) && !seats.contains_key(lead_name) {
                missing_leads.insert(lead_name.clone());
            }
        }
        // An ordered rest's row goes to the area's agent in this pass, not to the lead first.
        let taker = state.starts_with(RESTS_ON).then(|| area_taker(t, id, owner)).flatten();
        let tail = if taker.is_some() { AREA_TAIL } else { LEAD_TAIL };
        let lead = taker.map_or(lead, Ok);
        if let Ok(ref to) = lead {
            if !seats.contains_key(to) {
                missing_leads.insert(to.clone());
            }
        }
        resolved_rows.push(SweepRow {
            tail,
            id: id.as_str(),
            owner: owner.as_str(),
            project: project.as_str(),
            state,
            lead,
        });
    }
    if !missing_leads.is_empty() {
        let missing_vec: Vec<String> = missing_leads.into_iter().collect();
        lead_verdicts.extend(t.seat_states_batch(&missing_vec));
    }
    for SweepRow { id, owner, project, state, lead, tail } in resolved_rows {
        let lead = match lead {
            Ok(lead) if !lead.eq_ignore_ascii_case(owner) => lead,
            Ok(_) => {
                report.stayed.push((id.to_owned(), format!("its project {project} lead is {owner} itself, which {state}")));
                continue;
            }
            Err(why) => {
                report.stayed.push((id.to_owned(), why));
                continue;
            }
        };
        let lead_read = seats
            .get(&lead)
            .cloned()
            .or_else(|| lead_verdicts.get(&lead).cloned())
            .flatten();
        match lead_read.as_deref() {
            None => report.stayed.push((id.to_owned(), format!("its project {project} lead {lead} reads no verdict"))),
            Some(reads) if dead(reads) => {
                report.stayed.push((id.to_owned(), format!("its project {project} lead {lead} reads {reads}")));
            }
            Some(reads) => match stopped.entry(lead.clone()).or_insert_with(|| stopped_past(t, &st, &lead, reads, now)) {
                Some(phrase) => report.stayed.push((id.to_owned(), format!("its project {project} lead {lead} {phrase}"))),
                None => recipients
                    .entry(lead.clone())
                    .or_default()
                    .push((id.to_owned(), lead_reason(owner, &state, &lead, tail))),
            },
        }
    }
    for (lead, rows) in recipients {
        // The lead is handed what a handoff door hands: a roster seat, never a resting lead and never an unread roster.
        let to = match resolve_owner(roster, &lead) {
            Ok(to) => to,
            Err(e) => {
                report.why.push(format!("{} held by {} were not moved: {e}", ids_of(&rows), lead));
                continue;
            }
        };
        if let Some(why) = recipient_refusal(t, &to) {
            report.why.push(format!("{} held by {} were not moved: {why}", ids_of(&rows), lead));
            continue;
        }
        let (kept, native): (Vec<_>, Vec<_>) = rows.into_iter().partition(|(id, _)| carried_ids.contains(id));
        let ids: Vec<String> = native.iter().map(|(id, _)| id.clone()).collect();
        let reasons: BTreeMap<String, String> = native.into_iter().chain(kept.iter().cloned()).collect();
        // The sweep sends its own single [ACT] notice after the batch, naming only the rows that moved.
        let mut moved_ids: Vec<String> = Vec::new();
        let mut listed: Vec<String> = Vec::new();
        if !ids.is_empty() {
            let notice = Notice { because: None, why: &reasons, act: false };
            let (say, moved, _) = many(t, &st, &ids, &to, SWEEP_BY, Authority::Sweep, &notice)?;
            report.moved += moved.len();
            report.said.extend(say.lines().iter().cloned());
            report.why.extend(say.notes().iter().cloned());
            moved_ids.extend(moved.iter().map(|r| s(r, "id").to_owned()));
            listed.extend(moved.iter().map(|r| listing_for(r, &reasons)));
        }
        // A carried-over row moves in its own ledger, as the handoff verb moves one: no native copy is made.
        for (id, why) in carried.as_ref().map(|_| kept.iter()).into_iter().flatten() {
            let Some(union) = carried.as_ref() else { break };
            match legacy_handoff(t, &st, union, id, &to, SWEEP_BY, Some(why), Authority::Sweep) {
                Ok(LegacyMoved::Moved { status, .. }) => {
                    report.moved += 1;
                    report.said.push(format!("{id} handoff [{status}]"));
                    listed.push(format!("{id} ({why})"));
                    moved_ids.push(id.clone());
                }
                Ok(LegacyMoved::Unchanged(line)) => report.stayed.push((id.clone(), line)),
                Err(e) => report.why.push(format!("{id} held by {lead} was not moved: {e}")),
            }
        }
        if !moved_ids.is_empty() {
            let ids: Vec<&str> = moved_ids.iter().map(String::as_str).collect();
            let text = act_text(&ids, SWEEP_NOTICED_BY, None, &listed.join("; "));
            report.said.push(post_with(t, &to, &text));
        }
    }
    Ok(report)
}

/// The ids of `rows`, as the report names them.
fn ids_of(rows: &[(String, String)]) -> String {
    rows.iter().map(|(id, _)| id.as_str()).collect::<Vec<_>>().join(", ")
}

/// Each owner's seat verdict (`fleet seat state`'s word), read in ONE batch census walk across all unique owners;
/// an owner whose verdict did not read is absent.
fn seat_states(t: &Tasks, owners: impl IntoIterator<Item = impl AsRef<str>>) -> BTreeMap<String, Option<String>> {
    let unique: Vec<String> = owners.into_iter().map(|o| o.as_ref().to_owned()).collect::<BTreeSet<_>>().into_iter().collect();
    t.seat_states_batch(&unique)
}

/// Whether a seat's verdict reads dead: Gone or Archived (DEAD_SEAT_STATES), any case.
fn dead(state: &str) -> bool {
    DEAD_SEAT_STATES.iter().any(|w| w.eq_ignore_ascii_case(state.trim()))
}

/// The sweep's phrase for a seat that takes no work although it is not dead (`tasks.stopped_seat_rows_h`): its verdict reads
/// proven stopped (Asleep, Crashed or Saved only, `fleetd_seats::state::proven_stopped`) and the resident last counted a
/// live harness of it (its slots memo's stamp, `custodyserve::slots_memo_at`) longer ago than the setting. Its rows go to
/// the project lead as a Gone seat's do, and such a lead is handed none. None inside the window, for a seat with no slots
/// memo (when it stopped is UNKNOWN, never long ago), for one under a standing rest (`seats.rest_rows_to` owns a rested
/// seat's rows and their return), and whenever the setting is 0.
fn stopped_past(t: &Tasks, st: &Settings, seat: &str, state: &str, now: f64) -> Option<String> {
    let window = st.stopped_seat_rows_h * 3600.0;
    if window <= 0.0 || dead(state) || !fleetd_seats::state::proven_stopped(state) {
        return None;
    }
    let at = crate::custodyserve::slots_memo_at(t.root(), seat)?;
    if now - at < window {
        return None;
    }
    let rest = fleetd_seats::wake::read::rest_record(t.root(), seat);
    if fleetd_seats::wake::policy::standing_rest(&rest, seat, now, false, &fleetd_seats::wake::rest::owner_names(t.root())).is_some() {
        return None;
    }
    Some(format!(
        "is {}, with no live harness for {} (stopped_seat_rows_h {})",
        state.trim(),
        fleetd_bones::seat_passes::format_span(now - at),
        st.stopped_seat_rows_h
    ))
}

/// Whether `seat` was added less than [`settings::NEW_SEAT_ROWS_H`] hours ago and has never run: its record file stands
/// under the state root (`fleetd_seats::record::record_path`), is younger than that bound, the record carries no STARTED field
/// (`fleetd_seats::record::never_started`), and no slots memo is there (`custodyserve::slots_memo` answers "missing").
/// A seat of the estate is "not started yet"; its rows stay with it (`dead_seat_sweep`) and `fab task add`'s note says
/// so rather than "has ended". None: no record stands, the file's time is a time in the future or does not read, the
/// record carries a STARTED field (the seat ran — an absent memo is its normal state for every
/// OpenCode seat, `lane_census::seat_writes_slots_memo`), or a memo is there but damaged or names another seat
/// (`named_slots_memo`'s "other", which counts as "has run").
fn not_started_past(t: &Tasks, seat: &str, now: f64) -> Option<String> {
    let hours = settings::NEW_SEAT_ROWS_H;
    let path = fleetd_seats::record::record_path(&t.seat_domain().state_root, seat);
    let stamp = fleetd_infra::filecache::FileStamp::of_file(&path)?;
    let born = stamp.mtime_ns() as f64 * 1e-9;
    let fresh = born.is_finite() && born >= 0.0 && born <= now && now - born < hours * 3600.0;
    if fresh {
        // The record itself answers whether the seat ever ran: a record carrying any STARTED field (session,
        // started_at, ...) counts as started, so a seat that ran with no slots memo (every OpenCode seat:
        // lane_census.rs seat_writes_slots_memo — an absent memo is its normal state) is swept, not kept.
        // The memo state word then distinguishes missing (no memo, and the record says never started) from
        // other (a memo that is there but damaged or names another seat — the seat ran once the resident
        // wrote or touched its memo).
        let record = fleetd_seats::record::record_read(&t.seat_domain().state_root, seat).ok().flatten();
        let started = record.as_ref().is_some_and(|r| !fleetd_seats::record::never_started(r));
        let (_, _, state_word) = crate::custodyserve::slots_memo(t.root(), seat, now, 300.0);
        if !started && state_word == "missing" {
            return Some(format!("has not started yet (added {})", fleetd_bones::seat_passes::format_span(now - born)));
        }
    }
    None
}

/// The words between a seat and its rest-giver in the sweep's hand-off note (`ordered_rest`): `rests on X's order`.
const RESTS_ON: &str = "rests on ";
/// The tail of every sweep hand-off note, after the lead's name.
const LEAD_TAIL: &str = " is its project lead";
/// [`LEAD_TAIL`] of a note whose row went to the area's agent instead.
const AREA_TAIL: &str = " keeps its area";
/// The revision kinds that move a row's custody: a hand-off, a claim, and a placement on (or move to) a seat. A comment, an
/// update, an observation or a revise is none, so a row the lead only read or noted is still the sweep's to return.
const CUSTODY_EVS: [&str; 4] = ["handoff", "claim", "place", "move"];

/// Whether `ev` moves a row's custody (`add` or `CUSTODY_EVS`): used by `Record`'s incremental fold to track the
/// latest custody revision without re-reading history slots from disk.
pub(crate) fn is_custody_ev(ev: &str) -> bool {
    ev == "add" || CUSTODY_EVS.contains(&ev)
}

/// If `row` is a sweep ordered-rest hand-off, the `(seat, lead)` pair it took the row from and gave it to.
pub(crate) fn sweep_rest_handoff(row: &Row) -> Option<(&str, &str)> {
    (s(row, "ev") == "handoff" && s(row, "by") == SWEEP_BY)
        .then(|| rest_hand_off(s(row, "note")))
        .flatten()
}

/// The note the sweep's hand-off writes on each row it moves: the seat it leaves, that seat's state, the taker and why it.
fn lead_reason(owner: &str, state: &str, to: &str, tail: &str) -> String {
    format!("its owner {owner} {state}; {to}{tail}")
}

/// The seat an ordered rest's hand-off took a row from and the lead it gave it to, read back from that hand-off's note
/// (`lead_reason` over `ordered_rest`), or None for any other note: a dead seat's hand-off is never undone here.
fn rest_hand_off(note: &str) -> Option<(&str, &str)> {
    let (seat, rest) = note.strip_prefix("its owner ")?.split_once(' ')?;
    let (state, tail) = rest.rsplit_once("; ")?;
    let lead = tail.strip_suffix(LEAD_TAIL).or_else(|| tail.strip_suffix(AREA_TAIL))?;
    (state.starts_with(RESTS_ON) && !seat.is_empty() && !lead.is_empty()).then_some((seat, lead))
}

/// The return half of the ordered-rest hand-off. An open row goes back to seat X when:
/// 1. its latest custody revision (`CUSTODY_EVS`, or its `add`) is the sweep's own hand-off for X's ordered rest
///    (`rest_hand_off`); a comment, update or observation after it does not count;
/// 2. its owner is still the lead that hand-off gave it to; and
/// 3. X's verdict read and is not dead, and X's rest record reads and stands as no ordered rest (lifted, past its
///    `until`, absent, or a derived one since). A record or verdict that does not read is UNKNOWN and moves
///    nothing.
///
/// The rows go through the bulk hand-off `many` as the sweep (`SWEEP_BY`), ONE [ACT] notice per seat naming every row
/// and its reason, and the door's own refusals (a seat off the roster, one that reads resting or walled) leave them with
/// the lead and say why. A rest's end writes its record, so the land meter's clock sweeps on its next pass
/// (`rests_changed_since`); a rest whose `until` passed writes nothing and returns on the sweep's cadence.
fn return_rested_rows(t: &Tasks, st: &Settings, roster: &dyn Roster, report: &mut SweepReport) -> Result<(), String> {
    // One in-memory read of the fold's active ordered-rest hand-offs (maintained incrementally in `Record::fold_row`),
    // so steady-state sweeps read 0 B from `follow.jsonl` instead of re-reading every commented row's history from disk.
    let mut swept: Vec<(String, String)> = t.with_record(|record| {
        record.refresh()?;
        let mut out = Vec::new();
        for (id, (seat, lead)) in record.rest_handoffs() {
            let Some(row) = record.get(id) else { continue };
            if closed(row) || owner_of(row).is_empty() {
                continue;
            }
            if owner_of(row).eq_ignore_ascii_case(lead) && !seat.eq_ignore_ascii_case(lead) {
                out.push((id.to_owned(), seat.to_owned()));
            }
        }
        Ok(out)
    })?;
    if swept.is_empty() {
        return Ok(());
    }
    // The record answers its rows in no fixed order; a seat is told of its rows in id order, as the hand-off tells a lead.
    swept.sort();
    let seats = seat_states(t, swept.iter().map(|(_, seat)| seat.clone()));
    let mut home: BTreeMap<String, Vec<String>> = BTreeMap::new();
    let mut rested: BTreeMap<String, bool> = BTreeMap::new();
    for (id, seat) in swept {
        if !matches!(seats.get(&seat), Some(Some(state)) if !dead(state)) {
            continue;
        }
        let back = *rested.entry(seat.clone()).or_insert_with(|| match fleetd_seats::wake::read::rest_record(t.root(), &seat) {
            fleetd_seats::wake::Reader::Read(rec) => !fleetd_seats::wake::rest::ordered(&rec, crate::clock::now()),
            fleetd_seats::wake::Reader::Absent => true,
            _ => false,
        });
        if back {
            home.entry(seat).or_default().push(id);
        }
    }
    for (seat, ids) in home {
        let to = match resolve_owner(roster, &seat) {
            Ok(to) => to,
            Err(e) => {
                report.why.push(format!("{} were not returned to {seat}: {e}", ids.join(", ")));
                continue;
            }
        };
        if let Some(why) = recipient_refusal(t, &to) {
            report.why.push(format!("{} were not returned to {seat}: {why}", ids.join(", ")));
            continue;
        }
        let reason = format!("its rest ended; it returns to {to}, from whom the sweep took it");
        let reasons: BTreeMap<String, String> = ids.iter().map(|id| (id.clone(), reason.clone())).collect();
        let notice = Notice { because: None, why: &reasons, act: false };
        let (say, moved, _) = many(t, st, &ids, &to, SWEEP_BY, Authority::Sweep, &notice)?;
        report.returned += moved.len();
        report.said.extend(say.lines().iter().cloned());
        report.why.extend(say.notes().iter().cloned());
        if !moved.is_empty() {
            let ids: Vec<&str> = moved.iter().map(|r| s(r, "id")).collect();
            let listed: Vec<String> = moved.iter().map(|r| listing_for(r, &reasons)).collect();
            report.said.push(post_with(t, &to, &act_text(&ids, SWEEP_NOTICED_BY, None, &listed.join("; "))));
        }
    }
    Ok(())
}

/// How a row's note names `seat`'s state when it rests on a person's order (`fleetd_seats::wake::rest::ordered`), or
/// None: no rest, a derived, lifted or expired one, a record that does not read (UNKNOWN never moves a row), or
/// `seats.rest_rows_to` hold (the rows wait for its resume, as its addressed chat rows do).
fn ordered_rest(t: &Tasks, st: &Settings, seat: &str) -> Option<String> {
    if st.rest_rows_to.trim() != "lead" {
        return None;
    }
    match fleetd_seats::wake::read::rest_record(t.root(), seat) {
        fleetd_seats::wake::Reader::Read(rec) if fleetd_seats::wake::rest::ordered(&rec, crate::clock::now()) => {
            Some(format!("{RESTS_ON}{}'s order", rec.by))
        }
        _ => None,
    }
}

/// Whether any seat's rest record was written after `since` (epoch seconds): the land meter's clock sweeps at once on
/// it, so a rest a person orders hands its rows over on the next pass rather than at the sweep's cadence. A rest
/// directory that does not read answers false; the cadence still sweeps.
pub fn rests_changed_since(t: &Tasks, since: f64) -> bool {
    let dir = fleetd_seats::lifecycle::rest_dir(t.root());
    let mtime = |m: std::fs::Metadata| m.modified().ok().and_then(|at| at.duration_since(std::time::UNIX_EPOCH).ok()).map(|d| d.as_secs_f64());
    if std::fs::metadata(&dir).ok().and_then(mtime).is_some_and(|at| at > since) {
        return true;
    }
    std::fs::read_dir(&dir).is_ok_and(|entries| entries.flatten().any(|e| e.metadata().ok().and_then(mtime).is_some_and(|at| at > since)))
}


#[cfg(test)]
mod legacy_handoff_tests {
    use super::*;
    use serde_json::json;

    struct TestRoster;
    impl Roster for TestRoster {
        fn known(&self, name: &str) -> Option<bool> {
            Some(["walled-seat", "claude-seat", "other-seat", "lead-seat", "integrator-seat"].contains(&name))
        }
    }

    #[test]
    fn handoff_of_union_only_row_writes_owner_in_own_ledger_drops_claim_and_mints_no_native_shadow() {
        let dir = std::env::temp_dir().join(format!("g5-legacy-handoff-ok-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let fab = dir.join("fab");
        let global = fab.join("_global");
        let tool_dir = fab.join("astool");
        std::fs::create_dir_all(&global).unwrap();
        std::fs::create_dir_all(&tool_dir).unwrap();
        let own_ledger = tool_dir.join("tasks.jsonl");
        let routes = json!({
            "schema": 1,
            "kind": "fab-ledger-routes",
            "projects": {
                "astool": {
                    "prefix": "astool",
                    "keep_numbers": false,
                    "org": "testorg",
                    "ledger": own_ledger.to_string_lossy(),
                    "aliases": {},
                    "archive": null,
                    "switched": "2026-12-01T00:00:00Z",
                    "proof": "test"
                }
            }
        });
        std::fs::write(global.join("ledger-routes.json"), serde_json::to_vec(&routes).unwrap()).unwrap();
        std::fs::write(global.join("tasks.jsonl"), b"").unwrap();
        std::fs::write(
            dir.join("settings.json"),
            serde_json::to_vec(&json!({"tasks.fab_home": fab.to_string_lossy()})).unwrap(),
        )
        .unwrap();
        let row = json!({
            "id": "demo/101", "status": "open", "title": "union-only task",
            "owner": "walled-seat", "refs": ["claimed:claude-seat", "keep:ref"]
        });
        std::fs::write(&own_ledger, format!("{row}\n")).unwrap();

        let t = Tasks::open(&dir);
        let caller = Caller { principal_id: "p-w", name: Some("walled-seat"), project_id: None, session_id: None };
        let args: Vec<String> = ["demo/101", "claude-seat", "--because", "walled"]
            .iter()
            .map(|s| s.to_string())
            .collect();
        let say = handoff(&t, &args, &caller, &TestRoster).unwrap();
        assert_eq!(say.code, 0, "union-only row handoff must succeed: {:?}", say.notes());
        assert!(say.lines().iter().any(|l| l.contains("demo/101 handoff [open]")), "{:?}", say.lines());
        assert!(say.lines().iter().any(|l| l.contains("claude-seat is told in its inbox")), "{:?}", say.lines());

        // 1. Owner moved in its own ledger and claimed:* mark dropped (other refs preserved).
        let text = std::fs::read_to_string(&own_ledger).unwrap();
        let last: Value = serde_json::from_str(text.lines().last().unwrap()).unwrap();
        assert_eq!(last["owner"], "claude-seat");
        assert_eq!(last["refs"], json!(["keep:ref"]));

        // 2. No native shadow was minted in follow.jsonl.
        let follow = dir.join("follow.jsonl");
        let native_text = std::fs::read_to_string(&follow).unwrap_or_default();
        assert!(native_text.trim().is_empty(), "must mint no native shadow: {native_text:?}");

        // 3. New owner received the [ACT] DM in its inbox (via the canonical chat store reader, addressed with @seat).
        let st = Settings::load(&dir).unwrap();
        let store = t.chat_store();
        let dm_path = store.room_path(&fleetd_chat::store::dm_room("claude-seat"));
        let dm_text = std::fs::read_to_string(&dm_path).expect("DM written to claude-seat inbox");
        assert!(dm_text.contains("@claude-seat [ACT] demo/101 is yours now: walled-seat handed it to you (walled)"), "{dm_text}");

        // 4. `fab task show` and paused-work merged sweep agree on the moved owner.
        let show = crate::verbs::task(&t, "show", &["demo/101".to_owned()], &caller, &TestRoster, None).unwrap();
        assert_eq!(show.code, 0, "{:?}", show.notes());
        assert!(show.lines().iter().any(|l| l.contains("owner") && l.contains("claude-seat")), "{:?}", show.lines());
        let u = t.union_rows(&st).unwrap();
        let owned = t.with_record(|rec| Ok(crate::paused::merged_open_owned(rec, Some(&u)))).unwrap();
        assert_eq!(owned.len(), 1);
        assert_eq!(owned[0].1, "claude-seat");

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn non_owner_claimant_cannot_hand_off_union_only_row() {
        let dir = std::env::temp_dir().join(format!("g5-legacy-handoff-deny-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let fab = dir.join("fab");
        let global = fab.join("_global");
        std::fs::create_dir_all(&global).unwrap();
        std::fs::write(
            dir.join("settings.json"),
            serde_json::to_vec(&json!({"tasks.fab_home": fab.to_string_lossy()})).unwrap(),
        )
        .unwrap();
        let ledger = global.join("tasks.jsonl");
        let row = json!({
            "id": "task/902", "status": "open", "title": "union-only task",
            "owner": "walled-seat", "refs": ["claimed:claude-seat"]
        });
        std::fs::write(&ledger, format!("{row}\n")).unwrap();
        let before_bytes = std::fs::read(&ledger).unwrap();

        let t = Tasks::open(&dir);
        // claude-seat is the claimant, NOT the owner, project lead, or integrator -> refused by name!
        let caller = Caller { principal_id: "p-c", name: Some("claude-seat"), project_id: None, session_id: None };
        let args: Vec<String> = ["task/902", "other-seat"].iter().map(|s| s.to_string()).collect();
        let say = handoff(&t, &args, &caller, &TestRoster).unwrap();
        let after_bytes = std::fs::read(&ledger).unwrap();
        let _ = std::fs::remove_dir_all(&dir);

        assert_eq!(say.code, 2, "claimant who neither owns nor leads must be refused: {:?}", say.notes());
        let err = say.notes().join("\n");
        assert!(
            err.contains("only the row owner (walled-seat), project lead or integrator may hand task/902 off"),
            "must refuse by name: {err}"
        );
        assert_eq!(after_bytes, before_bytes, "refused handoff must leave ledger byte-identical");
    }

    #[test]
    fn the_lead_of_the_project_the_row_names_moves_it_when_its_about_word_names_none_the_registry_holds() {
        let dir = std::env::temp_dir().join(format!("g5-legacy-handoff-unregistered-about-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let fab = dir.join("fab");
        let global = fab.join("_global");
        std::fs::create_dir_all(&global).unwrap();
        std::fs::create_dir_all(dir.join("project-b")).unwrap();
        std::fs::write(
            dir.join("settings.json"),
            serde_json::to_vec(&json!({"tasks.fab_home": fab.to_string_lossy()})).unwrap(),
        )
        .unwrap();
        std::fs::write(dir.join("registry.json"), json!({"projects": {"project-b": {"name": "project-b", "path": dir.join("project-b")}}}).to_string()).unwrap();
        std::fs::write(dir.join("registry-authored.json"), json!({"version": 1, "projects": {"project-b": {"path": dir.join("project-b"), "team": {"v": 1, "members": [{"seat": "lead-seat", "family": "claude", "role": "lead"}]}}}}).to_string()).unwrap();
        // The `about` word names a project the registry does not hold; the `project` word names one it does.
        let row = json!({"id": "task/115", "status": "open", "title": "the criteria are wrong", "owner": "walled-seat",
            "about": "a sibling project", "project": "project-b", "refs": []});
        let ledger = global.join("tasks.jsonl");
        std::fs::write(&ledger, format!("{row}\n")).unwrap();

        let t = Tasks::open(&dir);
        let caller = |by: &'static str| Caller { principal_id: "p", name: Some(by), project_id: None, session_id: None };
        let hand = |by: &'static str| handoff(&t, &["task/115".to_string(), "other-seat".to_string()], &caller(by), &TestRoster).unwrap();
        let owner = || std::fs::read_to_string(&ledger).unwrap().lines().last().and_then(|l| serde_json::from_str::<Value>(l).ok()).map(|r| r["owner"].as_str().unwrap_or("").to_owned());

        let stranger = hand("claude-seat");
        assert_eq!(stranger.code, 2, "a stranger is still refused: {:?}", stranger.notes());
        assert!(stranger.notes().join("\n").contains("only the row owner (walled-seat), project lead or integrator may hand task/115 off"), "{:?}", stranger.notes());
        assert_eq!(owner().as_deref(), Some("walled-seat"), "the refused hand-off wrote nothing");
        // danger: refusal: a stand-in answers for the lead, but cannot transfer a carried row as the lead.
        std::fs::write(dir.join("stand-ins.json"), json!({"project-b": {"seat": "claude-seat", "lead": "lead-seat", "until": 4e9}}).to_string()).unwrap();
        let mut held = row.clone();
        held["about"] = json!("project-b");
        std::fs::write(&ledger, format!("{held}\n")).unwrap();
        assert_eq!(t.lead_now("project-b").unwrap(), "claude-seat");
        assert_eq!(hand("claude-seat").code, 2, "a stand-in cannot hand away someone else's row");
        assert_eq!(owner().as_deref(), Some("walled-seat"));
        std::fs::write(&ledger, format!("{row}\n")).unwrap();
        let lead = hand("lead-seat");
        assert_eq!(lead.code, 0, "the project's lead moves it: {:?}", lead.notes());
        assert_eq!(owner().as_deref(), Some("other-seat"), "the lead's hand-off moved the row");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// The same door, the other side: a row whose `about` word DOES name a registered project with its own lead is moved
    /// by that lead alone. The lead of the project the row's other word names is refused, or the fallback would open the
    /// row's write-granted files to a stranger.
    #[test]
    fn a_row_whose_about_word_names_a_registered_project_keeps_that_projects_lead_alone() {
        let dir = std::env::temp_dir().join(format!("g5-legacy-handoff-two-projects-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let fab = dir.join("fab");
        let global = fab.join("_global");
        std::fs::create_dir_all(&global).unwrap();
        std::fs::create_dir_all(dir.join("project-a")).unwrap();
        std::fs::create_dir_all(dir.join("project-b")).unwrap();
        std::fs::write(
            dir.join("settings.json"),
            serde_json::to_vec(&json!({"tasks.fab_home": fab.to_string_lossy()})).unwrap(),
        )
        .unwrap();
        let team = |seat: &'static str| json!({"v": 1, "members": [{"seat": seat, "family": "claude", "role": "lead"}]});
        std::fs::write(dir.join("registry.json"), json!({"projects": {
            "project-a": {"name": "project-a", "path": dir.join("project-a")},
            "project-b": {"name": "project-b", "path": dir.join("project-b")}}}).to_string()).unwrap();
        std::fs::write(dir.join("registry-authored.json"), json!({"version": 1, "projects": {
            "project-a": {"path": dir.join("project-a"), "team": team("lead-seat")},
            "project-b": {"path": dir.join("project-b"), "team": team("other-seat")}}}).to_string()).unwrap();
        // The `about` word names project-a, whose lead is lead-seat; the `project` word names project-b, whose lead is
        // other-seat. Only lead-seat may move the row.
        let row = json!({"id": "task/116", "status": "open", "title": "the criteria are wrong", "owner": "walled-seat",
            "about": "project-a", "project": "project-b", "refs": []});
        let ledger = global.join("tasks.jsonl");
        std::fs::write(&ledger, format!("{row}\n")).unwrap();

        let t = Tasks::open(&dir);
        let caller = |by: &'static str| Caller { principal_id: "p", name: Some(by), project_id: None, session_id: None };
        let hand = |by: &'static str| handoff(&t, &["task/116".to_string(), "claude-seat".to_string()], &caller(by), &TestRoster).unwrap();
        let owner = || std::fs::read_to_string(&ledger).unwrap().lines().last().and_then(|l| serde_json::from_str::<Value>(l).ok()).map(|r| r["owner"].as_str().unwrap_or("").to_owned());

        let other_lead = hand("other-seat");
        assert_eq!(other_lead.code, 2, "the other project's lead is still refused: {:?}", other_lead.notes());
        assert!(other_lead.notes().join("\n").contains("only the row owner (walled-seat), project lead or integrator may hand task/116 off"), "{:?}", other_lead.notes());
        assert_eq!(owner().as_deref(), Some("walled-seat"), "the refusal wrote nothing");
        let own_lead = hand("lead-seat");
        assert_eq!(own_lead.code, 0, "the about project's lead moves it: {:?}", own_lead.notes());
        assert_eq!(owner().as_deref(), Some("claude-seat"), "its lead's hand-off moved the row");
        let _ = std::fs::remove_dir_all(&dir);
    }
    #[test]
    fn a_bulk_handoff_of_union_only_rows_sends_the_new_owner_one_notice_naming_every_row() {
        let dir = std::env::temp_dir().join(format!("g5-legacy-handoff-bulk-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let fab = dir.join("fab");
        let global = fab.join("_global");
        std::fs::create_dir_all(&global).unwrap();
        std::fs::write(
            dir.join("settings.json"),
            serde_json::to_vec(&json!({"tasks.fab_home": fab.to_string_lossy()})).unwrap(),
        )
        .unwrap();
        let rows: String = ["task/903", "task/904", "task/905"]
            .iter()
            .map(|id| format!("{}\n", json!({"id": id, "status": "open", "title": format!("union-only {id}"), "owner": "walled-seat"})))
            .collect();
        std::fs::write(global.join("tasks.jsonl"), rows).unwrap();

        let t = Tasks::open(&dir);
        let caller = Caller { principal_id: "p-w", name: Some("walled-seat"), project_id: None, session_id: None };
        let args: Vec<String> = ["task/903", "task/904", "task/905", "claude-seat"].iter().map(|s| s.to_string()).collect();
        let say = handoff(&t, &args, &caller, &TestRoster).unwrap();
        let store = t.chat_store();
        let dm_text = std::fs::read_to_string(store.room_path(&fleetd_chat::store::dm_room("claude-seat"))).unwrap_or_default();
        let _ = std::fs::remove_dir_all(&dir);

        assert_eq!(say.code, 0, "{:?} {:?}", say.lines(), say.notes());
        let acts: Vec<&str> = dm_text.lines().filter(|l| l.contains("[ACT]")).collect();
        assert_eq!(acts.len(), 1, "one notice for the whole call, never one per row: {dm_text}");
        assert!(acts[0].contains("@claude-seat [ACT] task/903, task/904, task/905 are yours now: walled-seat handed them to you"), "{dm_text}");
        assert_eq!(say.lines().iter().filter(|l| l.contains("is told in its inbox")).count(), 1, "{:?}", say.lines());
    }

    #[test]
    fn dead_seat_sweep_batches_seat_states_into_one_walk() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        let dir = std::env::temp_dir().join(format!("g5-dead-sweep-batch-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let mut lines = String::new();
        for i in 0..6 {
            let row = json!({
                "id": format!("task/{}", 1000 + i),
                "kind": "task",
                "state": "open",
                "at": 1_700_000_000.0 + i as f64,
                "created": 1_700_000_000.0,
                "ev": "add",
                "by": "tester",
                "title": format!("open {i}"),
                "owner": format!("owner-{i}"),
            });
            lines.push_str(&row.to_string());
            lines.push('\n');
        }
        std::fs::write(dir.join("follow.jsonl"), lines).unwrap();

        let batch_calls = std::sync::Arc::new(AtomicUsize::new(0));
        let single_calls = std::sync::Arc::new(AtomicUsize::new(0));
        let bc = std::sync::Arc::clone(&batch_calls);
        let sc = std::sync::Arc::clone(&single_calls);
        let t = Tasks::open(&dir)
            .with_seat_state(std::sync::Arc::new(move |_| {
                sc.fetch_add(1, Ordering::SeqCst);
                Some("Working".into())
            }))
            .with_seat_states(std::sync::Arc::new(move |names: &[String]| {
                bc.fetch_add(1, Ordering::SeqCst);
                names.iter().map(|n| (n.clone(), Some("Working".into()))).collect()
            }));
        let report = dead_seat_sweep(&t, &TestRoster).expect("sweep runs");
        let _ = std::fs::remove_dir_all(&dir);
        assert_eq!(report.moved, 0);
        assert_eq!(batch_calls.load(Ordering::SeqCst), 1, "6 owners must be resolved in ONE batch census walk");
        assert_eq!(single_calls.load(Ordering::SeqCst), 0, "per-owner single seat_state must not be called when batch is bound");
    }

    /// A carried-over row (one that lives only in its own ledger of the routed union, never in the native record) held by
    /// a Gone seat goes to its project lead like a native row: written in its own ledger, no native copy, one notice to the
    /// lead. The same row held by a Gone seat whose rest stands stays put and says why; a live seat's row is never touched.
    #[test]
    fn dead_seat_sweep_hands_a_gone_seats_carried_over_rows_to_the_lead_and_leaves_a_rested_seats() {
        let dir = std::env::temp_dir().join(format!("dead-sweep-carried-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let fab = dir.join("fab");
        let global = fab.join("_global");
        std::fs::create_dir_all(&global).unwrap();
        std::fs::write(
            dir.join("settings.json"),
            serde_json::to_vec(&json!({"tasks.fab_home": fab.to_string_lossy()})).unwrap(),
        )
        .unwrap();
        let project = dir.join("proj");
        std::fs::create_dir_all(&project).unwrap();
        let path = project.to_string_lossy().into_owned();
        std::fs::write(
            dir.join("registry.json"),
            serde_json::to_vec(&json!({"version": 1, "projects": {"proj": {"name": "proj", "path": path}}})).unwrap(),
        )
        .unwrap();
        std::fs::write(
            dir.join("registry-authored.json"),
            serde_json::to_vec(&json!({"version": 1, "projects": {"proj": {"path": path, "team": {"v": 1, "members": [
                {"seat": "lead-seat", "family": "claude", "role": "lead"}]}}}}))
            .unwrap(),
        )
        .unwrap();
        // danger: a grant follows ownership. The sweep must give this row to the authored lead, not its stand-in.
        std::fs::write(dir.join("stand-ins.json"), json!({"proj": {"seat": "other-seat", "lead": "lead-seat", "until": 4e9}}).to_string()).unwrap();
        std::fs::write(dir.join("settings.json"), json!({"tasks.fab_home": fab.to_string_lossy(), "judge.authorized_write_paths": ["task/901=deploy/x"]}).to_string()).unwrap();
        let ledger = global.join("tasks.jsonl");
        let rows: String = [("task/901", "gone-seat"), ("task/902", "rested-seat"), ("task/903", "other-seat")]
            .iter()
            .map(|(id, owner)| {
                format!("{}\n", json!({"id": id, "status": "in_progress", "title": format!("carried {id}"), "owner": owner,
                                       "project": "proj", "refs": [format!("claimed:{owner}")]}))
            })
            .collect();
        std::fs::write(&ledger, rows).unwrap();
        let now = crate::clock::now();
        fleetd_seats::wake::rest::mark_with(&dir, "rested-seat", "rested-seat rests", "the-owner", "owner", None, now - 60.0, serde_json::Map::new())
            .expect("the rest writes");
        let states: BTreeMap<String, String> =
            [("gone-seat", "Gone"), ("rested-seat", "Gone"), ("other-seat", "Working"), ("lead-seat", "Listening")]
                .iter()
                .map(|(k, v)| ((*k).to_owned(), (*v).to_owned()))
                .collect();
        let (one, batch) = (states.clone(), states);
        let t = Tasks::open(&dir)
            .with_seat_state(std::sync::Arc::new(move |seat: &str| one.get(seat).cloned()))
            .with_seat_states(std::sync::Arc::new(move |names: &[String]| {
                names.iter().map(|n| (n.clone(), batch.get(n).cloned())).collect()
            }));
        let st = Settings::load(&dir).unwrap();
        // A second sweep took the same snapshot before the first one moved the row.
        let snapshot = t.union_rows(&st).unwrap();
        let report = dead_seat_sweep(&t, &TestRoster).expect("sweep runs");
        let owners: BTreeMap<String, (String, Value)> = t
            .union_rows(&st)
            .unwrap()
            .rows
            .iter()
            .map(|(id, r)| (id.clone(), (s(r, "owner").to_owned(), r.get("refs").cloned().unwrap_or(Value::Null))))
            .collect();
        let follow = std::fs::read_to_string(dir.join("follow.jsonl")).unwrap_or_default();
        let store = t.chat_store();
        let dm_text = std::fs::read_to_string(store.room_path(&fleetd_chat::store::dm_room("lead-seat"))).unwrap_or_default();
        // Another writer reassigns it or changes its project before the stale sweep takes the ledger lock.
        for (owner, project) in [("other-seat", "proj"), ("gone-seat", "elsewhere")] {
            t.legacy_amend(&st, &ledger, "task/901", |prev| {
                let mut changed = legacy::derived(prev, crate::clock::now());
                changed.insert("owner".into(), json!(owner));
                changed.insert("project".into(), json!(project));
                changed.insert("refs".into(), json!([format!("claimed:{owner}")]));
                Ok(Some(changed))
            }).unwrap();
            let stale = legacy_handoff(&t, &st, &snapshot, "task/901", "lead-seat", SWEEP_BY, None, Authority::Sweep);
            let current = t.union_rows(&st).unwrap();
            let row = &current.rows["task/901"];
            assert_eq!(owner_of(row), owner, "a stale sweep must not take the row");
            assert_eq!(row["refs"], json!([format!("claimed:{owner}")]));
            assert!(stale.is_err(), "a changed sweep decision must be reported");
        }
        let _ = std::fs::remove_dir_all(&dir);

        assert_eq!(report.moved, 1, "the Gone seat's carried-over row moves: {report:?}");
        assert_eq!(owners["task/901"].0, "lead-seat", "{owners:?}");
        assert_eq!(owners["task/901"].1, json!([]), "the dead holder's claim mark goes with it: {owners:?}");
        assert_eq!(owners["task/902"].0, "rested-seat", "a rested seat's rows stay put: {owners:?}");
        assert_eq!(owners["task/903"].0, "other-seat", "a live seat's row is never touched: {owners:?}");
        assert!(
            report.stayed.iter().any(|(id, why)| id == "task/902" && why.contains("rest")),
            "the rested seat's row says why it stays: {report:?}"
        );
        assert!(follow.trim().is_empty(), "no native copy is minted: {follow:?}");
        let acts: Vec<&str> = dm_text.lines().filter(|l| l.contains("[ACT]")).collect();
        assert_eq!(acts.len(), 1, "one notice to the lead: {dm_text}");
        assert!(acts[0].contains("@lead-seat [ACT]") && acts[0].contains("task/901") && acts[0].contains("gone-seat is Gone"), "{dm_text}");
    }

    #[test]
    fn handoff_with_split_front_chat_store_writes_addressed_dm_to_live_chat_not_global() {
        let dir = std::env::temp_dir().join(format!("g5-handoff-split-chat-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let state_root = dir.join(fleetd_chat::store::FRONT_STATE_DIR);
        let live_chat = state_root.join("chat");
        std::fs::create_dir_all(&live_chat).unwrap();
        let now = crate::clock::now();
        let row = json!({
            "id": "task/950", "kind": "task", "state": "open", "title": "split chat",
            "owner": "walled-seat", "refs": [], "next": "do it", "due": now + 3600.0,
            "created": now - 60.0, "rev": 1, "ev": "add", "by": "walled-seat", "at": now - 30.0
        });
        std::fs::write(dir.join("follow.jsonl"), format!("{row}\n")).unwrap();

        let t = Tasks::open(&dir).with_custody_domain(&state_root, &live_chat);
        let caller = Caller { principal_id: "p-a", name: Some("walled-seat"), project_id: None, session_id: None };
        let args: Vec<String> = ["task/950", "claude-seat"].iter().map(|s| s.to_string()).collect();
        let say = handoff(&t, &args, &caller, &TestRoster).unwrap();
        let store = fleetd_chat::store::resolve_chat_store(&dir, None);
        let lane = fleetd_chat::store::dm_room("claude-seat");
        let rows = fleetd_chat::read::read_room_all(&store, &lane).unwrap_or_default();
        let stale_exists = dir.join("chat").join("dm").exists();
        let _ = std::fs::remove_dir_all(&dir);

        assert_eq!(say.code, 0, "{:?} {:?}", say.lines(), say.notes());
        assert!(!stale_exists, "must not write into stale <global>/chat/dm");
        assert_eq!(rows.len(), 1, "DM must land in canonical live chat store: {rows:?}");
        let text = rows[0].text.as_deref().unwrap_or_default();
        assert!(text.starts_with("@claude-seat [ACT] task/950 is yours now:"), "{text:?}");
    }

    // danger: secret: a seat hands itself a task whose write grant opens protected files, then claims it
    /// The other verbs that change who may move a row ask the same.
    #[test]
    fn only_who_may_move_a_row_with_a_write_grant_moves_it_and_every_other_row_stays_free() {
        let dir = std::env::temp_dir().join(format!("g5-handoff-grant-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("settings.json"), json!({"judge.authorized_write_paths": [" task/960 =deploy/*.yml", "task/963=a", "task/965=b", "docs/*.md"]}).to_string()).unwrap();
        std::fs::write(dir.join("registry.json"), json!({"projects": {"elsewhere": {"path": "/nowhere"}}}).to_string()).unwrap();
        let now = crate::clock::now();
        let row = |id: &str, state: &str| json!({"id": id, "kind": "task", "state": state, "title": "t", "owner": "walled-seat", "refs": [], "next": "do it",
            "due": now + 3600.0, "created": now - 60.0, "rev": 1, "ev": "add", "by": "walled-seat", "at": now - 30.0});
        let rows = [("task/960", "open"), ("task/961", "open"), ("task/962", "open"), ("task/963", "done"), ("task/964", "done"), ("task/965", "open")];
        std::fs::write(dir.join("follow.jsonl"), rows.map(|(id, state)| format!("{}\n", row(id, state))).concat()).unwrap();
        let t = Tasks::open(&dir);
        let words = |w: &[&str]| w.iter().map(|s| s.to_string()).collect::<Vec<String>>();
        let caller = |by: &'static str| Caller { principal_id: "p", name: Some(by), project_id: None, session_id: None };
        let hand = |by: &'static str, w: &[&str]| handoff(&t, &words(w), &caller(by), &TestRoster).unwrap();
        let step = |w: &[&str]| crate::goals::step(&t, &words(w), Some("claude-seat"), &TestRoster);
        let project = |id: &str| crate::verbs::task(&t, "update", &words(&[id, "--project", "elsewhere", "--because", "it belongs there"]), &caller("claude-seat"), &TestRoster, None).unwrap();
        let owner = |id: &str| t.with_record(|r| { r.refresh()?; Ok(owner_of(r.get(id).unwrap()).to_owned()) }).unwrap();
        let refused = |what: &str, id: &str, say: &Say| {
            let said = say.notes().join("\n");
            assert!(say.code != 0 && said.contains("only its owner (walled-seat), its project's lead or the integrator") && said.contains(&format!("`fab task handoff {id} ")), "{what}: {said}");
            assert_eq!(owner(id), "walled-seat", "{what}");
        };

        refused("a stranger takes it", "task/960", &hand("claude-seat", &["task/960", "claude-seat"]));
        refused("a stranger gives it to a third seat", "task/960", &hand("claude-seat", &["task/960", "other-seat"]));
        refused("step --owner", "task/960", &step(&["task/960", "--owner", "claude-seat"]));
        refused("a move to another project, whose lead may then move it", "task/960", &project("task/960"));
        refused("a closed row opened again", "task/963", &step(&["task/963", "--act", "again", "--due", "2h"]));
        let batch = hand("claude-seat", &["task/960", "task/961", "claude-seat"]);
        refused("in a batch", "task/960", &batch);

        assert_eq!(owner("task/961"), "claude-seat", "a row with no grant is anybody's to take, in the same batch too: {:?}", batch.notes());
        for (what, say) in [
            ("step --owner", step(&["task/962", "--owner", "claude-seat"])),
            ("a move to another project", project("task/962")),
            ("a closed row opened again", step(&["task/964", "--act", "again", "--due", "2h"])),
            ("its owner hands a granted row on", hand("walled-seat", &["task/960", "claude-seat"])),
        ] {
            assert_eq!(say.code, 0, "{what}: {:?}", say.notes());
        }
        assert_eq!(owner("task/960"), "claude-seat");
        // As `hand_on` and the dead-seat sweep move one.
        let (st, seen) = (Settings::load(&dir).unwrap(), t.with_record(|r| Ok(r.get("task/965").unwrap().clone())).unwrap());
        move_native(&t, &st, &seen, "other-seat", SWEEP_BY, Authority::Sweep, "room".into(), now).expect("fleet's own movers ask nobody");
        assert_eq!(owner("task/965"), "other-seat");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_row_sent_to_an_expert_outside_its_area_moves_and_names_the_keeper_and_the_mover_hands_it_none() {
        struct Everybody;
        impl Roster for Everybody {
            fn known(&self, _: &str) -> Option<bool> { Some(true) }
        }
        let dir = std::env::temp_dir().join(format!("g5-handoff-expert-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("seats")).unwrap();
        for (seat, role, area) in [("sage", "expert", "| panes"), ("crier", "expert", "| voice"), ("hand-a", "worker", ""), ("lead-seat", "lead", "")] {
            std::fs::write(dir.join(format!("seats/{seat}.json")), json!({"v": 2, "seat": seat, "role": role, "project": "p", "area": area}).to_string()).unwrap();
        }
        let now = crate::clock::now();
        let rows = ["task/1", "task/2"].map(|id| format!("{}\n", json!({"id": id, "kind": "task", "state": "open", "title": "the voice stops", "owner": "chief", "refs": [],
            "next": "do it", "due": now + 3600.0, "created": now - 60.0, "rev": 1, "ev": "add", "by": "chief", "at": now - 30.0})));
        std::fs::write(dir.join("follow.jsonl"), rows.concat()).unwrap();
        let t = Tasks::open(&dir).with_custody_domain(&dir, &dir.join("chat"));
        let words = |w: &[&str]| w.iter().map(|s| s.to_string()).collect::<Vec<_>>();
        let caller = |by: &'static str| Caller { principal_id: "p", name: Some(by), project_id: None, session_id: None };
        let noted = |say: Say| {
            assert_eq!(say.code, 0, "{:?}", say.notes());
            say.lines().iter().filter(|l| l.contains("memory suffers")).map(|l| l.trim().to_owned()).collect::<Vec<_>>()
        };
        let hand = |by: &'static str, w: &[&str]| noted(handoff(&t, &words(w), &caller(by), &Everybody).unwrap());
        let owner = |id: &str| t.with_record(|r| { r.refresh()?; Ok(owner_of(r.get(id).unwrap()).to_owned()) }).unwrap();

        let line = "note: this is crier's area; an expert's memory suffers from it (its words: voice)";
        assert_eq!(hand("lead-seat", &["task/1", "task/2", "sage"]), [line], "one line for the batch");
        assert_eq!((owner("task/1"), owner("task/2")), ("sage".to_owned(), "sage".to_owned()), "the rows moved all the same");
        assert_eq!(hand("lead-seat", &["task/1", "hand-a"]), Vec::<String>::new(), "a worker takes a row in silence");
        assert_eq!(hand("lead-seat", &["task/1", "crier"]), Vec::<String>::new(), "its keeper is not told");
        let add = crate::verbs::task(&t, "add", &words(&["the voice is slow", "--owner", "sage", "--act", "do it", "--due", "2h"]), &caller("lead-seat"), &Everybody, None).unwrap();
        assert_eq!(noted(add), [line]);
        let seen = t.with_record(|r| Ok(r.get("task/2").unwrap().clone())).unwrap();
        let refused = hand_on(&t, &Everybody, None, &Value::Object(seen), "sage", "room").unwrap_err();
        assert!(refused.contains("sage is an expert"), "{refused}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_native_handover_takes_the_other_claim_and_tells_it_once() {
        let dir = std::env::temp_dir().join(format!("g5-handoff-claim-fall-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("chat")).unwrap();
        std::fs::write(dir.join("settings.json"), "{}").unwrap();
        let now = crate::clock::now();
        let row = json!({"id": "task/1", "kind": "task", "state": "open", "title": "t", "owner": "walled-seat",
            "refs": ["claimed:claude-seat", "keep:x"], "next": "do it", "due": now + 3600.0, "created": now - 60.0,
            "rev": 1, "ev": "add", "by": "walled-seat", "at": now - 30.0});
        std::fs::write(dir.join("follow.jsonl"), format!("{row}\n")).unwrap();
        let t = Tasks::open(&dir).with_custody_domain(&dir, &dir.join("chat"));
        let caller = Caller { principal_id: "p-w", name: Some("walled-seat"), project_id: None, session_id: None };
        let args: Vec<String> = ["task/1", "other-seat"].iter().map(|s| s.to_string()).collect();
        let say = handoff(&t, &args, &caller, &TestRoster).unwrap();
        assert_eq!(say.code, 0, "{:?}", say.notes());

        // The row moved, the other claim went with it, the other ref stayed.
        let after = t.with_record(|r| { r.refresh()?; Ok(r.get("task/1").unwrap().clone()) }).unwrap();
        assert_eq!(owner_of(&after), "other-seat", "the owner moved");
        assert_eq!(after["refs"], json!(["keep:x"]), "the claim went with the row, the other ref stayed");

        // The claimant was told once, in the same inbox message kind the new owner's notice uses.
        let store = t.chat_store();
        let told = std::fs::read_to_string(store.room_path(&fleetd_chat::store::dm_room("claude-seat"))).unwrap_or_default();
        let lines: Vec<&str> = told.lines().filter(|l| l.contains("stop there")).collect();
        assert_eq!(lines.len(), 1, "claude-seat is told once, and only there: {told}");
        assert!(lines[0].contains("task/1 went to other-seat, stop there"), "{lines:?}");

        // The answer to the hander says the row was claimed by NAME and NAME was told.
        let answer = say.lines().join("\n");
        assert!(answer.contains("task/1 was claimed by claude-seat, told"), "{answer}");
        let _ = std::fs::remove_dir_all(&dir);
    }
}

#[cfg(test)]
mod expert_area_tests {
    use super::*;

    /// The seven seats the journal of which experts the fleet keeps names as standing, and the area each holds word
    /// for word from that file, under stand-in seat names; the fixture writes them onto the records below.
    const AREAS: [(&str, &str); 7] = [
        ("expert-a", "the way in, tests at the door, releases"),
        ("expert-b", "seats: starts, restarts, accounts, limits, capacity"),
        ("expert-c", "machines: boxes, disks, running jobs"),
        ("expert-d", "Orca, herdr, tmux"),
        ("expert-e", "the console: pages, voice, On You, settings a person sees"),
        ("expert-f", "memory and talk: words over compactions, hooks, rules store, chat, tasks"),
        ("expert-g", "the whole"),
    ];

    const ROWS: [&str; 10] = [
        "task/24255", "task/24502", "task/24155", "task/24290", "task/24029",
        "task/24482", "task/24495", "task/24479", "task/24808", "task/24184",
    ];

    struct Everybody;
    impl Roster for Everybody {
        fn known(&self, _: &str) -> Option<bool> { Some(true) }
    }

    /// The estate the tooth stands on: the ten real rows of follow.jsonl, and the seven standing seats with the area
    /// each holds written on its record. Only `expert-a`'s record also names the role expert; the rest name the role
    /// the journal's seats carry in the field (lead), which is what makes the area the only thing that can say.
    fn estate() -> (std::path::PathBuf, Tasks) {
        let dir = std::env::temp_dir().join(format!("g5-expert-area-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("seats")).unwrap();
        std::fs::create_dir_all(dir.join("chat")).unwrap();
        let now = crate::clock::now();
        let rows = ROWS.iter().map(|id| format!("{}\n", json!({
            "id": id, "kind": "task", "state": "open", "title": "t", "owner": "lead-seat", "refs": [],
            "next": "do it", "due": now + 3600.0, "created": now - 60.0, "rev": 1, "ev": "add",
            "by": "lead-seat", "at": now - 30.0}))).collect::<String>();
        std::fs::write(dir.join("follow.jsonl"), rows).unwrap();
        for (n, (seat, area)) in AREAS.iter().enumerate() {
            let role = if n == 0 { "expert" } else { "lead" };
            std::fs::write(dir.join(format!("seats/{seat}.json")), json!({"seat": seat, "role": role, "area": area}).to_string()).unwrap();
        }
        let t = Tasks::open(&dir).with_custody_domain(&dir, &dir.join("chat"));
        (dir, t)
    }

    /// A row of `lead-seat`, the shape `hand_on` reads off the tick's judgment.
    fn a_row() -> Value {
        let now = crate::clock::now();
        json!({"id": "task/24844", "kind": "task", "state": "open", "title": "t", "owner": "lead-seat", "refs": [],
            "project": "project-a", "priority": "P2", "next": "do it", "due": now + 3600.0, "created": now - 60.0,
            "rev": 1, "ev": "add", "by": "lead-seat", "at": now - 30.0})
    }

    /// danger: reached-people: a seat of role expert is held to its area at the run-next mover's door, or it is handed another area's row and spends its area's memory on it.
    #[test]
    fn the_movers_door_holds_a_seat_to_its_area_by_its_role_alone() {
        let (dir, t) = estate();
        let row = a_row();
        // The control: the record that names the role expert is refused today, so the gate has teeth. expert-a holds
        // the role AND an area, so its refusal names the area too; the phrase both arms share is what the gate says.
        let why = hand_on(&t, &Everybody, None, &row, "expert-a", "a test").unwrap_err();
        assert!(why.contains("the mover hands it no row"), "role expert: {why}");
        let later = hand_on(&t, &Everybody, None, &row, "expert-b", "a test").err().unwrap_or_default();
        assert!(!later.contains("expert"), "an area alone holds no row back: {later}");
        let _ = std::fs::remove_dir_all(&dir);
    }
}

#[cfg(test)]
mod start_note_tests {
    use super::*;
    use serde_json::json;

    struct Three;
    impl Roster for Three {
        fn known(&self, name: &str) -> Option<bool> {
            Some(["lead-a", "seat-b", "seat-c", "seat-d"].contains(&name))
        }
    }

    #[test]
    fn a_new_owner_that_cannot_start_is_said_to_the_sender() {
        let dir = std::env::temp_dir().join(format!("start-note-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("seats")).unwrap();
        std::fs::create_dir_all(dir.join(".state")).unwrap();
        for (seat, family) in [("seat-b", "devin"), ("seat-c", "claude"), ("seat-d", "qwen4")] {
            let record = json!({"v": 2, "seat": seat, "harness": "claude-native", "family": family, "project": "proj"});
            std::fs::write(dir.join("seats").join(format!("{seat}.json")), record.to_string()).unwrap();
        }
        let now = crate::clock::now();
        let row = |id: &str| json!({"id": id, "kind": "task", "state": "open", "title": id, "owner": "lead-a", "refs": [],
            "next": "do it", "due": now + 86_400.0, "created": now - 60.0, "rev": 1, "ev": "add", "by": "lead-a", "at": now - 30.0});
        std::fs::write(dir.join("follow.jsonl"), format!("{}\n{}\n{}\n", row("task/1"), row("task/2"), row("task/3"))).unwrap();
        let states = std::sync::Arc::new(std::sync::Mutex::new(BTreeMap::<String, String>::new()));
        let held = std::sync::Arc::clone(&states);
        let t = Tasks::open(&dir).with_seat_state(std::sync::Arc::new(move |seat: &str| held.lock().unwrap().get(seat).cloned()));
        let set = |seat: &str, word: &str| { states.lock().unwrap().insert(seat.into(), word.into()); };
        let caller = Caller { principal_id: "p", name: Some("lead-a"), project_id: None, session_id: None };
        let said = |verb: &str, words: &[&str]| {
            let args: Vec<String> = words.iter().map(|w| w.to_string()).collect();
            let say = crate::verbs::task(&t, verb, &args, &caller, &Three, None).expect("the verb answers");
            (say.code, format!("{}\n{}", say.lines().join("\n"), say.notes().join("\n")))
        };
        let add = |title: &str| said("add", &[title, "--act", "x", "--due", "1d", "--owner", "seat-b"]);

        set("seat-d", "Listening");
        set("seat-c", "Listening");
        set("seat-b", "Listening");
        let (code, at_work) = add("one");
        assert!(code == 0 && !at_work.contains("NOTE:"), "an owner at work gives no line: {at_work}");

        states.lock().unwrap().remove("seat-b");
        let end = now + 1800.0;
        std::fs::write(dir.join(".state/wall-door.json"), json!({"seat-b": {"since": now - 600.0, "until": end - 30.0,
            "resume_at": end, "resumed": null, "released": null}}).to_string()).unwrap();
        let (code, unread) = add("two");
        assert!(code == 0 && !unread.contains("NOTE:"), "no state known says nothing: {unread}");

        set("seat-b", "Paused");
        let clock = fleetd_chat::ownerclock::OwnerClock::of(&fleetd_chat::settings::Settings::new(&dir)).when_epoch(end as i64);
        let line = format!("NOTE: seat-b is WALLED until {clock}; awake with room, same strength: seat-d");
        let (code, walled) = add("three");
        assert!(code == 0 && walled.contains(&line), "add: {walled}");
        assert!(walled.trim_end().lines().last().is_some_and(|l| l.starts_with("filed: task/6")), "callers keep the last line: {walled}");
        let (code, refused) = said("handoff", &["task/1", "seat-b"]);
        assert!(code == 3 && refused.contains(&line), "the refused hand-off: {refused}");

        std::fs::remove_file(dir.join(".state/wall-door.json")).unwrap();
        set("seat-b", "Asleep");
        set("seat-d", "Paused");
        let (code, asleep) = said("handoff", &["task/2", "seat-b"]);
        assert!(code == 0 && asleep.contains("NOTE: seat-b is asleep; nobody of that strength is awake"), "handoff: {asleep}");
        set("seat-b", "Working");
        let (code, working) = said("handoff", &["task/3", "seat-b"]);
        assert!(code == 0 && !working.contains("NOTE:"), "an owner at work gives no line: {working}");
        set("seat-d", "Working");
        let last = |said: &str| said.trim_end().lines().last().unwrap_or("").to_owned();
        let (_, bare) = said("add", &["four", "--act", "x", "--due", "1d", "--owner", "seat-d"]);
        assert!(last(&bare).starts_with("filed: task/7; not started until it has a criterion, ") && last(&bare).contains("fab task update task/7 --criterion"), "{bare}");
        let (_, handed) = said("handoff", &["task/1", "seat-d"]);
        assert!(last(&handed).starts_with("task/1: not started until it has a criterion, "), "{handed}");
        let (_, strong) = said("add", &["five", "--act", "x", "--due", "1d", "--owner", "seat-c"]);
        assert_eq!(last(&strong), "filed: task/8", "{strong}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_row_taken_from_a_rested_or_walled_owner_says_when_they_are_back() {
        let dir = std::env::temp_dir().join(format!("owner-back-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("seats")).unwrap();
        std::fs::create_dir_all(dir.join(".state/seat-rest")).unwrap();
        for seat in ["lead-a", "seat-b", "seat-c"] {
            let record = json!({"v": 2, "seat": seat, "harness": "claude-native", "family": "devin", "project": "proj"});
            std::fs::write(dir.join("seats").join(format!("{seat}.json")), record.to_string()).unwrap();
        }
        let now = crate::clock::now();
        let row = |id: &str| json!({"id": id, "kind": "task", "state": "open", "title": id, "owner": "lead-a", "refs": [],
            "next": "do it", "due": now + 86_400.0, "created": now - 60.0, "rev": 1, "ev": "add", "by": "lead-a", "at": now - 30.0});
        let body: String = (1..=8).map(|n| format!("{}\n", row(&format!("task/{n}")))).collect();
        std::fs::write(dir.join("follow.jsonl"), body).unwrap();
        let states = std::sync::Arc::new(std::sync::Mutex::new(BTreeMap::<String, String>::new()));
        let held = std::sync::Arc::clone(&states);
        let t = Tasks::open(&dir).with_seat_state(std::sync::Arc::new(move |seat: &str| held.lock().unwrap().get(seat).cloned()));
        let caller = Caller { principal_id: "p", name: Some("seat-c"), project_id: None, session_id: None };
        let said = |verb: &str, words: &[&str]| {
            let args: Vec<String> = words.iter().map(|w| w.to_string()).collect();
            let say = crate::verbs::task(&t, verb, &args, &caller, &Three, None).expect("the verb answers");
            (say.code, format!("{}\n{}", say.lines().join("\n"), say.notes().join("\n")))
        };
        let clock = |end: f64| fleetd_chat::ownerclock::OwnerClock::of(&fleetd_chat::settings::Settings::new(&dir)).when_epoch(end as i64);
        let rest = |until: Value| {
            std::fs::write(dir.join(".state/seat-rest/lead-a.json"),
                json!({"v": 1, "seat": "lead-a", "by": "owner", "because": "out of credit", "at": now - 60.0, "until": until}).to_string()).unwrap();
        };
        let back = |id: &str, end: f64| {
            let when = clock(end);
            format!("its owner lead-a is back at {when}; if nobody waits for this row, give it back after {when}: fab task handoff {id} lead-a")
        };

        // Resting with an end inside a day: the line names the owner and the time, and the move still lands.
        let end = now + 1800.0;
        rest(Value::from(end));
        let (code, rested) = said("handoff", &["task/1", "seat-b"]);
        assert_eq!(code, 0, "the move is never refused: {rested}");
        assert!(rested.contains(&back("task/1", end)), "a rested owner is said to be back: {rested}");

        // Walled with an end inside a day: the same line.
        std::fs::remove_file(dir.join(".state/seat-rest/lead-a.json")).unwrap();
        std::fs::write(dir.join(".state/wall-door.json"), json!({"lead-a": {"since": now - 600.0, "until": end - 30.0,
            "resume_at": end, "resumed": null, "released": null}}).to_string()).unwrap();
        let (code, walled) = said("handoff", &["task/2", "seat-b"]);
        assert_eq!(code, 0, "the move is never refused: {walled}");
        assert!(walled.contains(&back("task/2", end)), "a walled owner is said to be back: {walled}");

        // A wall whose end comes first while a longer rest still stands: the line names the rest's end.
        rest(Value::from(now + 7200.0));
        let (code, both) = said("handoff", &["task/8", "seat-b"]);
        assert_eq!(code, 0, "{both}");
        assert!(both.contains(&back("task/8", now + 7200.0)), "the later hold's end is the back time: {both}");
        std::fs::remove_file(dir.join(".state/wall-door.json")).unwrap();
        std::fs::remove_file(dir.join(".state/seat-rest/lead-a.json")).unwrap();

        // Not held at all: no line.
        let (code, free) = said("handoff", &["task/3", "seat-b"]);
        assert_eq!(code, 0, "{free}");
        assert!(!free.contains("is back at"), "an owner who is not held says nothing: {free}");

        // An end more than a day away: no line.
        rest(Value::from(now + 90_000.0));
        let (code, far) = said("handoff", &["task/4", "seat-b"]);
        assert_eq!(code, 0, "{far}");
        assert!(!far.contains("is back at"), "a rest past a day says nothing: {far}");

        // An end nobody knows: no line.
        rest(Value::Null);
        let (code, open) = said("handoff", &["task/5", "seat-b"]);
        assert_eq!(code, 0, "{open}");
        assert!(!open.contains("is back at"), "a rest with no end says nothing: {open}");

        // A batch: one line per moved row, each naming its own give-back.
        rest(Value::from(end));
        let (code, batch) = said("handoff", &["task/6", "task/7", "seat-b"]);
        assert_eq!(code, 0, "the batch still moves: {batch}");
        assert!(batch.contains(&back("task/6", end)) && batch.contains(&back("task/7", end)),
            "each moved row's owner-back line: {batch}");
        let _ = std::fs::remove_dir_all(&dir);
    }
}

#[cfg(test)]
mod helper_note_tests {
    use super::*;
    use serde_json::json;

    struct Seats;
    impl Roster for Seats {
        fn known(&self, name: &str) -> Option<bool> {
            Some(["seat-a", "seat-b", "seat-c"].contains(&name))
        }
    }

    fn estate(tag: &str, helper: bool) -> (std::path::PathBuf, Tasks, Option<std::process::Child>) {
        let dir = std::env::temp_dir().join(format!("g5-handoff-carried-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("chat")).unwrap();
        std::fs::write(dir.join("settings.json"), "{}").unwrap();
        let now = crate::clock::now();
        let row = json!({"id": "task/1", "kind": "task", "state": "open", "title": "t", "owner": "seat-a", "refs": [],
            "next": "do it", "due": now + 86_400.0, "created": now - 60.0, "rev": 1, "ev": "add", "by": "seat-a", "at": now - 30.0});
        std::fs::write(dir.join("follow.jsonl"), format!("{row}\n")).unwrap();
        let mut child = None;
        if helper {
            std::fs::create_dir_all(dir.join("panes")).unwrap();
            let c = std::process::Command::new("sleep").arg("60").spawn().unwrap();
            let start = fleetd_infra::proc::process_starttime(c.id()).unwrap();
            std::fs::write(dir.join("panes/pane_h.json"), json!({
                "handle": "pane_h", "title": "seat-a helper task/1", "cwd": "/tmp/helper-room",
                "pid": c.id(), "start": start, "log": "/dev/null"}).to_string()).unwrap();
            child = Some(c);
        }
        let t = Tasks::open(&dir).with_custody_domain(&dir, &dir.join("chat"));
        (dir, t, child)
    }

    fn hand(t: &Tasks, words: &[&str]) -> Say {
        let caller = Caller { principal_id: "p-c", name: Some("seat-c"), project_id: None, session_id: None };
        let args: Vec<String> = words.iter().map(|w| w.to_string()).collect();
        handoff(t, &args, &caller, &Seats).expect("the handoff answers")
    }

    fn dm(t: &Tasks, seat: &str) -> String {
        let store = t.chat_store();
        std::fs::read_to_string(store.room_path(&fleetd_chat::store::dm_room(seat))).unwrap_or_default()
    }

    /// danger: lost-data: a row handed on while its old owner's helper still works it says so to both sides, or two
    /// helpers meet on the same files with nothing said.
    #[test]
    fn a_handoff_says_when_the_old_owners_helper_still_carries_the_row() {
        let (dir, t, child) = estate("handoff-yes", true);
        let say = hand(&t, &["task/1", "seat-b"]);
        assert_eq!(say.code, 0, "{:?}", say.notes());
        let answer = say.lines().join("\n");
        assert!(answer.contains("seat-a") && answer.contains("is on it") && answer.contains("let it finish"),
            "the answer names the old owner's living helper: {answer}");
        let notice = dm(&t, "seat-b");
        assert!(notice.contains("is on it") && notice.contains("seat-a"),
            "the new owner's DM carries the same line: {notice}");
        let _ = child.map(|mut c| c.kill());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_handoff_with_no_living_helper_says_nothing_of_one() {
        let (dir, t, _child) = estate("handoff-no", false);
        let say = hand(&t, &["task/1", "seat-b"]);
        assert_eq!(say.code, 0, "{:?}", say.notes());
        let answer = say.lines().join("\n");
        assert!(!answer.contains("is on it"), "no helper, no line: {answer}");
        let notice = dm(&t, "seat-b");
        assert!(!notice.contains("is on it"), "the DM carries no such line either: {notice}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_step_owner_change_says_when_the_old_owners_helper_still_carries_the_row() {
        let (dir, t, child) = estate("step-yes", true);
        let args: Vec<String> = ["task/1", "--owner", "seat-b"].iter().map(|w| w.to_string()).collect();
        let say = crate::goals::step(&t, &args, Some("seat-c"), &Seats);
        assert_eq!(say.code, 0, "{:?}", say.notes());
        let answer = format!("{}\n{}", say.lines().join("\n"), say.notes().join("\n"));
        assert!(answer.contains("seat-a") && answer.contains("is on it"),
            "the step's answer names the old owner's living helper: {answer}");
        let _ = child.map(|mut c| c.kill());
        let _ = std::fs::remove_dir_all(&dir);
    }
}

#[cfg(test)]
mod lend_label_tests {
    use super::*;
    use serde_json::json;

    struct LendRoster;
    impl Roster for LendRoster {
        fn known(&self, name: &str) -> Option<bool> {
            Some(["walled-seat", "claude-seat", "lead-seat", "other-seat", "helper-seat"].contains(&name))
        }
    }

    /// One estate: a native open row of `sibling-proj` held by `owner`, and the headless `helper-seat` homed in
    /// `elsewhere` (family `family`) so the row is abroad to it. `train` marks the helper `chats_to_training`.
    fn estate(tag: &str, settings: Value, family: &str, train: bool, owner: &str) -> (std::path::PathBuf, Tasks) {
        let dir = std::env::temp_dir().join(format!("g5-lend-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let fab = dir.join("fab");
        let global = fab.join("_global");
        std::fs::create_dir_all(&global).unwrap();
        std::fs::create_dir_all(dir.join("sibling-proj")).unwrap();
        std::fs::create_dir_all(dir.join("seats")).unwrap();
        std::fs::create_dir_all(dir.join("chat")).unwrap();
        let path = dir.join("sibling-proj").to_string_lossy().into_owned();
        let mut settings = settings;
        let obj = settings.as_object_mut().unwrap();
        obj.insert("tasks.fab_home".into(), Value::from(fab.to_string_lossy().to_string()));
        std::fs::write(dir.join("settings.json"), serde_json::to_vec(&settings).unwrap()).unwrap();
        std::fs::write(dir.join("registry.json"),
            json!({"version": 1, "projects": {"sibling-proj": {"name": "sibling-proj", "path": path}}}).to_string()).unwrap();
        std::fs::write(dir.join("registry-authored.json"),
            json!({"version": 1, "projects": {"sibling-proj": {"path": path, "team": {"v": 1, "members": [
                {"seat": "lead-seat", "family": "claude", "role": "lead"}]}}}}).to_string()).unwrap();
        // The headless seat: named on in `lanefill.headless_seats`, homed to another project, family `family`.
        let mut helper_record = json!({"seat": "helper-seat", "family": family, "project": "elsewhere"});
        if train {
            helper_record.as_object_mut().unwrap().insert("chats_to_training".into(), Value::Bool(true));
        }
        std::fs::write(dir.join("seats/helper-seat.json"), helper_record.to_string()).unwrap();
        // The row's own owner, homed in `sibling-proj` (the row's project) unless the test wants a holder from `elsewhere`.
        let owner_home = if owner == "walled-seat" { "sibling-proj" } else { "elsewhere" };
        std::fs::write(dir.join(format!("seats/{owner}.json")),
            json!({"seat": owner, "family": "claude", "project": owner_home}).to_string()).unwrap();
        let now = crate::clock::now();
        let row = json!({"id": "task/1", "kind": "task", "state": "open", "title": "a sibling-proj row",
            "owner": owner, "refs": [], "project": "sibling-proj", "next": "do it", "due": now + 3600.0,
            "created": now - 60.0, "rev": 1, "ev": "add", "by": owner, "at": now - 30.0});
        std::fs::write(dir.join("follow.jsonl"), format!("{row}\n")).unwrap();
        let t = Tasks::open(&dir).with_custody_domain(&dir, &dir.join("chat"));
        (dir, t)
    }

    fn hand(t: &Tasks, by: &str, to: &str) -> Say {
        let caller = Caller { principal_id: "p", name: Some(by), project_id: None, session_id: None };
        let args: Vec<String> = ["task/1", to].iter().map(|w| w.to_string()).collect();
        handoff(t, &args, &caller, &LendRoster).expect("the handoff answers")
    }

    /// The row's labels after the hand-off, read back from the native record.
    fn labels_of_row(t: &Tasks) -> Vec<String> {
        t.with_record(|r| {
            r.refresh()?;
            let row = r.get("task/1").unwrap();
            Ok(row.get("labels").and_then(Value::as_array).cloned().unwrap_or_default().iter().filter_map(Value::as_str).map(str::to_owned).collect())
        })
        .unwrap()
    }

    /// The row's project lead hands it to the headless seat: the handoff sets the `lend` label itself, and the answer
    /// says so (no loan named, but the label the lead set is what makes the row lendable).
    #[test]
    fn a_row_of_another_project_by_its_lead_sets_the_lend_label_and_says_so() {
        let (dir, t) = estate(
            "lead",
            json!({"lanefill.headless_seats": ["helper-seat=on"], "runnext.lend_projects": [], "runnext.move_seats": []}),
            "qwen4",
            false,
            "walled-seat",
        );
        let say = hand(&t, "lead-seat", "helper-seat");
        assert_eq!(say.code, 0, "{:?}", say.notes());
        let answer = say.lines().join("\n");
        // The lead's hand-off sets the label itself: the answer names it as set by this handoff.
        assert!(answer.contains("the lend label is set by this handoff"), "the answer says the lead's hand-off set the label: {answer}");
        assert!(labels_of_row(&t).iter().any(|l| l == "lend"), "the lend label is set on the row: {:?}", labels_of_row(&t));
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Somebody else (neither the lead, the integrator nor the owner) hands the same row to the headless seat: the
    /// label is NOT set by the handoff, and the answer says what is missing (the loan or the label to add).
    #[test]
    fn a_row_of_another_project_by_somebody_else_says_what_is_missing_and_sets_no_label() {
        let (dir, t) = estate(
            "other",
            json!({"lanefill.headless_seats": ["helper-seat=on"], "runnext.lend_projects": [], "runnext.move_seats": []}),
            "qwen4",
            false,
            "walled-seat",
        );
        let say = hand(&t, "claude-seat", "helper-seat");
        assert_eq!(say.code, 0, "{:?}", say.notes());
        let answer = say.lines().join("\n");
        assert!(answer.contains("has no loan for"), "the answer says what is missing: {answer}");
        assert!(!labels_of_row(&t).iter().any(|l| l == "lend"), "somebody else's hand-off sets no lend label: {:?}", labels_of_row(&t));
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A private project (named in `capacity.private_projects`) row handed to a seat of ANOTHER project is refused BEFORE the move: nothing is written, nobody is told, and the way on is named.
    #[test]
    fn a_private_project_is_refused_before_the_move_and_nobody_is_told() {
        let (dir, t) = estate(
            "private",
            json!({"lanefill.headless_seats": ["helper-seat=on"], "runnext.lend_projects": [], "runnext.move_seats": [], "capacity.private_projects": ["sibling-proj"]}),
            "qwen4",
            false,
            "walled-seat",
        );
        let say = hand(&t, "lead-seat", "helper-seat");
        // The refusal refuses: a non-zero code (the hand-over did not happen), the line says why, and the way on is named.
        assert!(say.code != 0, "the hand-over is refused: {:?}", say.lines());
        let said = say.notes().join("\n");
        assert!(said.contains("sibling-proj is private, so it is never lent"), "the refusal says the project is private: {said}");
        assert!(said.contains("Hand it to an agent of sibling-proj, or its lead takes it"), "the refusal names the way on: {said}");
        // The owner is UNCHANGED: nothing was written.
        assert_eq!(owner_of_row(&t), "walled-seat", "the owner did not move");
        // Nobody was told: no DM to the new owner, and no lend label was set.
        assert!(dm_of(&t, "helper-seat").is_empty(), "the new owner was not told: {:?}", dm_of(&t, "helper-seat"));
        assert!(!labels_of_row(&t).iter().any(|l| l == "lend"), "a refused hand-off sets no lend label: {:?}", labels_of_row(&t));
        let _ = std::fs::remove_dir_all(&dir);
    }

    fn owner_of_row(t: &Tasks) -> String {
        t.with_record(|r| {
            r.refresh()?;
            Ok(owner_of(r.get("task/1").unwrap()).to_owned())
        })
        .unwrap()
    }

    /// The DM room of `seat`, as the chat store holds it ("" when nothing was ever posted there).
    fn dm_of(t: &Tasks, seat: &str) -> String {
        let store = t.chat_store();
        std::fs::read_to_string(store.room_path(&fleetd_chat::store::dm_room(seat))).unwrap_or_default()
    }

    /// The row's own owner (neither the lead nor the integrator) hands it to the headless seat: the handoff sets the
    /// label itself — the owner arm of [`lends_itself`] — and the answer says so. The row read back is the one AFTER the
    /// move, whose owner is the new seat, so `set_by_hand` must not be read from it alone.
    #[test]
    fn a_row_handed_by_its_own_owner_sets_the_label_and_says_so() {
        let (dir, t) = estate(
            "owner",
            json!({"lanefill.headless_seats": ["helper-seat=on"], "runnext.lend_projects": [], "runnext.move_seats": []}),
            "qwen4",
            false,
            "walled-seat",
        );
        let say = hand(&t, "walled-seat", "helper-seat");
        assert_eq!(say.code, 0, "{:?}", say.notes());
        let answer = say.lines().join("\n");
        assert!(labels_of_row(&t).iter().any(|l| l == "lend"), "the owner's hand-off sets the lend label: {:?}", labels_of_row(&t));
        assert!(answer.contains("the lend label is set by this handoff"), "the answer says the label is set by this handoff: {answer}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// The loan's family matches the seat's only through `capacity.provider_families` (seat `anthropic` -> `claude`):
    /// the hand-off finds the loan. Handed by the owner, not the lead — a lead's hand writes the `lent` mark, which
    /// short-circuits the loan check (fleet-demobd-claude's (1)).
    #[test]
    fn a_loan_family_matching_only_through_provider_families_is_found() {
        let (dir, t) = estate(
            "provider-family",
            json!({"lanefill.headless_seats": ["helper-seat=on"], "runnext.lend_projects": ["sibling-proj=claude:1"], "runnext.move_seats": ["helper-seat"], "capacity.provider_families": ["anthropic=claude"]}),
            "anthropic",
            false,
            "walled-seat",
        );
        let say = hand(&t, "walled-seat", "helper-seat");
        assert_eq!(say.code, 0, "{:?}", say.notes());
        let answer = say.lines().join("\n");
        assert!(!answer.contains("has no loan for"), "the loan is found through the provider family, not missing: {answer}");
        assert!(answer.contains("the lend label is set by this handoff"), "the loan is found and the label set by this handoff: {answer}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A later `PROJECT=FAMILY:0` word disables an earlier one (the last word per (project, family) wins), so the
    /// hand-off says the loan is missing. Handed by the owner, not the lead: a lead's hand writes the `lent` mark, which
    /// short-circuits the loan check (fleet-demobd-claude's (1)).
    #[test]
    fn a_zero_word_disables_the_loan_and_the_answer_says_so() {
        let (dir, t) = estate(
            "zero-word",
            json!({"lanefill.headless_seats": ["helper-seat=on"], "runnext.lend_projects": ["sibling-proj=claude:1", "sibling-proj=claude:0"], "runnext.move_seats": ["helper-seat"]}),
            "claude",
            false,
            "walled-seat",
        );
        let say = hand(&t, "walled-seat", "helper-seat");
        assert_eq!(say.code, 0, "{:?}", say.notes());
        let answer = say.lines().join("\n");
        assert!(answer.contains("has no loan for"), "the zero word disables the loan, so the answer says it is missing: {answer}");
        assert!(!answer.contains("is lent to"), "a disabled loan is never said as lent: {answer}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// The seat's record marks `chats_to_training`: the one mark that keeps a lent row out of its hands
    /// (fleetd-planner/src/plan/lend.rs `not_lent_why`). The hand-off says the seat cannot begin it instead of naming a
    /// loan the seat cannot use, and sets no label (fleet-demobd-claude's (2)).
    #[test]
    fn a_seat_marked_chats_to_training_is_said_cannot_begin_it_and_gets_no_label() {
        let (dir, t) = estate(
            "training",
            json!({"lanefill.headless_seats": ["helper-seat=on"], "runnext.lend_projects": ["sibling-proj=claude:1"], "runnext.move_seats": ["helper-seat"]}),
            "claude",
            true,
            "walled-seat",
        );
        let say = hand(&t, "walled-seat", "helper-seat");
        assert_eq!(say.code, 0, "{:?}", say.notes());
        let answer = say.lines().join("\n");
        assert!(answer.contains("cannot begin it"), "the answer says the seat cannot begin the row: {answer}");
        assert!(!answer.contains("has no loan for"), "a training seat is never said to lack a loan: {answer}");
        assert!(!labels_of_row(&t).iter().any(|l| l == "lend"), "a training seat's hand-off sets no lend label: {:?}", labels_of_row(&t));
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A holder from ANOTHER project (home `elsewhere`, not the row's project) hands the row to a headless seat: the
    /// owner arm counts the holder only when at home in the row's project, so no label is set and the answer says what
    /// is missing (fleet-demobd-claude's owner-arm no).
    #[test]
    fn a_holder_from_another_project_sets_no_label() {
        let (dir, t) = estate(
            "foreign-holder",
            json!({"lanefill.headless_seats": ["helper-seat=on"], "runnext.lend_projects": ["sibling-proj=claude:1"], "runnext.move_seats": ["helper-seat"]}),
            "claude",
            false,
            "other-seat",
        );
        let say = hand(&t, "other-seat", "helper-seat");
        assert_eq!(say.code, 0, "{:?}", say.notes());
        let answer = say.lines().join("\n");
        assert!(!labels_of_row(&t).iter().any(|l| l == "lend"), "a holder from another project sets no lend label: {:?}", labels_of_row(&t));
        assert!(!answer.contains("the lend label is set by this handoff"), "a holder from another project is not the row's project's owner: {answer}");
        let _ = std::fs::remove_dir_all(&dir);
    }
}
