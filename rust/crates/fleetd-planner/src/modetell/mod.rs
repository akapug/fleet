
use crate::capacity::Inputs;
use crate::modes::{self, Mode};
use crate::reading::{self, Room};
use crate::settings::Settings;
use fleetd_bones::clock::{Body, Ctx, Outcome};
use fleetd_infra::time::age_hm;
use serde_json::{json, Map, Value};
use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::time::Duration;

pub const PASS_ID: &str = "timer:kernel:tick:lane-plan-pass";
pub const PASS_DOC: &str = "the lane plan's pass: the burn modes recorded to the modes ledger and each edge told once to its seats and leads";
const WALL_CHECK: &str = "check it yourself before you stop: your own pane (the vendor's limit screen) or your last request \
                          (refused for quota or limit); a seat that is not refused keeps working";
const KEEP_WORKING: &str = "keep working";

fn head(m: &Mode) -> String {
    match m.pool_view.as_deref() {
        Some(pool) => format!("[capacity mode {} ({pool})]", m.family),
        None => format!("[capacity mode {}]", m.family),
    }
}

fn rate_clause(m: &Mode) -> String {
    let of = m.capacity_pct.filter(|c| *c != 100.0).map_or_else(String::new, |c| format!(" of {c:.0}%"));
    let mut parts = vec![format!("pool {}", m.burn_pct_h.map_or_else(|| "burn UNKNOWN".to_owned(), |b| format!("{b:.2}%/h"))),
                         format!("{} left{of}", m.read_pct.map_or_else(|| "UNKNOWN".to_owned(), |l| format!("{l:.0}%")))];
    parts.push(match (m.reset_at, m.dry_at) {
        (None, _) => "reset UNKNOWN".to_owned(),
        (Some(reset), Some(dry)) if dry < reset => format!("dry in {}, before its reset in {}", age_hm(dry - m.at), age_hm(reset - m.at)),
        (Some(reset), _) if m.read_pct.is_some_and(|l| l <= 0.0) => format!("empty until its reset in {}", age_hm(reset - m.at)),
        (Some(reset), dry) if dry.is_some() || m.dry_known => format!("lasts to its reset in {}", age_hm(reset - m.at)),
        (Some(reset), _) => format!("reset in {}, dry time UNKNOWN", age_hm(reset - m.at)),
    });
    parts.join(", ")
}

fn row_text(m: &Mode, was: Option<&str>, rows: &[modes::Row], own: Option<(u64, Option<&str>)>) -> String {
    let own = own.filter(|_| !matches!(m.mode.as_str(), "WALLED" | "UNKNOWN" | "EMPTY"));
    let lanes = match m.lanes {
        None => format!("lanes UNKNOWN ({})", if m.lanes_why.is_empty() { "no lane count" } else { &m.lanes_why }),
        Some(n) => format!("{n} child lanes for the family{} ({} used{})", if own.is_some() { " by the plan" } else { "" }, m.used.map_or_else(|| "?".to_owned(), |u| u.to_string()),
                           if m.lanes_why.is_empty() { String::new() } else { format!("; {}", m.lanes_why) }),
    };
    let said: Vec<&str> = m.events.iter().map(|e| e.1.as_str()).collect();
    let table = modes::row_of(rows, &m.mode);
    let meaning = table.and_then(|t| t.says.as_deref()).map_or_else(String::new, |s| format!(" ({s})"));
    let lead = m.lead_model.as_deref().map_or_else(String::new, |l| format!("; lead model {l}"));
    let read = m.read_at.map_or_else(|| "read time UNKNOWN".to_owned(), |r| format!("read {} ago", age_hm(m.at - r)));
    let source = format!("; source: {}, {read}", m.source.as_deref().unwrap_or("its pool reading"));
    let act = match (m.mode.as_str(), m.lanes) {
        ("WALLED", _) => format!("its seats are refused: {WALL_CHECK}"),
        ("UNKNOWN", _) => format!("reading unavailable, which is not a wall: {KEEP_WORKING}"),
        (_, None) => KEEP_WORKING.to_owned(),
        (mode, Some(n)) => match own {
            Some((places, until)) => format!("your places: {places}, by a word in force{}; the plan's {n} for the family is not \
                                              in force for you; {KEEP_WORKING}",
                                             until.map_or_else(String::new, |u| format!(" until {u}"))),
            None => format!("lanes {} {n}; {KEEP_WORKING}",
                            if mode == "EMPTY" || table.is_some_and(|t| !t.quiet) { "reduced to" } else { "at" }),
        },
    };
    let flip = was.filter(|w| *w != m.mode).map_or_else(String::new, |w| format!("{w} -> "));
    let events = if said.is_empty() { String::new() } else { format!("; events: {}", said.join("; ")) };
    format!("{h} {flip}{}{meaning} since {}: {}; {}; {lanes}{lead}{events}{source}. Act: {act}. Holds until the next {h} row.",
            m.mode, modes::stamp(m.since), rate_clause(m), m.why, h = head(m))
}

fn lead_line(m: &Mode, seat: &str) -> String {
    m.lead_model.as_deref().map_or_else(String::new, |model| format!(
        " Lead seats run {model} in {mode}: `fleet seat model {seat} {model} --because 'capacity mode {} {mode}'`.", m.family, mode = m.mode))
}

/// What one seat is sent for a family's edge: the row as it reads for that seat, and a lead's line.
fn seat_text(m: &Mode, was: Option<&str>, rows: &[modes::Row], inputs: &Inputs, seat: &str, lead: bool) -> String {
    let row = row_text(m, was, rows, inputs.width_over_plan(seat, m.lanes));
    format!("{row}{}", if lead { lead_line(m, seat) } else { String::new() })
}

fn ledger_row(m: &Mode, kinds: &[String], hold_room: Option<f64>, was: Option<&str>) -> Value {
    let mut row = m.to_json();
    let doc = row.as_object_mut().expect("a mode is an object");
    doc.remove("held");
    let more = json!({"pools": m.pools, "until": m.until, "basis": m.basis, "pace": m.pace, "window_lanes": m.window_lanes,
                      "per_lane": m.per_lane, "hold_room": hold_room, "source": m.source, "read_at": m.read_at,
                      "burn_pct_h": m.burn_pct_h, "capacity_pct": m.capacity_pct, "dry_at": m.dry_at, "dry_known": m.dry_known,
                      "reset_at": m.reset_at, "kinds": kinds, "applied": m.applied, "state": m.state, "states": m.states});
    doc.extend(more.as_object().cloned().unwrap_or_default());
    if let Some(w) = was {
        doc.insert("was".into(), json!(w));
    }
    row
}

/// One seat as `mode_edges` knows it: a fresh memo's with its register record's project and role over the memo's, or a
/// registered seat with no fresh memo.
struct Known {
    name: String,
    family: Option<String>,
    project: Option<String>,
    record: Option<Map<String, Value>>,
    registered_only: bool,
}

fn known(root: &Path, inputs: &Inputs, room: &Room, s: &Settings, now: f64) -> Vec<Known> {
    let register: BTreeMap<String, Map<String, Value>> = inputs.register.as_ref().map(|r| r.iter().map(|(n, seat)| {
        (n.clone(), seat.record.as_ref().and_then(Value::as_object).cloned().unwrap_or_default())
    }).collect()).unwrap_or_default();
    let text = |rec: Option<&Map<String, Value>>, k: &str| rec.and_then(|r| r.get(k)).and_then(Value::as_str).filter(|t| !t.is_empty()).map(str::to_owned);
    let mut out: Vec<Known> = room.fresh(s, now).unwrap_or_default().into_iter().map(|m| {
        let rec = register.get(&m.name);
        Known { name: m.name.clone(), family: m.family.clone(), project: text(rec, "project").or_else(|| m.project.clone()),
                record: rec.cloned(), registered_only: false }
    }).collect();
    let live: BTreeSet<String> = out.iter().map(|k| k.name.clone()).collect();
    for (name, rec) in &register {
        if !live.contains(name) && !rec.get("desired_down").is_some_and(|d| d.as_bool().unwrap_or(!d.is_null())) {
            out.push(Known { name: name.clone(), family: text(Some(rec), "family"), project: text(Some(rec), "project"),
                             record: Some(rec.clone()), registered_only: true });
        }
    }
    // A rested seat reads the mode when it resumes: a notice to it only woke the rest relay (seats.rest_rows_to), which
    // carried each rested recipient's copy to its lead. A rest record that does not read is no rest here; the notice goes.
    // Resolve rest_dir once (never calling `read_rest` per seat).
    let rest_dir = fleetd_seats::lifecycle::rest_dir(root);
    out.retain(|k| {
        fleetd_seats::lifecycle::RestReading::from(fleetd_seats::wake::read::rest_record_in(&rest_dir, &k.name))
            .standing(now)
            .is_none()
    });
    out
}

