//! The family lines: `fleet q family-lanes` and the capacity board's family rows (gen3 fleetd/familylanes.py `board_rows`,
//! `lines`, `override_row`, `walled`, `display_family`, `source_text`, `_pool_clause`, `_priority_clause`, `_pool_of`,
//! `_reserves`, `_register_notes`; fleetd/bones/familylanes.py `facts`, `read` and `mount`'s query). Per family: its
//! fleet-wide lane budget as the door enforces it (familylanes.rs `fams`, the one reader the door shares), its split per
//! project seat, what each seat runs and holds, and the key's refusal. A standing `subagent_cap.by_family` word naming the
//! family wins its line outright (owner 11-29: the board printed a derived 3 beside `kimi=0` and a seat raised the cap).
//!
//! Each seat fact gen3 reads is read here from gen5's own record of the same thing, and one that does not read is UNKNOWN on
//! its clause, never a confident blank:
//! - running: the seat's fresh free-slots memo (the resident's round, reading.rs `Room::fresh`); none and a program duty 2
//!   proves gone is 0 slots, said why; an unread memo directory names itself on the header line.
//! - queued: the open rows on duty 8's task fold whose `claimed:` ref names the seat (gen3 places `held_by`); a fold that
//!   does not read is `?` and names itself on the header line.
//! - next up: gen3 asks its placer's rank (fleetd/bones/places.py `_rows_for`) for a seat a `places.projects` word switches
//!   on; here the same rank (fleetd-tasks placer.rs `FoldRank`) reads duty 8's task fold this verb already read, once per
//!   answer. A fold that does not read is `next UNKNOWN (why)` on such a seat; a seat no word switches on has no next-up
//!   list in gen3 either.
//! - the key's last answer: proxy429.rs `last_answers`, the seat's proxy log and unit journal gen3 reads. A family whose
//!   every read seat last answered 401/403 is WALLED; a seat whose log and journal did not read says so on its clause.
//! - members: gen3 unions each family's model-family seats (planpace `seats_of_family`, the plan-pace reading); gen5's door
//!   does not (capacity.rs `Inputs::members` is the split and the register family), so a model-family seat outside the
//!   door's split is named on the line rather than counted as a member.

use crate::capacity::{Inputs, Limit};
use crate::familylanes::{ago, Fam};
use crate::proxy429::Last;
use crate::settings::Settings;
use crate::words::State;
use fleetd_infra::duty::CliAnswer;
use serde_json::{json, Map, Value};
use std::collections::{BTreeMap, BTreeSet};

/// A key's last FINAL answer that is the key itself refusing (gen3 `REFUSING`).
const REFUSING: [u16; 2] = [401, 403];
const HEAD: &str = "budget = fleet-wide subagent lanes, derived from its pool's pace every subagent_cap.family_lanes_derive_s \
(override= keeps a typed N), split per project seat";

/// What one split seat reads (gen3 bones/familylanes.py `facts`' row, the capacity board's seat row).
#[derive(Clone, Debug, Default)]
pub struct SeatFact {
    pub project: Option<String>,
    pub running: Option<i64>,
    /// Some(false) with why when duty 2 proves its program gone (0 slots).
    pub live: Option<bool>,
    pub live_why: Option<String>,
    /// The door's cap and its source; None is no cap read (the share stands as the effective cap, gen3's `"cap" not in got`).
    pub cap: Option<(Value, Option<String>)>,
    pub held: Option<i64>,
    /// The next rows in the shared rank, and why they did not read (UNKNOWN) when they did not.
    pub next_up: Vec<String>,
    pub next_up_why: Option<String>,
    /// The key's last answer; None is not read on this path.
    pub last: Option<Last>,
}

/// Python's `%s` of a JSON value: None, an integer's digits, a string bare.
fn py(v: &Value) -> String {
    match v { Value::Null => "None".into(), Value::String(s) => s.clone(), Value::Bool(b) => if *b { "True".into() } else { "False".into() }, other => other.to_string() }
}

