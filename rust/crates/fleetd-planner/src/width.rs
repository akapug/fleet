//! Duty 10's width sensor on duty 5's clock (gen3 a8e73dcfbc). The reading of one seat's width (fleetd/bones/widthread.py
//! `reading`, with widthresource.py `idle_resource` and `continuity`), its producer (the width half of the idle-seat pass,
//! fleetd/bones/idleseat.py:437-441, and the seat's own turn, width.py `notes`), and what fleetd/bones/width.py `mount`
//! registers over it: the `width` projection, the `under-width` and `lane-owing` subscriptions and their remedies
//! `width-post` and `lane-owing-post`. The fold, its keys and its texts are duty 5's (fleetd_bones::lane_passes, width.py's
//! `apply`, `query`, `due` and texts); this module reads and mounts them.
//!
//! THE READING joins the seat's fresh free-slots memo (duty 8's reader of gen3 capacity.slots_memo_state), the project
//! its memo places it in and that project's lead (the registry), and its own rows of the task union (duty 8's
//! `task_rows`, gen3 queue_pull.read_tasks), walked once per union version by owner (gen3 widthread `_owned`). On them it
//! judges the capacity board's own load verdict (crate::board::load_verdict), the proven-no-work state (duty 8's
//! row_reason per held row), the oldest own ready row behind an IDLE LANES deficit (`owing`), and, beside ready rows, the
//! seat's positively idle binding resource (`capacity.width_resources`: fresh takeable credit in the pool publication, or a
//! free device in the box-booking plan). Gen3's open [ACT] asks counted as held work (widthread `bind_acts`) have no reader
//! bound in gen5 yet: like gen3 with none bound, they count none.
//!
//! THE PRODUCER. Gen3 read every registered seat each `bones.idleseat.look_s` and emitted `seat.width` for each; here the pass
//! runs on that deadline and emits a seat's event only when its data moved since the last one said (O(change) downstream:
//! the fold's own clocks, `valid_until` and `owing_valid_until`, already judge staleness at every read). The seat's own turn
//! reads the same way through duty 6's `width.notes` fact and posts its event into the kernel (`Bones::post`); both share the
//! last-said map, so neither hides the other's newer reading. The seat.idle half of gen3's pass is duty 8's (OPEN-C).
//!
//! ONE POST PER (obligation, recipient) PER RESIDENT (gen3 2e1b722168, 6304c4ec65): each subscription posts at the opening
//! of an obligation, and the remedy at its deadline delivers only to a recipient the opening did not reach; a reused key
//! after a restart is posted, not undelivered.
//!
//! ONE LANE-OWING POST PER SEAT AND OWED ROW (12-07 hl/18, 12-09 hl/67): a deficit's episode lapses and reopens whenever
//! the slots memo outlives its freshness or one reading names no deficit, and gen3's episode key (width.py
//! `lane-owing/<seat>@<owing_since>`, kept here as the obligation id) re-told the same row at each reopening: hl/67 four
//! times in two hours at local-ai-claude, after two BLOCKED acks. The obligation stays per episode; its post is keyed by
//! the seat and the owed row id, told again only when the seat comes to owe another row or `capacity.owing_retell_s`
//! passes (0: never), and that key is the chat delivery key, so a restart re-tells nothing either. The row's revision is
//! not in the key: the seat's own answer (an `observed` record, a comment) writes the row.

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
/// duty 6's fact: the seat's own clauses for this turn's state line (gen3 width.py `notes`).
pub const NOTES_FACT: &str = "width.notes";
/// gen3 capacity.OPEN_STATUSES (fleetd/taskrows.py).
const OPEN_STATUSES: [&str; 2] = ["open", "in_progress"];
/// gen3 capacity SHARED, BEHIND, ON_PACE, UNKNOWN and TRANSITION_KEYS.
const SHARED: &str = "shared";
const TAKEABLE: [&str; 2] = ["BEHIND", "ON PACE"];
const TRANSITION_KEYS: [&str; 4] = ["authority_until", "next_reset_at", "horizon_at", "evidence_until"];
/// chat's typed refusal of a reused key with other words (fleetd-chat ChatError::KeyReused): the row is on disk.
const REUSED: &str = "operation key reused";

