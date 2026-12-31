//! Every figure is a count over the latest row of each id, native or routed, so its open count is the task list's
//! and the Work page's own. A routed row carries no `created`, no due and no close record: its filing is `ts`, its
//! end `closed_at`, else its last write. The definitions, each hand-countable:

use crate::actuator::standdown_rests_until;
use crate::argv::{self, task_usage, TASK_FLAGS};
use crate::clock;
use crate::legacy;
use crate::record::{closed, f, owner_of, s, Record, Row};
use crate::resident::offer::{is_waiting, Rules, Standing};
use crate::rowfold;
use crate::text::repr;
use crate::union::Rows;
use crate::verbs::{flag, leg_flags, spoken_at, switch, tagged_project, Say};
use fleetd_infra::owner_wait;
use serde_json::{json, Map, Value};
use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;

const DAY: f64 = 86_400.0;
const QUIET_DAYS: f64 = 3.0;
const OLD_S: f64 = 30.0 * DAY;
const WEEK: f64 = 7.0 * DAY;
const OLD_WEEKS: usize = 6;

/// One week of the old rows: those older than 30 days still open at its end, and those that old which ended in it.
#[derive(Default, Clone, Copy, Debug, PartialEq, Eq)]
struct OldWeek {
    open: u64,
    closed: u64,
}

/// One scope's figures: the counts over the rows the scope holds.
#[derive(Default, Clone, Debug, PartialEq, Eq)]
pub struct Figures {
    open: u64,
    late: u64,
    waiting: u64,
    quiet: u64,
    closes_waiting_on_lead: u64,
    closes_waiting_on_lead_24h: u64,
    closes_look_first: u64,
    closes_look_first_24h: u64,
    ends_look_owed: u64,
    ends_look_owed_oldest_age_s: Option<u64>,
    ends_waiting_for_event: u64,
    ends_reopened_24h: u64,
    ends_reopened_7d: u64,
    opened_24h: u64,
    ended_24h: u64,
    done_24h: u64,
    retired_24h: u64,
    opened_7d: u64,
    ended_7d: u64,
    done_7d: u64,
    retired_7d: u64,
    old: [OldWeek; OLD_WEEKS],
    old_undated: u64,
    seats: Tallies,
}

/// How long past its `due` an open row is, in seconds.
pub(crate) fn late_by(row: &Row, now: f64) -> Option<f64> {
    let due = f(row, "due").filter(|due| *due < now)?;
    if closed(row) || is_waiting(row, now).is_some() {
        return None;
    }
    let lift_max_s = crate::resident::idleassigned::STANDDOWN_LIFT_S;
    standdown_rests_until(row, now, lift_max_s).is_none().then_some(now - due)
}

/// One owner's rows: open now and late among them, and those of them filed and ended in the last 24 h.
#[derive(Default, Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Tally {
    pub(crate) open: u64,
    pub(crate) late: u64,
    pub(crate) opened_24h: u64,
    pub(crate) ended_24h: u64,
}

pub(crate) type Tallies = BTreeMap<String, Tally>;

/// Count one row for the seat that holds it: the one definition `fab task health` and `fab task add` both read. A row
/// nobody owns counts for no one.
pub(crate) fn tally(row: &Row, now: f64, into: &mut Tallies) {
    let owner = owner_of(row);
    if owner.is_empty() || owner.eq_ignore_ascii_case("unowned") {
        return;
    }
    let facts = rowfold::facts(row);
    let add = Tally {
        open: u64::from(facts.end.is_none()),
        late: u64::from(late_by(row, now).is_some()),
        opened_24h: u64::from(now - facts.created <= DAY),
        ended_24h: u64::from(facts.end.is_some_and(|end| now - end.at <= DAY)),
    };
    if add == Tally::default() {
        return;
    }
    if !into.contains_key(owner) {
        into.insert(owner.to_owned(), Tally::default());
    }
    if let Some(held) = into.get_mut(owner) {
        held.open += add.open;
        held.late += add.late;
        held.opened_24h += add.opened_24h;
        held.ended_24h += add.ended_24h;
    }
}

/// The seats that filed more than they ended in 24 h, the furthest ahead first, five at most.
fn grew(fig: &Figures) -> Vec<(&str, Tally)> {
    let mut out: Vec<(&str, Tally)> = fig.seats.iter().filter(|(_, t)| t.opened_24h > t.ended_24h).map(|(seat, t)| (seat.as_str(), *t)).collect();
    out.sort_by_key(|(seat, t)| (std::cmp::Reverse(t.opened_24h - t.ended_24h), *seat));
    out.truncate(5);
    out
}

fn grew_lines(fig: &Figures) -> impl Iterator<Item = String> + '_ {
    grew(fig).into_iter().map(|(seat, t)| format!("  {seat}: opened {}, closed {} in 24 h; {} open, {} of them late", t.opened_24h, t.ended_24h, t.open, t.late))
}