/// One delivered edge for a family: the mode word, when it was said, and whether WALLED was said while the pool read 0%.
#[derive(Clone)]
struct Announced {
    mode: String,
    at: f64,
    walled_at_zero: bool,
}

fn still_zero(read_pct: Option<f64>) -> bool {
    read_pct.is_some_and(|p| p <= 0.0)
}

/// A WALLED already told at 0% holds every later edge of that family while the pool still reads 0%. The mode word
/// flapping off WALLED and back does not count as a new wall. A read that is not 0% is not held.
fn hold_unchanged_wall(said: Option<&Announced>, read_pct: Option<f64>) -> bool {
    still_zero(read_pct) && said.is_some_and(|s| s.walled_at_zero)
}

/// What one delivered edge records. A non-zero read clears the wall latch; WALLED at 0% sets it; any other word at 0%
/// keeps whatever the previous tell left.
fn announced(prev: Option<&Announced>, mode: &str, read_pct: Option<f64>, now: f64) -> Announced {
    let prev_latch = prev.is_some_and(|s| s.walled_at_zero);
    let walled_at_zero = if !still_zero(read_pct) { false } else if mode == "WALLED" { true } else { prev_latch };
    Announced { mode: mode.to_owned(), at: now, walled_at_zero }
}

/// Who hears one family's edge: a seat with a fresh memo that spends the pool, and a lead that spends the pool even
/// when only its register record is live. A lead who does not spend the pool is not in either set. Whether a seat leads
/// is asked of its project's team (`fleetd_seats::duty::leads`), the record's role answering only where there is no team.
fn told_names_with(
    seats: &[Known],
    spends: impl Fn(&Known) -> bool,
    mut is_lead: impl FnMut(&str, &Map<String, Value>) -> bool,
) -> (BTreeSet<&str>, BTreeSet<&str>) {
    let mut names = BTreeSet::new();
    let mut leads = BTreeSet::new();
    for k in seats {
        if !spends(k) {
            continue;
        }
        let lead = k.record.as_ref().is_some_and(|rec| is_lead(&k.name, rec));
        if !k.registered_only || lead {
            names.insert(k.name.as_str());
        }
        if lead {
            leads.insert(k.name.as_str());
        }
    }
    (names, leads)
}

#[cfg(test)]
fn told_names<'a>(global: &Path, seats: &'a [Known], spends: impl Fn(&Known) -> bool) -> (BTreeSet<&'a str>, BTreeSet<&'a str>) {
    told_names_with(seats, spends, |seat, rec| fleetd_seats::duty::leads(global, seat, rec))
}

/// Who hears one family's rows: `told_names_with` over the seats that spend the family's pool,
/// reusing one pass-scoped [`fleetd_seats::duty::LeadLookup`] so `registry.json`,
/// `registry-authored.json`, and `settings.json` are never re-read per seat.
fn told_of<'a>(
    lookup: &mut fleetd_seats::duty::LeadLookup,
    seats: &'a [Known],
    m: &Mode,
    s: &Settings,
) -> (BTreeSet<&'a str>, BTreeSet<&'a str>) {
    let base = m.family.split('@').next().unwrap_or(&m.family);
    told_names_with(
        seats,
        |k: &Known| modes::spends_parts(k.family.as_deref(), k.project.as_deref(), base, &m.members, m.project.as_deref(), &m.not_projects, s, false),
        |seat, rec| lookup.leads(seat, rec),
    )
}

/// The refill page's bucket, in seconds: one page per family per six hours of the pass's clock.
const REFILL_PAGE_S: f64 = 21_600.0;

/// A refill (modes.rs reading_events' `windfall`: room rose past capacity.mode.band_tol_pct with no dated reset passed, or a member's weekly reset moved later while its old date is still ahead — the week began anew) is said once per six hours to `incidents.lead_seat`, the keeper of the tokens layer and each lead who draws the pool: the row that carries it is always recorded, so the next pass compares with the refilled reading.
fn refill_page(m: &Mode) -> Option<(String, String)> {
    let said: Vec<&str> = m.events.iter().filter(|e| e.0 == "windfall").map(|e| e.1.as_str()).collect();
    if said.is_empty() {
        return None;
    }
    let lanes = m.lanes.map_or_else(|| "UNKNOWN".to_owned(), |n| n.to_string());
    let by = if m.auto { "worked out from the new number".to_owned() } else { format!("still the hand word's: {}", m.why) };
    Some((format!("capacity-refill/{}@{}", m.family, (m.at / REFILL_PAGE_S) as i64),
          format!("[ACT] [capacity refill {}] {}. Mode {}, lanes {lanes}, {by}.", m.family, said.join("; "), m.mode)))
}

/// The sensor incident a lane jump raises (modes.rs step_lanes): the lanes moved past `LANE_STEP_MAX` in one pass,
/// which only the data gap the jump names allows (the room rose since the family's last row: a refill, a reset). A
/// pacing decision that moves that far is never silent: ONE row, keyed `capacity-lane-jump/<family>@<pass>`, to
/// `incidents.lead_seat`, else to each lead who draws the pool, and a `capacity.lane_jump` event on the ring.
/// -> (key, words) for a row that jumped.
fn jump_page(m: &Mode) -> Option<(String, String)> {
    let said: Vec<&str> = m.events.iter().filter(|e| e.0 == "lane_jump").map(|e| e.1.as_str()).collect();
    if said.is_empty() {
        return None;
    }
    let lanes = m.lanes.map_or_else(|| "UNKNOWN".to_owned(), |n| n.to_string());
    Some((format!("capacity-lane-jump/{}@{}", m.family, m.at as i64),
          format!("[capacity lane_jump {}] {}. Lanes move past the lane step cap ({}) in one pass only on the data gap named \
                   here: check that reading (`fleet creds`, the modes ledger row of {}); the family's lanes now {lanes}.",
                  m.family, said.join("; "), modes::LANE_STEP_MAX, modes::stamp(m.at))))
}

fn is_antigravity(family: &str) -> bool {
    family.split('@').next() == Some("antigravity")
}

fn pool_state_key(family: &str, pool: &str) -> String {
    let slug: Vec<&str> = pool.split_whitespace().collect();
    format!("{family}:{}", slug.join("-"))
}

/// Standalone `Mode` for one Antigravity non-primary `PoolView`, carrying only that pool's numbers, timing, and source.
fn pool_view_mode(m: &Mode, view: &modes::PoolView, since: f64, rows: &[modes::Row]) -> Mode {
    Mode {
        pool: view.pool.clone(),
        mode: view.mode.clone(),
        why: view.why.clone(),
        lanes: view.lanes,
        lanes_why: view.lanes_why.clone(),
        used: view.used,
        held: false,
        pending: None,
        since,
        read_pct: view.read_pct,
        events: Vec::new(),
        lead_model: modes::row_of(rows, &view.mode).and_then(|r| r.lead_model.clone()),
        source: Some(view.pool.clone()),
        read_at: view.read_at,
        burn_pct_h: view.burn_pct_h,
        capacity_pct: view.capacity_pct,
        dry_at: view.dry_at,
        dry_known: view.dry_known,
        reset_at: view.reset_at,
        pool_view: Some(view.pool.clone()),
        ..m.clone()
    }
}

/// One non-primary Antigravity pool's tracked state transition for a pass.
struct PoolEdge {
    pool: String,
    key: String,
    since: f64,
    was: Option<String>,
    settled: bool,
    persist: bool,
}

/// One family's recorded result from `record_edges`.
struct Recorded {
    mode: Mode,
    appended: bool,
    was: Option<String>,
    pool_edges: Vec<PoolEdge>,
}

/// Progress on the latest edge. Only failed seats still drawing the pool are owed a retry;
/// a newer edge supersedes the old one, just as it does in chat.
struct Delivery {
    since: f64,
    pending: BTreeSet<String>,
}

/// The pass's held state: the previous reading per family, the unread clock, and what was told and said.
pub struct Pass {
    root: PathBuf,
    tell: Option<crate::agentcost::Tell>,
    prev: Option<BTreeMap<String, Value>>,
    unread: BTreeMap<String, f64>,
    booted: bool,
    told: BTreeMap<String, Delivery>,
    said: BTreeMap<String, Announced>,
    /// A page whose tell failed, by (key, seat) -> (family, words): owed to the next pass, under the same key.
    owed: BTreeMap<(String, String), (String, String)>,
}

impl Pass {
    pub(crate) fn new(root: &Path, tell: Option<crate::agentcost::Tell>) -> Pass {
        Pass { root: root.to_path_buf(), tell, prev: None, unread: BTreeMap::new(), booted: false, told: BTreeMap::new(),
               said: BTreeMap::new(), owed: BTreeMap::new() }
    }