/// Python's `%g` of a percent.
fn g(x: f64) -> String { if x.fract() == 0.0 && x.abs() < 1e15 { format!("{}", x as i64) } else { format!("{x}") } }
fn str_list(v: &Value) -> Vec<&str> { v.as_array().into_iter().flatten().filter_map(Value::as_str).collect() }

/// The cap a door limit reads as on the line (gen3 `limit_and_source`'s N: -1 uncapped).
pub fn cap_value(limit: &Limit) -> Value {
    match limit { Limit::Lanes(n) => json!(n), Limit::Uncapped => json!(-1), Limit::Unknown => Value::Null }
}

/// gen3 `walled`: (True, why) when every split seat whose proxy log read says its key refuses.
fn walled(seats: &[Value]) -> Option<String> {
    let read: Vec<(&str, u64)> = seats.iter().filter_map(|s| Some((s["seat"].as_str()?, s["last_final"].as_u64()?))).collect();
    let refused: Vec<&str> = read.iter().filter(|(_, st)| REFUSING.iter().any(|r| u64::from(*r) == *st)).map(|(s, _)| *s).collect();
    (!refused.is_empty() && refused.len() == read.len()).then(|| format!(
        "its key refuses: the last answer of {} was 401/403 (key disabled, revoked or out of credential)", refused.join(", ")))
}

/// gen3 `display_family`: `<family>@<provider>` for a family its per-minute key derives.
fn display_family(fam: &Fam) -> String {
    let entry = fam.derived.as_ref();
    let provider = entry.and_then(|e| e.get("provider")).and_then(Value::as_str).filter(|p| !p.is_empty());
    match provider {
        Some(p) if entry.and_then(|e| e.get("pool")).and_then(Value::as_str) == Some("per-minute key") => format!("{}@{p}", fam.family),
        _ => fam.family.clone(),
    }
}

/// gen3 `source_text`: derived from pace, kept while UNKNOWN, an OVERRIDE, a plan constant, or the typed seed.
fn source_text(fam: &Fam) -> Option<String> {
    let entry = fam.derived.clone().unwrap_or_default();
    let e = |k: &str| entry.get(k).cloned().unwrap_or(Value::Null);
    match fam.source {
        "override" => Some(format!("OVERRIDE by {} (typed N wins over the derived {})", fam.override_by.as_deref().unwrap_or("None"),
                                   if e("lanes").is_null() { "UNKNOWN".into() } else { py(&e("lanes")) })),
        "derived" => Some(format!("derived {}", py(&e("basis")))),
        "plan" => Some(format!("plan constant {}", py(&e("basis")))),
        "kept" => Some(format!("kept {} from {}: UNKNOWN now ({})", py(&e("lanes")), ago(e("derived_at").as_f64(), e("at").as_f64()), py(&e("why")))),
        _ if !entry.is_empty() => Some(format!("typed N, no derivation yet: UNKNOWN ({})", py(&e("why")))),
        _ => None,
    }
}

/// gen3 `_priority_clause`: who gets the lanes, only once a derivation has run.
fn priority_clause(fam: &Fam) -> String {
    let pr = &fam.priority;
    // gen3 reads an empty entry as none (`not r.get("derived")`): no derivation has run, so no pace to be tight against.
    if fam.derived.as_ref().is_none_or(Map::is_empty) || pr.mode.is_empty() { return String::new(); }
    let top = pr.seat.as_deref().map_or_else(|| "top problem held by no split seat".into(), |s| format!("top problem {} held by {s}", pr.row.as_deref().unwrap_or("None")));
    if pr.mode == "priority" {
        let rest = if pr.rest.is_empty() { "none".into() } else { pr.rest.join(", ") };
        let tail = if !pr.fresh { " (pace UNKNOWN now: no rest written or ended)" }
            else if !pr.paced { " (no pool pace measured: their lanes are withheld, no seat is rested)" } else { "" };
        return format!("; PRIORITY ({}): {top} first; rest owed: {rest}{tail}", pr.why);
    }
    format!("; even split ({}); {top}", pr.why)
}