impl Figures {
    /// The open count 7 days ago, from the 7-day movement: rows opened in the window were not open then, rows ended
    /// in the window were.
    fn was_open(&self) -> i64 {
        (self.open as i64) - (self.opened_7d as i64 - self.ended_7d as i64)
    }

    fn burning_down(&self) -> bool {
        self.ended_7d > self.opened_7d
    }

    pub fn ends_look_owed(&self) -> u64 {
        self.ends_look_owed
    }

    pub fn ends_look_owed_oldest_age_s(&self) -> Option<u64> {
        self.ends_look_owed_oldest_age_s
    }

    pub fn ends_waiting_for_event(&self) -> u64 {
        self.ends_waiting_for_event
    }

    pub fn old_tasks(&self) -> (u64, u64, u64) {
        (self.old[0].open, self.old_undated, self.old[1].open)
    }
}

#[derive(Default, Clone, Debug, PartialEq, Eq)]
pub struct Snapshot {
    pub all: Figures,
    pub by_project: Vec<(String, Figures)>,
}

impl Snapshot {
    /// The figures for `project` (zeroed when the ledger holds no task of that project).
    pub fn for_project(&self, project: &str) -> Figures {
        self.by_project
            .iter()
            .find(|(name, _)| name == project)
            .map(|(_, fig)| fig.clone())
            .unwrap_or_default()
    }
}

/// Fold task rows once into whole-ledger and per-project health figures at `now`, over the exact rows
/// `fab task list` names so open counts never disagree across `fab task health`, `/work`, and `/`.
pub fn snapshot_rows<'a>(rows: impl Iterator<Item = &'a Row>, now: f64, owners: &[String], root: Option<&Path>) -> Snapshot {
    let mut all = Figures::default();
    let mut by_project: std::collections::BTreeMap<String, Figures> = std::collections::BTreeMap::new();
    let today = root.map(crate::custodyserve::Today::of).unwrap_or_default();
    for row in rows {
        count(row, now, owners, root, &mut all);
        let key = today.name(tagged_project(row).unwrap_or("(no project)")).to_owned();
        count(row, now, owners, root, by_project.entry(key).or_default());
    }
    let mut ordered: Vec<(String, Figures)> = by_project.into_iter().collect();
    ordered.sort_by(|a, b| b.1.open.cmp(&a.1.open).then(a.0.cmp(&b.0)));
    Snapshot { all, by_project: ordered }
}

/// One-pass snapshot over the native rows that speak for their id and the routed ones, as `fab task list` reads them.
pub(crate) fn snapshot_record(record: &Record, routed: &Rows, now: f64) -> Snapshot {
    let owners = crate::owner::owner_names(&record.settings);
    snapshot_rows(listed(record, routed), now, &owners, Some(record.root()))
}

/// What the open rows of one scope wait for.
#[derive(Default, Clone, Debug, PartialEq, Eq)]
pub struct Left {
    /// A seat could begin it now.
    pub ready: u64,
    /// A seat is at it, or its lanes did not read: never taken for a wait.
    pub in_work: u64,
    /// Whether a seat is at it did not read (its lanes or its owner's helpers).
    pub not_read: u64,
    pub person: u64,
    pub event: u64,
    /// In a project the owner paused.
    pub paused: u64,
    pub upkeep: u64,
}

impl Left {
    /// Whether a row of substance is open: one that a seat could begin, or is at.
    pub fn substance(&self) -> bool {
        self.ready + self.in_work + self.not_read > 0
    }

