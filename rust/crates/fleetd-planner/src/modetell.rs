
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

fn head(family: &str) -> String {
    format!("[capacity mode {family}]")
}

fn rate_clause(m: &Mode) -> String {
    let of = m.capacity_pct.filter(|c| *c != 100.0).map_or_else(String::new, |c| format!(" of {c:.0}%"));
    let mut parts = vec![format!("pool {}", m.burn_pct_h.map_or_else(|| "burn UNKNOWN".to_owned(), |b| format!("{b:.2}%/h"))),
                         format!("{} left{of}", m.read_pct.map_or_else(|| "UNKNOWN".to_owned(), |l| format!("{l:.0}%")))];
    parts.push(match (m.reset_at, m.dry_at) {
        (None, _) => "reset UNKNOWN".to_owned(),
        (Some(reset), Some(dry)) if dry < reset => format!("dry in {}, before its reset in {}", age_hm(dry - m.at), age_hm(reset - m.at)),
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
            m.mode, modes::stamp(m.since), rate_clause(m), m.why, h = head(&m.family))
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
    // Resolve rest_dir once from `s` (never calling `read_rest` per seat, which re-reads settings.json on every seat when
    // settings.json is inside the 2s racy window).
    let rest_dir = fleetd_seats::lifecycle::rest_dir_at(root, s.get(fleetd_seats::lifecycle::REST_DIR_KEY).as_str());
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

/// A refill (modes.rs reading_events' `windfall`: room rose past capacity.mode.band_tol_pct with no dated reset passed, or a member's weekly reset moved later while its old date is still ahead — the week began anew) is said ONCE, to `incidents.lead_seat`, the keeper of the tokens layer and each lead who draws the pool: the row that carries it is always recorded, so the next pass compares with the refilled reading.
fn refill_page(m: &Mode) -> Option<(String, String)> {
    let said: Vec<&str> = m.events.iter().filter(|e| e.0 == "windfall").map(|e| e.1.as_str()).collect();
    if said.is_empty() {
        return None;
    }
    let lanes = m.lanes.map_or_else(|| "UNKNOWN".to_owned(), |n| n.to_string());
    let by = if m.auto { "worked out from the new number".to_owned() } else { format!("still the hand word's: {}", m.why) };
    Some((format!("capacity-refill/{}@{}", m.family, m.at as i64),
          format!("[ACT] [capacity refill {}] {}. Mode {}, lanes {lanes}, {by}.", m.family, said.join("; "), m.mode)))
}

/// The sensor incident a lane jump raises (modes.rs step_lanes): the lanes moved past capacity.lane_step_max in one pass,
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
          format!("[capacity lane_jump {}] {}. Lanes move past capacity.lane_step_max in one pass only on the data gap named \
                   here: check that reading (`fleet creds`, the modes ledger row of {}); the family's lanes now {lanes}.",
                  m.family, said.join("; "), modes::stamp(m.at))))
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
    told: BTreeMap<String, Delivery>,
    said: BTreeMap<String, Announced>,
    /// A page whose tell failed, by (key, seat) -> (family, words): owed to the next pass, under the same key.
    owed: BTreeMap<(String, String), (String, String)>,
}

impl Pass {
    pub(crate) fn new(root: &Path, tell: Option<crate::agentcost::Tell>) -> Pass {
        Pass { root: root.to_path_buf(), tell, prev: None, unread: BTreeMap::new(), told: BTreeMap::new(), said: BTreeMap::new(),
               owed: BTreeMap::new() }
    }

    fn every(_s: &Settings) -> Duration {
        fleetd_infra::time::safe_duration_secs(600.0)
    }