/// gen3 `_pool_of`: the shared pool whose family word is `family`, {name, left_pct, says}; a pool that did not read keeps
/// left_pct None and its reason.
fn pool_of(family: &str, rooms: &[crate::pools::Pool], s: &Settings) -> Option<Value> {
    let want = crate::modes::family_word(family, s);
    rooms.iter().find(|p| matches!(p.scope.as_deref(), None | Some("shared")) && crate::modes::family_word(&p.family, s) == want)
        .map(|p| json!({"name": p.name, "left_pct": if p.quota_known { json!(p.remaining_pct) } else { Value::Null }, "says": p.says}))
}

/// gen3 `override_row`: the line a standing `subagent_cap.by_family` word gives its family, or None.
fn override_row(family: &str, inputs: &Inputs) -> Option<Value> {
    let w = inputs.words.get(family).filter(|w| w.state == State::Active)?;
    let cap = w.cap?;
    let said: Vec<String> = w.premise.iter().cloned().chain(w.valid_until.iter().map(|d| format!("until {d}"))).collect();
    let tail = if said.is_empty() { String::new() } else { format!(" ({})", said.join("; ")) };
    let source = format!("subagent_cap.by_family {family}={cap}{tail}");
    Some(json!({"family": family, "lanes": cap, "word": format!("{family}={cap}"), "state": "active", "source": source,
                "source_text": source, "by_family": true, "seats": [], "running": 0, "queued": 0, "walled": false,
                "budget": cap, "basis": "by_family word", "valid_until": w.valid_until, "premise": w.premise}))
}

/// The seats a budget's members were drawn from and the register dropped (gen3 `_excluded`): its split, then its family's
/// register seats, each absent from the register or retired/archived there.
fn excluded(inputs: &Inputs, fam: &Fam) -> Map<String, Value> {
    let (Ok(register), Some(b)) = (&inputs.register, inputs.budgets.get(&fam.family)) else { return Map::new() };
    let (mut out, mut seen) = (Map::new(), BTreeSet::new());
    let family_seats = register.iter().filter(|(_, x)| x.family.as_deref().is_ok_and(|f| f == fam.family)).map(|(n, _)| n);
    for seat in b.weights.iter().map(|(s, _)| s).chain(family_seats) {
        if !seen.insert(seat.clone()) { continue; }
        match register.get(seat) {
            None => { out.insert(seat.clone(), json!("absent")); }
            Some(x) => if let Some(gone) = x.gone { out.insert(seat.clone(), json!(gone)); },
        }
    }
    out
}

/// What one board read: the door's inputs and budgets, the seat facts, the pools (None: not read) and the plan-pace reading's
/// model families ({family: seats}, or why it did not read).
pub struct Board<'a> {
    pub inputs: &'a Inputs,
    pub fams: &'a BTreeMap<String, Fam>,
    pub facts: &'a BTreeMap<String, SeatFact>,
    pub rooms: Option<&'a [crate::pools::Pool]>,
    pub models: &'a Result<BTreeMap<String, BTreeSet<String>>, String>,
    pub settings: &'a Settings,
}