    fn every(_s: &Settings) -> Duration {
        fleetd_infra::time::safe_duration_secs(600.0)
    }

    /// Deliver one mode edge (top-level family when `view` is `None`, else an Antigravity `PoolView`) under `state_key`
    /// to the eligible seats kept by `keep`. Returns the number of delivered rows.
    #[allow(clippy::too_many_arguments)]
    fn deliver_edge(
        &mut self,
        state_key: &str,
        since: f64,
        was: Option<&str>,
        family_mode: &Mode,
        view: Option<&modes::PoolView>,
        keep: impl Fn(&str, &[Known], &Inputs) -> bool,
        now: f64,
        quiet: f64,
        inputs: &mut Inputs,
        inputs_finished: &mut bool,
        room: &Room,
        s: &Settings,
        seats: &mut Option<Vec<Known>>,
        lead_lookup: &mut Option<fleetd_seats::duty::LeadLookup>,
        table: &mut Option<Vec<modes::Row>>,
        emit: &mut dyn FnMut(&str, &str, Value),
    ) -> usize {
        let retry_set = match self.told.get(state_key) {
            Some(t) if since == t.since && !t.pending.is_empty() => Some(t.pending.clone()),
            Some(t) if since <= t.since => return 0,
            _ => None,
        };
        let (mode_word, read_pct) = match view {
            Some(v) => (v.mode.as_str(), v.read_pct),
            None => (family_mode.mode.as_str(), family_mode.read_pct),
        };
        // Quiet and wall holds suppress repeat announcements, not another seat's first delivery.
        let said = self.said.get(state_key).cloned();
        if retry_set.is_none()
            && (hold_unchanged_wall(said.as_ref(), read_pct)
                || (quiet > 0.0 && said.as_ref().is_some_and(|a| a.mode == mode_word && now - a.at < quiet)))
        {
            return 0;
        }
        let known_seats = seats.get_or_insert_with(|| known(&self.root, inputs, room, s, now));
        let lookup = lead_lookup.get_or_insert_with(|| {
            let policy = fleetd_seats::team::Policy::of(|k| s.doc().get(k).cloned());
            fleetd_seats::duty::LeadLookup::with_policy(&self.root, policy)
        });
        let (mut names, leads) = told_of(lookup, known_seats, family_mode, s);
        names.retain(|name| keep(name, known_seats, inputs));
        if let Some(pending) = &retry_set {
            names.retain(|name| pending.contains(*name));
        }
        if !*inputs_finished && names.iter().any(|name| inputs.words.contains_key(*name)) {
            inputs.finish_for_modetell(now);
            *inputs_finished = true;
        }
        let mode_table = table.get_or_insert_with(|| modes::table(s));
        let rendered = match view {
            Some(v) => std::borrow::Cow::Owned(pool_view_mode(family_mode, v, since, mode_table)),
            None => std::borrow::Cow::Borrowed(family_mode),
        };
        let mut pending = BTreeSet::new();
        for name in &names {
            let body = seat_text(&rendered, was, mode_table, inputs, name, leads.contains(name));
            // Read ages, rates and even the lead suffix can change without moving `since`.
            let digest = fleetd_infra::crypto::sha256_hex(body.as_bytes());
            let key = format!("capacity-mode/{state_key}@{}/{name}/{digest}", since as i64);
            let result = match &self.tell {
                Some(tell) => tell(name, &body, &key),
                None => Err("no delivery is bound".to_owned()),
            };
            if let Err(why) = result {
                pending.insert((*name).to_owned());
                emit("capacity.mode.delivery_failed", name, json!({"family": state_key, "since": since, "why": why}));
            }
        }
        let delivered = names.len() - pending.len();
        self.told.insert(state_key.to_owned(), Delivery { since, pending });
        if delivered > 0 {
            self.said.insert(state_key.to_owned(), announced(said.as_ref(), mode_word, read_pct, now));
        }
        delivered
    }

    /// Delivery faults go to the event ring; only recording and derivation faults fail the pass.
    fn pass(&mut self, now: f64, ctx: &mut Ctx) -> Result<(usize, Vec<String>), String> {
        self.pass_with_emit(now, &mut |kind, key, data| ctx.emit(kind, key, data))
    }

    fn pass_with_emit(&mut self, now: f64, emit: &mut dyn FnMut(&str, &str, Value)) -> Result<(usize, Vec<String>), String> {
        let (mut inputs, shared) = Inputs::load_for_modetell(&self.root, now);
        let s = inputs.settings.clone().map_err(|why| format!("settings unread ({why}): no mode judged"))?;
        let room = Room::load_with_shared_opts(&self.root, &inputs.settings, now, shared, self.prev.is_none());
        if self.prev.is_none() {
            self.prev = Some(room.prev.clone().map_err(|why| format!("the modes ledger {why}: nothing recorded"))?);
        }
        let prev = self.prev.as_mut().expect("read above");
        let modes = reading::judge(&inputs, &room, Ok(&*prev), &mut self.unread, &s, now);
        let mut notes = Vec::new();
        let rows = record_edges(&s.path(&self.root, "planner.modes_ledger"), modes, prev, &mut notes);
        if !self.booted {
            for r in &rows {
                if !r.appended {
                    self.told.insert(r.mode.family.clone(), Delivery { since: r.mode.since, pending: BTreeSet::new() });
                }
                for pe in &r.pool_edges {
                    if pe.settled {
                        self.told.insert(pe.key.clone(), Delivery { since: pe.since, pending: BTreeSet::new() });
                    }
                }
            }
            self.booted = true;
        }
        const MODE_NOTICE_QUIET_S: f64 = 3600.0;
        let quiet = MODE_NOTICE_QUIET_S;
        let mut seats: Option<Vec<Known>> = None;
        let mut lead_lookup: Option<fleetd_seats::duty::LeadLookup> = None;
        let mut table: Option<Vec<modes::Row>> = None;
        let mut inputs_finished = false;
        let mut sent = 0;
        let lead_seat = s.text("incidents.lead_seat");
        let mut keeper: Option<Option<String>> = None;
        let mut due = std::mem::take(&mut self.owed);
        for rec in rows.iter().filter(|r| r.appended) {
            let m = &rec.mode;
            for (kind, page) in [("capacity.refill", refill_page(m)), ("capacity.lane_jump", jump_page(m))] {
                let Some((key, words)) = page else { continue };
                let mut to: BTreeSet<String> = match lead_seat.trim() {
                    "" => BTreeSet::new(),
                    seat => BTreeSet::from([seat.to_owned()]),
                };
                // A refill is also the pool's users' and the tokens keeper's news; a jump goes to the users only where no
                // lead seat is named.
                if kind == "capacity.refill" {
                    let k = keeper.get_or_insert_with(|| {
                        fleetd_bones::holder::Holders::read(s.doc(), now).named("layer:tokens").map(str::to_owned)
                    });
                    to.extend(k.clone());
                }
                if kind == "capacity.refill" || to.is_empty() {
                    let known_seats = seats.get_or_insert_with(|| known(&self.root, &inputs, &room, &s, now));
                    let lookup = lead_lookup.get_or_insert_with(|| {
                        let policy = fleetd_seats::team::Policy::of(|k| s.doc().get(k).cloned());
                        fleetd_seats::duty::LeadLookup::with_policy(&self.root, policy)
                    });
                    to.extend(told_of(lookup, known_seats, m, &s).1.into_iter().map(str::to_owned));
                }
                emit(kind, &m.family, json!({"key": key, "to": to.iter().cloned().collect::<Vec<_>>().join(", "), "why": words}));
                // A newer page of one kind and family supersedes the one still owed.
                let same = key.split_once('@').map_or(key.as_str(), |k| k.0);
                due.retain(|owed, _| owed.0.split_once('@').map_or(owed.0.as_str(), |k| k.0) != same);
                due.extend(to.into_iter().map(|name| ((key.clone(), name), (m.family.clone(), words.clone()))));
            }
        }
        for ((key, name), (family, words)) in due {
            let result = match &self.tell {
                Some(tell) => tell(&name, &words, &key),
                None => Err("no delivery is bound".to_owned()),
            };
            match result {
                Ok(()) => sent += 1,
                Err(why) => {
                    emit("capacity.mode.delivery_failed", &name, json!({"family": family, "page": key, "why": why}));
                    self.owed.insert((key, name), (family, words));
                }
            }
        }
        for rec in &rows {
            let m = &rec.mode;
            let agy = is_antigravity(&m.family);
            let other_pool_seats: BTreeSet<&str> = if agy {
                m.by_pool.iter().filter(|(p, _)| **p != m.pool).flat_map(|(_, v)| v.seats.iter().map(String::as_str)).collect()
            } else {
                BTreeSet::new()
            };
            let primary_group = agy.then(|| {
                room.pools.as_deref().unwrap_or_default().iter()
                    .find(|p| p.name == m.pool)
                    .and_then(|p| p.room.get("quota_group").and_then(Value::as_str))
                    .filter(|g| !g.is_empty())
            }).flatten();
            sent += self.deliver_edge(
                &m.family, m.since, rec.was.as_deref(), m, None,
                |name, known_seats, inp| {
                    if !agy {
                        return true;
                    }
                    if other_pool_seats.contains(name) {
                        return false;
                    }
                    if let Some(pg) = primary_group {
                        let fam = known_seats.iter().find(|k| k.name == name).and_then(|k| k.family.as_deref());
                        let rec_val = inp.register.as_ref().ok().and_then(|r| r.get(name)).and_then(|seat| seat.record.as_ref());
                        if reading::antigravity_group_of(rec_val, fam, &s).is_some_and(|sg| !sg.eq_ignore_ascii_case(pg)) {
                            return false;
                        }
                    }
                    true
                },
                now, quiet, &mut inputs, &mut inputs_finished, &room, &s, &mut seats, &mut lead_lookup, &mut table, emit,
            );
            for pe in &rec.pool_edges {
                let Some(view) = m.by_pool.get(&pe.pool) else { continue };
                let pool_seats: BTreeSet<&str> = view.seats.iter().map(String::as_str).collect();
                sent += self.deliver_edge(
                    &pe.key, pe.since, pe.was.as_deref(), m, Some(view),
                    |name, _, _| pool_seats.contains(name),
                    now, quiet, &mut inputs, &mut inputs_finished, &room, &s, &mut seats, &mut lead_lookup, &mut table, emit,
                );
            }
        }
        Ok((sent, notes))
    }
}