    fn figures(&self) -> [(&'static str, u64); 7] {
        [("ready", self.ready), ("in work", self.in_work), ("not read", self.not_read), ("waits for a person", self.person), ("for a date or event", self.event), ("paused", self.paused), ("upkeep", self.upkeep)]
    }

    /// "N not read" stands only when there are some.
    fn words(&self) -> String {
        self.figures().iter().filter(|(what, n)| *what != "not read" || *n > 0)
            .map(|(what, n)| if *what == "not read" { format!("{n} {what}") } else { format!("{what} {n}") })
            .collect::<Vec<_>>().join(", ")
    }
}

/// [`left`]'s answer: each project's rows, the owners (in lower case) of rows of substance, and each project's newest row
/// that a seat could begin.
#[derive(Default, Debug)]
pub struct Remains {
    pub projects: BTreeMap<String, Left>,
    pub busy: BTreeSet<String>,
    pub newest: BTreeMap<String, Row>,
}

/// A project by its one registered name, else as it is said, in lower case ("" stays "").
pub fn known(global: &Path, project: &str) -> String {
    crate::custodyserve::project_key(global, Some(project)).unwrap_or_else(|| project.trim().to_ascii_lowercase())
}

/// The setting that names paused projects beside those whose light is red.
pub const PAUSED_KEY: &str = "tasks.paused_projects";

/// The paused projects, each by its one registered name: the owner set the light red, or `tasks.paused_projects` names it.
/// Err when the lights do not read.
pub fn paused_projects(global: &Path) -> Result<BTreeSet<String>, String> {
    let named = crate::settings::list(&crate::resident::values_arc(global), PAUSED_KEY, &[])?;
    Ok(fleetd_seats::team::red_lights(global)?.into_iter().chain(named).filter(|p| !p.trim().is_empty()).map(|p| known(global, &p)).collect())
}

/// Whether `project`, by any name of it, is paused ([`paused_projects`]): the one question for whoever counts or hands out.
pub fn paused(global: &Path, project: &str) -> Result<bool, String> {
    Ok(paused_projects(global)?.contains(&known(global, project)))
}

/// Whether nothing is left of `project`, by any name of it, so that no program thinks up work for it (`nothingleft::quiet`).
pub fn quiet(global: &Path, project: &str, now: f64) -> bool {
    fleetd_seats::nothingleft::quiet(global, &known(global, project), now)
}

/// What is left of each project that has a row at all, open or ended.
pub fn left<'a>(global: &Path, rules: &Rules, rows: impl Iterator<Item = &'a Row>, now: f64) -> Result<Remains, String> {
    let paused = paused_projects(global)?;
    // What every row asks of the live panes and helpers is read once for the whole pass.
    crate::resident::lanefill::with_pass_scope(|| {
        let mut names: BTreeMap<String, String> = BTreeMap::new();
        let mut out = Remains::default();
        for row in rows {
            let said = tagged_project(row).unwrap_or("");
            let project = names.entry(said.to_owned()).or_insert_with(|| known(global, said)).clone();
            let left = out.projects.entry(project.clone()).or_default();
            if closed(row) {
                continue;
            }
            if paused.contains(&project) {
                left.paused += 1;
                continue;
            }
            let owner = owner_of(row).to_ascii_lowercase();
            let standing = rules.standing(row, now);
            *match standing {
                Standing::Ready => &mut left.ready,
                Standing::InWork => &mut left.in_work,
                Standing::Unread => &mut left.not_read,
                Standing::Person => &mut left.person,
                Standing::Event => &mut left.event,
                Standing::Upkeep => &mut left.upkeep,
            } += 1;
            if standing == Standing::Ready && out.newest.get(&project).is_none_or(|held| f(held, "created") < f(row, "created")) {
                out.newest.insert(project, row.clone());
            }
            if matches!(standing, Standing::Ready | Standing::InWork | Standing::Unread) {
                out.busy.insert(owner);
            }
        }
        Ok(out)
    })
}

/// The resident's one count of what is left, and when it was made. `generation` is the record's generation as it stood
/// when the count was made: it stands while nothing was folded into the record after it.
pub struct Reading {
    at: f64,
    generation: u64,
    remains: Result<Remains, String>,
}

/// How long a count stands when nothing was folded into the record after it. A date or an event that comes due is
/// counted anew within it, so a row waiting on one is never held longer than this.
const KEEP_S: f64 = 300.0;

/// Make the count over the open rows `fab task list` names and keep it on `tasks` for the verb. The record is held only to
/// copy them (and one ended row of each project, so that a project with none open is still named): the judge reads lanes
/// and helpers without it. `global` holds the settings, lanes and registry the judge reads.
///
/// The resident makes this every 60 s whether or not anything moved. Judging every open row is
/// dear, so the last count stands while the record's own generation is the one it was made on and it is under
/// [`KEEP_S`] old; a count that did not read never stands, so an unread source stays UNKNOWN.
pub(crate) fn read_left(tasks: &crate::Tasks, global: &Path, now: f64) -> Result<std::sync::Arc<Reading>, String> {
    // The generation is taken where the rows are copied, so it is the one the count stands on: a row folded between
    // the look above and here is in this count and moves the mark.
    let count = || -> Result<(u64, Result<Remains, String>), String> {
        let union = tasks.union_rows(&crate::settings::Settings::load(tasks.root())?)?;
        let (mark, rows): (u64, Vec<Row>) = tasks.with_record(|record| {
            record.refresh()?;
            let mut ended = BTreeSet::new();
            Ok((record.generation(), listed(record, &union).filter(|row| !closed(row) || ended.insert(tagged_project(row).unwrap_or("").to_owned())).cloned().collect()))
        })?;
        Ok((mark, left(global, &Rules::of_root(global), rows.iter(), now)))
    };
    let standing = tasks.left_reading.lock().unwrap_or_else(|e| e.into_inner()).clone();
    // The record is asked only where a count stands that may be kept: without one, its look would be made twice.
    if let Some(kept) = standing.filter(|r| r.remains.is_ok() && now - r.at < KEEP_S) {
        let mark = tasks.with_record(|record| {
            record.refresh()?;
            Ok(record.generation())
        })?;
        if kept.generation == mark {
            return Ok(kept);
        }
    }
    // A count that did not read stays the last Reading, as UNKNOWN, never an empty one; it never stands (above), whatever its mark.
    let (made_on, remains) = match count() { Ok(pair) => pair, Err(why) => (0, Err(why)) };
    let reading = std::sync::Arc::new(Reading { at: now, generation: made_on, remains });
    *tasks.left_reading.lock().unwrap_or_else(|e| e.into_inner()) = Some(std::sync::Arc::clone(&reading));
    Ok(reading)
}

