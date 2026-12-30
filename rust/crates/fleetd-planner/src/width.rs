
use fleetd_bones::lanecap_sample::SeatWaiting;
use crate::board::Begin;
use crate::settings::Settings;
use fleetd_bones::clock::{Body, Ctx, Input, Mount, Outcome};
use fleetd_bones::kernel::{secs, Answer, Breach, Obligation};
use fleetd_bones::lane_passes::{self as lanes, WidthState, LANE_OWING_PREFIX, UNDER_WIDTH_PREFIX};
use fleetd_bones::{Bones, Opener, Poster};
use fleetd_tasks::union::{Rows as Routed, View};
use serde_json::Map;

/// A task row of the union.
type Row = Map<String, Value>;
use serde_json::{json, Value};
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Duration, SystemTime};

pub const EVENT: &str = "seat.width";
pub const PROJECTION: &str = "width";
pub const TICK: &str = "timer:kernel:tick:idle-seat";
pub const SUB_UNDER: &str = "timer:kernel:sub:under-width";
pub const SUB_OWING: &str = "timer:kernel:sub:lane-owing";
pub const POST_UNDER: &str = "width-post";
pub const POST_OWING: &str = "lane-owing-post";
pub const NOTES_FACT: &str = "width.notes";
/// The fact that serves one seat's helper places and ready rows to the hook rules (`Width::room`).
pub const ROOM_FACT: &str = "width.room";
/// The ready rows `width.room` names, first to take first.
const ROOM_ROWS: usize = 3;
pub const ROOM_HELPERS: usize = 3;
/// The fact that serves the open lane deficits to the hook rules (`WidthState::owing_facts`).
pub const OWING_FACT: &str = "width.owing";
const OPEN_STATUSES: [&str; 2] = ["open", "in_progress"];
const SHARED: &str = "shared";
const TAKEABLE: [&str; 2] = ["BEHIND", "ON PACE"];
const TRANSITION_KEYS: [&str; 4] = ["authority_until", "next_reset_at", "horizon_at", "evidence_until"];
/// chat's typed refusal of a reused key with other words (fleetd-chat ChatError::KeyReused): the row is on disk.
const REUSED: &str = "operation key reused";

#[derive(Clone)]
pub struct Union {
    pub rows: Arc<View>,
    pub routed: Arc<Routed>,
}

pub type Tasks = Arc<dyn Fn() -> Result<Union, String> + Send + Sync>;
/// Nonblocking hook union reader: `Ok(None)` when a cold multi-MiB ledger is still warming in the background.
pub type HookTasks = Arc<dyn Fn() -> Result<Option<Union>, String> + Send + Sync>;

/// A seat's open `[ACT]` asks at a time, newest first, `{id, from}` each (fleetd-tasks books.rs `fresh_acts`).
pub type Asks = Arc<dyn Fn(&str, f64) -> Result<Vec<Value>, String> + Send + Sync>;

/// What each seat that holds old git lanes hears of them (fleetd-tasks work/old.rs `clauses`).
pub type OldLanes = Arc<dyn Fn() -> Result<BTreeMap<String, String>, String> + Send + Sync>;
/// When a seat last claimed or released a lane, in unix seconds (fleetd-tasks work/old.rs `worked_at`).
pub type Worked = Arc<dyn Fn(&str) -> f64 + Send + Sync>;
/// A seat's line of finished lanes nobody handed in, given once (fleetd-tasks work/unhanded.rs `take`).
pub type Once = Arc<dyn Fn(&str) -> Option<String> + Send + Sync>;
/// How often the pass asks for them: it runs git, and a lane grows old by the hour.
const OLD_LANES_S: f64 = 600.0;

#[derive(Clone, Debug, PartialEq)]
pub enum NoWork {
    Unknown(String),
    Proven(Vec<(String, String)>),
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct Reading {
    pub seat: String,
    pub available: Option<i64>,
    pub running: Option<i64>,
    /// How many of `running` only wait for a machine.
    pub helpers_waiting: Option<i64>,
    /// The helpers that have reported and still count as open though nothing of their own runs: id and label.
    pub reported: Vec<(String, String)>,
    /// One line each for the background tasks that have printed nothing for long, with the stop that ends each.
    pub quiet: Vec<String>,
    /// The helpers that stand at a permission question nobody is shown, each by its question's delivery key and its line.
    pub asked: Vec<(String, String)>,
    /// The most helpers it may have alive, parked ones with the working.
    pub alive_limit: Option<i64>,
    pub effective: Option<i64>,
    /// Its places are a limit, never a number it owes ([`crate::board::bursts`]): no line asks it for one more helper.
    pub bursts: bool,
    pub posture: crate::board::LoadPosture,
    pub since: Option<f64>,
    pub held: Option<i64>,
    pub waiting: Option<i64>,
    pub under: Option<bool>,
    pub project: Option<String>,
    pub lead: Option<String>,
    pub why: Option<String>,
    pub ready: Option<i64>,
    /// The held rows that could start now, by the board's own count ([`crate::board::could_start`]): 0 for a seat that
    /// is asked for none (resting, bursting, its helpers mostly waiting), None where the rows did not read.
    pub could: Option<i64>,
    /// The ready rows behind `ready`, the first to take first ([`ROOM_ROWS`] at most): priority, then the oldest filed.
    pub ready_rows: Vec<String>,
    pub ready_urgent: Vec<String>,
    pub resource: Option<String>,
    pub valid_until: Option<f64>,
    pub load: Option<String>,
    pub load_why: Option<String>,
    pub deficit: Option<String>,
    pub finish_first: Option<String>,
    pub nowork: Option<NoWork>,
    /// The oldest own ready, not-running row behind the deficit.
    pub owing: Option<lanes::OwingRef>,
    pub owing_valid_until: Option<f64>,
    /// How the seat's free-slots memo read: fresh, missing, stale or other.
    pub memo: &'static str,
}

impl Reading {
    pub fn event(&self) -> Value {
        json!({"seat": self.seat, "under": self.under, "width": lanes::width_text(self.running.map(|r| r - self.helpers_waiting.unwrap_or(0)), self.effective), "held": self.held,
               "project": self.project, "lead": self.lead, "since": self.since, "ready": self.ready, "resource": self.resource,
               "valid_until": self.valid_until, "owing": self.owing,
               "owing_valid_until": self.owing_valid_until})
    }

    pub fn notes(&self) -> Vec<String> {
        let width = lanes::lanes_text(self.running, self.effective, self.helpers_waiting, self.alive_limit);
        let said = lanes::width_clause(self.under == Some(true), &width, self.held, self.resource.as_deref())
            .or_else(|| match &self.nowork {
                Some(NoWork::Unknown(why)) => lanes::nowork_clause(&width, "unknown", Some(why), &[]),
                Some(NoWork::Proven(rows)) => lanes::nowork_clause(&width, "proven", None, rows),
                None => None,
            })
            .or_else(|| lanes::deficit_clause(&width, self.finish_first.as_deref()));
        self.reported.iter().map(|(id, label)| {
            let named = if label.is_empty() { String::new() } else { format!(" ({label})") };
            format!("helper {id}{named} has reported, nothing of its own runs any more, and it still counts as open: TaskStop {id}")
        }).chain(self.quiet.iter().cloned()).chain(said).collect()
    }
}

/// A helper at a permission question as its seat is told it, once a question (the helper and its script's number are the key).
fn asked_line(helper: &Value, now: f64) -> Option<(String, String)> {
    let id = helper["id"].as_str()?;
    let said = |k: &str, open: &str, end: &str| helper[k].as_str().filter(|v| !v.is_empty()).map(|v| format!(" {open}{v}{end}")).unwrap_or_default();
    let min = ((now - num(&helper["since"])?) / 60.0) as u64;
    Some((format!("asked/{id}/{}", helper["eval"].as_str()?),
          format!("your helper {id}{} has stood for {min} min at a permission question that nobody is shown and fleet does not answer{}: \
                   look at its transcript first; stop it (TaskStop {id}) only if nothing of it runs, then start it again with a form of the command that asks nothing",
                  said("label", "(", ")"), said("cmd", "(`", "`)"))))
}

/// A silent background task as its seat is told it: whose, what it runs, how long it has printed nothing and run, and the stop.
/// A helper whose own call nobody answers (`act`) is told by its own words.
fn quiet_line(task: &Value, now: f64) -> Option<String> {
    let id = task["id"].as_str()?;
    let minutes = |at: &Value| num(at).map(|at| ((now - at) / 60.0) as u64);
    if let Some(act) = task["act"].as_str() {
        let label = task["label"].as_str().filter(|l| !l.is_empty()).map(|l| format!(" ({l})")).unwrap_or_default();
        let act = if act.is_empty() { String::new() } else { format!(" (`{act}`)") };
        return Some(format!("helper {id}{label} has written nothing for {} min with a call unanswered{act}: perhaps it waits for a permission nobody sees. Send it that act in another form, or TaskStop {id}", minutes(&task["since"])?));
    }
    let cmd = task["cmd"].as_str().filter(|c| !c.is_empty()).map(|c| format!(" (`{c}`)")).unwrap_or_default();
    let owner = match (task["helper"].as_str().filter(|h| !h.is_empty()), task["label"].as_str().filter(|l| !l.is_empty())) {
        (Some(helper), Some(label)) => format!(" of finished helper {helper} ({label})"),
        (Some(helper), None) => format!(" of finished helper {helper}"),
        (None, _) => String::new(),
    };
    let ran = minutes(&task["started"]).map(|m| format!(", running {m} min")).unwrap_or_default();
    Some(format!("background task {id}{owner}{cmd} has printed nothing for {} min{ran}: TaskStop {id} unless you still need it", minutes(&task["since"])?))
}

fn int(v: &Value) -> Option<i64> {
    v.as_i64().filter(|_| !v.is_boolean())
}

fn num(v: &Value) -> Option<f64> {
    v.as_f64().filter(|f| f.is_finite() && !v.is_boolean())
}

fn fold(s: &str) -> String {
    s.to_lowercase()
}

fn hold<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

/// The union's rows by owner (casefold), and the umbrellas (rows an open row names through one of `capacity.width_umbrella_links`), walked once per union version.
#[derive(Default)]
struct Owned {
    of: Option<Arc<View>>,
    links: Vec<String>,
    by: HashMap<String, Vec<String>>,
    umbrellas: BTreeSet<String>,
}

impl Owned {
    fn refresh(&mut self, rows: &Arc<View>, links: &[String]) {
        if self.of.as_ref().is_some_and(|held| Arc::ptr_eq(held, rows)) && self.links == links {
            return;
        }
        self.by.clear();
        self.umbrellas.clear();
        for (id, row) in rows.iter() {
            let owner = row.get("owner").map_or_else(String::new, |o| fold(&py(o)));
            self.by.entry(owner).or_default().push(id.clone());
            if OPEN_STATUSES.contains(&row.get("status").and_then(Value::as_str).unwrap_or_default()) {
                for up in links.iter().filter_map(|k| row.get(k).and_then(Value::as_str)).filter(|up| !up.is_empty() && up != id) {
                    self.umbrellas.insert(up.to_owned());
                }
            }
        }
        (self.of, self.links) = (Some(Arc::clone(rows)), links.to_vec());
    }

