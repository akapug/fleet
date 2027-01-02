//! A shortage is an observation, not permission to start anything. Only the mounted
//! tick observes it. The native report row is the durable receipt and inbox tell.
use fleetd_gates::land::ports::{Filing, TaskDoor};
use fleetd_infra::role_traits;
use fleetd_planner::{doorb, lend, modes, resident, settings::Settings, Planner};
use fleetd_seats::walldoor::{wall_state, Records, WallState};
use fleetd_tasks::{record, resident::{lanefill, offer}, Tasks};
use serde_json::{json, Value};
use std::{collections::BTreeMap, path::Path, sync::{Arc, OnceLock}};

const MIN_FREE: usize = 8;
const SUSTAINED: f64 = 600.;
const COOLDOWN: f64 = 3600.;
const QUIET: f64 = 4. * COOLDOWN;
/// The words the hand-over's note and its row comment carry, so a second pass knows the row was already handed on.
const HAND_NOTE: &str = "no word from";

#[derive(Default)]
struct Watch(BTreeMap<String, (f64, f64)>);

impl Watch {
    fn begin(&mut self, samples: &[Value], now: f64, look: f64, full: bool) {
        self.0.retain(|seat, (_, last)| (0.0..=look * 1.5).contains(&(now - *last))
            && (!full || samples.iter().any(|sample| sample["seat"] == seat.as_str())));
    }

    // A missing look, a backwards clock, and a restart all require fresh evidence.
    fn due(&mut self, seat: &str, now: f64, look: f64, short: bool) -> bool {
        if !short {
            self.0.remove(seat);
            return false;
        }
        let (since, last) = self.0.entry(seat.into()).or_insert((now, now));
        if !(0.0..=look * 1.5).contains(&(now - *last)) { *since = now; }
        *last = now;
        now - *since >= SUSTAINED
    }
}

fn gap(sample: &Value, starts: usize) -> Option<usize> {
    let free = usize::try_from(sample["free"].as_u64()?).ok()?;
    (sample["under"] == true && sample["headless_helpers"] == true && free >= MIN_FREE && starts < free)
        .then(|| free - starts)
}

fn public(root: &Path, s: &Settings, project: &str) -> bool {
    !project.is_empty() && s.get("capacity.private_projects").as_array().is_some_and(|a| a.iter().all(Value::is_string))
        && !lend::row_is_private(root, &json!({"project":project}), s)
}

fn projects(root: &Path, s: &Settings, seat: &str, family: &str, rec: &Value, lenders: &[String]) -> Vec<String> {
    let rules = lend::parse_rules(root, s);
    rules.iter().filter_map(|rule| {
        let p = &rule.project;
        (public(root, s, p) && lend::project_in_scope(root, p, s)
            && lend::not_lent_why(root, &json!({"project":p,"labels":[lend::LEND_LABEL]}), p, seat, Some(family), Some(rec), &rules, lenders, s).is_none())
            .then(|| p.clone())
    }).collect::<std::collections::BTreeSet<_>>().into_iter().collect()
}

/// May an ask go out for `seat` now?
fn may_file(tasks: &Tasks, seat: &str, now: f64) -> Result<bool, String> {
    let cause = format!("lane-fill/briefs/{seat}");
    let prior = lanefill::shortage_receipts(tasks, &cause, &format!("{seat} has room for "))?;
    Ok(prior.is_some_and(|(rows, newest)| {
        // Since the answer, not the filing: work that came while the ask was being answered was already in its sight.
        let asked = rows.iter().filter_map(|row| row["answered"].as_f64()).fold(0., f64::max);
        // The quiet hold binds only while the quiet answer IS the newest one: a later answer that brought
        // pieces already re-armed the ask.
        let quiet = rows.iter().filter(|row| row["quiet"] == true)
            .filter_map(|row| row["answered"].as_f64()).fold(0., f64::max);
        let cooled = quiet <= 0. || quiet < asked || now - quiet >= QUIET;
        // An UNKNOWN newest (no row says when work came) never stalls the ask: the signal goes, as it always did.
        clear(&rows, now) && cooled && (rows.is_empty() || newest <= 0. || asked <= 0. || newest > asked)
    }))
}