impl Reading {
    pub(crate) fn remains(&self) -> Result<&Remains, String> {
        self.remains.as_ref().map_err(Clone::clone)
    }
}

/// The wall-clock time, on this machine's clock, by which the next count is due.
fn next_count(tasks: &crate::Tasks, now: f64) -> String {
    let every = 60.0;
    let due = if tasks.opened + every > now { tasks.opened + every } else { now + every } as i64;
    let at = (due + fleetd_infra::time::Zone::local().offset_at(due)).rem_euclid(86_400) / 60;
    format!("{}:{:02}", at / 60, at % 60)
}

/// The rows `fab task list` names: the native ones that speak for their id, and the routed ones beside them.
/// native-only: with `legacy::routed` beside it
pub(crate) fn listed<'a>(record: &'a Record, routed: &'a Rows) -> impl Iterator<Item = &'a Row> {
    record
        .records()
        .filter(|row| legacy::pick(Some(*row), routed.get(s(row, "id"))) == legacy::Home::Native)
        .chain(legacy::routed(routed, record).map(|(_, row)| row).filter(|row| !legacy::continued(row)))
}

/// `fab task health [--project NAME | --all-projects] [--json]`: the ledger's weather gauge. Its own figures are counted
/// now; what is left is the resident's last [`Reading`], never counted for the asker.
pub(crate) fn command(tasks: &crate::Tasks, mut say: Say, args: &[String], caller: Option<&str>, union: Option<&Result<std::sync::Arc<Rows>, String>>) -> Result<Say, String> {
    let (fields, words) = match argv::take(args, &TASK_FLAGS) {
        Ok(taken) => taken,
        Err(e) => return Ok(say.fail(2, &format!("fab task health: {e}"))),
    };
    let mut foreign: Vec<&String> = fields.keys().filter(|k| !leg_flags("health").contains(&k.as_str())).collect();
    foreign.sort();
    if !foreign.is_empty() {
        let named: Vec<String> = foreign.iter().map(|k| format!("--{}", k.replace('_', "-"))).collect();
        let be = if foreign.len() == 1 { "is" } else { "are" };
        return Ok(say.fail(2, &format!("fab task health: {} {be} not read by this verb\n{}", named.join(", "), task_usage())));
    }
    if let Some(stray) = words.iter().find(|w| w.starts_with('-')) {
        return Ok(say.fail(2, &format!("fab task health: unknown flag {stray}\n{}", task_usage())));
    }
    if let Some(word) = words.first() {
        return Ok(say.fail(2, &format!("fab task health: unexpected {}\n{}", repr(word), task_usage())));
    }
    let project = flag(&fields, "project");
    if switch(&fields, "all_projects") {
        if let Some(p) = project {
            return Ok(say.fail(2, &format!("fab task health: --project {p} and --all-projects name two different scopes and cannot be combined; pass --project {p} for that project's rows, or --all-projects for every project's")));
        }
    }

    let routed = match union {
        Some(Ok(rows)) => rows,
        Some(Err(why)) => return Ok(say.fail(2, &format!("fab task health: the canonical task fold is UNKNOWN: {why}"))),
        None => return Ok(say.fail(2, "fab task health: this record is not bound to a task fold, so the count is UNKNOWN")),
    };
    let now = clock::now();
    let snap = tasks.with_record(|record| {
        record.refresh()?;
        Ok(snapshot_record(record, routed, now))
    })?;
    let as_json = switch(&fields, "json");
    // The figures stand though there is no count of what is left, or it did not read: that line then says so.
    let root = tasks.root();
    let reading = tasks.left_reading.lock().unwrap_or_else(|e| e.into_inner()).clone();
    let age = reading.as_ref().map(|r| (now - r.at).max(0.0));
    let due = reading.is_none().then(|| next_count(tasks, now));
    // None: not counted yet.
    let left_of = |project: Option<&str>| reading.as_ref().map(|r| r.remains().map(|all| match project {
        None => all.projects.values().fold(Left::default(), |a, b| Left {
            ready: a.ready + b.ready, in_work: a.in_work + b.in_work, not_read: a.not_read + b.not_read, person: a.person + b.person,
            event: a.event + b.event, paused: a.paused + b.paused, upkeep: a.upkeep + b.upkeep,
        }),
        Some(p) => all.projects.get(&if p == "(no project)" { String::new() } else { known(root, p) }).cloned().unwrap_or_default(),
    }));
    let left_words = |project: Option<&str>| match left_of(project) {
        None => format!("what is left: not counted yet, first count at {}", due.as_deref().unwrap_or("")),
        Some(Err(why)) => format!("what is left did not read ({why})"),
        Some(Ok(l)) => l.words(),
    };
    let counted = age.map(|s| format!("what is left counted {}", clock::ago(s)));
    let with_left = |figures: Value, project: Option<&str>| {
        let mut out = figures;
        out["left"] = match left_of(project) {
            None => json!({"not_counted_yet": true, "first_count_at": due}),
            Some(Err(why)) => json!({"unread": why}),
            Some(Ok(l)) => Value::Object(l.figures().into_iter().map(|(what, n)| (what.replace(' ', "_"), n.into())).collect()),
        };
        if let Some(s) = age {
            out["left_counted_s_ago"] = (s as u64).into();
        }
        out
    };
    let own_line = |fig: &Figures| caller.and_then(|seat| fig.seats.get(seat).filter(|t| t.open > 0))
        .map(|t| format!("  you hold {} open rows, {} of them late", t.open, t.late));
    if switch(&fields, "all_projects") && project.is_none() {
        // One line per project, sorted by open count; the same line stands on the console.
        if as_json {
            let mut out = Map::new();
            for (name, fig) in &snap.by_project {
                out.insert(name.clone(), with_left(json_figures(fig), Some(name)));
            }
            emit(&mut say, Value::Object(out));
        } else {
            if let Some(counted) = &counted {
                say.out(counted);
            }
            for (name, fig) in &snap.by_project {
                say.out(&format!("{} · {}", line(name, fig), left_words(Some(name))));
                grew_lines(fig).for_each(|l| say.out(&l));
            }
            own_line(&snap.all).iter().for_each(|l| say.out(l));
        }
        return Ok(say);
    }

    let figures = match project {
        Some(p) => snap.for_project(crate::custodyserve::Today::of(root).name(p)),
        None => snap.all,
    };
    let scope_name = project.unwrap_or("all projects");
    if as_json {
        emit(&mut say, with_left(json_figures(&figures), project));
    } else {
        let head = counted.as_deref().map_or_else(|| scope_name.to_owned(), |c| format!("{scope_name} · {c}"));
        say.out(&format!("{}\n{}", block(&head, &figures), left_words(project)));
        grew_lines(&figures).for_each(|l| say.out(&l));
        own_line(&figures).iter().for_each(|l| say.out(l));
    }
    Ok(say)
}