/// Duty 8's task union (gen3 read_tasks): the rows by id and the published union whose `homes` place an own-ledger row.
#[derive(Clone)]
pub struct Union {
    pub rows: Arc<View>,
    pub routed: Arc<Routed>,
}

pub type Tasks = Arc<dyn Fn() -> Result<Union, String> + Send + Sync>;
/// Nonblocking hook union reader: `Ok(None)` when a cold multi-MiB ledger is still warming in the background.
pub type HookTasks = Arc<dyn Fn() -> Result<Option<Union>, String> + Send + Sync>;

/// The proven-no-work state (gen3 widthread `_nowork`).
#[derive(Clone, Debug, PartialEq)]
pub enum NoWork {
    Unknown(String),
    Proven(Vec<(String, String)>),
}

/// One seat's reading (gen3 widthread `_reading`'s doc). Every field gen3 leaves None when it did not read is None here.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Reading {
    pub seat: String,
    pub available: Option<i64>,
    pub running: Option<i64>,
    pub effective: Option<i64>,
    pub since: Option<f64>,
    pub held: Option<i64>,
    pub waiting: Option<i64>,
    pub under: Option<bool>,
    pub project: Option<String>,
    pub lead: Option<String>,
    pub why: Option<String>,
    pub ready: Option<i64>,
    pub resource: Option<String>,
    pub valid_until: Option<f64>,
    pub load: Option<String>,
    pub load_why: Option<String>,
    pub deficit: Option<String>,
    pub nowork: Option<NoWork>,
    /// The oldest own ready, not-running row behind the deficit.
    pub owing: Option<lanes::OwingRef>,
    pub owing_valid_until: Option<f64>,
    /// How the seat's free-slots memo read: fresh, missing, stale or other.
    pub memo: &'static str,
}

impl Reading {
    /// The `seat.width` event's data (gen3 width.py `event`).
    pub fn event(&self) -> Value {
        json!({"seat": self.seat, "under": self.under, "width": lanes::width_text(self.running, self.effective), "held": self.held,
               "project": self.project, "lead": self.lead, "since": self.since, "ready": self.ready, "resource": self.resource,
               "valid_until": self.valid_until, "owing": self.owing,
               "owing_valid_until": self.owing_valid_until})
    }