/// gen3 `board_rows`: one row per standing budget (a `by_family` word naming the family wins it), JSON as the board's
/// `--json` carries them under `family_lanes`.
pub fn rows(b: &Board) -> Vec<Value> {
    let mut out = Vec::new();
    for (family, fam) in b.fams {
        if let Some(won) = override_row(family, b.inputs) {
            out.push(won);
            continue;
        }
        let word = b.inputs.budgets.get(family);
        let typed: BTreeSet<&String> = word.map(|w| w.weights.iter().map(|(s, _)| s).collect()).unwrap_or_default();
        let live = fam.state == State::Active && fam.budget.is_some() && word.is_some_and(|w| w.why.is_none());
        let members: Vec<&String> = if live { fam.weights.iter().map(|(s, _)| s).filter(|s| !typed.contains(s)).collect() } else { Vec::new() };
        let (members_why, outside) = match b.models {
            Err(why) => (Some(why.clone()), Vec::new()),
            Ok(by) => (None, by.get(family).into_iter().flatten().filter(|s| !fam.weights.iter().any(|(w, _)| w == *s)).cloned().collect::<Vec<_>>()),
        };
        let register_why = live.then(|| b.inputs.register.as_ref().err().cloned()).flatten();
        let mut row = json!({"family": family, "word": word.map(|w| w.word.clone()), "budget": fam.budget, "basis": fam.basis,
            "state": fam.state.word(), "source": fam.source, "source_text": source_text(fam), "word_budget": fam.word_budget,
            "derived": fam.derived, "why": word.and_then(|w| w.why.clone()), "valid_until": word.and_then(|w| w.valid_until.clone()),
            "premise": null, "members": members, "members_why": if live { members_why } else { None },
            "outside": if live { outside } else { Vec::new() },
            "excluded": if live { excluded(b.inputs, fam) } else { Map::new() }, "register_why": register_why,
            "priority": {"mode": fam.priority.mode, "why": fam.priority.why, "seat": fam.priority.seat, "row": fam.priority.row}});
        let (mut running, mut queued) = (Some(0i64), Some(0i64));
        let mut seats = Vec::new();
        let shared = fam.state == State::Active && !fam.shares.is_empty();
        for (seat, _) in fam.weights.iter().filter(|_| shared) {
            let share = fam.shares.get(seat).copied().unwrap_or(0);
            let got = b.facts.get(seat).cloned().unwrap_or_default();
            running = running.zip(got.running).map(|(a, r)| a + r);
            queued = queued.zip(got.held).map(|(a, h)| a + h);
            let (effective, source) = got.cap.clone().unwrap_or((json!(share), None));
            let (last_final, last_why) = match &got.last {
                Some(Last::Answer(st)) => (json!(st), None),
                Some(Last::Unread(why)) => (Value::Null, Some(why.clone())),
                _ => (Value::Null, None),
            };
            seats.push(json!({"seat": seat, "project": got.project, "share": share,
                "slots": if got.live == Some(false) { 0 } else { share },
                "slots_why": if got.live == Some(false) { json!(got.live_why) } else { Value::Null },
                "effective": effective, "source": source, "running": got.running, "held": got.held,
                "next_up": got.next_up.iter().take(3).collect::<Vec<_>>(), "next_up_why": got.next_up_why, "idle": fam.idle.get(seat), "last_final": last_final,
                "last_why": last_why}));
        }
        if !shared { (running, queued) = (None, None); }
        let (wall, name) = (walled(&seats), display_family(fam));
        // A family on a per-minute key spends that key's limits, never a window pool spelled like the family (owner 11-27).
        let pool = match b.rooms {
            Some(rooms) if name == *family => pool_of(family, rooms, b.settings).unwrap_or(Value::Null),
            _ => Value::Null,
        };
        let lanes = if wall.is_some() { json!(0) } else if fam.state == State::Active { json!(fam.budget) } else { Value::Null };
        if let Some(m) = row.as_object_mut() {
            m.extend([
                ("running", json!(running)), ("queued", json!(queued)), ("seats", json!(seats)), ("lanes", lanes),
                ("walled", json!(wall)), ("pool", pool), ("pools_read", json!(b.rooms.is_some())),
                ("reserve_pct", json!(crate::modes::hard_reserve(family, b.settings))), ("name", json!(name)),
                ("priority_clause", json!(priority_clause(fam))),
            ].into_iter().map(|(k, v)| (k.into(), v)));
        }
        out.push(row);
    }
    out
}

/// gen3 `_pool_clause`.
fn pool_clause(r: &Value) -> String {
    let mut said = if r["pool"].is_object() {
        let pool = &r["pool"];
        match pool["left_pct"].as_f64() {
            None => format!("; pool {} UNKNOWN ({})", py(&pool["name"]), pool["says"].as_str().unwrap_or("no reading")),
            Some(left) => format!("; pool {} {}% left", py(&pool["name"]), g((left * 10.0).round() / 10.0)),
        }
    } else if !r["reserve_pct"].is_null() {
        format!("; pool UNKNOWN (no shared pool of {} read)", py(&r["family"]))
    } else { String::new() };
    if let Some(pct) = r["reserve_pct"].as_f64() {
        said += &format!("; hard reserve {}% (capacity.hard_reserve: at or under it every seat parks, no lane floor)", g(pct));
    }
    said
}

