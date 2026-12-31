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

fn may_file(tasks: &Tasks, seat: &str, now: f64) -> Result<bool, String> {
    let cause = format!("lane-fill/briefs/{seat}");
    let prior = lanefill::shortage_receipts(tasks, &cause, &format!("{seat} has room for "))?;
    Ok(prior.is_some_and(|rows| clear(&rows, now)))
}

fn clear(rows: &[Value], now: f64) -> bool {
    rows.iter().all(|row| row.as_object().is_some_and(record::closed)
        && row["created"].as_f64().is_some_and(|at| at > 0. && now - at >= COOLDOWN))
}

fn listening(mut choices: Vec<(u8, String, String)>, verdicts: &fleetd_planner::board::LiveReader) -> Option<(String, String)> {
    if choices.is_empty() { return None; }
    choices.sort();
    let live = verdicts(&choices.iter().map(|(_, name, _)| name.clone()).collect::<Vec<_>>());
    choices.into_iter().find(|(_, name, _)| matches!(live.get(name), Some(Ok(v)) if v.eq_ignore_ascii_case("Listening")))
        .map(|(_, name, home)| (name, home))
}

fn headroom(card: Option<&doorb::CardRoom>, family: Option<i64>, count: usize) -> Option<usize> {
    if !card?.is_open() { return None; }
    let width = usize::try_from(family?).ok()?;
    (width > 0).then_some(count.min(width))
}

fn priority(family: &str, credit: bool, burn: bool, metered: bool) -> Option<u8> {
    match family {
        _ if credit => Some(0),
        "codex" if burn => Some(1),
        "claude" if metered => Some(2),
        _ => None,
    }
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
            || inputs.credit_gate(seat).is_some() || resident::rationed(self.held, &self.modes, seat).ok()?.is_some() { return None; }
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

    fn writer(&self, target: &str) -> Option<(String, String)> {
        let inputs = &self.held.inputs;
        let register = inputs.register.as_ref().ok()?;
        let traits = self.s.words(role_traits::KEY);
        let rules = offer::Rules::of_root(self.root);
        let mut choices = Vec::new();
        let mut leads = fleetd_seats::duty::LeadLookup::with_policy(self.root, fleetd_seats::team::home_policy(self.root));
        for memo in self.held.room.fresh(self.s, self.now).ok()? {
            let name = &memo.name;
            let Some(entry) = register.get(name) else { continue };
            let (Some(rec), Ok(family), Some(home)) = (entry.record.as_ref(), entry.family.as_deref(), entry.project.as_deref()) else { continue };
            if name == target || entry.gone.is_some() || self.held.room.gone.contains(name) || memo.running.is_none() || !memo.free.is_some_and(|n| n > 0)
                || !public(self.root, self.s, home) || fleetd_planner::board::finish_first(memo.running, memo.waiting, self.s).is_some()
                || fleetd_seats::record::chats_to_training_why(rec).is_some() { continue; }
            let Some(role) = rec["role"].as_str().filter(|r| !r.is_empty()) else { continue };
            if matches!(role.trim().to_ascii_lowercase().as_str(), "lead" | "expert") || !role_traits::Traits::new(&traits, name, Some(role)).on(role_traits::OFFERS) { continue; }
            let credit = matches!(inputs.credit.empty(name, Some(family)), Some(None));
            if !credit && !matches!(modes::family_word(family, self.s).as_str(), "claude" | "codex") { continue; }
            let Some((burn, _)) = self.room(name, family, home) else { continue };
            let mode = modes::seat_mode(&self.modes, family, Some(home), name, self.s);
            let Some(rank) = priority(&modes::family_word(family, self.s), credit, burn, mode.is_some()) else { continue };
            if rules.seat_held_why(name, self.now).is_some() || leads.leads(name, rec.as_object()?) { continue; }
            let Ok(walls) = doorb::build_live_walls(name, family, Some(rec), Some(&json!({"project":home})), self.s) else { continue };
            if doorb::check_walls(&walls.as_ref()).is_ok() { choices.push((rank, name.clone(), home.to_owned())); }
        }
        listening(choices, inputs.verdicts.as_ref()?)
    }
}

fn request(seat: &str, count: usize, projects: &[String], writer: (String, String), stopped: &[String], now: f64) -> Filing {
    let (owner, project) = writer;
    let cause = format!("lane-fill/briefs/{seat}");
    Filing {
        event_id: format!("{cause}/{}", now as u64), cause, owner, project,
        title: format!("{seat} has room for {count} more approved pieces"),
        act: format!("Look in existing approved open work (fab task list) for {}. Within your existing authority only, supply up to {count} independent briefs for {seat}: wrong, cause FILE:LINE, change, keep, test. Include “about N lines” in each brief. Estimate new program lines yourself; do not wait for a count. Recheck fleet q lane-fill first. No invented work, private rows, grants, provisioning, purchases or credential access. Do not start helpers. Close with the row IDs or why none qualify.", projects.join(", ")),
        note: format!("Short for ten minutes. Respect lending limits and existing approvals; never duplicate active work. Why rows stopped: {}", if stopped.is_empty() { "none to show".into() } else { stopped.join("; ") }),
        priority: "P2".into(), due: "1h".into(),
    }
}

pub(super) fn observer(tasks: Arc<Tasks>, door: Arc<dyn TaskDoor>, planner: Arc<OnceLock<Arc<Planner>>>, hold: lanefill::Hold, active: lanefill::HelperOwners) -> lanefill::Shortage {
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
            let Some(writer) = facts.writer(seat) else { continue };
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
        Ok(())
    })
}

#[cfg(test)]
mod tests;
