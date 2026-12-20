//! THE CONSUMER. Each pass reads the task union (duty 8's fold, the `Rows` seam) and, for every open row naming seats,
//! rests each one through the one rest writer (`wake::rest::mark`); when that row's go-live is recorded (its `landed`
//! record carries a `go_live` step, an observation of THIS land is recorded, or it closed), the rest this consumer wrote
//! is ENDED and the seat relaunched where a relaunch is bound. When another hand ends the rest, the seat is RELEASED: it
//! leaves the projection and is never rested again for that row.
//!
//! WHAT IS NEVER DONE. An owner's own rest is never overwritten and never ended: only a rest whose `by` is `affects` and
//! whose `because` names the same row is ended. An unreadable fold is a reason, not an empty ledger: nothing is ended on
//! a failed read. The consumer's record (`<fleet global>/.state/seat-affects.json`) is the plan re-derived at each start.

use crate::bodies::{on, read_record, keep_record, Emitted, Pass, Seams, Tick};
use crate::wake::rest::{self, RestRecord};
use crate::wake::Reader;
use crate::SeatsDuty;
use fleetd_bones::clock::{hold, Mount};
use fleetd_bones::seat_passes::RestLiveState;
use fleetd_bones::Bones;
use serde_json::{json, Map, Value};
use std::collections::{BTreeMap, BTreeSet};
use std::path::PathBuf;
use std::sync::{Arc, Mutex};

/// The `by` this consumer writes on a rest record it owns, and its role.
pub const BY: &str = "affects";
pub const ROLE: &str = "derived";
/// Seats one row may name.
pub const MAX: usize = 12;
pub const RECORD: &str = "seat-affects.json";
pub const TICK: &str = "timer:kernel:tick:seat-affects";
const CLOSED: [&str; 4] = ["done", "closed", "abandoned", "archived"];
const UNBOUND_AT_REST: &str = "no seat domain is bound here, so the rest record alone holds this seat";

pub fn because(rid: &str, title: &str) -> String {
    let title: String = title.split_whitespace().collect::<Vec<_>>().join(" ").chars().take(200).collect();
    format!("affects {rid}: {title}").chars().take(400).collect()
}

/// Is `rec` the rest this consumer wrote for `rid` (and no one else's)?
pub fn ours(rec: &RestRecord, rid: &str) -> bool {
    rec.by == BY && rec.because.starts_with(&format!("affects {rid}:"))
}

pub const INSTEAD: &str = "A row that only concerns a seat mentions it in chat instead (`fleet chat dm SEAT ...` or the seat's room); \
`--affects` STOPS each seat it names until the row's go-live step is recorded.";

pub fn valid_name(name: &str) -> bool {
    (1..=64).contains(&name.len()) && name.bytes().all(|b| b.is_ascii_alphanumeric() || b"._-".contains(&b))
}

pub trait Authority {
    fn owners(&self) -> Vec<String>;
    fn leads(&self) -> Result<BTreeSet<String>, String>;
    fn lead_of(&self, seat: &str) -> Option<String>;
}

pub struct HomeAuthority {
    pub global: PathBuf,
    pub state_root: PathBuf,
    pub chat_dir: Option<PathBuf>,
    pub integrator_seat: String,
    pub owner_names: Vec<String>,
    pub now: f64,
}

impl Authority for HomeAuthority {
    fn owners(&self) -> Vec<String> {
        let mut out: Vec<String> = self
            .owner_names
            .iter()
            .map(|n| n.trim().to_owned())
            .filter(|n| !n.is_empty())
            .collect();
        if !out.iter().any(|n| n.eq_ignore_ascii_case("owner")) {
            out.push("owner".to_owned());
        }
        out
    }

    fn leads(&self) -> Result<BTreeSet<String>, String> {
        let mut out = BTreeSet::new();
        let integrator = self.integrator_seat.trim();
        if !integrator.is_empty() {
            out.insert(integrator.to_owned());
        }
        let projects = crate::team::registered(&self.global)?;
        let policy = crate::team::home_policy(&self.global)?;
        let mut unread: Vec<String> = Vec::new();
        for (project, rec) in &projects {
            let rec_path = rec.get("path").and_then(Value::as_str).unwrap_or("");
            match crate::team::team_at(&self.global, project, rec_path, &policy) {
                Ok(Some(team)) => {
                    if let Some(lead) = team.lead() {
                        out.insert(lead);
                    }
                }
                Ok(None) => {}
                Err(_) => unread.push(project.clone()),
            }
        }
        if !unread.is_empty() {
            unread.sort();
            unread.truncate(5);
            return Err(format!("the authored lead for {} is unreadable", unread.join(", ")));
        }
        Ok(out)
    }