    fn mine(&self, seat: &str) -> Vec<String> {
        self.by.get(&fold(seat)).cloned().unwrap_or_default()
    }
}

pub(crate) struct Holds<'a> {
    root: &'a Path,
    project: &'a str,
    seat_aliases: Arc<BTreeMap<String, String>>,
    settings: &'a Settings,
    states: Vec<String>,
    umbrellas: BTreeSet<String>,
    standdown: Option<f64>,
    now: f64,
}

impl<'a> Holds<'a> {
    /// The holds of one seat's rows in `project` by the settings the width reads, with no umbrella named: `Reader` alone walks
    /// the rows for those.
    pub(crate) fn new(root: &'a Path, project: &'a str, seat_aliases: Arc<BTreeMap<String, String>>, settings: &'a Settings,
                      now: f64) -> Self {
        let standdown = settings.flag("capacity.width_hold_standdown")
            .then_some(fleetd_tasks::resident::idleassigned::STANDDOWN_LIFT_S);
        Holds { root, project, seat_aliases, settings, states: settings.words("capacity.width_hold_states"), umbrellas: BTreeSet::new(), standdown, now }
    }

    pub(crate) fn reason(&self, id: &str, row: &Row, seat: &str) -> Option<(String, bool)> {
        reason_in_at(row, seat, Some(self.root), self.now)
            .or_else(|| {
                (fleetd_tasks::close_proposal::proposal_unanswered(row, Some(self.root), &self.seat_aliases)
                    || fleetd_bones::seat_passes::awaiting_close_confirmation(
                        row,
                        seat,
                        &self.seat_aliases,
                        |p| {
                            p == self.project
                                || fleetd_tasks::custodyserve::project_key(self.root, Some(p)).as_deref()
                                    == Some(self.project)
                        },
                        |by| {
                            fleetd_tasks::actuator::is_project_lead_with_aliases(
                                self.root,
                                Some(self.project),
                                by,
                                &self.seat_aliases,
                            )
                        },
                    ))
                .then(|| ("waiting for the project lead to confirm closure".to_owned(), false))
            })
            .or_else(|| fleetd_tasks::resident::offer::is_waiting(row, self.now).map(|why| (why, false)))
            .or_else(|| {
                let placed = row.get("placed").and_then(Value::as_object)?;
                let state = placed.get("state").and_then(Value::as_str).filter(|st| self.states.iter().any(|w| w == st))?;
                let why = placed.get("why").map(py).unwrap_or_default();
                // A hold for the one seat that can run the row lasts as long as that seat's rest, never longer.
                match placed.get("seat").and_then(Value::as_str).filter(|s| !s.is_empty()) {
                    None => Some((format!("placement {state}: {why}"), false)),
                    Some(waits) => rests(self.root, self.settings, waits, self.now)
                        .map(|how| (format!("placement {state} for {waits}, which rests ({how}): {why}"), false)),
                }
            })
            .or_else(|| self.umbrellas.contains(id).then(|| ("an umbrella: its open children carry the work".to_owned(), false)))
            .or_else(|| {
                let lift = self.standdown?;
                fleetd_tasks::actuator::standdown_hold(&Value::Object(row.clone()), self.now, lift)
            })
            .or_else(|| {
                row.get("clock_move")?;
                fleetd_tasks::resident::offer::waits_on_event(&Value::Object(row.clone()), self.now).map(|why| (why, false))
            })
    }
}

/// Python's `str(x or "")` of a row field.
fn py(v: &Value) -> String {
    match v {
        Value::Null | Value::Bool(false) => String::new(),
        Value::String(s) => s.clone(),
        other => other.to_string(),
    }
}

type LeadStamp = (u64, u64, u64, i64, i64, i64, i64);