/// Fold one row into the figures at `now`.
fn count(row: &Row, now: f64, owners: &[String], root: Option<&Path>, fig: &mut Figures) {
    tally(row, now, &mut fig.seats);
    let facts = rowfold::facts(row);
    let created = facts.created;
    let age = [row.get("created"), row.get("created_at"), row.get("ts")]
        .into_iter()
        .flatten()
        .find_map(|v| {
            v.as_f64().filter(|t| t.is_finite() && *t > 0.0)
                .or_else(|| v.as_str().and_then(crate::clock::parse_stamp).filter(|t| t.is_finite() && *t > 0.0))
        });
    let undated = age.is_none();
    let old_at = |at: f64| age.is_none_or(|t| at - t > OLD_S);
    let week_end = |back: usize| now - back as f64 * WEEK;
    // Opened: every row's creation falls in the window, open or closed — a row opened and ended inside the window
    // was opened in it, and the trend's net movement needs both sides counted.
    if now - created <= DAY {
        fig.opened_24h += 1;
    }
    if now - created <= 7.0 * DAY {
        fig.opened_7d += 1;
    }
    if let Some(reopen_at) = facts.reopened_at {
        if now - reopen_at <= DAY {
            fig.ends_reopened_24h += 1;
        }
        if now - reopen_at <= 7.0 * DAY {
            fig.ends_reopened_7d += 1;
        }
    }
    if let Some(end) = facts.end {
        match rowfold::look(row, now) {
            Some(rowfold::Look::Ready) => {
                fig.ends_look_owed += 1;
                let owed_at = crate::close_proposal::look_ready_at(row);
                if owed_at > 0.0 && now >= owed_at {
                    let owed_age = (now - owed_at) as u64;
                    fig.ends_look_owed_oldest_age_s =
                        Some(fig.ends_look_owed_oldest_age_s.map_or(owed_age, |prev| prev.max(owed_age)));
                }
            }
            Some(rowfold::Look::WaitingForEvent) => fig.ends_waiting_for_event += 1,
            None => {}
        }
        // Ended: the close instant, split done and retired (abandoned).
        let done = u64::from(end.done);
        let at = end.at;
        if now - at <= DAY {
            fig.ended_24h += 1;
            fig.done_24h += done;
            fig.retired_24h += 1 - done;
        }
        if now - at <= 7.0 * DAY {
            fig.ended_7d += 1;
            fig.done_7d += done;
            fig.retired_7d += 1 - done;
        }
        // An old row was open at the end of every week before the one it ended in, and counts as closed in that one.
        for (back, week) in fig.old.iter_mut().enumerate() {
            if back > 0 && at > week_end(back) {
                week.open += u64::from(old_at(week_end(back)));
            } else if at > week_end(back + 1) {
                week.closed += u64::from(old_at(at));
            }
        }
        return;
    }
    // Open.
    fig.open += 1;
    // Open now reads as open in the weeks before — the same standing assumption the trend's was_open makes — and the
    // bound then sat a week deeper each.
    for (back, week) in fig.old.iter_mut().enumerate() {
        week.open += u64::from(old_at(week_end(back)));
    }
    if undated && old_at(now) {
        fig.old_undated += 1;
    }
    fig.late += u64::from(late_by(row, now).is_some());
    let proposal_stands = crate::close_proposal::proposal_stands(row, now, root);
    if owner_wait::marked_waits_on_owner(&Value::from(row.clone())) || s(row, "state") == "met" || proposal_stands {
        fig.waiting += 1;
    }
    if let Some((at, look_first)) = rowfold::standing_proposal(row, proposal_stands, owners, created) {
        let in_day = now - at <= DAY;
        if look_first {
            fig.closes_look_first += 1;
            if in_day {
                fig.closes_look_first_24h += 1;
            }
        } else {
            fig.closes_waiting_on_lead += 1;
            if in_day {
                fig.closes_waiting_on_lead_24h += 1;
            }
        }
    }
    if now - spoken_at(row).max(created) > QUIET_DAYS * DAY {
        fig.quiet += 1;
    }
}