/// gen3 `_register_notes`, and the model-family seats gen5's door leaves outside the split.
fn register_notes(r: &Value) -> Vec<String> {
    if let Some(why) = r["register_why"].as_str().filter(|w| !w.is_empty()) {
        return vec![format!("register membership UNKNOWN ({why}); no roster exclusions")];
    }
    let mut notes = Vec::new();
    if let Some(ex) = r["excluded"].as_object().filter(|e| !e.is_empty()) {
        notes.push(format!("excluded: {}", ex.iter().map(|(s, w)| format!("{s} ({})", py(w))).collect::<Vec<_>>().join(", ")));
    }
    if r.get("register_why").is_some() { notes.push("registered Gone status not checked".into()); }
    let outside = str_list(&r["outside"]);
    if !outside.is_empty() {
        notes.push(format!("model-family seats outside the split: {} (the plan-pace reading names them; this door admits only \
                            the split and the register family)", outside.join(", ")));
    }
    notes
}

/// gen3 `lines`: the board's per-family lines from `rows`.
pub fn lines(rows: &[Value]) -> Vec<String> {
    let mut out = Vec::new();
    for r in rows {
        let name = r["name"].as_str().or(r["family"].as_str()).unwrap_or_default();
        let seats = r["seats"].as_array().map(Vec::as_slice).unwrap_or_default();
        if let Some(wall) = r["walled"].as_str() {
            let mut parts: Vec<String> = seats.iter().map(|s| format!("{} {} ({})", s["project"].as_str().unwrap_or("-"), py(&s["share"]), py(&s["seat"]))).collect();
            parts.extend(register_notes(r));
            out.push(format!("  family {name}: WALLED, 0 of {} lanes fleet-wide: {wall}{}; split {}", py(&r["budget"]), pool_clause(r), parts.join("; ")));
            continue;
        }
        if r["state"] != "active" {
            let why = r["why"].as_str().filter(|w| !w.is_empty()).or(r["word"].as_str()).unwrap_or_default();
            out.push(format!("  family {name} budget {}: {why}", r["state"].as_str().unwrap_or_default().to_uppercase()));
            continue;
        }
        let q = |v: &Value| if v.is_i64() { py(v) } else { "?".into() };
        let members = str_list(&r["members"]);
        let mut parts: Vec<String> = seats.iter().map(|s| {
            let note = if s["effective"] == s["share"] { String::new() } else { format!(", OVERRIDDEN: cap {} from {}", py(&s["effective"]), py(&s["source"])) };
            let next = str_list(&s["next_up"]);
            let nxt = match s["next_up_why"].as_str() {
                Some(why) => format!(" next UNKNOWN ({why})"),
                None if !next.is_empty() => format!(" next {}", next.join(", ")),
                None => String::new(),
            };
            let slots = s["slots_why"].as_str().map_or_else(String::new, |w| format!(", 0 slots: {w}"));
            let member = if members.contains(&s["seat"].as_str().unwrap_or_default()) { " member" } else { "" };
            let idle = s["idle"].as_str().map_or_else(String::new, |w| format!(", IDLE ({w}): 0 until it spends"));
            let key = s["last_why"].as_str().map_or_else(String::new, |w| format!(", key UNKNOWN ({w})"));
            format!("{} {} ({}{member}): {} running, {} queued{slots}{idle}{key}{note}{nxt}", s["project"].as_str().unwrap_or("-"),
                py(&s["share"]), py(&s["seat"]), q(&s["running"]), q(&s["held"]))
        }).collect();
        // The members are the family's own seats; a model-family read that failed is said, never silent.
        parts.push(match r["members_why"].as_str() {
            Some(why) => format!("members: the word's and the register's only; model families UNKNOWN ({why})"),
            None => format!("members: every {} seat ({} by family, {} weighted in the word)", py(&r["family"]), members.len(), seats.len().saturating_sub(members.len())),
        });
        parts.extend(register_notes(r));
        let said = match (r["source_text"].as_str(), r["basis"].as_str()) {
            (Some(s), _) => format!(" ({s})"), (None, Some(b)) => format!(" (basis {b})"), (None, None) => " (no basis stated)".into(),
        };
        out.push(format!("  family {name}: {} lanes fleet-wide{said}{}{}; running {} of {}, queued {}; split {}", py(&r["budget"]),
            pool_clause(r), r["priority_clause"].as_str().unwrap_or_default(), q(&r["running"]), py(&r["budget"]), q(&r["queued"]), parts.join("; ")));
    }
    out
}