fn lead_file_stamp(path: &Path) -> (Option<LeadStamp>, bool) {
    use std::os::unix::fs::MetadataExt;
    match std::fs::symlink_metadata(path) {
        Ok(m) if m.is_file() => {
            let stamp = (m.dev(), m.ino(), m.size(), m.mtime(), m.mtime_nsec(), m.ctime(), m.ctime_nsec());
            let now = fleetd_infra::time::UtcTimestamp::now().map_or(0.0, fleetd_infra::time::UtcTimestamp::as_unix_f64);
            let changed = (m.mtime() as f64 + m.mtime_nsec() as f64 * 1e-9).max(m.ctime() as f64 + m.ctime_nsec() as f64 * 1e-9);
            (Some(stamp), now - changed >= fleetd_infra::filecache::RACY_S)
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => (None, true),
        _ => (None, false),
    }
}

struct HeldLead {
    project: String,
    stamps: [Option<LeadStamp>; 3],
    lead: Result<Option<String>, String>,
}

/// Default path of the box-booking hardware plan advisory snapshot (`~/` expands to HOME).
pub const HARDWARE_SNAPSHOT_DEFAULT: &str = "~/.local/state/box-booking/plan.json";

/// The reader: the state root, duty 8's union, and the owner walk it keeps.
pub struct Reader {
    root: PathBuf,
    tasks: Option<Tasks>,
    hook_tasks: Option<HookTasks>,
    owned: Mutex<Owned>,
    lead_cache: Mutex<Vec<HeldLead>>,
    /// Test-only override for [`HARDWARE_SNAPSHOT_DEFAULT`].
    hardware_snapshot: Option<PathBuf>,
}

/// One pass's view of the union: read once for every seat the pass reads.
pub type Fold = Result<Union, String>;

impl Reader {
    pub fn new(root: &Path, tasks: Option<Tasks>) -> Reader {
        Reader {
            root: root.to_path_buf(),
            tasks,
            hook_tasks: None,
            owned: Mutex::new(Owned::default()),
            lead_cache: Mutex::new(Vec::new()),
            hardware_snapshot: None,
        }
        .with_hardware_snapshot(None)
    }

    /// Override the box-booking hardware snapshot path (`None` uses [`HARDWARE_SNAPSHOT_DEFAULT`]).
    pub fn with_hardware_snapshot(mut self, path: Option<PathBuf>) -> Reader {
        self.hardware_snapshot = path;
        self
    }

    /// The union, or why it did not read (no reader bound is UNKNOWN, said).
    pub fn union(&self) -> Fold {
        match &self.tasks {
            Some(read) => read(),
            None => Err("no task ledger is bound on this front".into()),
        }
    }

    fn finished(&self, union: &Fold, now: f64) -> fleetd_tasks::finished::Finished {
        match union {
            Ok(u) => fleetd_tasks::finished::Finished::of(&self.root, u.rows.values().map(|r| &**r), now, Duration::from_secs(30), None),
            Err(_) => fleetd_tasks::finished::Finished::empty(&self.root, now),
        }
    }

    pub fn reading(&self, seat: &str, now: f64, s: &Settings, union: &Fold) -> Reading {
        let mut pass = crate::board::StartablePass::new(&self.root, self.finished(union, now));
        let mut leads = HashMap::new();
        self.reading_in_pass(seat, now, s, union, &mut pass, &mut leads, None)
    }

    #[allow(clippy::too_many_arguments)]
    fn reading_in_pass(
        &self,
        seat: &str,
        now: f64,
        s: &Settings,
        union: &Fold,
        pass: &mut crate::board::StartablePass<'_>,
        leads: &mut HashMap<String, Result<Option<String>, String>>,
        ceilings: Option<&BTreeMap<String, (u64, String)>>,
    ) -> Reading {
        let mut doc = self.raw_in_pass(seat, now, s, union, pass, leads, ceilings);
        if doc.under == Some(true) {
            let lock = safe_duration(s.number("planner.settings_lock_wait_s").unwrap_or_default(), 3600.0);
            let input = lanes::ContinuityInput { seat, under: true, project: doc.project.as_deref(), resource: doc.resource.as_deref(),
                                                 valid_until: doc.valid_until };
            doc.since = Some(lanes::update_width_continuity(&self.root.join(".state"), &input, now, lock));
        } else {
            let input = lanes::ContinuityInput { seat, under: false, project: None, resource: None, valid_until: None };
            lanes::update_width_continuity(&self.root.join(".state"), &input, now, Duration::ZERO);
        }
        doc
    }

    fn raw(&self, seat: &str, now: f64, s: &Settings, union: &Fold) -> Reading {
        let mut pass = crate::board::StartablePass::new(&self.root, self.finished(union, now));
        let mut leads = HashMap::new();
        self.raw_in_pass(seat, now, s, union, &mut pass, &mut leads, None)
    }

    #[allow(clippy::too_many_arguments)]
    fn raw_in_pass(
        &self,
        seat: &str,
        now: f64,
        s: &Settings,
        union: &Fold,
        pass: &mut crate::board::StartablePass<'_>,
        leads: &mut HashMap<String, Result<Option<String>, String>>,
        ceilings: Option<&BTreeMap<String, (u64, String)>>,
    ) -> Reading {
        let mut doc = Reading { seat: seat.to_owned(), ..Reading::default() };
        // A resting seat's free lanes are no capacity: it owes no row and is under no width, so no obligation opens on it
        // and nothing is paged to its lead in its name.
        if let Some(how) = rests(&self.root, s, seat, now) {
            doc.why = Some(format!("{seat} rests ({how}); its lanes are no capacity"));
            doc.could = Some(0);
            return doc;
        }
        let memo_s = s.number("stopguard.slots_memo_s").unwrap_or_default();
        let (memo, why, state) = fleetd_tasks::custodyserve::slots_memo(&self.root, seat, now, memo_s);
        doc.memo = state;
        let Some(memo) = memo else {
            doc.why = why;
            return doc;
        };
        doc.available = int(&memo["free"]);
        doc.running = int(&memo["running"]);
        doc.helpers_waiting = int(&memo["waiting"]);
        doc.reported = memo["reported"].as_array().into_iter().flatten()
            .filter_map(|h| Some((h["id"].as_str()?.to_owned(), h["label"].as_str().unwrap_or_default().to_owned()))).collect();
        doc.quiet = memo["quiet"].as_array().into_iter().flatten().filter_map(|t| quiet_line(t, now)).collect();
        doc.asked = memo["asked"].as_array().into_iter().flatten().filter_map(|h| asked_line(h, now)).collect();
        doc.effective = int(&memo["effective"]);
        let rec = crate::capacity::register_record(&self.root, s, seat);
        let role = rec.as_ref().and_then(|r| r["role"].as_str());
        // The same role_traits answer the live board reads, so this seat's own line says what the board says.
        doc.posture = crate::board::load_posture(&fleetd_seats::duty::role_trait_rows(&self.root), seat, role);
        let native_fam = rec.as_ref()
            .filter(|r| r["harness"].as_str() == Some(s.text("seats.native_harness").as_str()))
            .map(|_| s.text("seats.native_family"));
        let family = rec.as_ref().and_then(|r| r["family"].as_str()).filter(|f| !f.is_empty())
            .or(native_fam.as_deref().filter(|f| !f.is_empty()))
            .or_else(|| memo["family"].as_str().filter(|f| !f.is_empty() && *f != "UNKNOWN"));
        doc.bursts = crate::board::bursts(family, role, s);
        let px = crate::ceilings::parked_x(s, Some(seat), family);
        if !crate::capacity::login_budget_stands(s, family, now) {
            bound_by_measured_ceiling(&mut doc, &self.root, now, s, px, ceilings);
        }
        bound_by_pace_cut(&mut doc, &self.root, now, s, px);
        if let Some(room) = crate::ceilings::free_of(doc.effective, doc.running, doc.helpers_waiting, px) {
            doc.available = Some(doc.available.map_or(room, |a| a.min(room)));
        }
        doc.alive_limit = doc.effective.map(|e| crate::ceilings::alive_limit(e, px));
        let label = memo["project"].as_str().filter(|l| !l.is_empty());
        let project = label.and_then(|l| pass.resolve(l));
        let lead = match &project {
            Some(p) => {
                let got = leads.entry(p.clone()).or_insert_with(|| self.lead(p)).clone();
                match got {
                    Ok(l) => l,
                    Err(why) => {
                        doc.why = Some(why.clone());
                        return deficit(doc, s, Err(format!("held rows unread ({why})")));
                    }
                }
            }
            None => None,
        };
        (doc.project, doc.lead) = (project.clone(), lead.clone());
        let Some(project) = project else {
            doc.why = Some("seat has no placed project".into());
            return deficit(doc, s, Err("held rows unread (no placed project)".into()));
        };
        let union = match union {
            Ok(u) => u,
            Err(why) => {
                doc.why = Some(why.clone());
                return deficit(doc, s, Err(format!("held rows unread ({why})")));
            }
        };
        let (mine, umbrellas) = {
            let mut owned = hold(&self.owned);
            owned.refresh(&union.rows, &s.words("capacity.width_umbrella_links"));
            let mine = owned.mine(seat);
            let umbrellas = mine.iter().filter(|id| owned.umbrellas.contains(*id)).cloned().collect();
            (mine, umbrellas)
        };
        let holds = Holds { umbrellas, ..Holds::new(&self.root, &project, pass.seat_aliases(), s, now) };
        let rows: Vec<(&String, &Row)> = mine.iter().filter_map(|id| union.rows.get_key_value(id)).map(|(k, r)| (k, &**r)).collect();
        let is_lead = lead.as_deref().is_some_and(|l| fold(l) == fold(seat));
        let queue = vec!["open".to_owned()];
        let held = held_row_list(pass, &union.routed.homes, &rows, seat, &project, is_lead, &queue);
        doc.held = Some(held.len() as i64);
        if let Some(said) = crate::board::finish_first(doc.running, doc.helpers_waiting, s) {
            (doc.load, doc.load_why, doc.finish_first, doc.under) = (Some("OK".into()), Some(said.clone()), Some(said), Some(false));
            doc.could = Some(0);
            return doc;
        }
        doc.nowork = if doc.bursts { None } else { nowork(&doc, &held, seat, &holds) };
        let may_begin = |pass: &mut crate::board::StartablePass<'_>, id: &String, row: &Row| {
            if holds.umbrellas.contains(id) || pass.carried(row, now) {
                return Begin::No;
            }
            pass.may_begin(row, seat, &project, family, s, now)
        };
        let startable: Vec<(&String, &Row)> = held.iter().copied().filter(|&(id, row)| may_begin(pass, id, row) == Begin::Free).collect();
        let mut doc = deficit(doc, s, Ok(startable.len() as i64));
        // A lead's queue is no load of its own, and its rows still wait for a free place: the sample counts them.
        if is_lead {
            let all = held_row_list(pass, &union.routed.homes, &rows, seat, &project, false, &queue);
            let free = all.iter().filter(|(id, row)| may_begin(pass, id, row) == Begin::Free).count() as i64;
            let own = if doc.bursts { crate::board::burst_thresholds(s) } else { crate::board::thresholds(s) }.own;
            doc.could = own.zip(doc.running).map(|(own, running)| crate::board::could_start(free, all.len() as i64, own, running));
        }
        (doc.owing, doc.owing_valid_until) = owing(&doc, &memo, &startable, is_lead, s);
        if doc.running.is_none() {
            return doc;
        }
        let skip: &[String] = if is_lead { &queue } else { &[] };
        let mut ready_rows: Vec<(String, f64, String)> = Vec::new();
        for (id, row) in &rows {
            let status = fleetd_tasks::record::work_status(row).unwrap_or_default();
            if skip.iter().any(|w| w == status) || may_begin(pass, id, row) != Begin::Free {
                continue;
            }
            let priority = row.get("priority").map(py).filter(|p| !p.is_empty()).unwrap_or_else(|| "~".into());
            let filed = fleetd_tasks::custodyserve::filed_epoch(&Value::Object((*row).clone())).unwrap_or(f64::MAX);
            ready_rows.push((priority, filed, fleetd_tasks::record::normalize_id(id).unwrap_or_else(|| (*id).clone())));
        }
        let ready = ready_rows.len() as i64;
        (doc.ready, doc.waiting) = (Some(ready), Some(ready));
        ready_rows.sort_by(|a, b| a.0.cmp(&b.0).then(a.1.total_cmp(&b.1)).then_with(|| a.2.cmp(&b.2)));
        let top: Vec<(String, f64, String)> = ready_rows.into_iter().take(ROOM_ROWS).collect();
        doc.ready_urgent = top
            .iter()
            .filter(|(prio, _, _)| matches!(prio.to_ascii_uppercase().as_str(), "P0" | "P1"))
            .map(|(_, _, id)| id.clone())
            .collect();
        doc.ready_rows = top.into_iter().map(|(_, _, id)| id).collect();
        if ready == 0 || doc.bursts {
            doc.under = Some(false);
            return doc;
        }
        let (resource, until, why) = self.idle_resource(seat, &memo, now, s);
        (doc.resource, doc.why) = (resource, why);
        let Some(until) = until.filter(|_| doc.resource.is_some()) else {
            doc.under = Some(false);
            return doc;
        };
        doc.under = Some(true);
        doc.valid_until = Some(until.min(num(&memo["at"]).unwrap_or_default() + memo_s));
        doc
    }

    fn lead(&self, project: &str) -> Result<Option<String>, String> {
        let (s_reg, ok_reg) = lead_file_stamp(&self.root.join("registry.json"));
        let (s_auth, ok_auth) = lead_file_stamp(&self.root.join("registry-authored.json"));
        let (s_set, ok_set) = lead_file_stamp(&self.root.join("settings.json"));
        let stamps = [s_reg, s_auth, s_set];
        let settled = ok_reg && ok_auth && ok_set;
        if settled {
            let mut held = hold(&self.lead_cache);
            if let Some(pos) = held.iter().position(|h| h.project == project && h.stamps == stamps) {
                let res = held[pos].lead.clone();
                fleetd_infra::filecache::touch(&mut held, pos);
                return res;
            }
        }
        let res = (|| -> Result<Option<String>, String> {
            let st = fleetd_tasks::settings::Settings::load(&self.root).map_err(|e| format!("project {project}'s lead is unreadable: {e}"))?;
            let population = fleetd_tasks::lanes::projects(&self.root).map_err(|e| format!("project {project}'s lead is unreadable: {e}"))?;
            Ok(fleetd_tasks::lanes::lead_of(&self.root, project, &population, &st.lanes).ok())
        })();
        if settled {
            let mut held = hold(&self.lead_cache);
            fleetd_infra::filecache::hold_newest(&mut held, 16, HeldLead { project: project.to_owned(), stamps, lead: res.clone() }, |a, b| a.project == b.project);
        }
        res
    }

    fn idle_resource(&self, seat: &str, memo: &Value, now: f64, s: &Settings) -> (Option<String>, Option<f64>, Option<String>) {
        let none = |why: &str| (None, None, Some(why.to_owned()));
        let source = lanes::width_resource_binding(&s.words("capacity.width_resources"), seat);
        match source.as_deref() {
            Some("credit") => {
                if int(&memo["running"]) != Some(0) {
                    return none("model lanes already consume the binding credit resource");
                }
                let lifetime = 300.0_f64;
                let record = s.path(&self.root, "planner.pace_record");
                let name = record.file_name().and_then(|n| n.to_str()).unwrap_or_default();
                let (pools, why) = fleetd_tasks::custodyserve::pools_reading(&self.root, now, name);
                if let Some(why) = why {
                    return (None, None, Some(why));
                }
                let Some(family) = memo["family"].as_str().map(|f| crate::modes::family_word(f, s)).filter(|f| !f.is_empty() && f != "UNKNOWN")
                else {
                    return none("seat provider is unread");
                };
                for pool in &pools {
                    if pool["scope"] != SHARED {
                        continue;
                    }
                    let names = std::iter::once(&pool["family"]).chain(pool["families"].as_array().into_iter().flatten());
                    if !names.filter_map(Value::as_str).any(|n| crate::modes::family_word(n, s) == family) {
                        continue;
                    }
                    let (left, at) = (num(&pool["remaining_pct"]), num(&pool["ts"]));
                    let state = pool["state"].as_str().unwrap_or_default();
                    // AHEAD forecasts the pool dry before its reset, so it is never free credit; the reserve is withheld.
                    let known = TAKEABLE.contains(&state) || (state == "UNKNOWN" && pool["quota_known"] == true
                        && pool["takeability_known"] == true && left.is_some());
                    let reserve = num(&pool["reserve_held_pct"]).unwrap_or(0.0);
                    let (Some(left), Some(at)) = (left, at) else { continue };
                    if !known || left <= reserve || !(0.0..lifetime).contains(&(now - at)) {
                        continue;
                    }
                    let ends = [Some(at + lifetime), num(&pool["valid_until"])].into_iter()
                        .chain(TRANSITION_KEYS.iter().map(|k| num(&pool[*k])));
                    let until = ends.flatten().fold(f64::INFINITY, f64::min);
                    if until > now {
                        let label = pool["name"].as_str().filter(|n| !n.is_empty()).unwrap_or(family.as_str());
                        return (Some(format!("{label} credit")), Some(until), None);
                    }
                }
                none("no fresh takeable credit headroom for this seat provider")
            }
            Some(src) if src.starts_with("hardware:") || src.starts_with("gpu:") => self.hardware(src, now),
            _ => none("no recognized binding resource setting for this seat"),
        }
    }

    /// widthresource `idle_resource`'s hardware leg: the first free device of the binding pattern in the fresh box-booking plan.
    fn hardware(&self, source: &str, now: f64) -> (Option<String>, Option<f64>, Option<String>) {
        let none = |why: &str| (None, None, Some(why.to_owned()));
        let (kind, pattern) = source.split_once(':').unwrap_or((source, ""));
        let path = self.hardware_snapshot.clone().unwrap_or_else(|| crate::meters::expand(HARDWARE_SNAPSHOT_DEFAULT));
        let bound = 1_048_576_u64;
        let held: Option<Value> = fleetd_infra::filecache::read_bounded(&path, bound).ok()
            .and_then(|bytes| fleetd_infra::json::decode(&bytes).ok());
        let Some(plan) = held.as_ref().and_then(|h| h.get("plan")).filter(|p| p.is_object()) else {
            return none("hardware plan absent or unread");
        };
        let Some(at) = plan["generated"].as_str().and_then(plan_instant) else {
            return none("hardware plan timestamp unread");
        };
        let lifetime = 2100.0_f64;
        if !(0.0..lifetime).contains(&(now - at)) {
            return none("hardware plan stale or future");
        }
        let (Some(free), Some(boxes)) = (plan["free"].as_array(), plan["boxes"].as_object()) else {
            return none("hardware plan resources unread");
        };
        let Some(mut free) = free.iter().map(|f| f.as_str().map(str::to_owned)).collect::<Option<Vec<String>>>() else {
            return none("hardware plan resources unread");
        };
        free.sort();
        for resource in free {
            let Some((host, device)) = resource.split_once(':') else { continue };
            let Some(bx) = boxes.get(host).filter(|b| b.is_object()) else { continue };
            if pattern.is_empty() || !fleetd_infra::glob::fnmatch_case(&resource, pattern) || (kind == "gpu" && device == "cpu") {
                continue;
            }
            let (Some(resources), Some(unknown), Some(bookings)) =
                (bx["resources"].as_array(), bx["unknown_resources"].as_object(), bx["bookings"].as_array())
            else {
                continue;
            };
            let booked = bookings.iter().any(|b| !b.is_object() || b["resource"] == device);
            if bx["status"] != "ok" || !resources.iter().any(|r| r == device) || unknown.contains_key(device) || booked {
                continue;
            }
            return (Some(resource), Some(at + lifetime), None);
        }
        none("no positively free binding hardware in the fresh plan")
    }
}