fn clear(rows: &[Value], now: f64) -> bool {
    rows.iter().all(|row| row.as_object().is_some_and(record::closed)
        && row["created"].as_f64().is_some_and(|at| at > 0. && now - at >= COOLDOWN))
}

/// Credit standing of an eligible strong writer, ordered best-first (smaller = more credit to spend):
/// prepaid gift credit (tier 0) > spend-ahead/burn surplus (tier 1) > on-pace metered (tier 2),
/// then more remaining pool room (`read_pct` descending). No family name is a criterion.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
struct CreditRank {
    tier: u8,
    pct_inv: u16,
}

fn credit_rank(credit: bool, burn: bool, mode: Option<(&str, Option<f64>)>) -> Option<CreditRank> {
    let pct_inv = mode
        .and_then(|(_, pct)| pct)
        .filter(|pct| pct.is_finite())
        .map_or(1001, |pct| 1000_u16.saturating_sub((pct.clamp(0.0, 100.0) * 10.0).round() as u16));
    if credit {
        return Some(CreditRank { tier: 0, pct_inv });
    }
    let (word, _) = mode?;
    let ahead = burn || matches!(word, "BURN" | "RUNAHEAD" | "EXPIRING");
    Some(CreditRank { tier: if ahead { 1 } else { 2 }, pct_inv })
}

fn tier_brief_words(s: &Settings) -> Vec<String> {
    match s.get(fleetd_tasks::brief::TIER_BRIEFS_KEY) {
        Value::Array(items) => items.iter().filter_map(Value::as_str).map(str::to_owned).collect(),
        _ => fleetd_infra::settings_read::fleet_default_words(fleetd_tasks::brief::TIER_BRIEFS_KEY),
    }
}

/// Strong families are those Fleet's `tasks.tier_briefs` already names as not needing a brief from a stronger seat
/// (`Policy::None` or `Policy::Say`); tier-2/3 (`Policy::Brief`), unknown/empty, and disabled (`Policy::Off`) stay out.
fn strong_family(family: &str, tier_words: &[String]) -> bool {
    let fam = family.trim();
    if fam.is_empty() || fam.eq_ignore_ascii_case("unknown") || fam == "?" {
        return false;
    }
    matches!(
        fleetd_tasks::brief::policy_for_family(Some(fam), tier_words),
        fleetd_tasks::brief::Policy::None | fleetd_tasks::brief::Policy::Say
    )
}

/// Pick one live eligible writer: idle (`Listening`) with much credit before one at work (`Working`) with a free place;
/// deaf, gone, stopped, and unreadable seats are dropped.
fn choose(choices: Vec<(CreditRank, String, String)>, verdicts: &fleetd_planner::board::LiveReader) -> Option<(String, String)> {
    if choices.is_empty() { return None; }
    let names: Vec<String> = choices.iter().map(|(_, name, _)| name.clone()).collect();
    let live = verdicts(&names);
    choices
        .into_iter()
        .filter_map(|(rank, name, home)| {
            let busy = match live.get(&name)?.as_deref().ok()? {
                v if v.eq_ignore_ascii_case(fleetd_seats::state::LISTENING) => 0_u8,
                v if v.eq_ignore_ascii_case(fleetd_seats::state::WORKING) => 1_u8,
                _ => return None,
            };
            Some(((busy, rank, name.clone()), (name, home)))
        })
        .min_by(|(a, _), (b, _)| a.cmp(b))
        .map(|(_, picked)| picked)
}

fn headroom(card: Option<&doorb::CardRoom>, family: Option<i64>, count: usize) -> Option<usize> {
    if !card?.is_open() { return None; }
    let width = usize::try_from(family?).ok()?;
    (width > 0).then_some(count.min(width))
}