    /// The seat's own clauses for this turn (gen3 width.py `notes`): the width clause while it is under its width, else the
    /// proven-no-work state, else the lane-deficit clause; none when it is none of them.
    pub fn notes(&self) -> Vec<String> {
        let (run, eff) = (self.running, self.effective);
        let said = lanes::width_clause(self.under == Some(true), run, eff, self.held, self.resource.as_deref())
            .or_else(|| match &self.nowork {
                Some(NoWork::Unknown(why)) => lanes::nowork_clause(run, eff, "unknown", Some(why), &[]),
                Some(NoWork::Proven(rows)) => lanes::nowork_clause(run, eff, "proven", None, rows),
                None => None,
            })
            .or_else(|| lanes::deficit_clause(run, eff, self.deficit.as_deref()));
        said.into_iter().collect()
    }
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

/// The union's rows by owner (casefold), and the umbrellas (rows an open row names through one of
/// `capacity.width_umbrella_links`), walked once per union version (gen3 widthread `_owned`, 11-16: 0.79 CPU-s a pass over
/// 11,518 rows when each seat walked the whole fold).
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

/// Why a row is held from dispatch, and so is neither a ready row of the idle-credit nag nor owed by the lane deficit: duty
/// 8's row reason (a claim, a dispatch, a lane, a `BLOCKED:` comment or act, an operation blocker), a placement whose
/// state `capacity.width_hold_states` names (`fab task place --hold`), an umbrella whose open children carry the work, or,
/// while `capacity.width_hold_standdown` is on, a live stand-down (`standdown`, gen3 taskrows.standdown_blocks_offer: the
/// work-offer rung never hands such a row to an idle seat, so the lane deficit does not ask for it either; `standdown`
/// holds the reason re-test's bound, `tasks.standdown.principal_lift_max_h`, in seconds).
struct Holds {
    states: Vec<String>,
    umbrellas: BTreeSet<String>,
    standdown: Option<f64>,
    now: f64,
}

impl Holds {
    fn reason(&self, id: &str, row: &Row, seat: &str) -> Option<(String, bool)> {
        reason(row, seat)
            .or_else(|| {
                let placed = row.get("placed").and_then(Value::as_object)?;
                let state = placed.get("state").and_then(Value::as_str)?;
                self.states.iter().any(|w| w == state).then(|| {
                    (format!("placement {state}: {}", placed.get("why").map(py).unwrap_or_default()), false)
                })
            })
            .or_else(|| self.umbrellas.contains(id).then(|| ("an umbrella: its open children carry the work".to_owned(), false)))
            .or_else(|| {
                let lift = self.standdown?;
                fleetd_tasks::actuator::standdown_hold(&Value::Object(row.clone()), self.now, lift)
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
            (Some(stamp), now - changed >= 2.0)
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

/// The reader: the state root, duty 8's union, and the owner walk it keeps.
pub struct Reader {
    root: PathBuf,
    tasks: Option<Tasks>,
    hook_tasks: Option<HookTasks>,
    owned: Mutex<Owned>,
    lead_cache: Mutex<Vec<HeldLead>>,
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
        }
    }

    /// The union, or why it did not read (no reader bound is UNKNOWN, said).
    pub fn union(&self) -> Fold {
        match &self.tasks {
            Some(read) => read(),
            None => Err("no task ledger is bound on this front".into()),
        }
    }

    /// gen3 widthread `reading`: the joined reading with its resource stretch carried across restarts (`continuity`).
    pub fn reading(&self, seat: &str, now: f64, s: &Settings, union: &Fold) -> Reading {
        let mut doc = self.raw(seat, now, s, union);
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

    /// gen3 widthread `_reading`.
    fn raw(&self, seat: &str, now: f64, s: &Settings, union: &Fold) -> Reading {
        let mut doc = Reading { seat: seat.to_owned(), ..Reading::default() };
        let memo_s = s.number("stopguard.slots_memo_s").unwrap_or_default();
        let (memo, why, state) = fleetd_tasks::custodyserve::slots_memo(&self.root, seat, now, memo_s);
        doc.memo = state;
        let Some(memo) = memo else {
            doc.why = why;
            return doc;
        };
        doc.available = int(&memo["free"]);
        doc.running = int(&memo["running"]);
        doc.effective = int(&memo["effective"]);
        let label = memo["project"].as_str().filter(|l| !l.is_empty());
        let project = label.and_then(|l| fleetd_tasks::custodyserve::project_key(&self.root, Some(l)));
        let lead = match &project {
            Some(p) => match self.lead(p) {
                Ok(l) => l,
                Err(why) => {
                    doc.why = Some(why.clone());
                    return deficit(doc, s, Some(format!("held rows unread ({why})")));
                }
            },
            None => None,
        };
        (doc.project, doc.lead) = (project.clone(), lead.clone());
        let Some(project) = project else {
            doc.why = Some("seat has no placed project".into());
            return deficit(doc, s, Some("held rows unread (no placed project)".into()));
        };
        let union = match union {
            Ok(u) => u,
            Err(why) => {
                doc.why = Some(why.clone());
                return deficit(doc, s, Some(format!("held rows unread ({why})")));
            }
        };
        let (mine, umbrellas) = {
            let mut owned = hold(&self.owned);
            owned.refresh(&union.rows, &s.words("capacity.width_umbrella_links"));
            let mine = owned.mine(seat);
            let umbrellas = mine.iter().filter(|id| owned.umbrellas.contains(*id)).cloned().collect();
            (mine, umbrellas)
        };
        let standdown = s.flag("capacity.width_hold_standdown")
            .then(|| s.number("tasks.standdown.principal_lift_max_h").unwrap_or_default() * 3600.0);
        let holds = Holds { states: s.words("capacity.width_hold_states"), umbrellas, standdown, now };
        let rows: Vec<(&String, &Row)> = mine.iter().filter_map(|id| union.rows.get_key_value(id)).map(|(k, r)| (k, &**r)).collect();
        let mut resolver = ProjectResolver::new(&self.root, &union.routed.homes);
        let is_lead = lead.as_deref().is_some_and(|l| fold(l) == fold(seat));
        let queue = s.words("capacity.lead_queue_statuses");
        let held = held_row_list(&mut resolver, &rows, seat, &project, is_lead, &queue);
        doc.held = Some(held.len() as i64);
        doc.nowork = nowork(&doc, &held, seat, &holds);
        let mut doc = deficit(doc, s, None);
        (doc.owing, doc.owing_valid_until) = owing(&doc, &memo, &held, seat, is_lead, s, &holds);
        if doc.running.is_none() {
            return doc;
        }
        let ready_statuses = s.words("capacity.width_ready_statuses");
        let skip: &[String] = if is_lead { &queue } else { &[] };
        // A held row is no ready work (gen3 counted it: the idle-credit nag asked a parked seat for a row it may not start).
        let ready = rows.iter().filter(|(id, row)| {
            let status = row.get("status").and_then(Value::as_str).unwrap_or_default();
            ready_statuses.iter().any(|w| w == status) && !skip.iter().any(|w| w == status)
                && row.get("owner").is_some_and(|o| fold(&py(o)) == fold(seat))
                && resolver.matches(row, id, &project)
                && holds.reason(id, row, seat).is_none()
        }).count() as i64;
        (doc.ready, doc.waiting) = (Some(ready), Some(ready));
        if ready == 0 {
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

    /// gen3 seats.ops `project_lead`: the authored lead, or None; an unread registry is UNKNOWN (gen3 RegistryUnknown).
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
                if pos + 1 < held.len() {
                    let hit = held.remove(pos);
                    held.push(hit);
                }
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
            held.retain(|h| h.project != project);
            while held.len() >= 16 {
                held.remove(0);
            }
            held.push(HeldLead { project: project.to_owned(), stamps, lead: res.clone() });
        }
        res
    }

    /// gen3 widthresource `idle_resource`: (resource, evidence expiry, why); no positive resource on busy or unknown.
    fn idle_resource(&self, seat: &str, memo: &Value, now: f64, s: &Settings) -> (Option<String>, Option<f64>, Option<String>) {
        let none = |why: &str| (None, None, Some(why.to_owned()));
        let source = lanes::width_resource_binding(&s.words("capacity.width_resources"), seat);
        match source.as_deref() {
            Some("credit") => {
                if int(&memo["running"]) != Some(0) {
                    return none("model lanes already consume the binding credit resource");
                }
                let lifetime = s.number("capacity.width_resource_fresh_s").unwrap_or_default();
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
            Some(src) if src.starts_with("hardware:") || src.starts_with("gpu:") => self.hardware(src, now, s),
            _ => none("no recognized binding resource setting for this seat"),
        }
    }

    /// widthresource `idle_resource`'s hardware leg: the first free device of the binding pattern in the fresh box-booking plan.
    fn hardware(&self, source: &str, now: f64, s: &Settings) -> (Option<String>, Option<f64>, Option<String>) {
        let none = |why: &str| (None, None, Some(why.to_owned()));
        let (kind, pattern) = source.split_once(':').unwrap_or((source, ""));
        let path = crate::meters::expand(&s.text("capacity.width_hardware_snapshot"));
        let bound = s.number("capacity.width_resource_max_bytes").unwrap_or_default() as u64;
        let held: Option<Value> = fleetd_infra::fs::read_no_follow(&path, bound, false).ok()
            .and_then(|(bytes, _)| fleetd_infra::json::decode(&bytes).ok());
        let Some(plan) = held.as_ref().and_then(|h| h.get("plan")).filter(|p| p.is_object()) else {
            return none("hardware plan absent or unread");
        };
        let Some(at) = plan["generated"].as_str().and_then(plan_instant) else {
            return none("hardware plan timestamp unread");
        };
        let lifetime = s.number("capacity.width_hardware_fresh_s").unwrap_or_default();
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
            if pattern.is_empty() || !lanes::fnmatch_case(pattern, &resource) || (kind == "gpu" && device == "cpu") {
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

/// The plan's `generated` instant, gen3's `%Y-%m-%dT%H:%MZ` exactly.
fn plan_instant(text: &str) -> Option<f64> {
    let b = text.as_bytes();
    let shape = b.len() == 17 && b[4] == b'-' && b[7] == b'-' && b[10] == b'T' && b[13] == b':' && b[16] == b'Z';
    if !shape {
        return None;
    }
    fleetd_infra::time::UtcTimestamp::parse_iso_utc(&format!("{}:00Z", &text[..16])).map(|t| t.as_unix_f64())
}

/// Per-pass canonicalizer joining a row's project (its own field, else the union's home) to the seat's canonical
/// registry project id, caching one lookup per distinct raw label.
struct ProjectResolver<'a> {
    root: &'a Path,
    homes: &'a BTreeMap<String, String>,
    cache: HashMap<String, String>,
}

impl<'a> ProjectResolver<'a> {
    fn new(root: &'a Path, homes: &'a BTreeMap<String, String>) -> Self {
        Self { root, homes, cache: HashMap::new() }
    }

    fn matches(&mut self, row: &Row, id: &str, want: &str) -> bool {
        let Some(raw) = row
            .get("project")
            .and_then(Value::as_str)
            .filter(|p| !p.is_empty())
            .or_else(|| self.homes.get(id).map(String::as_str))
        else {
            return false;
        };
        let resolved = self.cache.entry(raw.to_owned()).or_insert_with(|| {
            fleetd_tasks::custodyserve::project_key(self.root, Some(raw)).unwrap_or_else(|| raw.to_owned())
        });
        resolved.as_str() == want
    }
}

/// gen3 capacity `held_row_list`: the seat's open and in-progress rows in its project; a lead's rows in a queue status are its
/// dispatch queue, not its load. Gen1 also added the seat's open dispatch rows; not read (as gen3).
fn held_row_list<'a>(resolver: &mut ProjectResolver<'_>, rows: &[(&'a String, &'a Row)], seat: &str, project: &str, lead: bool,
                     queue: &[String]) -> Vec<(&'a String, &'a Row)> {
    rows.iter().copied().filter(|(id, row)| {
        let status = row.get("status").and_then(Value::as_str).unwrap_or_default();
        OPEN_STATUSES.contains(&status) && !(lead && queue.iter().any(|q| q == status))
            && row.get("owner").is_some_and(|o| fold(&py(o)) == fold(seat))
            && resolver.matches(row, id, project)
    }).collect()
}

/// gen3 rowreason `row_reason` (duty 8's port): an unreadable blocker schema is UNKNOWN, never dispatchable.
fn reason(row: &Row, seat: &str) -> Option<(String, bool)> {
    match fleetd_tasks::actuator::row_reason(&Value::Object(row.clone()), seat) {
        Ok(got) => got,
        Err(why) => Some((why.into(), true)),
    }
}

/// gen3 widthread `_nowork`: below its floor with held rows, each named with why it cannot be dispatched; one dispatchable row
/// is no no-work state. The floor is the owner's (record 5cf5b855): an uncapped seat's is one lane per held row.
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

/// gen3 widthread `_deficit`: the board's own load verdict on this reading, and the deficit sentence only when it names a free slot
/// beside waiting work (IDLE LANES) or the fold that would say so did not read (UNKNOWN beside a running count).
fn deficit(mut doc: Reading, s: &Settings, why: Option<String>) -> Reading {
    let th = crate::board::thresholds(s);
    let (load, said, _more) = crate::board::load_verdict(doc.running, doc.available, doc.held, &th, doc.effective.is_none(), doc.effective);
    let owed = load == "IDLE LANES" || (load == "UNKNOWN" && doc.running.is_some() && doc.available != Some(0));
    doc.deficit = owed.then(|| why.unwrap_or_else(|| said.clone()));
    (doc.load, doc.load_why) = (Some(load), Some(said));
    doc
}

/// gen3 widthread `_owing` (task/11206): the oldest own ready, not-running row behind the SAME measured deficit, with the memo's
/// freshness. A lead holds allocation visibility, not its own lane: it never owes.
fn owing(doc: &Reading, memo: &Value, held: &[(&String, &Row)], seat: &str, lead: bool, s: &Settings, holds: &Holds) -> (Option<lanes::OwingRef>, Option<f64>) {
    if lead || doc.load.as_deref() != Some("IDLE LANES") || !doc.available.is_some_and(|a| a >= 1) {
        return (None, None);
    }
    let Some(at) = num(&memo["at"]) else { return (None, None) };
    let ready = s.words("capacity.width_ready_statuses");
    let mut best: Option<(f64, String)> = None;
    for (id, row) in held {
        let status = row.get("status").and_then(Value::as_str).unwrap_or_default();
        if !ready.iter().any(|w| w == status) || holds.reason(id, row, seat).is_some() {
            continue;
        }
        let as_value = Value::Object((*row).clone());
        let Some(filed) = fleetd_tasks::custodyserve::filed_epoch(&as_value) else { continue };
        let rid = fleetd_tasks::record::normalize_id(id)
            .or_else(|| row.get("id").and_then(Value::as_str).and_then(fleetd_tasks::record::normalize_id))
            .unwrap_or_else(|| (*id).clone());
        if best.as_ref().is_none_or(|(t, r)| (filed, &rid) < (*t, r)) {
            best = Some((filed, rid));
        }
    }
    let Some((ts, id)) = best else { return (None, None) };
    (Some(lanes::OwingRef { id, ts }), Some(at + s.number("stopguard.slots_memo_s").unwrap_or_default()))
}

/// The setting that re-tells an unchanged owing row: seconds after its last post, 0 never.
pub const RETELL: &str = "capacity.owing_retell_s";

/// One owed row's delivery window and the recipients whose receipts it holds.
#[derive(Clone)]
struct OwingReceipt {
    row: String,
    at: f64,
    recipients: BTreeSet<String>,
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
}

impl Width {
    pub fn new(root: &Path, tasks: Option<Tasks>, poster: Option<Poster>, tell: Option<fleetd_bones::bnw::Tell>) -> Width {
        Width { root: root.to_path_buf(), reader: Reader::new(root, tasks), state: Mutex::new(WidthState::default()),
                posted: Mutex::new(BTreeSet::new()), told: Mutex::new(BTreeMap::new()), said: Mutex::new(BTreeMap::new()), poster,
                tell }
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

    /// The seat's own clauses for this turn's state line (gen3 width.py `notes`), its reading posted as a `seat.width` event
    /// when it moved. Settings that do not read, or a seat named by no one, say nothing.
    pub fn notes(&self, seat: &str, now: f64) -> Vec<String> {
        if seat.is_empty() {
            return Vec::new();
        }
        let Ok(s) = Settings::load(&self.root) else { return Vec::new() };
        let union = match &self.reader.hook_tasks {
            Some(read) => match read() {
                Ok(Some(u)) => Ok(u),
                Ok(None) => return Vec::new(),
                Err(why) => Err(why),
            },
            None => self.reader.union(),
        };
        let doc = self.reader.reading(seat, now, &s, &union);
        let data = doc.event();
        if let Some(poster) = self.poster.as_ref().filter(|_| self.news(seat, &data)) {
            // A prompt never waits on the width: a post the clock cannot take is no clause lost.
            let _ = poster.post(EVENT, seat, data);
        }
        doc.notes()
    }

    /// One recipient's delivery under its once-per-`key` delivery key (gen3 width.py `deliver_once`): what it said, and
    /// whether every recipient now holds it. A resting seat's work pages nobody, and a resting lead is not paged (autoswitch
    /// `resting`: a rest, an archive, or a record of either that does not read); the obligation stays open, so its remedy
    /// delivers once the rest ends.
    fn deliver_once(&self, key: &str, seat: &str, lead: Option<&str>, now: f64, render: &dyn Fn(&str) -> String) -> (String, bool) {
        if !may_page(&self.root, seat, now) {
            return (format!("{seat} rests; nobody is paged for its work"), false);
        }
        let mut recipients = vec![seat.to_owned()];
        if let Some(l) = lead.filter(|l| !l.is_empty() && fold(l) != fold(seat) && may_page(&self.root, l, now)) {
            recipients.push(l.to_owned());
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
        let (said, whole) = self.deliver_once(&key, seat, row.lead.as_deref(), now, &|r| lanes::owing_action_text(r, seat, row, oid));
        if whole {
            let recipients = hold(&self.posted).range((key.clone(), String::new())..)
                .take_while(|(k, _)| k == &key).map(|(_, r)| r.clone()).collect();
            hold(&self.told).insert(fold(seat), OwingReceipt { row: owed.id.clone(), at, recipients });
        }
        said
    }

    /// Keep only the posted keys of `prefix`'s live obligations (gen3 width.py `forget`).
    fn forget(&self, prefix: &str, live: &BTreeSet<String>) {
        hold(&self.posted).retain(|(oid, _)| !oid.starts_with(prefix) || live.contains(oid));
    }

    /// The remedy at the deadline, and the opening's post (gen3 width.py `post` and `owing_post`).
    fn post(&self, kind: Kind, oid: &str, seat: &str, now: f64) -> String {
        let row = hold(&self.state).seats.get(seat).cloned();
        match (kind, row) {
            (Kind::Under, Some(row)) if now < row.valid_until => {
                self.deliver_once(oid, seat, row.lead.as_deref(), now, &|r| lanes::width_action_text(r, seat, &row, oid)).0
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

    /// The setting that is both its wait and its deadline.
    fn wait_key(self) -> &'static str {
        match self {
            Kind::Under => "capacity.under_width_obligation_s",
            Kind::Owing => "capacity.owing_resurface_s",
        }
    }
}

/// Whether the width's nags may page `seat` now: the one seat-eligibility call both nags make, read at delivery. Today it
/// is autoswitch `resting` (a rest, an archive, or a record of either that does not read pages nobody); the fleet's shared
/// fail-closed predicate (fleet-codex, `fleetd_tasks::resident::may_nag` over the seat's roster verdict, row df2c4620)
/// replaces this body when it reaches main, and no second predicate is kept beside it.
fn may_page(root: &Path, seat: &str, now: f64) -> bool {
    !crate::autoswitch::resting(root, seat, now)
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

/// The producer: the width half of gen3's idle-seat pass, every registered seat each `bones.idleseat.look_s`.
struct Tick(Arc<Width>);

impl Body for Tick {
    fn run(&mut self, ctx: &mut Ctx) -> Outcome {
        produce(&self.0, ctx)
    }
}

/// The width half of gen3's one idle-seat pass (idleseat.py:437-441). Duty 8's tick calls this when both are mounted,
/// so the kernel holds a single `timer:kernel:tick:idle-seat`.
pub fn produce(w: &Width, ctx: &mut Ctx) -> Outcome {
        let s = match Settings::load(&w.root) {
            Ok(s) => s,
            Err(why) => {
                ctx.wake_in(after(Settings::empty().number("bones.idleseat.look_s").unwrap_or_default(), 0.0));
                return Outcome::Failed(format!("settings unread ({why}); no seat read"));
            }
        };
        ctx.wake_in(after(s.number("bones.idleseat.look_s").unwrap_or_default(), 0.0));
        if !s.flag("bones.idleseat.enabled") {
            return Outcome::Unchanged;
        }
        let names: Vec<String> = match crate::capacity::read_register_with_gen5(&w.root, &s) {
            Ok(register) => register.into_iter().filter(|(_, seat)| seat.gone.is_none()).map(|(name, _)| name).collect(),
            Err(why) => return Outcome::Failed(format!("the seat register did not read: {why}")),
        };
        let (now, union) = (secs(ctx.now), w.reader.union());
        let mut moved = false;
        for seat in &names {
            let data = w.reader.reading(seat, now, &s, &union).event();
            if w.news(seat, &data) {
                ctx.emit(EVENT, seat, data);
                moved = true;
            }
        }
        hold(&w.said).retain(|seat, _| names.contains(seat));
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

    fn query(&self, _args: &[String]) -> Option<Vec<String>> {
        Some(hold(&self.0.state).query(secs(wall())))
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
        let (now, wait, retell) = (secs(ctx.now), s.number(self.kind.wait_key()).unwrap_or_default(), s.number(RETELL).unwrap_or_default());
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

/// Mount the sensor on `bones` (gen3 width.mount and the idle-seat Tick): the remedies, the projection, the two subscriptions
/// over it and the producer pass.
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
    use std::sync::atomic::{AtomicU64, Ordering};

    static SEQ: AtomicU64 = AtomicU64::new(1);

    #[test]
    fn width_notes_warm_calls_do_not_reread_settings_registry_or_pools() {
        let root = std::env::temp_dir().join(format!(
            "g5-width-cache-{}-{}",
            std::process::id(),
            SEQ.fetch_add(1, Ordering::Relaxed)
        ));
        let _ = std::fs::remove_dir_all(&root);
        let state = root.join(".state");
        let proj = root.join("proj-p");
        std::fs::create_dir_all(&state).unwrap();
        std::fs::create_dir_all(&proj).unwrap();

        let now = 1_796_000_000.0f64;
        // Large settled settings.json (~40 KiB), registry.json (~90 KiB), even-pace.json (~80 KiB).
        let mut settings_map = Map::new();
        settings_map.insert("stopguard.slots_memo_s".into(), json!(300));
        settings_map.insert("capacity.width_resources".into(), json!(["*=credit"]));
        settings_map.insert("capacity.width_ready_statuses".into(), json!(["open"]));
        settings_map.insert("capacity.width_resource_fresh_s".into(), json!(300));
        settings_map.insert("capacity.provider_families".into(), json!(["claude=claude"]));
        settings_map.insert("planner.pace_record".into(), json!("even-pace.json"));
        for i in 0..40usize {
            settings_map.insert(format!("_pad_{i:02}"), json!("s".repeat(900)));
        }
        let settings_path = root.join("settings.json");
        std::fs::write(&settings_path, serde_json::to_vec(&Value::Object(settings_map.clone())).unwrap()).unwrap();

        let mut projects = Map::new();
        projects.insert("p".into(), json!({"path": proj.to_string_lossy()}));
        for i in 0..70usize {
            projects.insert(format!("other-{i:03}"), json!({"path": format!("/tmp/other-{i:03}"), "pad": "r".repeat(1200)}));
        }
        let reg_path = root.join("registry.json");
        std::fs::write(&reg_path, serde_json::to_vec(&json!({"projects": projects})).unwrap()).unwrap();

        let mut pools = vec![json!({
            "name": "claude-shared",
            "scope": "shared",
            "family": "claude",
            "state": "BEHIND",
            "remaining_pct": 80.0,
            "reserve_held_pct": 5.0,
            "ts": now - 10.0,
        })];
        for i in 0..60usize {
            pools.push(json!({"name": format!("pad-{i}"), "scope": "private", "pad": "p".repeat(1200)}));
        }
        let pace_path = state.join("even-pace.json");
        std::fs::write(
            &pace_path,
            serde_json::to_vec(&json!({"ts": now - 10.0, "fresh_until": now + 300.0, "pools": pools})).unwrap(),
        )
        .unwrap();

        let memo_path = state.join("stopguard-slots-seat-a.json");
        std::fs::write(
            &memo_path,
            serde_json::to_vec(&json!({
                "v": 1, "seat": "seat-a", "at": now - 5.0,
                "free": 2, "running": 0, "effective": 2,
                "project": "p", "family": "claude"
            }))
            .unwrap(),
        )
        .unwrap();

        std::thread::sleep(Duration::from_millis(2_100));

        let mut rows_map = BTreeMap::new();
        rows_map.insert(
            "task/1".into(),
            Arc::new(json!({"id": "task/1", "owner": "seat-a", "status": "open", "project": "p"}).as_object().unwrap().clone()),
        );
        let union_obj = Union { rows: Arc::new(rows_map), routed: Arc::new(Routed::default()) };
        let tasks: Tasks = Arc::new(move || Ok(union_obj.clone()));
        let w = Width::new(&root, Some(tasks), None, None);

        let cold = w.notes("seat-a", now);
        assert!(
            cold.iter().any(|l| l.contains("claude-shared credit")),
            "expected width credit note on cold call, got: {cold:?}"
        );

        let r0 = fleetd_infra::proc::thread_read_bytes().expect("rchar");
        for _ in 0..10 {
            let got = w.notes("seat-a", now);
            assert_eq!(got, cold);
        }
        let warm_rchar = fleetd_infra::proc::thread_read_bytes().expect("rchar").saturating_sub(r0);
        assert!(
            warm_rchar < 24_576,
            "10 warm Width::notes calls read {warm_rchar}B (expected < 24 KiB; uncached settings/registry/pools)"
        );

        let _ = std::fs::remove_dir_all(&root);
    }
}

#[cfg(test)]
mod hardening_w2_tests {
    use super::*;

    #[test]
    fn after_does_not_panic_on_non_finite_or_huge_delta() {
        assert_eq!(after(f64::NAN, 0.0), Duration::ZERO);
        assert_eq!(after(f64::INFINITY, 0.0), Duration::ZERO);
        assert_eq!(after(0.0, f64::NEG_INFINITY), Duration::ZERO);
        assert!(after(1e30, 0.0) <= Duration::from_secs(86_400 * 365));
        assert_eq!(after(10.0, 100.0), Duration::ZERO);
        assert_eq!(after(105.0, 100.0), Duration::from_secs(5));
    }
}