fn plan_instant(text: &str) -> Option<f64> {
    let b = text.as_bytes();
    let shape = b.len() == 17 && b[4] == b'-' && b[7] == b'-' && b[10] == b'T' && b[13] == b':' && b[16] == b'Z';
    if !shape {
        return None;
    }
    fleetd_infra::time::UtcTimestamp::parse_iso_utc(&format!("{}:00Z", &text[..16])).map(|t| t.as_unix_f64())
}

fn held_row_list<'a>(
    pass: &mut crate::board::StartablePass<'_>,
    homes: &BTreeMap<String, String>,
    rows: &[(&'a String, &'a Row)],
    seat: &str,
    project: &str,
    lead: bool,
    queue: &[String],
) -> Vec<(&'a String, &'a Row)> {
    rows.iter().copied().filter(|(id, row)| {
        let status = row.get("status").and_then(Value::as_str).unwrap_or_default();
        if !OPEN_STATUSES.contains(&status)
            || (lead && queue.iter().any(|q| q == status))
            || !row.get("owner").is_some_and(|o| fold(&py(o)) == fold(seat))
        {
            return false;
        }
        let Some(raw) = row
            .get("project")
            .and_then(Value::as_str)
            .filter(|p| !p.is_empty())
            .or_else(|| homes.get(*id).map(String::as_str))
        else {
            return false;
        };
        pass.canonical(raw) == project && !pass.is_finished_map(row)
    }).collect()
}

/// The task ids a LIVE lane claim serves, one read of the claims book per reading.
pub(crate) fn lane_claims(root: &Path, now: f64) -> BTreeSet<String> {
    let mut ids = BTreeSet::new();
    let Ok(book) = fleetd_infra::claimsbook::path(root) else { return ids };
    let Ok(raw) = fleetd_infra::filecache::read_bounded(&book, 16 << 20) else { return ids };
    let Ok(doc) = serde_json::from_slice::<Map<String, Value>>(&raw) else { return ids };
    for (resource, grant) in doc {
        if resource == fleetd_tasks::custody::FENCE || !fleetd_infra::claimsbook::live(&grant, now) {
            continue;
        }
        let Some(lane) = fleetd_tasks::custody::worktree_lane(&resource) else { continue };
        for id in fleetd_tasks::custody::grant_task_ids(lane, grant.get("task").and_then(Value::as_str)) {
            ids.insert(id);
        }
    }
    ids
}

fn reason_in_at(row: &Row, seat: &str, global: Option<&Path>, now: f64) -> Option<(String, bool)> {
    match fleetd_tasks::actuator::row_reason_map_in_at(row, seat, global, now) {
        Ok(got) => got,
        Err(why) => Some((why.into(), true)),
    }
}

/// The width a seat can actually run is the narrower of its qualified width and the measured ceiling the board published for
/// it (`seat-facts.json` `lanes_ceiling`, the same reading the spawn door binds by, [`crate::capacity::Inputs::spawn_limit`]).
/// A seat at that ceiling owes no lane: the memo's free slots count the qualified width the planner withheld, so they and the
/// width text are clamped here, at the one reader every width clause, deficit and owing row is built from. An unread, stale or
/// fallback ceiling is not published, so it changes nothing; off with [`crate::capacity::MEASURED_BINDS_KEY`] false.
fn bound_by_measured_ceiling(
    doc: &mut Reading,
    root: &Path,
    now: f64,
    s: &Settings,
    px: f64,
    ceilings: Option<&BTreeMap<String, (u64, String)>>,
) {
    if s.get(crate::capacity::MEASURED_BINDS_KEY) == Value::Bool(false) {
        return;
    }
    let Some(running) = doc.running else { return };
    let owned;
    let map = match ceilings {
        Some(c) => c,
        None => {
            owned = crate::usagefold::published_ceilings(root, now);
            &owned
        }
    };
    let Some(ceiling) = map.get(&doc.seat).and_then(|(lanes, _)| i64::try_from(*lanes).ok()) else { return };
    if doc.effective.is_some_and(|e| e <= ceiling) || crate::capacity::seat_word_stands(root, s, &doc.seat, now) {
        return;
    }
    clamp_to(doc, running, ceiling, px);
}

/// The lane cut the main-seat pace made and that stands now bounds the width of the seat it was made for, its own word
/// included: the pace is the one actuator that may (the ambient measured ceiling never does, [`bound_by_measured_ceiling`]).
fn bound_by_pace_cut(doc: &mut Reading, root: &Path, now: f64, s: &Settings, px: f64) {
    let Some(running) = doc.running else { return };
    let Some(cut) = crate::autoswitch::lane_cuts_with(root, s, now).ok().and_then(|c| c.get(&doc.seat).and_then(|(lanes, _, _)| i64::try_from(*lanes).ok())) else { return };
    if doc.effective.is_some_and(|e| e <= cut) {
        return;
    }
    clamp_to(doc, running, cut, px);
}

fn clamp_to(doc: &mut Reading, running: i64, ceiling: i64, px: f64) {
    doc.effective = Some(ceiling);
    let room = crate::ceilings::free_of(Some(ceiling), Some(running), doc.helpers_waiting, px).unwrap_or(0);
    doc.available = Some(doc.available.map_or(room, |a| a.min(room)));
}

fn nowork(doc: &Reading, held: &[(&String, &Row)], seat: &str, holds: &Holds) -> Option<NoWork> {
    let running = doc.running?;
    let below = match doc.available {
        Some(a) => a > 0,
        None => doc.effective.is_none() && doc.held.is_some_and(|h| h > 0 && running < h),
    };
    if !below || doc.held.is_none() {
        return None;
    }
    let (mut reasons, mut unknown) = (Vec::new(), Vec::new());
    for (id, row) in held {
        let (why, unsure) = holds.reason(id, row, seat)?;
        let rid = row.get("id").map(py).filter(|s| !s.is_empty()).unwrap_or_else(|| (*id).clone());
        if unsure { unknown.push((rid, why)) } else { reasons.push((rid, why)) }
    }
    if !unknown.is_empty() {
        return Some(NoWork::Unknown(unknown.iter().map(|(r, w)| format!("{r} {w}")).collect::<Vec<_>>().join("; ")));
    }
    (!reasons.is_empty()).then_some(NoWork::Proven(reasons))
}

fn deficit(mut doc: Reading, s: &Settings, startable: Result<i64, String>) -> Reading {
    let th = if doc.bursts { crate::board::burst_thresholds(s) } else { crate::board::thresholds(s) };
    let ready = startable.as_ref().ok().copied();
    doc.could = ready.and_then(|r| Some(crate::board::could_start(r, doc.held?, th.own?, doc.running?)));
    let (load, said, _more) = crate::board::load_verdict_ready(doc.running, doc.available, doc.held, &th, doc.effective.is_none(), doc.effective, ready, doc.posture, false,
                                                              crate::board::HeldCounts::default());
    let owed = !doc.bursts && (load == "IDLE LANES" || (load == "UNKNOWN" && doc.running.is_some() && doc.available != Some(0)));
    doc.deficit = owed.then(|| startable.err().unwrap_or_else(|| said.clone()));
    (doc.load, doc.load_why) = (Some(load), Some(said));
    doc
}

fn owing(doc: &Reading, memo: &Value, startable: &[(&String, &Row)], lead: bool, s: &Settings) -> (Option<lanes::OwingRef>, Option<f64>) {
    if lead || doc.load.as_deref() != Some("IDLE LANES") || !doc.available.is_some_and(|a| a >= 1) {
        return (None, None);
    }
    let Some(at) = num(&memo["at"]) else { return (None, None) };
    let mut owed: Vec<(f64, String)> = Vec::new();
    for (id, row) in startable {
        let as_value = Value::Object((*row).clone());
        let Some(filed) = fleetd_tasks::custodyserve::filed_epoch(&as_value) else { continue };
        let rid = fleetd_tasks::record::normalize_id(id)
            .or_else(|| row.get("id").and_then(Value::as_str).and_then(fleetd_tasks::record::normalize_id))
            .unwrap_or_else(|| (*id).clone());
        owed.push((filed, rid));
    }
    owed.sort_by(|a, b| a.0.total_cmp(&b.0).then_with(|| a.1.cmp(&b.1)));
    let mut seen = BTreeSet::new();
    owed.retain(|(_, rid)| seen.insert(rid.clone()));
    let Some((ts, id)) = owed.first().cloned() else { return (None, None) };
    let held_ids = owed.iter().map(|(_, rid)| rid.clone()).collect();
    (Some(lanes::OwingRef { id, ts, held: held_ids }), Some(at + s.number("stopguard.slots_memo_s").unwrap_or_default()))
}

/// The setting that re-tells an unchanged owing row: seconds after its last post, 0 never.
pub const RETELL: &str = "capacity.owing_retell_s";