    /// Delivery faults go to the event ring; only recording and derivation faults fail the pass.
    fn pass(&mut self, now: f64, ctx: &mut Ctx) -> Result<(usize, Vec<String>), String> {
        let (mut inputs, shared) = Inputs::load_for_modetell(&self.root, now);
        let s = inputs.settings.clone().map_err(|why| format!("settings unread ({why}): no mode judged"))?;
        let room = Room::load_with_shared_opts(&self.root, &inputs.settings, now, shared, self.prev.is_none());
        if self.prev.is_none() {
            self.prev = Some(room.prev.clone().map_err(|why| format!("the modes ledger {why}: nothing recorded"))?);
        }
        let prev = self.prev.as_mut().expect("read above");
        let modes = reading::judge(&inputs, &room, Ok(&*prev), &mut self.unread, &s, now);
        let mut notes = Vec::new();
        let rows = record(&s.path(&self.root, "planner.modes_ledger"), modes, prev, &mut notes);
        if self.told.is_empty() {
            self.told.extend(rows.iter().filter(|r| !r.1).map(|r| {
                (r.0.family.clone(), Delivery { since: r.0.since, pending: BTreeSet::new() })
            }));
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
        for (m, _, _) in rows.iter().filter(|r| r.1) {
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
                ctx.emit(kind, &m.family, json!({"key": key, "to": to.iter().cloned().collect::<Vec<_>>().join(", "), "why": words}));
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
                    ctx.emit("capacity.mode.delivery_failed", &name, json!({"family": family, "page": key, "why": why}));
                    self.owed.insert((key, name), (family, words));
                }
            }
        }
        for (m, _, was) in &rows {
            let retry = match self.told.get(&m.family) {
                Some(t) if m.since == t.since && !t.pending.is_empty() => Some(&t.pending),
                Some(t) if m.since <= t.since => continue,
                _ => None,
            };
            // Quiet and wall holds suppress repeat announcements, not another seat's first delivery.
            let said = self.said.get(&m.family);
            if retry.is_none() && (hold_unchanged_wall(said, m.read_pct)
                || (quiet > 0.0 && said.is_some_and(|s| s.mode == m.mode && now - s.at < quiet))) {
                continue;
            }
            let known_seats = seats.get_or_insert_with(|| known(&self.root, &inputs, &room, &s, now));
            let lookup = lead_lookup.get_or_insert_with(|| {
                let policy = fleetd_seats::team::Policy::of(|k| s.doc().get(k).cloned());
                fleetd_seats::duty::LeadLookup::with_policy(&self.root, policy)
            });
            let (mut names, leads) = told_of(lookup, known_seats, m, &s);
            if let Some(pending) = retry {
                names.retain(|name| pending.contains(*name));
            }
            if !inputs_finished && names.iter().any(|name| inputs.words.contains_key(*name)) {
                inputs.finish_for_modetell(now);
                inputs_finished = true;
            }
            let mode_table = table.get_or_insert_with(|| modes::table(&s));
            let mut pending = BTreeSet::new();
            for name in &names {
                let body = seat_text(m, was.as_deref(), mode_table, &inputs, name, leads.contains(name));
                // Read ages, rates and even the lead suffix can change without moving `since`.
                let digest = fleetd_infra::crypto::sha256_hex(body.as_bytes());
                let key = format!("capacity-mode/{}@{}/{name}/{digest}", m.family, m.since as i64);
                let result = match &self.tell {
                    Some(tell) => tell(name, &body, &key),
                    None => Err("no delivery is bound".to_owned()),
                };
                if let Err(why) = result {
                    pending.insert((*name).to_owned());
                    ctx.emit("capacity.mode.delivery_failed", name, json!({"family": m.family, "since": m.since, "why": why}));
                }
            }
            let delivered = names.len() - pending.len();
            self.told.insert(m.family.clone(), Delivery { since: m.since, pending });
            if delivered > 0 {
                sent += delivered;
                self.said.insert(m.family.clone(), announced(said, &m.mode, m.read_pct, now));
            }
        }
        Ok((sent, notes))
    }
}

/// The pass's recording half: every family's judged row against `prev` (the rows the pass holds), each edge appended to
/// the ledger at `path` and held as the family's last row; a held row writes nothing. -> (row, appended, the mode it left).
fn record(path: &Path, modes: BTreeMap<String, Mode>, prev: &mut BTreeMap<String, Value>, notes: &mut Vec<String>)
          -> Vec<(Mode, bool, Option<String>)> {
    let mut rows = Vec::new();
    for (family, m) in modes {
        let last = prev.get(&family).cloned().unwrap_or(Value::Null);
        // The dwell's clock is the ledger's: a held row is written when the mode it waits on starts, changes or ends, so a
        // restart and every reader of the ledger count the same dwell. Otherwise a held row writes nothing.
        let pending = json!(m.pending) != last["pending_mode"];
        // A refill is recorded on a held row too: unrecorded, every held pass would see it again.
        if m.held && !pending && !m.events.iter().any(|e| e.0 == "windfall") {
            rows.push((m, false, None));
            continue;
        }
        let kinds: Vec<String> = m.events.iter().map(|e| e.0.clone()).collect::<BTreeSet<_>>().into_iter().collect();
        let moved = last["mode"].as_str() != Some(m.mode.as_str());
        let saved = last["applied"].as_object().cloned().unwrap_or_default();
        // A lane step is a decision too: its count and clock are the next pass's step base.
        let changed = moved || pending || last["kinds"] != json!(kinds) || m.applied != saved || last["lanes"] != json!(m.lanes)
            || last["lanes_asking"] != json!(m.lanes_asking)
            || m.loop_test.as_ref().map_or(!last["loop_test"].is_null(), |t| t.news(&last["loop_test"]));
        let was = moved.then(|| last["mode"].as_str().map(str::to_owned)).flatten();
        let hold_room = if m.mode == "UNKNOWN" {
            None
        } else if moved {
            m.reading
        } else {
            modes::edge_hold_room(&last).or(m.reading)
        };
        let row = ledger_row(&m, &kinds, hold_room, was.as_deref());
        let mut edge = false;
        if changed {
            match append(path, &row) {
                Ok(()) => edge = true,
                Err(e) => notes.push(format!("the modes ledger {} did not take {family}'s row ({e})", path.display())),
            }
        }
        prev.insert(family, row);
        rows.push((m, edge, was));
    }
    rows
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
#[path = "modetell/replay_tests.rs"]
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
        let mut cfg = json!({"capacity.provider_families": ["anthropic=claude", "codex=codex", "gemini-agy=antigravity"], "subagent_cap.by_family": ["work-claude=4"], "stopguard.slots_memo_s": 1800, "capacity.api_credit_budgets": ["fleet-astra-demosb=200/cycle@15,reserve=8"], "planner.usage_record": root.join(".cache/fleet/usage-reader.json").display().to_string(), "_padding": "s".repeat(168_000)});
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