/// The plan-pace reading's model families, {family: seats} (gen3 planpace `seats_of_family` over the held reading), or its
/// error.
pub fn model_families(held: &Value) -> Result<BTreeMap<String, BTreeSet<String>>, String> {
    if let Some(why) = held.get("error").filter(|e| !e.is_null() && **e != false && **e != "") { return Err(py(why)); }
    let mut out: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();
    for entry in held["keys"].as_object().into_iter().flatten().map(|(_, e)| e) {
        for (seat, fam) in entry["seat_family"].as_object().into_iter().flatten() {
            if let Some(fam) = fam.as_str() { out.entry(fam.to_owned()).or_default().insert(seat.clone()); }
        }
    }
    Ok(out)
}

/// The rows a seat holds: open (not done or abandoned) task records whose `claimed:` ref names it (gen3 places `held_by`).
pub fn held_by(rows: &[Value], seat: &str) -> i64 {
    rows.iter().filter(|r| !matches!(r["state"].as_str(), Some("done" | "abandoned")))
        .filter(|r| r["refs"].as_array().into_iter().flatten().filter_map(Value::as_str).find_map(|x| x.strip_prefix("claimed:")) == Some(seat))
        .count() as i64
}

/// The task rows the family board reads, the only ones copied out of duty 8's fold: the open records (each seat's queued
/// rows, `held_by`, and the rank's listed rows) and the closed records their `needs` and `blocked_on` name, which the
/// rank reads settled (`FoldRank::deps`). Both selections read one snapshot of the fold, so a row closed between them is
/// never counted open and settled in the same answer (codex 6e32ae77 on bf64e9927).
fn rank_rows(read: &crate::board::TaskReader) -> Result<Vec<Value>, String> {
    read(&|pick| {
        let mut rows = pick(&|r| !fleetd_tasks::record::closed(r));
        let deps = fleetd_tasks::placer::FoldRank::deps(&rows);
        if !deps.is_empty() {
            let named = |r: &Map<String, Value>| r.get("id").and_then(Value::as_str).is_some_and(|id| deps.contains(id));
            rows.extend(pick(&|r| fleetd_tasks::record::closed(r) && named(r)));
        }
        rows
    })
}