/// `fleet q width --days N`: each seat's day as the lead-hand rule counted it (rules/lead_hand.ts, its `state.session` rows,
/// one file a session): its own looking and building calls, the helpers it started, the lines it was told, and how many a
/// helper start followed within ten minutes. Newest day first.
pub fn hand_days(root: &Path, now: f64, days: i64) -> Vec<String> {
    const FIELDS: [&str; 4] = ["own", "starts", "said", "answered"];
    let dir = root.join(".state/hooks/session-state/lead-hand");
    let from = (now / 86_400.0).floor() as i64 - days.max(1) + 1;
    let mut by: BTreeMap<(std::cmp::Reverse<i64>, String), [i64; 4]> = BTreeMap::new();
    let files = match std::fs::read_dir(&dir) {
        Ok(files) => files,
        Err(e) => return vec![format!("width, by day: {} did not read ({e})", dir.display())],
    };
    for path in files.flatten().map(|f| f.path()).filter(|p| p.extension().is_some_and(|e| e == "json")) {
        let Some(doc) = fleetd_infra::filecache::read_bounded(&path, 4 << 20).ok().and_then(|b| fleetd_infra::json::decode::<Value>(&b).ok()) else { continue };
        let Some(seat) = doc["state"]["seat"].as_str() else { continue };
        for day in doc["state"]["days"].as_array().into_iter().flatten() {
            let Some(at) = day["day"].as_i64().filter(|d| *d >= from) else { continue };
            let sum = by.entry((std::cmp::Reverse(at), seat.to_owned())).or_default();
            for (have, field) in sum.iter_mut().zip(FIELDS) {
                *have += day[field].as_i64().unwrap_or(0);
            }
        }
    }
    let mut out = vec!["width, by day (UTC): own looking and building calls, helpers started, times told of free places, helper within 10 min of it; \
        helpers of width: fleet q lane-fill --hours 24".to_owned()];
    out.extend(by.into_iter().map(|((day, seat), [own, starts, said, answered])| {
        let date = fleetd_infra::time::UtcTimestamp::from_unix_parts(day.0 * 86_400, 0).map(|t| t.format_utc_seconds()[..10].to_owned()).unwrap_or_default();
        let each = if starts > 0 { format!("{:.0} own a helper", own as f64 / starts as f64) } else { "no helper".into() };
        format!("  {date} {seat:<28} own {own}, helpers {starts} ({each}); told {said}, answered {answered}")
    }));
    if out.len() == 1 {
        out.push("  no seat's day is counted yet".into());
    }
    out
}

/// One owed row's delivery window and the recipients whose receipts it holds.
#[derive(Clone)]
struct OwingReceipt {
    row: String,
    at: f64,
    recipients: BTreeSet<String>,
}

/// Failed attempts throttle discovery but never make an old notice newer than a claim or release.
#[derive(Default)]
struct LaneNotices {
    attempted_at: f64,
    sampled_at: f64,
    clauses: BTreeMap<String, String>,
}

/// What the width's jobs share: the reader, the fold, the posted keys, the row state last told per seat, the last event
/// said per seat, and the doors.
pub struct Width {
    root: PathBuf,
    reader: Reader,
    state: Mutex<WidthState>,
    posted: Mutex<BTreeSet<(String, String)>>,
    told: Mutex<BTreeMap<String, OwingReceipt>>,
    said: Mutex<BTreeMap<String, Value>>,
    poster: Option<Poster>,
    tell: Option<fleetd_bones::bnw::Tell>,
    asks: Option<Asks>,
    old_lanes: Option<OldLanes>,
    /// When a seat last claimed or released a lane, in unix seconds: an older answer about its lanes is not said.
    worked: Option<Worked>,
    old: Mutex<LaneNotices>,
    once: Option<Once>,
    /// Each seat's waiting work as the last pass read it, with the moment it goes stale.
    waiting: Mutex<Option<(f64, BTreeMap<String, SeatWaiting>)>>,
    /// Test-only override for `UNDER_WIDTH_OBLIGATION_S` (seconds before under-width opens an obligation).
    pub under_width_obligation_s: Option<f64>,
    /// Test-only override for `OWING_RESURFACE_S` (seconds before lane-owing opens an obligation).
    pub owing_resurface_s: Option<f64>,
}

impl Width {
    pub fn new(root: &Path, tasks: Option<Tasks>, poster: Option<Poster>, tell: Option<fleetd_bones::bnw::Tell>) -> Width {
        Width { root: root.to_path_buf(), reader: Reader::new(root, tasks), state: Mutex::new(WidthState::default()),
                posted: Mutex::new(BTreeSet::new()), told: Mutex::new(BTreeMap::new()), said: Mutex::new(BTreeMap::new()), poster,
                tell, asks: None, old_lanes: None, worked: None, old: Mutex::default(), once: None, waiting: Mutex::default(),
                under_width_obligation_s: None, owing_resurface_s: None }
            .with_hardware_snapshot(None)
    }

    /// Each seat's waiting work at `now`, from the width's own last pass: nothing is read here. None before a first pass
    /// and once its reading is stale.
    pub fn waiting(&self, now: f64) -> Option<BTreeMap<String, SeatWaiting>> {
        hold(&self.waiting).as_ref().filter(|(until, _)| now < *until).map(|(_, seats)| seats.clone())
    }

    /// Override the box-booking hardware snapshot path (`None` uses [`HARDWARE_SNAPSHOT_DEFAULT`]).
    pub fn with_hardware_snapshot(mut self, path: Option<PathBuf>) -> Width {
        self.reader = self.reader.with_hardware_snapshot(path);
        self
    }

    /// Wire the reader of a seat's open asks, which `room` names before the ready rows.
    pub fn with_asks(mut self, asks: Asks) -> Width {
        self.asks = Some(asks);
        self
    }

    /// Wire the reader of the git lanes seats hold and work in no more, which `notes` says from the last pass.
    pub fn with_old_lanes(mut self, old_lanes: OldLanes, worked: Worked) -> Width {
        self.old_lanes = Some(old_lanes);
        self.worked = Some(worked);
        self
    }

    /// Wire the line a seat hears once, which `notes` takes.
    pub fn with_once(mut self, once: Once) -> Width {
        self.once = Some(once);
        self
    }

    /// Ask for the old lanes again once the last attempt is [`OLD_LANES_S`] old. One that did not read leaves the last.
    fn look_at_lanes(&self, now: f64) {
        let Some(read) = self.old_lanes.as_ref().filter(|_| now - hold(&self.old).attempted_at >= OLD_LANES_S) else { return };
        let got = read();
        let mut old = hold(&self.old);
        old.attempted_at = now;
        if let Ok(said) = got {
            old.sampled_at = now;
            old.clauses = said;
        }
    }

    /// Wire a nonblocking union reader for hook calls (`Width::notes`), keeping `produce` on the blocking reader.
    pub fn with_hook_tasks(mut self, hook_tasks: HookTasks) -> Width {
        self.reader.hook_tasks = Some(hook_tasks);
        self
    }

    /// Whether `data` is news for `seat` (it moved since the last event said), keeping it as said.
    fn news(&self, seat: &str, data: &Value) -> bool {
        let mut said = hold(&self.said);
        if said.get(seat) == Some(data) {
            return false;
        }
        said.insert(seat.to_owned(), data.clone());
        true
    }

    /// `fleet q width` (width.py `query`): the held projection's freshness-filtered view at `now`, the lines duty 5's
    /// `q:width` projection answers.
    pub fn query(&self, now: f64) -> Vec<String> {
        hold(&self.state).query(now)
    }

    /// `fleet q width` with its words: the projection's view, or, with `--days N`, what each seat did with its width.
    pub fn lines(&self, args: &[String], now: f64) -> Vec<String> {
        match args.iter().position(|a| a == "--days") {
            Some(i) => hand_days(&self.root, now, args.get(i + 1).and_then(|n| n.parse().ok()).unwrap_or(1)),
            None => self.query(now),
        }
    }

    /// The open lane deficits at `now`, as the `width.owing` fact serves them.
    pub fn owing(&self, now: f64) -> Vec<Value> {
        hold(&self.state).owing_facts(now)
    }

    /// The union a hook call reads: the nonblocking reader where one is wired. None while a cold ledger still warms.
    fn hook_union(&self) -> Option<Fold> {
        match &self.reader.hook_tasks {
            Some(read) => read().transpose(),
            None => Some(self.reader.union()),
        }
    }

    /// One seat's helper places, its ready rows, its newest open asks and its living headless helpers now
    /// `{width, running, waiting, free, ready, asks, helpers}`, from the reading `notes` says its clause of; asks that did not read
    /// are none, and the rows still speak. `helpers` is [`WIDTH_HELPERS`] of the seat's own LIVING headless helpers, oldest
    /// last output first, `{row, age}` each: what a seat that says "nobody of mine is on that one" cannot otherwise check.
    /// A seat with none carries an empty list, so a telling that names no helper says nothing new. it posts nothing and
    /// moves no stretch, so a rule may ask inside a turn. Null where the settings, the slots memo or the rows did not read,
    /// or the seat rests: an unread room is never a free one. Helpers that did not read are none, never a refusal of the room.
    /// `waiting` of `running` only wait for a job and take no place, as the spawn door counts them. A seat that takes no
    /// offers, told a plain OK by the board's load word ([`crate::board::load_verdict_ready`], "it takes no offers"), is
    /// offered no row here either; an ask sent to it still stands.
    pub fn room(&self, seat: &str, now: f64) -> Value {
        if seat.is_empty() {
            return Value::Null;
        }
        let (Ok(s), Some(union)) = (Settings::load(&self.root), self.hook_union()) else { return Value::Null };
        let doc = self.reader.raw(seat, now, &s, &union);
        let (Some(width), Some(running), Some(free), Some(_)) = (doc.effective, doc.running, doc.available, doc.ready) else { return Value::Null };
        let mut asks = self.asks.as_ref().filter(|_| free > 0).and_then(|read| read(seat, now).ok()).unwrap_or_default();
        asks.truncate(ROOM_ROWS - 1);
        let ready = if !doc.posture.offers && doc.load.as_deref() == Some("OK") { Vec::new() } else { doc.ready_rows };
        json!({"width": width, "running": running, "waiting": doc.helpers_waiting.unwrap_or(0), "free": free, "ready": ready, "urgent": doc.ready_urgent, "asks": asks, "helpers": self.helpers(seat)})
    }

    /// The seat's own LIVING headless helpers as `room` names them: at most [`ROOM_HELPERS`], oldest last output first, each `{row, age}` where `age` is its last output in whole minutes and is absent when the pane host stamped none.
    fn helpers(&self, seat: &str) -> Vec<Value> {
        // `self.root` IS the global dir (the front builds `Width::new(global, ..)`), and the headless pane host keeps
        // its records under `<global>/fleetd-front` — the convention `lanefill` already reads.
        let global = self.root.as_path();
        let state_root = global.join("fleetd-front");
        let Ok(found) = fleetd_seats::duty::headless_helpers(global, &state_root, Some(seat)) else {
            return Vec::new();
        };
        found
            .into_iter()
            .take(ROOM_HELPERS)
            .map(|helper| match helper.age() {
                Some(age) => json!({"row": helper.row, "age": age}),
                None => json!({"row": helper.row}),
            })
            .collect()
    }

    pub fn notes(&self, seat: &str, now: f64) -> Vec<String> {
        if seat.is_empty() {
            return Vec::new();
        }
        let old = {
            let held = hold(&self.old);
            held.clauses.get(seat).filter(|_| self.worked.as_ref().is_none_or(|worked| worked(seat) < held.sampled_at)).cloned()
        };
        let Ok(s) = Settings::load(&self.root) else { return Vec::new() };
        let Some(union) = self.hook_union() else { return old.into_iter().collect() };
        let doc = self.reader.reading(seat, now, &s, &union);
        let data = doc.event();
        if let Some(poster) = self.poster.as_ref().filter(|_| self.news(seat, &data)) {
            // A prompt never waits on the width: a post the clock cannot take is no clause lost.
            let _ = poster.post(EVENT, seat, data);
        }
        let once = self.once.as_ref().and_then(|take| take(seat));
        doc.notes().into_iter().chain(old).chain(once).collect()
    }