/// The JSON of one scope's figures.
fn json_figures(fig: &Figures) -> Value {
    json!({
        "open": fig.open,
        "late": fig.late,
        "waiting_for_a_word": fig.waiting,
        "closes_waiting_on_lead": fig.closes_waiting_on_lead,
        "closes_look_first": fig.closes_look_first,
        "ends_look_owed": fig.ends_look_owed,
        "ends_look_owed_oldest_age_s": fig.ends_look_owed_oldest_age_s,
        "ends_waiting_for_event": fig.ends_waiting_for_event,
        "quiet_over_3_days": fig.quiet,
        "trend": {"open_was_7d_ago": fig.was_open(), "burning_down": fig.burning_down()},
        "today": {"opened": fig.opened_24h, "ended": fig.ended_24h, "done": fig.done_24h, "retired": fig.retired_24h, "closes_waiting_on_lead": fig.closes_waiting_on_lead_24h, "closes_look_first": fig.closes_look_first_24h, "ends_reopened": fig.ends_reopened_24h},
        "seven_days": {"opened": fig.opened_7d, "ended": fig.ended_7d, "done": fig.done_7d, "retired": fig.retired_7d, "ends_reopened": fig.ends_reopened_7d},
        "seats_that_grew": grew(fig).iter().map(|(seat, t)| json!({"seat": seat, "opened": t.opened_24h, "closed": t.ended_24h, "open": t.open, "late": t.late})).collect::<Vec<_>>(),
        "old_tasks": {"open_over_30d": fig.old[0].open, "undated": fig.old_undated, "a_week_ago": fig.old[1].open},
    })
}

/// The ended rows nobody else has looked at and those waiting for an event, each half left out at 0: the words Home,
/// Work and Burndown all say.
pub fn look_owed_parts(owed: u64, oldest_age_s: Option<u64>, waiting: u64) -> Vec<String> {
    let mut parts = Vec::new();
    if owed > 0 {
        let oldest = oldest_age_s.map_or_else(String::new, |age| format!(" (oldest {})", clock::span(age)));
        parts.push(format!("{owed} done, not yet checked by a second agent{oldest}"));
    }
    if waiting > 0 {
        parts.push(if waiting == 1 {
            "1 waits for an event".to_owned()
        } else {
            format!("{waiting} wait for an event")
        });
    }
    parts
}

fn look_owed_tail(fig: &Figures) -> String {
    let parts = look_owed_parts(fig.ends_look_owed, fig.ends_look_owed_oldest_age_s, fig.ends_waiting_for_event);
    if parts.is_empty() {
        String::new()
    } else {
        format!(" · {}", parts.join("; "))
    }
}

/// The one line a project stands on: open with its trend, then late, waiting, quiet, and any ended rows waiting for look.
pub fn line(name: &str, fig: &Figures) -> String {
    format!(
        "{name}: open {}{} · late {} · waiting for a word {} · quiet over 3 days {}{}",
        fig.open, trend(fig), fig.late, fig.waiting, fig.quiet, look_owed_tail(fig)
    )
}

/// The old rows of one scope in words: open now and a week ago, then those closed week by week. None where no week holds one.
pub fn old_line(fig: &Figures) -> Option<String> {
    if fig.old.iter().all(|week| *week == OldWeek::default()) {
        return None;
    }
    let closed: Vec<String> = fig.old.iter().map(|week| week.closed.to_string()).collect();
    Some(format!(
        "Tasks older than 30 days: {} open, {} a week ago. Closed in each of the last {OLD_WEEKS} weeks, latest first: {}.",
        fig.old[0].open, fig.old[1].open, closed.join(", ")
    ))
}