struct Look<'a> {
    root: &'a Path,
    held: &'a resident::Held,
    s: &'a Settings,
    now: f64,
    modes: BTreeMap<String, modes::Mode>,
}

impl Look<'_> {
    // A metered writer may have no family ceiling. For the local seat require
    // positive evidence of family room in addition to the card's own verdict.
    fn room(&self, seat: &str, family: &str, project: &str) -> Option<(bool, Option<i64>)> {
        let inputs = &self.held.inputs;
        if !matches!(wall_state(&Records::global(self.root), seat, self.now).ok()?, WallState::Closed | WallState::Due { confirmed: false, .. })
            || fleetd_planner::reading::refused_of(&self.held.room, seat).is_some()
            || inputs.ask_gate(seat).is_some() || resident::rationed(self.held, &self.modes, seat).ok()?.is_some() { return None; }
        let (budget, _, over) = modes::family_width(family, Some(project), Some(seat),
            |b| inputs.members(b).iter().any(|(name, _)| name == seat), &inputs.budgets, &self.modes, self.s);
        if let (Some(cap), None) = (budget, &over) {
            let word = modes::family_word(family, self.s);
            let mut used = 0_i64;
            let mut own = false;
            for memo in self.held.room.fresh(self.s, self.now).ok()? {
                let family = memo.family.as_deref().or_else(|| inputs.register.as_ref().ok()?.get(&memo.name)?.family.as_deref().ok())?;
                if modes::family_word(family, self.s) == word {
                    own |= memo.name == seat;
                    used = used.checked_add(memo.running.filter(|n| *n >= 0)?)?;
                }
            }
            return (own && used < cap).then(|| (false, Some(cap - used)));
        }
        Some((over.is_some(), None))
    }

    fn writer(&self, target: &str, skip: &[&str]) -> Option<(String, String)> {
        let inputs = &self.held.inputs;
        let register = inputs.register.as_ref().ok()?;
        let traits = self.s.words(role_traits::KEY);
        let tier_words = tier_brief_words(self.s);
        let rules = offer::Rules::of_root(self.root);
        let mut choices = Vec::new();
        let mut leads = fleetd_seats::duty::LeadLookup::with_policy(self.root, fleetd_seats::team::home_policy(self.root));
        for memo in self.held.room.fresh(self.s, self.now).ok()? {
            let name = &memo.name;
            let Some(entry) = register.get(name) else { continue };
            let (Some(rec), Ok(family), Some(home)) = (entry.record.as_ref(), entry.family.as_deref(), entry.project.as_deref()) else { continue };
            if name == target || skip.contains(&name.as_str()) || entry.gone.is_some() || self.held.room.gone.contains(name) || memo.running.is_none() || !memo.free.is_some_and(|n| n > 0)
                || !public(self.root, self.s, home) || fleetd_planner::board::finish_first(memo.running, memo.waiting, self.s).is_some()
                || fleetd_seats::record::chats_to_training_why(rec).is_some() { continue; }
            let Some(role) = rec["role"].as_str().filter(|r| !r.is_empty()) else { continue };
            if matches!(role.trim().to_ascii_lowercase().as_str(), "lead" | "expert") || !role_traits::Traits::new(&traits, name, Some(role)).on(role_traits::OFFERS) { continue; }
            if !strong_family(family, &tier_words) { continue; }
            let resting = match fleetd_seats::lifecycle::read_rest(self.root, name) {
                fleetd_seats::lifecycle::RestReading::Unreadable(_) => true,
                reading => reading.standing(self.now).is_some(),
            };
            if resting { continue; }
            let credit = matches!(inputs.credit.empty(name, Some(family)), Some(None));
            let Some((burn, _)) = self.room(name, family, home) else { continue };
            let mode = modes::seat_mode_drawn(&self.modes, family, Some(home), name, self.s);
            let Some(rank) = credit_rank(credit, burn, mode.as_deref().map(|m| (m.mode.as_str(), m.read_pct))) else { continue };
            if rules.seat_held_why(name, self.now).is_some() || leads.leads(name, rec.as_object()?) { continue; }
            let Ok(walls) = doorb::build_live_walls(name, family, Some(rec), Some(&json!({"project":home})), self.s) else { continue };
            if doorb::check_walls(&walls.as_ref()).is_ok() { choices.push((rank, name.clone(), home.to_owned())); }
        }
        choose(choices, inputs.verdicts.as_ref()?)
    }
}