    /// A seat lane-fill already serves ([`lanefill_serves`]) is not DM'd its `[ACT]` line: lane-fill tells that seat once a
    /// window to start its owned rows, so a second `[ACT]` DM here would be two surfaces telling one seat the same thing
    /// (the journal's Map #12 fast cure). The lead `[FYI]` line and `WidthState::owing_facts` stay either way.
    fn deliver_once(&self, key: &str, seat: &str, row: &lanes::WidthRow, now: f64, render: &dyn Fn(&str) -> String) -> (String, bool) {
        if !may_page(&self.root, seat, now) {
            return (format!("{seat} rests; nobody is paged for its work"), false);
        }
        let served = lanefill_serves(&self.root, seat);
        let mut recipients = if served { Vec::new() } else { vec![seat.to_owned()] };
        // Keep the width calculation on the authored role; resolve its FYI at delivery, not at sampling.
        let lead = match (&row.project, &row.lead) {
            (Some(project), Some(lead)) => Some(fleetd_seats::team::instead(&self.root, project, lead.clone(), now)),
            _ => row.lead.clone(),
        };
        if let Some(l) = lead.filter(|l| !l.is_empty() && fold(l) != fold(seat) && may_page(&self.root, l, now)) {
            recipients.push(l);
        }
        let (mut errors, mut sent) = (Vec::new(), Vec::new());
        for recipient in &recipients {
            let pkey = (key.to_owned(), fold(recipient));
            if hold(&self.posted).contains(&pkey) {
                continue;
            }
            let key = format!("bones/width/{key}/{}", fold(recipient));
            let got = match &self.tell {
                Some(tell) => tell(recipient, &render(recipient), &key),
                None => Err("no seat or no delivery bound".into()),
            };
            match got {
                Ok(()) => {
                    hold(&self.posted).insert(pkey);
                    sent.push(recipient.clone());
                }
                Err(e) if e.starts_with(REUSED) => {
                    hold(&self.posted).insert(pkey);
                }
                Err(e) => errors.push(format!("{recipient}: {e}")),
            }
        }
        if !errors.is_empty() {
            return (format!("post undelivered: {}", errors.join("; ")), false);
        }
        (if sent.is_empty() { format!("posted at opening: {}", recipients.join(", ")) } else { format!("posted {}", sent.join(", ")) }, true)
    }

    /// Tell `seat` of each helper of its own that stands at a permission question, once a question: its parent may sleep
    /// until that helper ends, so the line goes as a row that wakes it. A seat at rest reads no memo and is told nothing.
    fn tell_asked(&self, seat: &str, asked: &[(String, String)]) {
        let Some(tell) = &self.tell else { return };
        for (key, line) in asked {
            let pkey = (key.clone(), fold(seat));
            if hold(&self.posted).contains(&pkey) {
                continue;
            }
            match tell(seat, &format!("[ACT] @{seat} {line}"), &format!("bones/width/{key}/{}", fold(seat))) {
                Err(e) if !e.starts_with(REUSED) => eprintln!("width: {seat} was not told of its helper's question ({e}); the next look tries again"),
                _ => { hold(&self.posted).insert(pkey); }
            }
        }
    }

    /// The lane-owing post: once per seat and owed row, whichever episode's obligation asks, again only when the seat comes
    /// to owe another row or `capacity.owing_retell_s` has passed since it was told. The row's own writes (a comment, an
    /// `observed` record: the seat's answer to the post) move nothing here.
    fn owe(&self, oid: &str, seat: &str, row: &lanes::WidthRow, now: f64) -> String {
        let Some(owed) = row.owing.as_ref() else { return "lane deficit names no row".into() };
        let retell = Settings::load(&self.root).ok().and_then(|s| s.number(RETELL)).unwrap_or_default();
        let previous = hold(&self.told).get(&fold(seat))
            .filter(|receipt| receipt.row == owed.id && (retell <= 0.0 || now - receipt.at < retell)).cloned();
        let at = previous.as_ref().map_or(now, |receipt| receipt.at);
        let key = told_key(seat, &owed.id, retell, at);
        // A seat's receipt is not its lead's. Retain each recipient across episode-key pruning, then let delivery
        // re-check rest and reach anyone the opening skipped, under the original key and re-tell window.
        if let Some(receipt) = previous {
            hold(&self.posted).extend(receipt.recipients.into_iter().map(|r| (key.clone(), r)));
        }
        let (said, _whole) = self.deliver_once(&key, seat, row, now, &|r| lanes::owing_action_text(r, seat, row, oid));
        let recipients: BTreeSet<String> = hold(&self.posted).range((key.clone(), String::new())..)
            .take_while(|(k, _)| k == &key).map(|(_, r)| r.clone()).collect();
        if !recipients.is_empty() {
            hold(&self.told).insert(fold(seat), OwingReceipt { row: owed.id.clone(), at, recipients });
        }
        said
    }

    fn forget(&self, prefix: &str, live: &BTreeSet<String>) {
        hold(&self.posted).retain(|(oid, _)| !oid.starts_with(prefix) || live.contains(oid));
    }

    fn post(&self, kind: Kind, oid: &str, seat: &str, now: f64) -> String {
        let row = hold(&self.state).seats.get(seat).cloned();
        match (kind, row) {
            (Kind::Under, Some(row)) if now < row.valid_until => {
                self.deliver_once(oid, seat, &row, now, &|r| lanes::width_action_text(r, seat, &row, oid)).0
            }
            (Kind::Under, _) => "idle resource evidence expired".into(),
            (Kind::Owing, Some(row)) if row.owing_fresh(now) => self.owe(oid, seat, &row, now),
            (Kind::Owing, _) => "lane deficit no longer measured".into(),
        }
    }
}

/// The two obligations the projection opens.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Kind {
    Under,
    Owing,
}

impl Kind {
    fn prefix(self) -> &'static str {
        match self {
            Kind::Under => UNDER_WIDTH_PREFIX,
            Kind::Owing => LANE_OWING_PREFIX,
        }
    }

    fn remedy(self) -> &'static str {
        match self {
            Kind::Under => POST_UNDER,
            Kind::Owing => POST_OWING,
        }
    }

    /// Both the wait and the deadline for this obligation kind.
    fn wait_s(self, width: &Width) -> f64 {
        const UNDER_WIDTH_OBLIGATION_S: f64 = 1800.0;
        const OWING_RESURFACE_S: f64 = 300.0;
        match self {
            Kind::Under => width.under_width_obligation_s.unwrap_or(UNDER_WIDTH_OBLIGATION_S),
            Kind::Owing => width.owing_resurface_s.unwrap_or(OWING_RESURFACE_S),
        }
    }
}

/// Whether the width's nags may page `seat` now: the one seat-eligibility call both nags make, read at delivery, and the
/// same [`rests`] the reading asks before it counts a lane. Settings that do not read leave the rest folder at its default.
fn may_page(root: &Path, seat: &str, now: f64) -> bool {
    let s = Settings::load(root).unwrap_or_else(|_| Settings::empty());
    rests(root, &s, seat, now).is_none()
}

/// Whether lane-fill already serves `seat` (the journal's Map #12 fast cure): lane-fill's `names` closure
/// (fleetd-front/src/lib.rs) tells a seat once a window to start its owned rows as parallel subagents, so a lane-owing
/// `[ACT]` DM to the SAME seat would be the second telling of one fact by two surfaces. The scope is lane-fill's own:
/// `bones.lanefill.enabled`, and the seat is `lanefill.headless_seats` `=on`, OR a vendor-CLI seat (`turn_source ==
/// TURN_DRIVER`) whose family a `bones.lanefill.families` pattern matches. The lead `[FYI]` line and `WidthState::owing_facts`
/// stay: only the seat's own `[ACT]` DM is skipped, because lane-fill tells that seat. Read at delivery; a setting that does
/// not read serves no seat, so the `[ACT]` DM stays (fail-open to the one surface that was already there).
fn lanefill_serves(root: &Path, seat: &str) -> bool {
    let s = Settings::load(root).unwrap_or_else(|_| Settings::empty());
    if !s.flag("bones.lanefill.enabled") {
        return false;
    }
    if words_seat_on(&s.get("lanefill.headless_seats"), seat) {
        return true;
    }
    let families = match s.get("bones.lanefill.families") {
        Value::Array(a) => a.iter().filter_map(Value::as_str).map(|w| w.trim().to_lowercase()).filter(|w| !w.is_empty()).collect::<Vec<_>>(),
        Value::String(t) => t.split([',', ' ']).map(|w| w.trim().to_lowercase()).filter(|w| !w.is_empty()).collect::<Vec<_>>(),
        _ => Vec::new(),
    };
    let record = crate::capacity::register_record(root, &s, seat);
    let word = |k: &str| record.as_ref().and_then(|r| r.get(k)).and_then(Value::as_str).unwrap_or_default().to_lowercase();
    fleetd_seats::recipe::turn_source(&word("harness")) == fleetd_seats::recipe::TURN_DRIVER
        && families.iter().any(|pat| fleetd_infra::glob::fnmatch_case(&word("family"), pat))
}

/// The `<seat>=on` words of a `lanefill.headless_seats` list: the seat's own flag, as lane-fill's `names` reads it.
fn words_seat_on(value: &Value, seat: &str) -> bool {
    let Some(words) = value.as_array() else { return false };
    words.iter().filter_map(Value::as_str).any(|word| {
        word.split_once('=')
            .is_some_and(|(name, flag)| name.trim().eq_ignore_ascii_case(seat.trim()) && flag.trim().eq_ignore_ascii_case("on"))
    })
}

/// How `seat` rests, or None when it works: a standing rest record or one that will not read, a standing archive or one
/// that will not read (each holds, as every waker reads it), or the desired-down mark on its register record (`fleet seat
/// down`). The seat domain's one law, the one chat's rest route reads (fleetd-seats `wake::read::rest_record_in`,
/// `wake::rest::over` and `wake::rest::down_of`), never a copy. The rest directory is `.state/seat-rest` and the record goes through the
/// register's stat-checked cache, so a turn's state line rereads neither the settings file nor an unchanged record.
fn rests(root: &Path, s: &Settings, seat: &str, now: f64) -> Option<String> {
    use fleetd_seats::lifecycle::rest_dir;
    use fleetd_seats::wake::{read::rest_record_in, rest, Reader};
    match rest_record_in(&rest_dir(root), seat) {
        Reader::Read(rec) if !rest::over(&rec, now) => return Some(rest::phrase_named(&rec, &rest::owner_names(root))),
        Reader::Unknown(why) => return Some(format!("a rest record that will not read ({why})")),
        Reader::Read(_) | Reader::Absent => {}
    }
    match fleetd_seats::record::archive_live(root, seat) {
        Ok((None, None)) => {}
        Ok((Some(rec), _)) => return Some(fleetd_seats::record::archive_phrase(&rec)),
        Ok((None, Some(err))) | Err(err) => return Some(format!("an archive record that will not read ({err})")),
    }
    let front_seats = s.path(root, "planner.front_seats_dir");
    let drain_h = fleetd_seats::relaunchqueue::FRESH_START_DRAIN_DEFAULT_H;
    match fleetd_seats::relaunchqueue::fresh_start_drain(&front_seats, seat, now, drain_h) {
        Some(fleetd_seats::relaunchqueue::FreshStartDrain::Draining { why, .. }) => return Some(why),
        Some(fleetd_seats::relaunchqueue::FreshStartDrain::Expired { .. }) => {}
        None if fleetd_seats::helperdoor::pauses(&front_seats, seat) => return Some("a promised restart".to_owned()),
        None => {}
    }
    let record = crate::capacity::register_record(root, s, seat)?;
    rest::down_of(record.as_object()?).map(|down| rest::describe_down(&down))
}