/// `fleet q family-lanes` (gen3 bones/familylanes.py `mount`'s query) over the resident's held round: its inputs and door
/// budgets, its pools and memos, its plan-pace reading; duty 8's task fold and duty 2's program fact through the verb's
/// sources; each split seat's proxy log read now.
pub fn serve(call: &crate::Verb, held: &crate::resident::Held, rest: &[String]) -> CliAnswer {
    if let Some(w) = rest.iter().find(|w| !matches!(w.as_str(), "-h" | "--help")) {
        return CliAnswer::refuse(2, format!("fleet q family-lanes: unknown argument {w:?}; it takes none"));
    }
    if !rest.is_empty() {
        return CliAnswer::out(0, vec!["fleet q family-lanes: per family, the fleet-wide lane budget, its per-project split, running, queued and next up".into()]);
    }
    let (now, inputs) = (call.now, &held.inputs);
    let s = match &inputs.settings {
        Ok(s) => s,
        Err(why) => return CliAnswer::refuse(1, format!("fleet q family-lanes: UNKNOWN: settings unread ({why}); nothing read")),
    };
    let (fams, mut header_unread) = (inputs.fams(), Vec::new());
    let seats: Vec<String> = fams.values().filter(|f| f.state == State::Active).flat_map(|f| f.shares.keys().cloned())
        .collect::<BTreeSet<_>>().into_iter().collect();
    let memos = held.room.fresh(s, now);
    if let Err((_, why)) = &memos { header_unread.push(format!("running UNKNOWN where no fresh memo reads (free-slots memos: {why})")); }
    let memos: Vec<&crate::reading::Memo> = memos.unwrap_or_default();
    let tasks = call.sources.tasks.as_ref().map_or_else(|| Err("not bound on this front".to_owned()), rank_rows);
    if let Err(why) = &tasks { header_unread.push(format!("queued UNKNOWN (task fold: {why})")); }
    let program = call.sources.program.as_ref().map(|read| read(&seats));
    let rank = tasks.as_ref().ok().map(|rows| fleetd_tasks::placer::FoldRank::new(rows, now));
    let (switched, register) = (s.words("places.projects"), inputs.register.as_ref().ok());
    let (on, _) = fleetd_tasks::placer::switched_on(&switched);
    let records: Vec<(String, Option<&Value>)> = seats.iter()
        .map(|seat| (seat.clone(), register.and_then(|r| r.get(seat)).and_then(|x| x.record.as_ref()))).collect();
    let mut last = crate::proxy429::last_answers(call.state_root, s, &records, now);
    let mut facts = BTreeMap::new();
    for seat in &seats {
        let memo = memos.iter().find(|m| m.name == *seat);
        let mut got = SeatFact { running: memo.and_then(|m| m.running), project: memo.and_then(|m| m.project.clone()),
                                 last: last.remove(seat), ..SeatFact::default() };
        if got.running.is_none() {
            // No memo is UNKNOWN only for a seat whose program may be running: duty 2 proving it gone is 0 slots, said why.
            if let Some(Some(Ok(word))) = program.as_ref().map(|p| p.get(seat)) {
                if word == fleetd_seats::lifecycle::NOT_RUNNING {
                    got.running = Some(0); got.live = Some(false);
                    got.live_why = Some("no live session (its program is not running)".into());
                }
            }
        }
        if let Some(project) = register.and_then(|r| r.get(seat)).and_then(|x| x.project.clone()) { got.project = Some(project); }
        got.cap = Some(match inputs.limit(seat) {
            Ok(cap) => (cap_value(&cap.limit), Some(cap.source)),
            Err(raised) => (Value::Null, Some(format!("cap did not read ({})", raised.kind))),
        });
        let projects: Vec<String> = on.iter().filter(|(_, names)| names.iter().any(|n| n == seat)).map(|(p, _)| p.clone()).collect();
        match (&tasks, &rank) {
            (Ok(rows), Some(rank)) => {
                got.held = Some(held_by(rows, seat));
                if !projects.is_empty() { got.next_up = rank.next_up(seat, &projects); }
            }
            (Err(why), _) if !projects.is_empty() => got.next_up_why = Some(format!("task fold: {why}")),
            _ => {}
        }
        facts.insert(seat.clone(), got);
    }
    let (rooms, models) = (held.room.pools.as_ref().ok().map(Vec::as_slice), model_families(&held.pace.held));
    let rows = rows(&Board { inputs, fams: &fams, facts: &facts, rooms, models: &models, settings: s });
    if rows.is_empty() { return CliAnswer::out(0, vec!["family-lanes: no family budget is set (subagent_cap.family_lanes names none)".into()]); }
    let mut clock = match &held.room.pools {
        Ok(_) => format!("pool snapshot {}s ago", (now - held.at).max(0.0) as i64),
        Err(why) => format!("pool snapshot UNKNOWN ({why})"),
    };
    for said in header_unread { clock += &format!("; {said}"); }
    let mut out = vec![format!("family-lanes: {} famil{}; {HEAD}; {clock}", rows.len(), if rows.len() == 1 { "y" } else { "ies" })];
    out.extend(lines(&rows));
    CliAnswer::out(0, out)
}