    fn lead_of(&self, seat: &str) -> Option<String> {
        let register = crate::record::Register::new(self.state_root.join("seats"), self.global.join("seats"))
            .with_global_dir(self.global.clone())
            .with_chat(self.chat_dir.clone());
        let record = match register.get_map(seat) {
            Ok(Some(map)) => map,
            Ok(None) => Map::new(),
            Err(_) => return None,
        };
        let raw = crate::team::read_obj(&self.global.join("settings.json")).ok()?.unwrap_or_default();
        let doc = fleetd_infra::settings_until::until_view(&raw, self.now);
        let setting = |key: &str| -> Option<Value> {
            if let Some(v) = doc.get(key) {
                return Some(v.clone());
            }
            if key == "seats.integrator_seat" && !self.integrator_seat.trim().is_empty() {
                return Some(Value::String(self.integrator_seat.clone()));
            }
            if key == "proxywatch.outbox_lead_project" {
                return Some(Value::String("fleet".to_owned()));
            }
            None
        };
        crate::lead::lead_for(&self.global, self.chat_dir.as_deref(), &record, &setting, self.now)
    }
}

pub fn admit(seats: &[String], by: &str, down: Option<&str>, authority: Option<&dyn Authority>) -> Option<String> {
    if seats.is_empty() {
        return None;
    }
    let joined = seats.join(", ");
    if down.unwrap_or("").trim().is_empty() {
        return Some(format!(
            "--affects rests each named seat's PROCESS until the row's go-live step is recorded; it needs \
             --go-live-down TEXT naming what that step does that needs {joined} stopped. {INSTEAD}"
        ));
    }
    let Some(authority) = authority else {
        return Some(format!(
            "no seat authority is bound to this door, so who may rest {joined} is UNKNOWN; nothing was written"
        ));
    };
    let leads = match authority.leads() {
        Ok(leads) => leads,
        Err(why) => {
            return Some(format!(
                "the leads do not read ({why}), so whether {joined} leads anything is UNKNOWN; nothing was written"
            ));
        }
    };
    let owners: BTreeSet<String> = authority.owners().into_iter().map(|n| n.to_lowercase()).collect();
    let named: Vec<&str> = seats.iter().filter(|s| leads.contains(s.as_str())).map(String::as_str).collect();
    if !named.is_empty() {
        let be = if named.len() == 1 { "is" } else { "are" };
        return Some(format!(
            "{} {be} a lead; no row rests a lead (incident 2026-11-24: a peer's row stopped the fleet lead mid-turn). {INSTEAD}",
            named.join(", ")
        ));
    }
    let who = by.trim();
    if owners.contains(&who.to_lowercase()) {
        return None;
    }
    for seat in seats {
        if who == seat {
            continue;
        }
        let lead = authority.lead_of(seat);
        if lead.as_deref() != Some(who) {
            let who_shown = if who.is_empty() { "an unnamed author" } else { who };
            let lead_shown = lead.as_deref().unwrap_or("UNKNOWN");
            return Some(format!(
                "{who_shown} may not rest {seat}: only the owner, the seat itself or its lead ({lead_shown}) names it in --affects. {INSTEAD}"
            ));
        }
    }
    None
}

/// The seats a row names in its `affects` field, in order, without duplicates; anything not a seat name is dropped.
pub fn names(row: &Value) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    for word in row.get("affects").and_then(Value::as_array).into_iter().flatten() {
        let name = word.as_str().map_or_else(|| word.to_string(), str::to_owned).trim().to_owned();
        if valid_name(&name) && !out.contains(&name) {
            out.push(name);
        }
    }
    out.truncate(MAX);
    out
}

fn field<'a>(row: &'a Value, key: &str) -> &'a str {
    row.get(key).and_then(Value::as_str).unwrap_or("").trim()
}