fn micros(t: f64) -> i64 {
    (t * 1e6).round() as i64
}

/// The owing post's delivery key: the seat and the owed row, and with a re-tell window, which window it falls in.
fn told_key(seat: &str, row: &str, retell: f64, now: f64) -> String {
    let window = if retell > 0.0 { format!("#{}", (now / retell).floor() as i64) } else { String::new() };
    format!("{LANE_OWING_PREFIX}{seat}/{row}{window}")
}

fn safe_duration(secs: f64, cap: f64) -> Duration {
    if !secs.is_finite() || secs <= 0.0 {
        Duration::ZERO
    } else {
        fleetd_infra::time::safe_duration_secs(secs.min(cap))
    }
}

fn after(at: f64, now: f64) -> Duration {
    safe_duration(at - now, 86_400.0 * 365.0)
}

/// Seconds between idle-seat width passes.
const IDLESEAT_LOOK_S: f64 = 60.0;

struct Tick(Arc<Width>);

impl Body for Tick {
    fn run(&mut self, ctx: &mut Ctx) -> Outcome {
        produce(&self.0, ctx)
    }
}

pub fn produce(w: &Width, ctx: &mut Ctx) -> Outcome {
        let s = match Settings::load(&w.root) {
            Ok(s) => s,
            Err(why) => {
                ctx.wake_in(after(IDLESEAT_LOOK_S, 0.0));
                return Outcome::Failed(format!("settings unread ({why}); no seat read"));
            }
        };
        ctx.wake_in(after(IDLESEAT_LOOK_S, 0.0));
        if !s.flag("bones.idleseat.enabled") {
            return Outcome::Unchanged;
        }
        let names: Vec<String> = match crate::capacity::read_register_with_front(&w.root, &s) {
            Ok(register) => register.into_iter().filter(|(_, seat)| seat.gone.is_none()).map(|(name, _)| name).collect(),
            Err(why) => return Outcome::Failed(format!("the seat register did not read: {why}")),
        };
        let (now, union) = (secs(ctx.now), w.reader.union());
        // Lane reminders have no audience without a seat. Leave the refresh due for the first one
        // rather than opening the project registry on an otherwise idle restart.
        if !names.is_empty() {
            w.look_at_lanes(now);
        }
        let mut pass = crate::board::StartablePass::new(&w.root, w.reader.finished(&union, now));
        let mut leads = HashMap::new();
        let ceilings = (s.get(crate::capacity::MEASURED_BINDS_KEY) != Value::Bool(false))
            .then(|| crate::usagefold::published_ceilings(&w.root, now));
        let mut moved = false;
        let mut waiting = BTreeMap::new();
        for seat in &names {
            let doc = w.reader.reading_in_pass(seat, now, &s, &union, &mut pass, &mut leads, ceilings.as_ref());
            waiting.insert(seat.clone(), SeatWaiting { project: doc.project.clone().unwrap_or_else(|| "-".into()), rows: doc.could });
            w.tell_asked(seat, &doc.asked);
            let data = doc.event();
            if w.news(seat, &data) {
                ctx.emit(EVENT, seat, data);
                moved = true;
            }
        }
        hold(&w.said).retain(|seat, _| names.contains(seat));
        *hold(&w.waiting) = Some((now + s.number("stopguard.slots_memo_s").unwrap_or_default(), waiting));
        if moved { Outcome::Changed } else { Outcome::Unchanged }
}

/// The `width` projection: each `seat.width` event folded (width.py `apply`); `fleet q width` reads it.
struct Projection(Arc<Width>);

impl Body for Projection {
    fn run(&mut self, ctx: &mut Ctx) -> Outcome {
        let events: Vec<_> = ctx.events().iter().filter(|e| e.etype == EVENT).collect();
        if events.is_empty() {
            return Outcome::Unchanged;
        }
        let mut st = hold(&self.0.state);
        for e in events {
            st.apply(secs(e.at), &e.data);
        }
        Outcome::Changed
    }

    fn query(&self, args: &[String]) -> Option<Vec<String>> {
        Some(self.0.lines(args, secs(wall())))
    }
}

/// A subscription over the projection (width.py `due`/`fire` and `owing_due`/`owing_fire`): fires once per new key.
struct Sub {
    width: Arc<Width>,
    opener: Opener,
    kind: Kind,
    key: Option<String>,
}

impl Body for Sub {
    fn run(&mut self, ctx: &mut Ctx) -> Outcome {
        let w = Arc::clone(&self.width);
        let Ok(s) = Settings::load(&w.root) else { return Outcome::Failed("settings unread; nothing judged".into()) };
        let (now, wait, retell) = (secs(ctx.now), self.kind.wait_s(&w), s.number(RETELL).unwrap_or_default());
        let (key, wake, live) = {
            let st = hold(&w.state);
            let (key, wake) = match self.kind {
                Kind::Under => st.due(wait, now),
                Kind::Owing => st.owing_due(wait, now),
            };
            // The posted keys still live: an under-width obligation's own id; an owing row's delivery key.
            let live: BTreeSet<String> = st.seats.iter().filter_map(|(seat, row)| match self.kind {
                Kind::Under => (now < row.valid_until).then(|| format!("{UNDER_WIDTH_PREFIX}{seat}@{}", micros(row.since))),
                Kind::Owing => row.owing.as_ref().filter(|_| row.owing_fresh(now)).map(|o| told_key(seat, &o.id, retell, now)),
            }).collect();
            (key, wake, live)
        };
        w.forget(self.kind.prefix(), &live);
        if let Some(at) = wake {
            ctx.wake_in(after(at, now));
        }
        let Some(key) = key else {
            self.key = None;
            return Outcome::Unchanged;
        };
        if self.key.as_deref() == Some(key.as_str()) {
            return Outcome::Unchanged;
        }
        self.key = Some(key.clone());
        let mut failed = Vec::new();
        for item in key.split(',') {
            if let Err(e) = self.fire(item, ctx.now, now, wait) {
                failed.push(format!("{item}: {e}"));
            }
        }
        if failed.is_empty() { Outcome::Changed } else { Outcome::Failed(failed.join("; ")) }
    }
}

impl Sub {
    fn fire(&self, item: &str, at: SystemTime, now: f64, wait: f64) -> Result<(), String> {
        let (kind, w) = (self.kind, Arc::clone(&self.width));
        let (seat, since) = item.rsplit_once('@').ok_or("a key names no stretch")?;
        let since: i64 = since.parse().map_err(|_| "a key's stretch is not a number")?;
        let row = hold(&w.state).seats.get(seat).cloned().unwrap_or_default();
        let oid = format!("{}{item}", kind.prefix());
        let none = || "None".to_owned();
        let (args, why) = match kind {
            Kind::Under => (
                json!({"seat": seat, "lead": row.lead, "width": row.width, "held": row.held, "resource": row.resource, "ready": row.ready}),
                format!("{seat} has idle {} with {} ready rows for {} min", row.resource.clone().unwrap_or_else(none),
                        row.ready.map_or_else(none, |r| r.to_string()), ((now - since as f64 / 1e6) / 60.0).floor() as i64),
            ),
            Kind::Owing => {
                let id = row.owing.as_ref().map(|o| o.id.clone());
                (json!({"seat": seat, "lead": row.lead, "width": row.width, "row": id}),
                 format!("{seat} has idle lanes with oldest not-running held row {}", id.unwrap_or_else(none)))
            }
        };
        let (ground, who) = (Arc::clone(&w), seat.to_owned());
        let discharge = Box::new(move |at: SystemTime| -> Result<Option<String>, String> {
            let now = secs(at);
            let held = hold(&ground.state).seats.get(&who).cloned();
            Ok(match (kind, held) {
                (Kind::Under, Some(h)) if micros(h.since) == since => (now >= h.valid_until).then(|| format!("{who}'s width reading went stale")),
                (Kind::Under, _) => Some(format!("{who} is no longer under its width")),
                (Kind::Owing, Some(h)) if h.owing_fresh(now) && h.owing_since.map(micros) == Some(since) => None,
                (Kind::Owing, _) => Some("lane deficit no longer measured".into()),
            })
        });
        let ob = Obligation {
            id: oid.clone(),
            owner: seat.to_owned(),
            deadline: at.checked_add(safe_duration(wait, 86_400.0 * 365.0)).unwrap_or(at),
            remedy: kind.remedy().into(),
            args,
            why,
            keep_breached: false,
            revisable: None,
            inputs: vec![Input::Job(format!("q:{PROJECTION}"))],
            discharge,
        };
        // One post per continuous stretch: the opening posts; a NEW episode is a new obligation id and posts again.
        if self.opener.obligate(ob)? {
            w.post(kind, &oid, seat, now);
        }
        Ok(())
    }
}

pub fn mount(bones: &Bones, width: &Arc<Width>) -> Result<(), String> {
    mount_parts(bones, width, true)
}

/// Remedies, the projection and the two subscriptions. `own_tick` also mounts the producer on the idle-seat tick.
/// The front passes false: duty 8's tick already runs `produce` for that id.
pub fn mount_parts(bones: &Bones, width: &Arc<Width>, own_tick: bool) -> Result<(), String> {
    for kind in [Kind::Under, Kind::Owing] {
        let w = Arc::clone(width);
        bones.remedy(kind.remedy(), true, Box::new(move |b: &Breach| match b.args["seat"].as_str() {
            Some(seat) => Answer::Done(w.post(kind, b.id, seat, secs(wall()))),
            None => Answer::Done("no seat named".into()),
        }))?;
    }
    let doc = "seats running under their measured width with rows held";
    let inputs = vec![Input::Event(EVENT.into())];
    bones.project(PROJECTION, 10, Mount { inputs, due_in: None, at_start: false, doc: doc.into(), body: Box::new(Projection(Arc::clone(width))) })?;
    for (id, kind, doc) in [(SUB_UNDER, Kind::Under, "a seat under its width past capacity.under_width_obligation_s opens under-width/<seat>@<since>"),
                            (SUB_OWING, Kind::Owing, "a lane deficit past capacity.owing_resurface_s opens lane-owing/<seat>@<since>")] {
        let body = Box::new(Sub { width: Arc::clone(width), opener: bones.opener(), kind, key: None });
        bones.mount(id, Mount { inputs: vec![Input::Job(format!("q:{PROJECTION}"))], due_in: None, at_start: false, doc: doc.into(), body })?;
    }
    if !own_tick {
        return Ok(());
    }
    let doc = "the width half of the idle-seat pass: each registered seat's width reading and its seat.width event when it moved";
    bones.mount(TICK, Mount { inputs: Vec::new(), due_in: None, at_start: true, doc: doc.into(), body: Box::new(Tick(Arc::clone(width))) })
}

/// The wall clock, as duty 5's clock reads it.
fn wall() -> SystemTime {
    fleetd_bones::clock::utc_to_system_time(fleetd_bones::clock::now_utc())
}