/// The seat a lane-fill ask names: its `cause` suffix, else its title's (a slimmed row keeps the title, not the cause).
fn ask_seat(row: &Value) -> Option<String> {
    let obj = row.as_object()?;
    if let Some(seat) = record::s(obj, "cause").strip_prefix("lane-fill/briefs/").filter(|seat| !seat.is_empty()) {
        return Some(seat.to_owned());
    }
    let rest = record::s(obj, "title").strip_suffix(" more approved pieces")?;
    if !rest.contains(" has room for ") { return None; }
    rest.split(" has room for ").next().filter(|seat| !seat.is_empty()).map(str::to_owned)
}

fn takes(row: &Value, now: f64) -> Option<(String, String)> {
    let obj = row.as_object()?;
    if record::closed(obj) { return None; }
    let seat = ask_seat(row)?;
    let owner = record::owner_of(obj);
    if owner.is_empty() { return None; }
    let owner = owner.to_owned();
    let mark = record::f(obj, "due").filter(|due| *due > 0.)
        .or_else(|| record::f(obj, "created").map(|made| made + COOLDOWN))?;
    if now < mark { return None; }
    let comments = || obj.get("comments").and_then(Value::as_array).into_iter().flatten();
    if comments().any(|c| c.get("by").and_then(Value::as_str) == Some(owner.as_str())) { return None; }
    if obj.get("refs").and_then(Value::as_array).into_iter().flatten().any(|r| r.as_str().is_some_and(|r| r.starts_with("claimed:"))) { return None; }
    if comments().any(|c| c.get("text").and_then(Value::as_str).is_some_and(|t| t.starts_with(HAND_NOTE))) { return None; }
    if record::s(obj, "ev") == "handoff" && record::s(obj, "note").contains(HAND_NOTE) { return None; }
    Some((seat, owner))
}

fn handovers(
    tasks: &Tasks,
    door: &dyn TaskDoor,
    hand: &dyn Fn(&Value, &str, &str) -> Result<(), String>,
    pick: &dyn Fn(&str, &str) -> Option<(String, String)>,
    now: f64,
) -> Result<(), String> {
    let rows = tasks.rows_where(|row| {
        record::s(row, "cause").starts_with("lane-fill/briefs/")
            || (record::s(row, "title").contains(" has room for ") && record::s(row, "title").ends_with(" more approved pieces"))
    })?;
    let ids: Vec<String> = rows.iter().filter_map(|row| row.get("id").and_then(Value::as_str).map(str::to_owned)).collect();
    for (id, row) in tasks.full_rows(&ids)? {
        let Some((seat, owner)) = takes(&row, now) else { continue };
        let Some((writer, _)) = pick(&seat, &owner) else { continue };
        let note = format!("{HAND_NOTE} {owner} for an hour");
        if hand(&row, &writer, &note).is_ok() {
            let _ = door.comment(&id, &note);
        }
    }
    Ok(())
}

fn request(seat: &str, count: usize, projects: &[String], writer: (String, String), stopped: &[String], now: f64) -> Filing {
    let (owner, project) = writer;
    let cause = format!("lane-fill/briefs/{seat}");
    Filing {
        event_id: format!("{cause}/{}", now as u64), cause, owner, project,
        title: format!("{seat} has room for {count} more approved pieces"),
        act: format!("Look in existing approved open work (fab task list) for {}. Within your existing authority only, supply up to {count} independent briefs for {seat}: wrong, cause FILE:LINE, change, keep, test. Include “about N lines” in each brief. Estimate new program lines yourself; do not wait for a count. Recheck fleet q lane-fill first. No invented work, private rows, grants, provisioning, purchases or credential access. Do not start helpers. Close with the row IDs or why none qualify.", projects.join(", ")),
        note: format!("Short for ten minutes. Respect lending limits and existing approvals; never duplicate active work. A new thing given in parts: each part lands together with something that calls it, and the last part names who looks at the whole once. Why rows stopped: {}", if stopped.is_empty() { "none to show".into() } else { stopped.join("; ") }),
        priority: "P2".into(), due: "1h".into(),
    }
}