/// The trend words: how many fewer or more are open than 7 days ago, and whether the ledger burns down.
fn trend(fig: &Figures) -> String {
    let verdict = crate::burndown::verdict(fig.was_open(), fig.open as i64);
    // Nothing open a week ago is nothing to compare with: a new list has no trend.
    match fig.open as i64 - fig.was_open() {
        _ if fig.was_open() <= 0 => String::new(),
        0 => format!(" (as many as 7 days ago, {verdict})"),
        n => format!(" ({} {} than 7 days ago, {verdict})", n.abs(), if n < 0 { "fewer" } else { "more" }),
    }
}

/// The block one scope answers: the open figure with its trend, the snapshot counts, then today and 7 days.
pub fn block(scope: &str, fig: &Figures) -> String {
    let lf_part = if fig.closes_look_first_24h > 0 {
        format!(" and {} more that must be looked at first", fig.closes_look_first_24h)
    } else {
        String::new()
    };
    format!(
        "fab task health — {scope}\n\
         open {}{}\n\
         late {} · waiting for a word {} · quiet over 3 days {}{}\n\
         last 24 h: {} opened, {} ended ({} done, {} retired), {} closes waiting on lead{lf_part}, {} ends opened again\n\
         last 7 days: {} opened, {} ended ({} done, {} retired)",
        fig.open,
        trend(fig),
        fig.late,
        fig.waiting,
        fig.quiet,
        look_owed_tail(fig),
        fig.opened_24h,
        fig.ended_24h,
        fig.done_24h,
        fig.retired_24h,
        fig.closes_waiting_on_lead_24h,
        fig.ends_reopened_24h,
        fig.opened_7d,
        fig.ended_7d,
        fig.done_7d,
        fig.retired_7d,
    )
}

fn emit(say: &mut Say, value: Value) {
    let encoded = fleetd_infra::json::encode(&value).unwrap_or_default();
    say.out(&String::from_utf8_lossy(&encoded));
}

#[cfg(test)]
mod tests {
    use super::*;
    use fleetd_seats::nothingleft::{decide, Act, Agent, Stands};