/// The pass's recording half: every family's judged row against `prev` (the rows the pass holds), each edge appended to
/// the ledger at `path` and held as the family's last row; a held row writes nothing unless a non-primary Antigravity
/// pool moved.
fn record_edges(path: &Path, modes: BTreeMap<String, Mode>, prev: &mut BTreeMap<String, Value>, notes: &mut Vec<String>) -> Vec<Recorded> {
    let mut rows = Vec::new();
    for (family, m) in modes {
        let last = prev.get(&family).cloned().unwrap_or(Value::Null);
        let mut pool_edges = Vec::new();
        if is_antigravity(&family) && !m.by_pool.is_empty() {
            for (pool_name, view) in &m.by_pool {
                if *pool_name == m.pool {
                    continue;
                }
                let prev_pool = last.get("by_pool").and_then(|bp| bp.get(pool_name));
                let prev_mode = prev_pool.and_then(|v| v["mode"].as_str());
                let prev_since = prev_pool.and_then(|v| v["since"].as_f64());
                let (since, was, settled, persist) = if prev_mode == Some(view.mode.as_str()) {
                    let s = prev_since.or_else(|| last["at"].as_f64()).or_else(|| last["since"].as_f64()).unwrap_or(m.at);
                    (s, None, true, false)
                } else {
                    let legacy_upgrade = !last.is_null() && prev_mode.is_none();
                    (m.at, prev_mode.map(str::to_owned), legacy_upgrade, true)
                };
                pool_edges.push(PoolEdge { pool: pool_name.clone(), key: pool_state_key(&family, pool_name), since, was, settled, persist });
            }
        }
        let any_pool_persist = pool_edges.iter().any(|e| e.persist);
        // The dwell's clock is the ledger's: a held row is written when the mode it waits on starts, changes or ends, so a
        // restart and every reader of the ledger count the same dwell. Otherwise a held row writes nothing.
        let pending = json!(m.pending) != last["pending_mode"];
        // A refill is recorded on a held row too: unrecorded, every held pass would see it again.
        let top_held = m.held && !pending && !m.events.iter().any(|e| e.0 == "windfall");
        if top_held && !any_pool_persist {
            rows.push(Recorded { mode: m, appended: false, was: None, pool_edges });
            continue;
        }
        let kinds: Vec<String> = m.events.iter().map(|e| e.0.clone()).collect::<BTreeSet<_>>().into_iter().collect();
        let moved = last["mode"].as_str() != Some(m.mode.as_str());
        let saved = last["applied"].as_object().cloned().unwrap_or_default();
        // A lane step is a decision too: its count and clock are the next pass's step base.
        let top_changed = !top_held && (moved || pending || last["kinds"] != json!(kinds) || m.applied != saved || last["lanes"] != json!(m.lanes)
            || last["lanes_asking"] != json!(m.lanes_asking)
            || m.loop_test.as_ref().map_or(!last["loop_test"].is_null(), |t| t.news(&last["loop_test"])));
        let was = moved.then(|| last["mode"].as_str().map(str::to_owned)).flatten();
        let hold_room = if m.mode == "UNKNOWN" {
            None
        } else if moved {
            m.reading
        } else {
            modes::edge_hold_room(&last).or(m.reading)
        };
        let mut row = ledger_row(&m, &kinds, hold_room, was.as_deref());
        if let Some(bp) = row.get_mut("by_pool").and_then(Value::as_object_mut) {
            for pe in &pool_edges {
                if let Some(obj) = bp.get_mut(&pe.pool).and_then(Value::as_object_mut) {
                    obj.insert("since".into(), json!(pe.since));
                    if let Some(w) = &pe.was {
                        obj.insert("was".into(), json!(w));
                    }
                }
            }
        }
        let mut edge = false;
        if top_changed || any_pool_persist {
            match append(path, &row) {
                Ok(()) => edge = true,
                Err(e) => notes.push(format!("the modes ledger {} did not take {family}'s row ({e})", path.display())),
            }
        }
        prev.insert(family, row);
        rows.push(Recorded { mode: m, appended: edge && top_changed, was, pool_edges });
    }
    rows
}

#[cfg(test)]
fn record(path: &Path, modes: BTreeMap<String, Mode>, prev: &mut BTreeMap<String, Value>, notes: &mut Vec<String>)
          -> Vec<(Mode, bool, Option<String>)> {
    record_edges(path, modes, prev, notes).into_iter().map(|r| (r.mode, r.appended, r.was)).collect()
}

/// One ledger row appended; its error is the pass's to say, never swallowed.
fn append(path: &Path, row: &Value) -> std::io::Result<()> {
    use std::io::Write;
    let mut line = fleetd_infra::json::encode(row).map_err(|e| std::io::Error::other(e.to_string()))?;
    line.push(b'\n');
    path.parent().map_or(Ok(()), fleetd_infra::fs::create_private_dirs)?;
    let mut opts = std::fs::OpenOptions::new();
    opts.create(true).append(true);
    let mut f = fleetd_infra::fs::open_no_follow(path, &mut opts, true)?;
    if !f.metadata()?.is_file() {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "not a regular file",
        ));
    }
    f.write_all(&line)
}

impl Body for Pass {
    fn run(&mut self, ctx: &mut Ctx) -> Outcome {
        ctx.wake_in(Pass::every(&Settings::empty()));
        let now = ctx.now.duration_since(std::time::UNIX_EPOCH).map_or(0.0, |d| d.as_secs_f64());
        match self.pass(now, ctx) {
            Err(why) => Outcome::Failed(why),
            Ok((_, notes)) if !notes.is_empty() => Outcome::Failed(notes.join("; ")),
            Ok((0, _)) => Outcome::Unchanged,
            Ok(_) => Outcome::Changed,
        }
    }
}

#[cfg(test)]
#[path = "replay_tests.rs"]
mod replay_tests;

#[cfg(test)]
mod audit16_tests {
    use super::*;