#[cfg(test)]
mod tests {
    use super::*;
    use fleetd_bones::lanecap_sample::{beside, free_beside_hours, sample, SampleInput, SampleSeat};
    use std::sync::atomic::{AtomicU64, Ordering};

    static SEQ: AtomicU64 = AtomicU64::new(1);

    fn ceiling_fixture(tag: &str, ceiling: Option<u64>) -> (PathBuf, Reading) {
        ceiling_with_words(tag, ceiling, &["claude=2"])
    }

    fn ceiling_with_words(tag: &str, ceiling: Option<u64>, words: &[&str]) -> (PathBuf, Reading) {
        ceiling_and_cut(tag, ceiling, words, None)
    }

    // danger: reached-people: waiting work beside a free place reads 0, and nobody matches the free agent to it.
    #[test]
    fn three_waiting_rows_beside_one_free_place_are_three_in_the_sample_and_an_unread_one_is_unknown_never_0() {
        let (root, doc) = ceiling_holding("waiting", Some(2), &["claude=2"], None, 5);
        assert_eq!((doc.available, doc.could), (Some(1), Some(3)), "{doc:?}");
        let s = Settings::load(&root).unwrap();
        let failed = Reader::new(&root, Some(Arc::new(|| Err("the ledger did not read".into()))));
        let unread = failed.reading("seat-a", 1_796_000_000.0, &s, &failed.union());
        assert_eq!(unread.could, None, "{unread:?}");
        let seats = [SampleSeat { seat: "seat-a".into(), project: "p".into(), family: "claude".into(), subs: Some(1), effective: Some(2), at: 3_600.0 }];
        let row = |rows: Option<i64>| {
            let waiting = BTreeMap::from([("seat-a".to_owned(), SeatWaiting { project: "p".into(), rows })]);
            sample(&SampleInput { now: 3_600.0, seats: &seats, verdict: &|_: &str| None, families: &[],
                                  memo_s: 300.0, gone_after_s: None, waiting: Some(&waiting) })
        };
        let (read, lost) = (row(doc.could), row(unread.could));
        assert_eq!((&read["waiting"], &read["waiting_seats"]), (&json!({"p": 3}), &json!({"seat-a": 3})), "{read}");
        assert_eq!(lost["waiting"], json!({"p": null}), "{lost}");
        let hour = |row: &Value| free_beside_hours(&row.to_string(), 0.0).remove(0);
        assert_eq!((hour(&read).ready_beside_free_min, hour(&read).peak_ready, hour(&read).unknown), (1, 3, 0));
        assert_eq!((hour(&lost).ready_beside_free_min, hour(&lost).unknown), (0, 1));
        assert_eq!((beside(lost.get("seats"), lost.get("waiting"), None), beside(read.get("seats"), read.get("waiting"), Some("p"))), (None, Some(true)));
        let _ = std::fs::remove_dir_all(&root);
    }

    /// The fixture with the main-seat pace's lane cut `cut` = (lanes, seconds from now) standing in the pass's state file.
    fn ceiling_and_cut(tag: &str, ceiling: Option<u64>, words: &[&str], cut: Option<(u64, f64)>) -> (PathBuf, Reading) {
        ceiling_holding(tag, ceiling, words, cut, 3)
    }

    fn open_rows_reader(root: &Path, held: u32) -> Reader {
        let mut rows = BTreeMap::new();
        for n in 1..=held {
            let id = format!("task/{n}");
            rows.insert(id.clone(), Arc::new(json!({"id": id, "owner": "seat-a", "status": "open", "project": "p", "ts": 1_795_000_000.0}).as_object().unwrap().clone()));
        }
        let union = Union { rows: Arc::new(rows), routed: Arc::new(Routed::default()) };
        Reader::new(root, Some(Arc::new(move || Ok(union.clone()))))
    }

    /// The same fixture with `held` open rows of the seat's own.
    fn ceiling_holding(tag: &str, ceiling: Option<u64>, words: &[&str], cut: Option<(u64, f64)>, held: u32) -> (PathBuf, Reading) {
        let root = std::env::temp_dir().join(format!("g5-width-ceil-{tag}-{}-{}", std::process::id(), SEQ.fetch_add(1, Ordering::Relaxed)));
        let _ = std::fs::remove_dir_all(&root);
        let (state, proj) = (root.join(".state"), root.join("proj-p"));
        std::fs::create_dir_all(state.join("rulehost")).unwrap();
        std::fs::create_dir_all(&proj).unwrap();
        let now = 1_796_000_000.0f64;
        std::fs::write(root.join("settings.json"), json!({"stopguard.slots_memo_s": 300,
            "subagent_cap.by_family": words}).to_string()).unwrap();
        std::fs::write(root.join("registry.json"), json!({"projects": {"p": {"path": proj.to_string_lossy()}}}).to_string()).unwrap();
        std::fs::write(state.join("stopguard-slots-seat-a.json"), json!({"v": 1, "seat": "seat-a", "at": now - 5.0, "free": 1, "running": 1, "effective": 2, "project": "p", "family": "claude"}).to_string()).unwrap();
        if let Some((lanes, secs)) = cut {
            std::fs::write(state.join("autoswitch.json"), json!({"agy_pace_trim": {"seat-a": {"lanes": lanes, "until": now + secs}}}).to_string()).unwrap();
        }
        let seat = json!({"lanes_cap": 2, "lanes_used": 1, "lanes_ceiling": ceiling, "ceiling_source": "mode claude SIP: 1 lane for 7 seats"});
        std::fs::write(state.join("rulehost/seat-facts.json"), json!({"v": 1, "at": now - 5.0, "max_age_s": 900.0, "seats": {"seat-a": seat}}).to_string()).unwrap();
        let reader = open_rows_reader(&root, held);
        let s = Settings::load(&root).unwrap();
        let doc = reader.reading("seat-a", now, &s, &reader.union());
        (root, doc)
    }

    #[test]
    fn a_seat_with_a_promised_restart_gets_no_lane_owing_line_until_the_word_is_taken_back() {
        let (root, _) = ceiling_fixture("promised", Some(2));
        let seats = root.join("fleetd-front/seats");
        std::fs::create_dir_all(&seats).unwrap();
        let queue = seats.join("seat-a.relaunch.queued");
        assert!(may_page(&root, "seat-a", 1_796_000_000.0));
        std::fs::write(&queue, json!({"seat": "seat-a"}).to_string()).unwrap();
        assert!(!may_page(&root, "seat-a", 1_796_000_000.0), "asked to end its turn, so asked for nothing else");
        std::fs::write(&queue, json!({"seat": "seat-a", "taken_back": 1_796_000_000.0}).to_string()).unwrap();
        assert!(may_page(&root, "seat-a", 1_796_000_000.0));
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn a_seat_at_its_measured_ceiling_owes_no_lane_though_its_qualified_width_is_wider() {
        let (root, doc) = ceiling_fixture("at", Some(1));
        assert_eq!(lanes::width_text(doc.running, doc.effective), "1/1", "{doc:?}");
        assert_eq!((doc.available, doc.owing.clone()), (Some(0), None), "{doc:?}");
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn a_seat_below_its_measured_ceiling_still_owes_the_difference() {
        let (root, doc) = ceiling_fixture("below", Some(2));
        assert_eq!(lanes::width_text(doc.running, doc.effective), "1/2", "{doc:?}");
        assert!(doc.owing.is_some(), "{doc:?}");
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn a_standing_seat_word_exempts_width_from_the_measured_ceiling_like_spawn() {
        let (root, doc) = ceiling_with_words("own", Some(1), &["claude=2", "seat-a=2"]);
        assert_eq!((doc.effective, doc.available), (Some(2), Some(1)), "{doc:?}");
        assert!(doc.owing.is_some(), "{doc:?}");
        let _ = std::fs::remove_dir_all(&root);
    }

    /// The pace's own cut is no ambient ceiling: it bounds the width of a seat with its own word, and only while it stands.
    #[test]
    fn a_pace_cut_bounds_width_even_over_a_standing_seat_word_until_it_lapses() {
        let (root, doc) = ceiling_and_cut("cut", None, &["claude=2", "seat-a=4"], Some((1, 600.0)));
        assert_eq!((doc.effective, doc.available), (Some(1), Some(0)), "{doc:?}");
        let _ = std::fs::remove_dir_all(&root);
        let (root, doc) = ceiling_and_cut("lapsed", None, &["claude=2", "seat-a=4"], Some((1, -1.0)));
        assert_eq!(doc.effective, Some(2), "{doc:?}");
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn an_expired_seat_word_does_not_exempt_width_from_the_measured_ceiling() {
        let (root, doc) = ceiling_with_words("expired", Some(1), &["claude=2", "seat-a=2:valid_until=2025-01-01"]);
        assert_eq!((doc.effective, doc.available), (Some(1), Some(0)), "{doc:?}");
        assert!(doc.owing.is_none(), "{doc:?}");
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn an_unpublished_ceiling_leaves_the_qualified_width() {
        let (root, doc) = ceiling_fixture("none", None);
        assert_eq!(lanes::width_text(doc.running, doc.effective), "1/2", "{doc:?}");
        assert!(doc.owing.is_some(), "{doc:?}");
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn a_native_claude_expert_without_explicit_family_still_bursts_in_width() {
        for (role, want_burst) in [("expert", true), ("worker", false)] {
            let root = std::env::temp_dir().join(format!("g5-width-native-burst-{role}-{}-{}", std::process::id(), SEQ.fetch_add(1, Ordering::Relaxed)));
            let _ = std::fs::remove_dir_all(&root);
            let (state, proj, seats) = (root.join(".state"), root.join("proj-p"), root.join("fleetd-front/seats"));
            std::fs::create_dir_all(&state).unwrap();
            std::fs::create_dir_all(&proj).unwrap();
            std::fs::create_dir_all(&seats).unwrap();
            let now = 1_796_000_000.0f64;
            std::fs::write(root.join("settings.json"), json!({"stopguard.slots_memo_s": 300}).to_string()).unwrap();
            std::fs::write(root.join("registry.json"), json!({"projects": {"p": {"path": proj.to_string_lossy()}}}).to_string()).unwrap();
            std::fs::write(seats.join("seat-a.json"), json!({"harness": "claude-native", "role": role}).to_string()).unwrap();
            std::fs::write(state.join("stopguard-slots-seat-a.json"), json!({"v": 1, "seat": "seat-a", "at": now - 5.0, "free": 1, "running": 1, "effective": 2, "project": "p"}).to_string()).unwrap();
            let reader = open_rows_reader(&root, 3);
            let s = Settings::load(&root).unwrap();
            let doc = reader.reading("seat-a", now, &s, &reader.union());
            assert_eq!(doc.bursts, want_burst, "role={role}: {doc:?}");
            assert_eq!(doc.owing.is_none(), want_burst, "role={role}: {doc:?}");
            if want_burst {
                assert_ne!(doc.load.as_deref(), Some("IDLE LANES"), "role={role}: {doc:?}");
                assert_eq!((doc.deficit.as_deref(), doc.under), (None, Some(false)), "role={role}: {doc:?}");
            }
            let _ = std::fs::remove_dir_all(&root);
        }
    }
}