    // danger: reached-people: a row taken for a wait while a seat could begin it, or is at it, tells the owner that all is
    // done and lays working agents to rest.
    #[test]
    fn nothing_is_left_only_where_no_row_can_be_begun_or_is_under_way_and_only_an_idle_agent_rests() {
        let now = 1_800_000_000.0;
        let dir = std::env::temp_dir().join(format!("g5-left-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("registry-authored.json"), r#"{"projects":{"halted":{"state":{"colour":"red"}},"alpha":{"state":{"colour":"green"}}}}"#).unwrap();
        let rules = Rules::of_values(&Map::new(), None);
        let unread = Rules::of_values(&Map::new(), None).with_global(&dir.join("broken"));
        std::fs::create_dir_all(dir.join("broken/work")).unwrap();
        for claims in ["broken/.claims.json", "broken/work/.claims.json"] { std::fs::write(dir.join(claims), "{torn").unwrap(); }
        let row = |more: Value| {
            let mut row = json!({"id": "task/1", "kind": "task", "state": "open", "about": "alpha", "title": "t", "criteria": ["c"], "owner": "ann", "created": now - 60.0});
            row.as_object_mut().unwrap().extend(more.as_object().unwrap().clone());
            row.as_object().unwrap().clone()
        };
        let of = |rules: &Rules, row: &Row| left(&dir, rules, std::iter::once(row), now).unwrap();
        // (the row, the one count it falls in)
        let table = [
            (json!({}), "ready"),
            (json!({"owner": ""}), "ready"),
            (json!({"state": "late", "due": now - 9.0}), "ready"),
            (json!({"title": "routine upkeep of the logs"}), "ready"),
            (json!({"refs": ["claimed:ann"]}), "in work"),
            (json!({"refs": ["dispatch:7"]}), "in work"),
            (json!({"refs": ["lane:x"]}), "in work"),
            (json!({"state": "met"}), "in work"),
            (json!({"state": null, "status": "in_progress"}), "in work"),
            (json!({"close_proposal": {"by": "ann", "at": now - 60.0, "because": "done"}}), "in work"),
            (json!({"refs": ["needs-person"]}), "waits for a person"),
            (json!({"labels": ["waits:owner"]}), "waits for a person"),
            (json!({"next": "not before 2027-06-01", "created": now - 60.0}), "for a date or event"),
            (json!({"waits_for": "the release", "due": now + 9e4}), "for a date or event"),
            (json!({"waits_for": "the release", "due": now - 9.0}), "ready"),
            (json!({"kind": "goal"}), "for a date or event"),
            (json!({"about": "halted"}), "paused"),
            (json!({"labels": ["upkeep"]}), "upkeep"),
        ];
        let mut wrong = Vec::new();
        for (more, want) in table {
            let got = of(&rules, &row(more.clone()));
            let total = got.projects.values().next().unwrap();
            let is: Vec<&str> = total.figures().into_iter().filter(|(_, n)| *n > 0).map(|(what, _)| what).collect();
            if is != [want] || total.substance() != ["ready", "in work"].contains(&want) { wrong.push(format!("{more}: {is:?}, not {want}")); }
        }
        assert!(wrong.is_empty(), "{wrong:#?}");
        assert!(of(&unread, &row(json!({}))).projects["alpha"].substance(), "lanes that do not read are no proof that nobody works");
        let _ = std::fs::remove_dir_all(&dir);

        let idle = Agent { quiet: true, owes: false, idle: Some(true), rest: Stands::None, idle_s: 1800.0 };
        for (agent, want) in [
            (idle, Act::Rest),
            (Agent { quiet: false, ..idle }, Act::Leave),
            (Agent { owes: true, ..idle }, Act::Leave),
            (Agent { idle: Some(false), ..idle }, Act::Leave),
            (Agent { idle: None, ..idle }, Act::Leave),
            (Agent { idle_s: 60.0, ..idle }, Act::Leave),
            (Agent { rest: Stands::Other, ..idle }, Act::Leave),
            (Agent { rest: Stands::Ours, ..idle }, Act::Leave),
            (Agent { rest: Stands::Ours, quiet: false, idle: None, ..idle }, Act::End("there is work again")),
            (Agent { rest: Stands::Ours, owes: true, ..idle }, Act::End("there is work again")),
            (Agent { rest: Stands::Ours, idle: Some(false), ..idle }, Act::End("it was given a turn")),
            (Agent { rest: Stands::Other, quiet: false, ..idle }, Act::Leave),
        ] {
            assert_eq!(decide(agent, 1800.0), want, "{agent:?}");
        }
    }

    // The resident makes the count every 60 s whether or not anything moved: while the record's
    // generation stands and the count is under `KEEP_S`, the last one stands; past it, a new one is made.
    #[test]
    fn the_last_count_stands_while_the_record_stands_and_a_new_one_is_made_past_keep() {
        let now = 1_800_000_000.0;
        let dir = std::env::temp_dir().join(format!("g5-left-keep-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let tasks = crate::Tasks::open(&dir);
        let first = read_left(&tasks, &dir, now).unwrap_or_else(|e| panic!("the count did not read: {e}"));
        let standing = read_left(&tasks, &dir, now + 30.0).unwrap();
        assert!(std::sync::Arc::ptr_eq(&first, &standing), "nothing moved, so the count was made again");
        let past = read_left(&tasks, &dir, now + KEEP_S + 1.0).unwrap();
        assert!(!std::sync::Arc::ptr_eq(&first, &past), "a count older than KEEP_S stands past KEEP_S");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn old_open_tasks_count_undated_as_old_and_the_same_count_a_week_ago() {
        let now = 1_800_000_000.0;
        let day = 86_400.0;
        let task = |id: &str, state: &str, created: Option<f64>, closed_at: Option<f64>| {
            let mut r = json!({"id": id, "kind": "task", "state": state, "about": "fleet", "title": "t", "owner": "ann"});
            if let Some(c) = created { r["created"] = json!(c); }
            if let Some(at) = closed_at { r["closed"] = json!({"at": at}); }
            r.as_object().unwrap().clone()
        };
        let rows = [
            task("task/1", "open", Some(now - 40.0 * day), None),                  // 40d old; 33d a week ago: old both times
            task("task/2", "open", Some(now - 33.0 * day), None),                  // 33d old; 26d a week ago: old now only
            task("task/3", "open", None, None),                                    // undated: old at every age
            task("task/4", "open", Some(now - 10.0 * day), None),                   // young
            task("task/5", "done", Some(now - 60.0 * day), Some(now - 2.0 * day)),  // ended in the week: open+old a week ago
            task("task/6", "done", Some(now - 60.0 * day), Some(now - 10.0 * day)), // ended before the week: not open then
            task("task/7", "done", Some(now - 20.0 * day), Some(now - 2.0 * day)),  // ended in the week but 13d old then
        ];
        let snap = snapshot_rows(rows.iter(), now, &[], None);
        // open+old now: task/1, task/2, task/3 — 3, of them 1 undated;
        // a week ago: task/1 (33d then), task/3 (undated), task/5 (53d then, still open) — 3.
        assert_eq!(snap.all.old_tasks(), (3, 1, 3));
        assert_eq!(snap.for_project("fleet").old_tasks(), (3, 1, 3));
        // A routed row carries no created/ts: undated, so old, and said.
        let routed = [json!({"id": "task/8", "kind": "task", "status": "open", "about": "fleet", "title": "r"}).as_object().unwrap().clone()];
        assert_eq!(snapshot_rows(routed.iter(), now, &[], None).all.old_tasks(), (1, 1, 1));
    }
}