pub(super) fn observer(tasks: Arc<Tasks>, door: Arc<dyn TaskDoor>, planner: Arc<OnceLock<Arc<Planner>>>, hold: lanefill::Hold, active: lanefill::HelperOwners, hand: fleetd_planner::rowmove::Hand) -> lanefill::Shortage {
    let mut watch = Watch::default();
    Box::new(move |samples, now, look, full| {
        watch.begin(samples, now, look, full);
        let root = tasks.root();
        for sample in samples {
            let Some(seat) = sample["seat"].as_str() else { continue };
            let reading = (|| {
                gap(sample, 0)?;
                let (starts, waits) = lanefill::shortage_offer(root, sample, Some(&active))?;
                let count = gap(sample, starts)?;
                if hold(seat, now).ok()?.is_some() { return None; }
                let held = planner.get()?.resident().held();
                let s = held.inputs.settings.as_ref().ok()?;
                let own = held.inputs.register.as_ref().ok()?.get(seat)?;
                let family = own.family.as_deref().ok()?;
                let home = own.project.as_deref()?;
                if own.gone.is_some() || !public(root, s, home) { return None; }
                if held.room.gone.contains(seat) || !held.publication_fresh_until.is_some_and(|end| now <= end) { return None; }
                let (modes, until) = resident::modes_sample_for_tick(Some(&held), root, now).ok()?;
                if until? < now { return None; }
                let facts = Look { root, held: &held, s, now, modes };
                let (_, family_room) = facts.room(seat, family, home)?;
                let card = doorb::read_door(root, seat, now, &held, Some(None), s).card_room;
                let count = headroom(card.as_ref(), family_room, count)?;
                let lenders = lend::move_seats(root, None, held.inputs.register.as_ref().ok(), s, now, false).0;
                let allowed = projects(root, s, seat, family, own.record.as_ref()?, &lenders);
                (!allowed.is_empty()).then_some((Arc::clone(&held), facts.modes, count, waits, allowed))
            })();
            if !watch.due(seat, now, look, reading.is_some()) { continue; }
            let Some((held, modes, count, waits, allowed)) = reading else { continue };
            let Ok(s) = &held.inputs.settings else { continue };
            if !may_file(&tasks, seat, now)? { continue; }
            let facts = Look { root, held: &held, s, now, modes };
            let Some(writer) = facts.writer(seat, &[]) else { continue };
            let mut stopped = Vec::new();
            for (id, why) in waits {
                let Some(row) = tasks.row_strict(&id)? else { continue };
                if !record::closed(&row) && row.get("owner").and_then(Value::as_str) == Some(seat)
                    && row.get("project").and_then(Value::as_str) == Some(&writer.1)
                    && !lend::row_is_private(root, &Value::Object(row), s) {
                    stopped.push(format!("{id}: {why}"));
                }
            }
            door.report(&request(seat, count, &allowed, writer, &stopped, now))?;
        }
        if let Some(held) = planner.get().map(|p| p.resident().held()) {
            if let (Ok(s), Ok((modes, until))) = (&held.inputs.settings, resident::modes_sample_for_tick(Some(&held), root, now)) {
                if until.is_some_and(|end| now <= end) {
                    let facts = Look { root, held: &held, s, now, modes };
                    handovers(&tasks, door.as_ref(), hand.as_ref(), &|seat, owner| facts.writer(seat, &[owner]), now)?;
                }
            }
        }
        Ok(())
    })
}

#[cfg(test)]
mod tests;