    #[test]
    fn audit16_append_refuses_symlink() {
        let dir = std::env::temp_dir().join(format!("g5modetell-sym-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let victim = dir.join("victim.txt");
        std::fs::write(&victim, "keep\n").unwrap();
        let link = dir.join("modes.jsonl");
        std::os::unix::fs::symlink(&victim, &link).unwrap();

        let res = append(&link, &serde_json::json!({"mode": "HOT"}));
        let after = std::fs::read_to_string(&victim).unwrap();
        let _ = std::fs::remove_dir_all(&dir);

        assert!(res.is_err(), "modetell::append must refuse symlink");
        assert_eq!(after, "keep\n", "modetell::append must never append through symlink");
    }

    #[test]
    fn wave3_pass_every_bounds_extreme_interval() {
        let mut doc = Map::new();
        doc.insert("lane_plan.pass_s".to_owned(), json!(1e30));
        let s = Settings::from_doc(doc);
        let d = Pass::every(&s);
        assert!(d >= Duration::from_secs(60));
        assert!(d <= Duration::from_secs(86_400 * 365));
    }

    fn seat(name: &str, family: &str, project: &str, role: Option<&str>, registered_only: bool) -> Known {
        let mut record = Map::new();
        record.insert("seat".into(), serde_json::Value::String(name.to_owned()));
        record.insert("project".into(), serde_json::Value::String(project.to_owned()));
        if let Some(r) = role {
            record.insert("role".into(), serde_json::Value::String(r.to_owned()));
        }
        Known { name: name.to_owned(), family: Some(family.to_owned()), project: Some(project.to_owned()),
                record: Some(record), registered_only }
    }

    /// A Claude-only lead of a project that also has a Gemini seat does not hear an antigravity wall.
    /// The Gemini seat does, and so does the Gemini lead whose memo is stale.
    #[test]
    fn a_claude_lead_is_not_told_an_antigravity_wall() {
        let seats = vec![
            seat("example-claude", "claude", "example", Some("lead"), false),
            seat("example-gemini", "gemini", "example", None, false),
            seat("example-gemini-lead", "gemini", "example", Some("lead"), true),
            seat("idle-gemini", "gemini", "example", None, true),
        ];
        let spends = |k: &Known| k.family.as_deref() == Some("gemini");
        let (names, leads) = told_names(std::path::Path::new("/nonexistent"), &seats, spends);
        assert!(!names.contains("example-claude"), "a seat that cannot draw the pool is not told");
        assert!(names.contains("example-gemini"));
        assert!(names.contains("example-gemini-lead"), "the pool's own lead is told even with no fresh memo");
        assert!(leads.contains("example-gemini-lead"));
        assert!(!leads.contains("example-claude"));
        assert!(!names.contains("idle-gemini"), "a non-lead with no fresh memo is not told");
    }

    /// WALLED told at 0% is not said again while the read stays 0%, including a SIP in between.
    /// A read that leaves 0% is said, and the next wall at 0% is said once.
    #[test]
    fn a_walled_at_zero_is_not_said_again_while_zero_stays() {
        let mut said = Some(announced(None, "WALLED", Some(0.0), 1.0));
        assert!(said.as_ref().unwrap().walled_at_zero);
        assert!(hold_unchanged_wall(said.as_ref(), Some(0.0)), "the flap back to WALLED at 0% is held");
        // The pass does not record an edge it holds, so the latch stays on the WALLED tell.
        assert!(hold_unchanged_wall(said.as_ref(), Some(0.0)), "SIP at the same 0% is held too");
        assert!(!hold_unchanged_wall(said.as_ref(), Some(5.0)), "a read that leaves 0% is told");
        said = Some(announced(said.as_ref(), "SIP", Some(5.0), 2.0));
        assert!(!said.as_ref().unwrap().walled_at_zero);
        assert!(!hold_unchanged_wall(said.as_ref(), Some(0.0)), "the next wall at 0% is told once");
        said = Some(announced(said.as_ref(), "WALLED", Some(0.0), 3.0));
        assert!(hold_unchanged_wall(said.as_ref(), Some(0.0)));
    }
}

#[cfg(test)]
mod perf_16001_tests {
    use super::*;
    use std::sync::{mpsc, Arc, Mutex};
    use std::time::Instant;

    fn rchar() -> u64 {
        std::fs::read_to_string("/proc/thread-self/io").expect("io").lines().find_map(|l| l.strip_prefix("rchar:")?.trim().parse::<u64>().ok()).expect("rchar")
    }
    fn put_json(path: &Path, val: &Value) {
        if let Some(p) = path.parent() { std::fs::create_dir_all(p).unwrap(); }
        std::fs::write(path, fleetd_infra::json::encode(val).unwrap()).unwrap();
    }
    fn put_jsonl(path: &Path, rows: &[Value]) {
        if let Some(p) = path.parent() { std::fs::create_dir_all(p).unwrap(); }
        let out: Vec<u8> = rows.iter().flat_map(|r| fleetd_infra::json::encode(r).unwrap().into_iter().chain(Some(b'\n'))).collect();
        std::fs::write(path, out).unwrap();
    }
    fn pace_doc(now: f64, state: &str, left: f64) -> Value {
        json!({"v": 5, "ts": now, "fresh_until": now + 3600.0, "families": {}, "pools": [{"name": "claude max pool", "family": "anthropic", "scope": "shared", "state": state, "quota_known": true, "remaining_pct": left, "capacity_pct": 400.0, "actual_pct_per_h": 1.0, "ts": now, "next_reset_at": now + 72.0 * 3600.0, "reset_walk": {"known": true, "dry_at": (state == "SPENT").then_some(now), "through": now + 72.0 * 3600.0, "break_even_pct_per_h": if state == "SPENT" { 0.0 } else { 2.0 }}}]})
    }
    fn build_estate(root: &Path, now: f64) -> Value {
        let (seats, rest) = (root.join("fleetd-front/seats"), root.join(".state/seat-rest"));
        for s in ["work-claude", "lead-claude"] { put_json(&seats.join(format!("{s}.json")), &json!({"v": 2, "seat": s, "family": "claude", "project": "proj-alpha", "role": "worker"})); }
        let fams = ["codex", "gemini-agy", "deepseek"];
        for i in 0..248 {
            let (name, fam) = (format!("seat-{i:03}"), fams[i % 3]);
            put_json(&seats.join(format!("{name}.json")), &json!({"v": 2, "seat": name, "family": fam, "project": format!("proj-{}", i % 10), "role": "worker"}));
            if i < 100 { put_json(&rest.join(format!("{name}.json")), &json!({"v": 1, "seat": name, "by": "owner", "because": "done", "at": now - 7200.0, "until": now - 3600.0, "ended": {"at": now - 3600.0, "by": "owner"}})); }
        }
        let proj = root.join("repos/proj-alpha");
        std::fs::create_dir_all(&proj).unwrap();
        let (mut projs, mut auth) = (Map::new(), Map::new());
        projs.insert("proj-alpha".into(), json!({"name": "proj-alpha", "path": proj.to_string_lossy()}));
        auth.insert("proj-alpha".into(), json!({"path": proj.to_string_lossy(), "team": {"v": 1, "members": [{"seat": "lead-claude", "family": "claude", "role": "lead"}, {"seat": "work-claude", "family": "claude", "role": "builder"}]}}));
        for i in 0..20 {
            let (k, p) = (format!("proj-{i}"), root.join(format!("repos/proj-{i}")));
            projs.insert(k.clone(), json!({"name": k, "path": p.to_string_lossy(), "pad": "r".repeat(2500)}));
            auth.insert(k, json!({"path": p.to_string_lossy(), "pad": "a".repeat(4000)}));
        }
        put_json(&root.join("registry.json"), &json!({"projects": projs}));
        put_json(&root.join("registry-authored.json"), &json!({"projects": auth}));
        let mut cfg = json!({"capacity.provider_families": ["anthropic=claude", "codex=codex", "gemini-agy=antigravity"], "subagent_cap.by_family": ["work-claude=4"], "stopguard.slots_memo_s": 1800, "capacity.api_credit_budgets": ["fleet-astra-demowb=200/cycle@15,reserve=8"], "planner.usage_record": root.join(".cache/fleet/usage-reader.json").display().to_string(), "_padding": "s".repeat(168_000)});
        put_json(&root.join("settings.json"), &cfg);
        let pad = "x".repeat(1500);
        put_jsonl(&root.join("settings-changes.jsonl"), &(0..600).map(|i| json!({"ts": "2026-12-20T00:00:00Z", "key": format!("other.{i}"), "pad": &pad})).collect::<Vec<_>>());
        let mut cm: Vec<Value> = (0..500).map(|i| json!({"family": format!("other{}", i % 4), "mode": "MIDDLE", "since": now - 7200.0, "at": now - 7200.0, "pad": &pad})).collect();
        cm.push(json!({"family": "claude", "pool": "claude max pool", "mode": "MIDDLE", "since": now - 3600.0, "at": now - 3600.0, "auto": true, "lanes": 1, "lanes_since": now - 3600.0, "read_pct": 160.0, "hold_room": 160.0, "kinds": []}));
        put_jsonl(&root.join(".state/capacity-modes.jsonl"), &cm);
        put_jsonl(&root.join(".state/lane-capacity.jsonl"), &(0..300).map(|i| json!({"at": now - 3600.0 + i as f64 * 5.0, "seats": [["work-claude", "proj-alpha", "claude", 1, 0]], "pad": &pad})).collect::<Vec<_>>());
        put_jsonl(&fleetd_infra::ledger_resume::daily_path_for_day(&root.join("proxy-usage.jsonl"), fleetd_infra::ledger_resume::utc_day(now)), &(0..300).map(|i| json!({"v": 1, "kind": "request", "ts": now - 3600.0 + i as f64, "at": now - 3600.0 + i as f64, "seat": "other-seat", "model": "m", "pad": &pad})).collect::<Vec<_>>());
        put_json(&root.join(".state/stopguard-slots-work-claude.json"), &json!({"v": 1, "at": now - 10.0, "seat": "work-claude", "family": "claude", "project": "proj-alpha", "free": 3, "running": 1, "effective": 4}));
        put_json(&root.join(".state/even-pace.json"), &pace_doc(now - 30.0, "AHEAD", 160.0));
        cfg["_padding"] = json!("s".repeat(168_001));
        cfg
    }
    struct Probe { pass: Pass, tx: mpsc::Sender<(Outcome, u64, f64)>, shift: Arc<Mutex<Option<Duration>>> }
    impl Body for Probe {
        fn run(&mut self, ctx: &mut Ctx) -> Outcome {
            let _g = self.shift.lock().unwrap().map(fleetd_infra::time::advance_test_clock);
            let (b0, t0) = (rchar(), Instant::now());
            let out = self.pass.run(ctx);
            let _ = self.tx.send((out.clone(), rchar().saturating_sub(b0), t0.elapsed().as_secs_f64() * 1000.0));
            out
        }
    }
    type PassRx = mpsc::Receiver<(Outcome, u64, f64)>; type Delivered = Arc<Mutex<Vec<(String, String, String)>>>;
    fn mount_probe(root: &Path, shift: Arc<Mutex<Option<Duration>>>) -> (fleetd_bones::Bones, PassRx, Delivered) {
        let del: Delivered = Arc::new(Mutex::new(Vec::new()));
        let (sink, (tx, rx)) = (Arc::clone(&del), mpsc::channel());
        let tell: crate::agentcost::Tell = Arc::new(move |s, t, k| { sink.lock().unwrap().push((s.to_owned(), t.to_owned(), k.to_owned())); Ok(()) });
        let bones = fleetd_bones::Bones::start_in(root, &|_| None).unwrap();
        bones.mount(PASS_ID, fleetd_bones::clock::Mount { inputs: vec![], due_in: None, at_start: true, doc: "16001".into(), body: Box::new(Probe { pass: Pass::new(root, Some(tell)), tx, shift }) }).unwrap();
        (bones, rx, del)
    }
    #[test]
    fn lane_plan_pass_reads_only_growth_and_matches_fresh_pass() {
        let now = fleetd_infra::time::UtcTimestamp::now().unwrap().as_unix_f64();
        let root = std::env::temp_dir().join(format!("g5-modetell-16001-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let next_cfg = build_estate(&root, now);
        let shift = Arc::new(Mutex::new(None));
        let (bones, rx, delivered) = mount_probe(&root, Arc::clone(&shift));
        let recv = || rx.recv_timeout(Duration::from_secs(30)).unwrap();
        let (o1, p1_b, p1_ms) = recv();
        assert!(matches!(o1, Outcome::Unchanged | Outcome::Changed), "{o1:?}");
        put_json(&root.join("settings.json"), &next_cfg);
        bones.ask(PASS_ID).unwrap();
        let (o2, p2_b, p2_ms) = recv();
        assert_eq!(o2, Outcome::Unchanged);
        let ledger_before_edge = std::fs::read(root.join(".state/capacity-modes.jsonl")).unwrap();
        delivered.lock().unwrap().clear();
        put_json(&root.join("settings.json"), &next_cfg);
        put_json(&root.join(".state/even-pace.json"), &pace_doc(now, "SPENT", 0.0));
        bones.ask(PASS_ID).unwrap();
        let (o3, p3_b, p3_ms) = recv();
        assert_eq!(o3, Outcome::Changed);
        let got_edges = delivered.lock().unwrap().clone();
        let got_ledger = std::fs::read_to_string(root.join(".state/capacity-modes.jsonl")).unwrap();
        assert_eq!(got_edges.iter().map(|(s, _, _)| s.as_str()).collect::<BTreeSet<_>>(), BTreeSet::from(["lead-claude", "work-claude"]));
        *shift.lock().unwrap() = Some(Duration::from_secs(10));
        bones.ask(PASS_ID).unwrap();
        assert_eq!(recv().0, Outcome::Unchanged);
        let (mut sb, mut sm) = (0u64, 0.0f64);
        for _ in 0..6 { bones.ask(PASS_ID).unwrap(); let (o, b, m) = recv(); assert_eq!(o, Outcome::Unchanged); sb += b; sm += m; }
        put_jsonl(&root.join(".state/lane-capacity.jsonl"), &[json!({"at": now - 60.0, "seats": [["work-claude", "proj-alpha", "claude", 2, 0]]})]);
        bones.ask(PASS_ID).unwrap();
        assert_eq!(recv().0, Outcome::Unchanged);
        bones.stop();
        let (settled_b, settled_ms) = (sb / 6, sm / 6.0);
        eprintln!("MEASURED 16001: p1_boot={p1_b}B/{p1_ms:.1}ms p2_racy_unchanged={p2_b}B/{p2_ms:.1}ms p3_racy_edge={p3_b}B/{p3_ms:.1}ms settled_avg={settled_b}B/{settled_ms:.1}ms");
        let fresh = std::env::temp_dir().join(format!("g5-modetell-16001-fresh-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&fresh);
        let next_cfg2 = build_estate(&fresh, now);
        std::fs::write(fresh.join(".state/capacity-modes.jsonl"), &ledger_before_edge).unwrap();
        put_json(&fresh.join("settings.json"), &next_cfg2);
        put_json(&fresh.join(".state/even-pace.json"), &pace_doc(now, "SPENT", 0.0));
        let (fbones, frx, fdel) = mount_probe(&fresh, Arc::new(Mutex::new(None)));
        assert_eq!(frx.recv_timeout(Duration::from_secs(30)).unwrap().0, Outcome::Changed);
        fbones.stop();
        let fresh_edges = fdel.lock().unwrap().clone();
        assert_eq!(got_edges.len(), fresh_edges.len());
        let norm = |s: &str| {
            let s = s.find(" since ").zip(s.find(": pool ")).map_or_else(|| s.to_owned(), |(a, b)| format!("{} since <T>{}", &s[..a], &s[b..]));
            s.find(", read ").zip(s.find(" ago.")).map_or(s.clone(), |(a, b)| format!("{}, read <A>{}", &s[..a], &s[b..]))
        };
        for ((s1, t1, _), (s2, t2, _)) in got_edges.iter().zip(fresh_edges.iter()) { assert_eq!((s1, norm(t1)), (s2, norm(t2))); }
        let strip = |raw: &str| {
            let mut v: Value = fleetd_infra::json::decode(raw.lines().last().unwrap().as_bytes()).unwrap();
            for k in ["at", "since", "lanes_since"] { v.as_object_mut().unwrap().remove(k); }
            if let Some(o) = v.get_mut("state").and_then(Value::as_object_mut) { o.remove("at"); }
            for o in v.get_mut("states").and_then(Value::as_object_mut).into_iter().flatten().filter_map(|(_, x)| x.as_object_mut()) { o.remove("at"); }
            for o in v.get_mut("main_pace").and_then(Value::as_array_mut).into_iter().flatten().filter_map(Value::as_object_mut) { o.remove("even_used_pct"); }
            v
        };
        assert_eq!(strip(&got_ledger), strip(&std::fs::read_to_string(fresh.join(".state/capacity-modes.jsonl")).unwrap()));
        assert!(p2_b < 2_000_000 && p3_b < 4_000_000 && settled_b < 50_000, "p2={p2_b} p3={p3_b} settled={settled_b}");
        for d in [&root, &fresh] { let _ = std::fs::remove_dir_all(d); }
    }
}

#[cfg(test)]
mod agy_pool_tests {
    use super::*;
    use std::sync::{Arc, Mutex};

    const T0: f64 = 1_798_588_800.0;
    type Log = Arc<Mutex<Vec<(String, String, String)>>>;

    struct Rig { root: PathBuf, now: f64, pass: Pass, log: Log }
    impl Drop for Rig { fn drop(&mut self) { let _ = std::fs::remove_dir_all(&self.root); } }
    impl Rig {
        fn new(tag: &str, seats: &[(&str, &str, Option<&str>)], ledger: &[Value]) -> Self {
            let root = std::env::temp_dir().join(format!("g5-modetell-17904-{tag}-{}", std::process::id()));
            let _ = std::fs::remove_dir_all(&root);
            std::fs::create_dir_all(&root).unwrap();
            put(&root.join("settings.json"), &json!({
                "capacity.provider_families": ["gemini-agy=antigravity", "anthropic=claude"],
                "stopguard.slots_memo_s": 1800,
                "planner.usage_record": root.join(".cache/fleet/usage-reader.json").display().to_string(),
                "capacity.local_meter_path": root.join("no-local-engine-meter.json").display().to_string(),
            }));
            for row in ledger { append(&root.join(".state/capacity-modes.jsonl"), row).unwrap(); }
            let mut rig = Self { root, now: T0, pass: Pass::new(Path::new(""), None), log: Arc::new(Mutex::new(Vec::new())) };
            rig.reboot();
            rig.write_seats(seats);
            rig
        }
        fn reboot(&mut self) {
            let sink = Arc::clone(&self.log);
            let tell: crate::agentcost::Tell = Arc::new(move |s, t, k| { sink.lock().unwrap().push((s.to_owned(), t.to_owned(), k.to_owned())); Ok(()) });
            self.pass = Pass::new(&self.root, Some(tell));
        }
        fn write_seats(&self, seats: &[(&str, &str, Option<&str>)]) {
            for (name, fam, model) in seats {
                let mut rec = json!({"v": 2, "seat": name, "family": fam, "project": "fleet", "role": if *fam == "claude" { "lead" } else { "worker" }});
                if let Some(m) = model { rec["model"] = json!(m); }
                put(&self.root.join(format!("seats/{name}.json")), &rec);
                put(&self.root.join(format!(".state/stopguard-slots-{name}.json")),
                    &json!({"v": 1, "at": self.now - 10.0, "seat": name, "family": fam, "project": "fleet", "free": 2, "running": 1, "effective": 3}));
            }
        }
        fn step(&mut self, dt: f64, seats: &[(&str, &str, Option<&str>)], pools: Value) -> Vec<(String, String, String)> {
            self.now += dt;
            self.write_seats(seats);
            put(&self.root.join(".state/even-pace.json"), &json!({"v": 5, "ts": self.now - 10.0, "fresh_until": self.now + 3600.0, "families": {}, "pools": pools}));
            self.pass.pass_with_emit(self.now, &mut |_, _, _| {}).expect("pass");
            std::mem::take(&mut *self.log.lock().unwrap())
        }
    }

    fn put(path: &Path, val: &Value) {
        if let Some(p) = path.parent() { std::fs::create_dir_all(p).unwrap(); }
        std::fs::write(path, fleetd_infra::json::encode(val).unwrap()).unwrap();
    }
    fn agy_pool(name: &str, group: &str, scope: &str, now: f64, left: f64, burn: f64, dry_h: Option<f64>, reset_h: f64) -> Value {
        let reset_at = now + reset_h * 3600.0;
        json!({"name": name, "family": "antigravity", "provider": "antigravity", "scope": scope, "quota_group": group,
               "state": if left <= 0.0 { "SPENT" } else { "BEHIND" }, "quota_known": true, "takeability_known": true,
               "remaining_pct": left, "capacity_pct": 100.0, "actual_pct_per_h": burn, "ts": now - 20.0, "next_reset_at": reset_at,
               "reset_walk": {"known": true, "dry_at": dry_h.map(|h| now + h * 3600.0), "through": reset_at, "break_even_pct_per_h": left / reset_h.max(1.0)}})
    }
    fn unread_pool(name: &str, group: &str, scope: &str, now: f64) -> Value {
        json!({"name": name, "family": "antigravity", "provider": "antigravity", "scope": scope, "quota_group": group,
               "state": "UNKNOWN", "quota_known": false, "takeability_known": false, "remaining_pct": 0.0,
               "capacity_pct": 100.0, "actual_pct_per_h": null, "ts": now - 20.0, "next_reset_at": null, "why": "meter unread"})
    }
    fn settled_loop_test() -> Value {
        json!({"verdict": "unknown", "holds": true, "noted": []})
    }
    fn settled_ledger(by_pool: Option<Value>) -> Value {
        let mut row = json!({"family": "antigravity", "pool": "gemini models pool", "mode": "MIDDLE", "since": T0 - 3600.0, "at": T0 - 3600.0,
                             "auto": true, "lanes": 1, "lanes_since": T0 - 3600.0, "read_pct": 72.0, "hold_room": 72.0, "kinds": [],
                             "loop_test": settled_loop_test()});
        if let Some(bp) = by_pool { row["by_pool"] = bp; }
        row
    }
    fn both_middle_bp() -> Value {
        json!({"gemini models pool": {"pool": "gemini models pool", "mode": "MIDDLE", "since": T0 - 3600.0},
               "claude and gpt models pool": {"pool": "claude and gpt models pool", "mode": "MIDDLE", "since": T0 - 3600.0}})
    }

    #[test]
    fn antigravity_two_pools_notify_only_own_pool_and_never_duplicate() {
        let seats = [("fleet-demopc", "gemini-agy", Some("gemini-4-neon-high")), ("demobb-opus", "gemini-agy", Some("claude-opus-5-5-medium")), ("lead-claude", "claude", None)];
        let claude = |now| json!({"name": "claude max pool", "family": "anthropic", "scope": "shared", "state": "AHEAD", "quota_known": true,
                                  "remaining_pct": 160.0, "capacity_pct": 400.0, "actual_pct_per_h": 1.0, "ts": now - 20.0, "next_reset_at": now + 72.0 * 3600.0,
                                  "reset_walk": {"known": true, "dry_at": null, "through": now + 72.0 * 3600.0, "break_even_pct_per_h": 2.0}});
        let mut r = Rig::new("two-pools", &seats, &[
            json!({"family": "claude", "pool": "claude max pool", "mode": "MIDDLE", "since": T0 - 3600.0, "at": T0 - 3600.0, "auto": true, "lanes": 1, "lanes_since": T0 - 3600.0, "read_pct": 160.0, "hold_room": 160.0, "kinds": [], "loop_test": settled_loop_test()}),
            settled_ledger(Some(both_middle_bp())),
        ]);
        assert!(r.step(0.0, &seats, json!([agy_pool("gemini models pool", "gemini models", "shared", T0, 72.0, 0.4, None, 140.0),
            agy_pool("claude and gpt models pool", "claude and gpt models", "detail", T0, 80.0, 0.5, None, 102.0), claude(T0)])).is_empty());
        // Flip ONLY claude-and-gpt MIDDLE -> SIP: only demobb-opus hears its pool's numbers.
        let m1 = r.step(600.0, &seats, json!([agy_pool("gemini models pool", "gemini models", "shared", r.now + 600.0, 72.0, 0.4, None, 140.0),
            agy_pool("claude and gpt models pool", "claude and gpt models", "detail", r.now + 600.0, 21.0, 6.5, Some(3.23), 102.0), claude(r.now + 600.0)]));
        assert_eq!(m1.len(), 1, "{m1:?}");
        assert_eq!(m1[0].0, "demobb-opus");
        assert!(m1[0].1.contains("claude and gpt models pool") && m1[0].1.contains("MIDDLE -> SIP") && m1[0].1.contains("21% left")
                && m1[0].1.contains("dry in ") && !m1[0].1.contains("gemini models pool"), "{}", m1[0].1);
        // Same mode next pass -> silence.
        assert!(r.step(600.0, &seats, json!([agy_pool("gemini models pool", "gemini models", "shared", r.now + 600.0, 71.0, 0.4, None, 139.8),
            agy_pool("claude and gpt models pool", "claude and gpt models", "detail", r.now + 600.0, 20.0, 6.5, Some(3.0), 101.8), claude(r.now + 600.0)])).is_empty());
        // Flip ONLY claude-and-gpt SIP -> EMPTY.
        let m2 = r.step(600.0, &seats, json!([agy_pool("gemini models pool", "gemini models", "shared", r.now + 600.0, 71.0, 0.4, None, 139.6),
            agy_pool("claude and gpt models pool", "claude and gpt models", "detail", r.now + 600.0, 0.0, 0.0, None, 101.6), claude(r.now + 600.0)]));
        assert_eq!((m2.len(), m2[0].0.as_str()), (1, "demobb-opus"), "{m2:?}");
        assert!(m2[0].1.contains("SIP -> EMPTY") && m2[0].1.contains("0% left") && !m2[0].1.contains("lasts to its reset"), "{}", m2[0].1);
        // Flip ONLY gemini MIDDLE -> SIP: only fleet-demopc gets ONE row.
        let m3 = r.step(600.0, &seats, json!([agy_pool("gemini models pool", "gemini models", "shared", r.now + 600.0, 30.0, 5.0, Some(6.0), 139.4),
            agy_pool("claude and gpt models pool", "claude and gpt models", "detail", r.now + 600.0, 0.0, 0.0, None, 101.4), claude(r.now + 600.0)]));
        assert_eq!((m3.len(), m3[0].0.as_str()), (1, "fleet-demopc"), "{m3:?}");
        assert!(m3[0].1.starts_with("[capacity mode antigravity] MIDDLE -> SIP") && m3[0].1.contains("30% left"), "{}", m3[0].1);
        // Flip ONLY claude-and-gpt EMPTY -> MIDDLE (refill).
        let m4 = r.step(600.0, &seats, json!([agy_pool("gemini models pool", "gemini models", "shared", r.now + 600.0, 29.0, 5.0, Some(5.8), 139.2),
            agy_pool("claude and gpt models pool", "claude and gpt models", "detail", r.now + 600.0, 100.0, 0.0, None, 168.0), claude(r.now + 600.0)]));
        assert_eq!((m4.len(), m4[0].0.as_str()), (1, "demobb-opus"), "{m4:?}");
        assert!(m4[0].1.contains("EMPTY -> MIDDLE") && m4[0].1.contains("100% left") && m4[0].1.contains("lasts to its reset in 168h00m"), "{}", m4[0].1);
    }

    #[test]
    fn antigravity_unread_unknown_model_and_legacy_reload() {
        let seats = [("fleet-demopc", "gemini-agy", Some("gemini-4-neon-high")), ("demobb-opus", "gemini-agy", Some("claude-opus-5-5-medium")), ("agy-mystery", "gemini-agy", Some("unclassified-x"))];
        // 1. Unread pool prints UNKNOWN, never 0%; unknown-model seat gets no wrong-pool spam, falls back safely on primary.
        let mut r = Rig::new("unread-unk", &seats, &[settled_ledger(Some(both_middle_bp()))]);
        assert!(r.step(0.0, &seats, json!([agy_pool("gemini models pool", "gemini models", "shared", T0, 72.0, 0.6, None, 140.0),
            agy_pool("claude and gpt models pool", "claude and gpt models", "detail", T0, 80.0, 0.5, None, 102.0)])).is_empty());
        let u = r.step(600.0, &seats, json!([agy_pool("gemini models pool", "gemini models", "shared", r.now + 600.0, 72.0, 0.6, None, 139.8),
            unread_pool("claude and gpt models pool", "claude and gpt models", "detail", r.now + 600.0)]));
        assert_eq!((u.len(), u[0].0.as_str()), (1, "demobb-opus"), "{u:?}");
        assert!(u[0].1.contains("MIDDLE -> UNKNOWN") && u[0].1.contains("UNKNOWN left") && !u[0].1.contains("0% left"), "{}", u[0].1);
        let g = r.step(600.0, &seats, json!([agy_pool("gemini models pool", "gemini models", "shared", r.now + 600.0, 30.0, 5.0, Some(6.0), 139.6),
            unread_pool("claude and gpt models pool", "claude and gpt models", "detail", r.now + 600.0)]));
        assert_eq!(g.iter().map(|m| m.0.as_str()).collect::<BTreeSet<_>>(), BTreeSet::from(["agy-mystery", "fleet-demopc"]), "{g:?}");
        // 2. Legacy ledger without `by_pool` and legacy `by_pool` without `since`: zero spam on boot/restart, notifies on real flip.
        let s2 = &seats[..2];
        let mut r_a = Rig::new("legacy-a", s2, &[settled_ledger(None)]);
        assert!(r_a.step(0.0, s2, json!([agy_pool("gemini models pool", "gemini models", "shared", T0, 72.0, 0.4, None, 140.0),
            agy_pool("claude and gpt models pool", "claude and gpt models", "detail", T0, 0.0, 0.0, None, 102.0)])).is_empty());
        r_a.reboot();
        assert!(r_a.step(600.0, s2, json!([agy_pool("gemini models pool", "gemini models", "shared", r_a.now + 600.0, 71.0, 0.4, None, 139.8),
            agy_pool("claude and gpt models pool", "claude and gpt models", "detail", r_a.now + 600.0, 0.0, 0.0, None, 101.8)])).is_empty());
        let flip = r_a.step(600.0, s2, json!([agy_pool("gemini models pool", "gemini models", "shared", r_a.now + 600.0, 71.0, 0.4, None, 139.6),
            agy_pool("claude and gpt models pool", "claude and gpt models", "detail", r_a.now + 600.0, 100.0, 0.0, None, 168.0)]));
        assert_eq!((flip.len(), flip[0].0.as_str()), (1, "demobb-opus"), "{flip:?}");
        assert!(flip[0].1.contains("EMPTY -> MIDDLE") && flip[0].1.contains("100% left"), "{}", flip[0].1);
        let mut r_b = Rig::new("legacy-b", s2, &[settled_ledger(Some(json!({"gemini models pool": {"pool": "gemini models pool", "mode": "MIDDLE"},
            "claude and gpt models pool": {"pool": "claude and gpt models pool", "mode": "EMPTY"}})))]);
        assert!(r_b.step(0.0, s2, json!([agy_pool("gemini models pool", "gemini models", "shared", T0, 72.0, 0.4, None, 140.0),
            agy_pool("claude and gpt models pool", "claude and gpt models", "detail", T0, 0.0, 0.0, None, 102.0)])).is_empty());
        // 3. Missing detail pool: gemini flip never spams demobb-opus.
        let mut r_m = Rig::new("missing-detail", s2, &[settled_ledger(None)]);
        assert!(r_m.step(0.0, s2, json!([agy_pool("gemini models pool", "gemini models", "shared", T0, 72.0, 0.4, None, 140.0)])).is_empty());
        let mm = r_m.step(600.0, s2, json!([agy_pool("gemini models pool", "gemini models", "shared", r_m.now + 600.0, 30.0, 5.0, Some(6.0), 139.8)]));
        assert_eq!(mm.iter().map(|m| m.0.as_str()).collect::<Vec<_>>(), vec!["fleet-demopc"], "{mm:?}");
        // 4. Non-mode top-level ledger change on boot (e.g. `kinds` changed) is NOT silenced as settled.
        let mut kinds_changed = settled_ledger(Some(both_middle_bp()));
        kinds_changed["kinds"] = json!(["old"]);
        let mut r_k = Rig::new("boot-kinds", s2, &[kinds_changed]);
        let bk = r_k.step(0.0, s2, json!([agy_pool("gemini models pool", "gemini models", "shared", T0, 72.0, 0.4, None, 140.0),
            agy_pool("claude and gpt models pool", "claude and gpt models", "detail", T0, 80.0, 0.5, None, 102.0)]));
        assert_eq!(bk.iter().map(|m| m.0.as_str()).collect::<Vec<_>>(), vec!["fleet-demopc"], "{bk:?}");
    }
}

#[cfg(test)]
#[test]
fn two_refills_inside_six_hours_share_a_page_and_a_later_one_gets_another() {
    let mode = |at: f64, said: &str| Mode {
        family: "claude".into(), pool: "claude max pool".into(), weekly_group: None, unspent: vec![],
        mode: "MIDDLE".into(), why: String::new(), auto: true, lanes: Some(3), lanes_why: String::new(), used: None,
        members: vec![], project: None, not_projects: vec![], held: false, pending: None, since: at, at,
        read_pct: None, promised_pct: 0.0, promised_notes: vec![], aged_drawn_pct: 0.0, aged_drawn_why: None,
        events: vec![("windfall".to_owned(), said.to_owned())], applied: Map::new(), state: Value::Null, lead_model: None,
        until: None, pools: vec!["claude max pool".into()], states: Map::new(), basis: String::new(), pace: None,
        window_lanes: None, per_lane: None, free_share: None, reading: None, source: None, read_at: None,
        burn_pct_h: None, capacity_pct: None, dry_at: None, dry_known: false, reset_at: None, by_pool: BTreeMap::new(),
        unproven: vec![], paces: vec![], pool_view: None, pending_since: None, lanes_since: None, lanes_asking: None,
        lanes_asking_since: None, waste: None, loop_test: None,
    };
    let t0: f64 = 1_792_800_000.0; // a six-hour bucket's first second
    let t1: f64 = t0 + 3600.0; // a second account's week beginning anew, inside the same bucket
    let t2: f64 = t0 + REFILL_PAGE_S + 60.0; // a refill past the window: the next bucket

    let a = refill_page(&mode(t0, "acct-a@ began anew: next refill was X, is Y")).expect("a page");
    let b = refill_page(&mode(t1, "acct-b@ began anew: next refill was X, is Y")).expect("a page");
    assert_eq!(a.0, b.0, "two accounts began anew within six hours: one page, not one per account: {:?} vs {:?}", a.0, b.0);
    assert_ne!(a.1, b.1, "the two accounts' words differ, as the 12-31 passes' did");
    assert!(a.0.starts_with("capacity-refill/claude@"), "{}", a.0);
    assert!(a.1.starts_with("[ACT] [capacity refill claude]"), "{}", a.1);

    let c = refill_page(&mode(t2, "acct-a@ began anew: next refill was X, is Y")).expect("a page");
    assert_ne!(c.0, a.0, "a refill past the six-hour window is a new page: {} vs {}", c.0, a.0);
}