/// Why this record may not rest the seats it names, read off the record alone, else None.
pub fn standing(row: &Value) -> Option<String> {
    if field(row, "go_live_down").is_empty() {
        return Some("it names no go-live step that needs the seats stopped (`go_live_down`)".into());
    }
    if field(row, "affects_by").is_empty() {
        return Some("it records no author for `affects` (`affects_by`)".into());
    }
    None
}

pub fn gate(row: &Value) -> bool {
    let status = row.get("status").or_else(|| row.get("state")).and_then(Value::as_str).unwrap_or("");
    if CLOSED.contains(&status) {
        return true;
    }
    let land = row.get("landed").filter(|l| l.is_object());
    let sha = |v: Option<&Value>| v.filter(|s| !s.is_null()).cloned();
    if let Some(seen) = row.get("observed").and_then(Value::as_object).filter(|o| !o.is_empty()) {
        if sha(seen.get("sha")) == sha(land.and_then(|l| l.get("sha"))) {
            return true;
        }
    }
    land.and_then(|l| l.get("go_live")).and_then(Value::as_str).is_some_and(|g| !g.trim().is_empty())
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Act {
    Rest,
    End,
    Release,
    Forget,
    Hold,
}

pub type Step = (Act, String, String, String);

/// `rows` is {id: row} carrying `affects`, `go_live_down`, `affects_by` and the go-live half; `rested` the consumer's own
/// record ({seat: {row, at[, released]}}); `held(seat)` the seat's rest record as the three-way reader answers it;
/// `admit_row(row)` why a row may not rest its seats, else None.
pub fn plan(rows: &BTreeMap<String, Value>, rested: &Map<String, Value>, held: &dyn Fn(&str) -> Reader<RestRecord>, now: f64,
            admit_row: &dyn Fn(&Value) -> Option<String>) -> Vec<Step> {
    let mut out = Vec::new();
    let title = |row: &Value| field(row, "title").to_owned();
    for (seat, entry) in rested {
        let rid = entry.get("row").and_then(Value::as_str).unwrap_or("").to_owned();
        let row = rows.get(&rid);
        if entry.get("released").and_then(Value::as_bool) == Some(true) {
            if row.is_none_or(gate) {
                out.push((Act::Forget, seat.clone(), rid, "the row that asked is past its go-live or gone".into()));
            }
            continue;
        }
        let Some(row) = row else { continue };
        let current = match held(seat) {
            Reader::Unknown(unread) => {
                out.push((Act::Hold, seat.clone(), rid, format!("its rest record does not read ({unread}): nothing is ended or released on it")));
                continue;
            }
            Reader::Read(r) => r,
            Reader::Absent => continue,
        };
        if !ours(&current, &rid) || rest::over(&current, now) {
            let how = match (&current.ended, ours(&current, &rid)) {
                (Some(e), true) => format!("ended by {}", e.by),
                (_, false) => "replaced by another hand's".into(),
                (None, true) => "over".into(),
            };
            out.push((Act::Release, seat.clone(), rid.clone(), format!("its rest was {how}, so {rid} does not rest it again")));
            continue;
        }
        if let Some(refused) = admit_row(row) {
            out.push((Act::End, seat.clone(), rid.clone(), format!("the row no longer stands ({refused}): {}", because(&rid, &title(row)))));
            continue;
        }
        if gate(row) {
            out.push((Act::End, seat.clone(), rid.clone(), format!("its go-live step is recorded: {}", because(&rid, &title(row)))));
        }
    }
    let mut rested: Map<String, Value> =
        rested.iter().filter(|(_, e)| e.get("row").and_then(Value::as_str).is_some_and(|r| rows.contains_key(r))).map(|(k, v)| (k.clone(), v.clone())).collect();
    for (rid, row) in rows {
        let seats = names(row);
        if gate(row) || seats.is_empty() || admit_row(row).is_some() {
            continue;
        }
        for seat in seats {
            if rested.contains_key(&seat) {
                continue;
            }
            match held(&seat) {
                Reader::Unknown(unread) => {
                    out.push((Act::Hold, seat, rid.clone(), format!("its rest record does not read ({unread}): no rest is written over it")));
                    continue;
                }
                Reader::Read(r) if ours(&r, rid) || !rest::over(&r, now) => continue,
                _ => {}
            }
            out.push((Act::Rest, seat.clone(), rid.clone(), because(rid, &title(row))));
            rested.insert(seat, json!({"row": rid}));
        }
    }
    out
}

pub struct Watch {
    pub duty: Arc<SeatsDuty>,
    pub seams: Seams,
    pub why: Option<String>,
}

impl Watch {
    fn path(&self) -> PathBuf {
        self.duty.fleet_global().join(".state").join(RECORD)
    }

    fn rested_state(&self) -> Result<(Map<String, Value>, bool, bool), String> {
        let Some(doc) = read_record(&self.path()).map_err(|e| format!("{RECORD} {e}"))? else {
            return Ok((Map::new(), false, false));
        };
        let seats = doc.get("seats").and_then(Value::as_object).ok_or_else(|| format!("{RECORD} is not a seat-affects record"))?;
        let filtered: Map<String, Value> = seats
            .iter()
            .filter(|(_, e)| e.is_object())
            .map(|(k, v)| (k.clone(), v.clone()))
            .collect();
        let needs_rewrite = filtered.len() != seats.len() || doc.get("v").and_then(Value::as_i64) != Some(1);
        Ok((filtered, true, needs_rewrite))
    }
}

/// Filter the task union to ONLY the rows `plan` can ever consult: rows referenced by `rested` or carrying a
/// non-empty `affects` array. Avoids deep-cloning ~10k unaffected task rows on every steady tick while preserving
/// exact bit-for-bit parity with `plan` over the full union.
fn relevant_rows(
    union: &BTreeMap<String, Arc<Map<String, Value>>>,
    rested: &Map<String, Value>,
) -> BTreeMap<String, Value> {
    let rested_rids: BTreeSet<&str> = rested
        .values()
        .filter_map(|e| e.get("row").and_then(Value::as_str))
        .collect();
    let mut rows = BTreeMap::new();
    for (id, row) in union {
        let tracked = rested_rids.contains(id.as_str());
        let has_affects = row
            .get("affects")
            .and_then(Value::as_array)
            .is_some_and(|a| !a.is_empty());
        if tracked || has_affects {
            rows.insert(id.clone(), Value::Object(row.as_ref().clone()));
        }
    }
    rows
}

impl Pass for Watch {
    fn tick(&mut self, now: f64) -> Vec<Emitted> {
        if !on(&self.seams.setting, "bones.seat_affects.enabled") {
            self.why = None;
            return Vec::new();
        }
        let Some(rows) = &self.seams.rows else {
            self.why = Some("the task fold is UNKNOWN: no task union is bound here".into());
            return Vec::new();
        };
        let union = match rows() {
            Ok(union) => union,
            Err(why) => {
                self.why = Some(format!("the task fold is UNKNOWN: {why}"));
                return Vec::new();
            }
        };
        let (mut rested, had_file, needs_rewrite) = match self.rested_state() {
            Ok(r) => r,
            Err(why) => {
                self.why = Some(why);
                return Vec::new();
            }
        };
        let rows = relevant_rows(&union, &rested);
        self.why = None;
        let global = self.duty.fleet_global().to_path_buf();
        let held = |seat: &str| crate::wake::read::rest_record(&global, seat);
        let steps = plan(&rows, &rested, &held, now, &standing);
        let mut whys = Vec::new();
        let holds: Vec<String> = steps.iter().filter(|s| s.0 == Act::Hold).map(|(_, seat, _, said)| format!("{seat} ({said})")).collect();
        let mut out = Vec::new();
        let mut mutated = !had_file || needs_rewrite;
        for (act, seat, rid, said) in steps {
            let key = format!("{seat}@{rid}");
            match act {
                Act::Hold => {}
                Act::Rest => match rest::mark(&global, &seat, &said, BY, ROLE, None, now) {
                    Err(e) => whys.push(format!("{seat}' rest for {rid} not written: {e}")),
                    Ok(rec) => {
                        rested.insert(seat.clone(), json!({"row": rid, "at": rec.at}));
                        mutated = true;
                        out.push(("seat.affected".into(), key, json!({"seat": seat, "row": rid, "action": "rest", "said": said,
                                                                     "at_rest": {"outcome": null, "said": UNBOUND_AT_REST}})));
                    }
                },
                Act::Release => {
                    let mut entry = rested.get(&seat).and_then(Value::as_object).cloned().unwrap_or_default();
                    entry.insert("row".into(), json!(rid));
                    entry.insert("released".into(), json!(true));
                    rested.insert(seat.clone(), Value::Object(entry));
                    mutated = true;
                    out.push(("seat.affected".into(), key, json!({"seat": seat, "row": rid, "action": "release", "said": said})));
                }
                Act::Forget => {
                    if rested.remove(&seat).is_some() {
                        mutated = true;
                    }
                }
                Act::End => {
                    match crate::wake::read::rest_record(&global, &seat) {
                        Reader::Read(r) if ours(&r, &rid) => {}
                        _ => {
                            whys.push(format!("{seat}'s rest changed under the consumer; not ended"));
                            continue;
                        }
                    }
                    match rest::end(&global, &seat, BY, ROLE, Some(&said), now) {
                        Err(e) => whys.push(format!("{seat}'s rest not ended: {e}")),
                        Ok(_) => {
                            rested.remove(&seat);
                            mutated = true;
                            out.push(("seat.affected".into(), key, json!({"seat": seat, "row": rid, "action": "end", "said": said})));
                            let (rc, line) = self.seams.relaunch(&seat, &[]);
                            if rc.is_some_and(|rc| rc != 0) {
                                whys.push(format!("{seat} woken by no relaunch: {line}"));
                            }
                        }
                    }
                }
            }
        }
        if mutated {
            if let Err(e) = keep_record(&self.path(), &json!({"v": 1, "seats": rested})) {
                whys.push(format!("seat-affects record not written ({e})"));
            }
        }
        if !holds.is_empty() {
            whys.push(format!("held, a rest record does not read: {}", holds.join("; ")));
        }
        self.why = (!whys.is_empty()).then(|| whys.join("; "));
        out
    }

    fn why(&self) -> Option<String> {
        self.why.clone()
    }
}

fn query(state: &RestLiveState, _args: &[String], _now: f64) -> Vec<String> {
    state.query()
}

/// The clock mount of a watch folding into `state`: at start, then every `bones.seat_affects.look_s`.
pub fn mount_of(watch: Watch, state: Arc<Mutex<RestLiveState>>) -> Mount {
    let setting = watch.seams.setting.clone();
    let fold = Box::new(move |_: &str, at: f64, data: &Value| hold(&state).apply(at, data));
    Mount {
        inputs: Vec::new(),
        due_in: None,
        at_start: true,
        doc: "seats a row names, rested until its go-live step".into(),
        body: Box::new(Tick { pass: watch, setting, look_key: "bones.seat_affects.look_s", look_default: 60.0, fold }),
    }
}

/// Mount the seat-affects Tick and `fleet q seat-affects`.
pub fn mount(bones: &Bones, duty: Arc<SeatsDuty>, seams: Seams) -> Result<(), String> {
    let state = Arc::new(Mutex::new(RestLiveState::default()));
    crate::bodies::project(bones, "seat-affects", "seats rested for a row naming them, until its go-live step",
                           Arc::clone(&state), query)?;
    bones.mount(TICK, mount_of(Watch { duty, seams, why: None }, state))
}

#[cfg(test)]
mod restlive_perf_tests {
    use super::*;
    use std::os::unix::fs::MetadataExt;
    use std::sync::atomic::{AtomicU64, Ordering};

    type RowMap = BTreeMap<String, Arc<Map<String, Value>>>;

    static SEQ: AtomicU64 = AtomicU64::new(0);

    fn temp_home() -> (PathBuf, Arc<SeatsDuty>) {
        let dir = std::env::temp_dir().join(format!(
            "g5-restlive-perf-{}-{}",
            std::process::id(),
            SEQ.fetch_add(1, Ordering::Relaxed)
        ));
        let _ = std::fs::remove_dir_all(&dir);
        let global = dir.join("global");
        let state = dir.join("state");
        std::fs::create_dir_all(global.join(".state")).unwrap();
        std::fs::create_dir_all(&state).unwrap();
        let duty = Arc::new(SeatsDuty::new(&global, &state, None));
        (dir, duty)
    }

    #[test]
    fn relevant_rows_filters_unaffected_union_and_matches_full_plan() {
        let mut union: RowMap = BTreeMap::new();
        for i in 0..500 {
            let row = json!({
                "id": format!("task/{i}"),
                "status": "open",
                "title": format!("ordinary task {i}"),
            })
            .as_object()
            .unwrap()
            .clone();
            union.insert(format!("task/{i}"), Arc::new(row));
        }
        let affecting = json!({
            "id": "task/900",
            "status": "open",
            "title": "deploy rollout",
            "affects": ["seat-a"],
            "go_live_down": "stop seat-a during rollout",
            "affects_by": "owner",
        })
        .as_object()
        .unwrap()
        .clone();
        union.insert("task/900".into(), Arc::new(affecting));
        let closed_tracked = json!({
            "id": "task/901",
            "status": "done",
            "title": "previous deploy",
        })
        .as_object()
        .unwrap()
        .clone();
        union.insert("task/901".into(), Arc::new(closed_tracked));

        let mut rested = Map::new();
        rested.insert("seat-b".into(), json!({"row": "task/901", "at": 100.0, "released": true}));

        let filtered = relevant_rows(&union, &rested);
        assert_eq!(filtered.len(), 2, "only the affecting row and rested row should be materialized");
        assert!(filtered.contains_key("task/900"));
        assert!(filtered.contains_key("task/901"));

        let full: BTreeMap<String, Value> = union
            .iter()
            .map(|(id, row)| (id.clone(), Value::Object(row.as_ref().clone())))
            .collect();
        let held = |_: &str| Reader::Absent;
        assert_eq!(
            plan(&filtered, &rested, &held, 200.0, &standing),
            plan(&full, &rested, &held, 200.0, &standing),
        );
    }

    #[test]
    fn tick_skips_record_rewrite_when_unchanged_and_re_writes_on_go_live() {
        let (dir, duty) = temp_home();
        let shared_union: Arc<Mutex<RowMap>> = Arc::new(Mutex::new(BTreeMap::new()));
        {
            let mut u = shared_union.lock().unwrap();
            for i in 0..200 {
                let row = json!({"id": format!("task/{i}"), "status": "open", "title": "plain"})
                    .as_object()
                    .unwrap()
                    .clone();
                u.insert(format!("task/{i}"), Arc::new(row));
            }
            let aff = json!({
                "id": "task/777",
                "status": "open",
                "title": "release-roll",
                "affects": ["seat-a"],
                "go_live_down": "stop seat-a",
                "affects_by": "owner",
            })
            .as_object()
            .unwrap()
            .clone();
            u.insert("task/777".into(), Arc::new(aff));
        }

        let rows_ref = Arc::clone(&shared_union);
        let seams = Seams {
            setting: Arc::new(|k: &str| {
                if k == "bones.seat_affects.enabled" {
                    json!(true)
                } else {
                    Value::Null
                }
            }),
            relaunch: None,
            tell: None,
            rows: Some(Arc::new(move || Ok(Arc::new(rows_ref.lock().unwrap().clone())))),
        };
        let mut watch = Watch { duty: Arc::clone(&duty), seams, why: None };

        // Tick 1: rests seat-a and writes seat-affects.json.
        let out1 = watch.tick(1_000.0);
        assert_eq!(out1.len(), 1);
        assert_eq!(out1[0].2["action"], "rest");
        let rec_path = duty.fleet_global().join(".state").join(RECORD);
        let ino1 = std::fs::symlink_metadata(&rec_path).unwrap().ino();

        // Tick 2: steady state -> no steps, no atomic rewrite (inode unchanged).
        let out2 = watch.tick(1_060.0);
        assert!(out2.is_empty());
        let ino2 = std::fs::symlink_metadata(&rec_path).unwrap().ino();
        assert_eq!(ino1, ino2, "steady-state tick must not atomically rewrite seat-affects.json");

        // Tick 3: row records go_live -> ends rest and updates seat-affects.json.
        {
            let mut u = shared_union.lock().unwrap();
            let done_row = json!({
                "id": "task/777",
                "status": "open",
                "title": "release-roll",
                "affects": ["seat-a"],
                "go_live_down": "stop seat-a",
                "affects_by": "owner",
                "landed": {"sha": "abc1234", "go_live": "restarted"},
            })
            .as_object()
            .unwrap()
            .clone();
            u.insert("task/777".into(), Arc::new(done_row));
        }
        let out3 = watch.tick(1_120.0);
        assert_eq!(out3.len(), 1);
        assert_eq!(out3[0].2["action"], "end");
        let after: Value = serde_json::from_slice(&std::fs::read(&rec_path).unwrap()).unwrap();
        assert!(after["seats"].as_object().unwrap().is_empty());

        let _ = std::fs::remove_dir_all(&dir);
    }
}
