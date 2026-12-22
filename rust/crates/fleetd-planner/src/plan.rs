
use crate::board::Sources;
use crate::settings::Settings;
use fleetd_infra::duty::CliAnswer;
use fleetd_infra::json::truthy;
use fleetd_infra::pyjson::dumps_value;
use serde_json::{json, Map, Value};
use std::path::Path;
use std::sync::Mutex;

pub const USAGE: &str = "usage: fleet plan [ID...] [--project NAME] [--json]";
const SPELLING: &str = "fleet plan";
const HOLD_MAX: usize = 2;
const HOLD_SHIPPED_S: f64 = 15.0;
/// The declared divergence that owns the sections this duty has no reader for (ledger/divergences.jsonl).
const DIVERGENCE: &str = "ledger/divergences.jsonl fleet-plan-sections-unbound";
const GOAL_UNREAD: &str = "the goal loop's gates and big asks have no reader in fleet 0.1 yet";

#[derive(Debug, Default, PartialEq)]
pub struct Args {
    pub ids: Vec<String>,
    pub project: Option<String>,
    pub json: bool,
    pub help: bool,
}

pub fn parse(args: &[String]) -> Result<Args, String> {
    let mut out = Args::default();
    let mut i = 0;
    while i < args.len() {
        let arg = args[i].as_str();
        if arg == "--project" {
            if out.project.is_some() || i + 1 == args.len() || args[i + 1].starts_with('-') {
                return Err("--project needs one value".into());
            }
            out.project = Some(args[i + 1].clone());
            i += 2;
            continue;
        }
        match arg {
            "--json" => out.json = true,
            "--help" | "-h" => out.help = true,
            _ if arg.starts_with('-') => return Err(format!("unknown flag {arg}")),
            _ => out.ids.push(arg.to_owned()),
        }
        i += 1;
    }
    Ok(out)
}

/// One held answer: its project, when it was read, and the answer.
type Held = (Option<String>, f64, Map<String, Value>);

/// The held answers, one per project.
#[derive(Default)]
pub struct Plan {
    hold: Mutex<Vec<Held>>,
}

impl Plan {
    pub fn compat(&self, root: &Path, sources: &Sources, args: &[String], now: f64) -> CliAnswer {
        let args = match parse(args) {
            Ok(args) => args,
            Err(why) => return CliAnswer::refuse(2, format!("{SPELLING}: {why}; use {SPELLING} --help")),
        };
        self.answer(root, sources, &args, now)
    }

    pub fn owner(&self, root: &Path, sources: &Sources, args: &[String], now: f64) -> CliAnswer {
        let args = match parse(args) {
            Ok(args) => args,
            Err(why) => return CliAnswer::refuse(2, format!("{SPELLING}: {why}\n{USAGE}")),
        };
        self.answer(root, sources, &args, now)
    }

    fn answer(&self, root: &Path, sources: &Sources, args: &Args, now: f64) -> CliAnswer {
        if args.help {
            return CliAnswer::out(0, vec![USAGE.to_owned()]);
        }
        let s = match Settings::load(root) {
            Ok(s) => s,
            Err(why) => return CliAnswer::refuse(1, format!("{SPELLING}: the settings did not read ({why}); nothing was read")),
        };
        let doc = self.full(root, sources, &s, &args.ids, args.project.as_deref(), now);
        let rc = if doc.get("state").and_then(Value::as_str) == Some("ok") { 0 } else { 1 };
        if args.json {
            return CliAnswer::out(rc, vec![dumps_value(&Value::Object(doc), None, true)]);
        }
        CliAnswer::out(rc, lines(&doc))
    }

    pub fn full(&self, root: &Path, sources: &Sources, s: &Settings, ids: &[String], project: Option<&str>, now: f64)
                -> Map<String, Value> {
        let mut doc = self.held(root, sources, s, project, now);
        if !ids.is_empty() {
            let kept: Vec<Value> = doc.get("items").and_then(Value::as_array).into_iter().flatten()
                .filter(|r| r.get("id").and_then(Value::as_str).is_some_and(|id| ids.iter().any(|w| w == id)))
                .cloned().collect();
            doc.insert("items".into(), Value::Array(kept));
        }
        doc.insert("planner".into(), json!({"state": "UNKNOWN", "why": format!("no planner is bound to this fleetd ({DIVERGENCE})")}));
        doc
    }

    fn held(&self, root: &Path, sources: &Sources, s: &Settings, project: Option<&str>, now: f64) -> Map<String, Value> {
        let ttl = s.number("plan.hold_s").filter(|t| t.is_finite()).unwrap_or(HOLD_SHIPPED_S);
        {
            let mut hold = self.hold.lock().unwrap_or_else(|e| e.into_inner());
            if let Some((_, _, doc)) = hold.iter().find(|(p, at, _)| p.as_deref() == project && ttl > 0.0 && now - at < ttl) {
                return doc.clone();
            }
            hold.retain(|(_, at, _)| ttl > 0.0 && now - at < ttl);
        }
        let doc = read(root, sources, s, project, now);
        if ttl > 0.0 {
            let mut hold = self.hold.lock().unwrap_or_else(|e| e.into_inner());
            hold.retain(|(p, _, _)| p.as_deref() != project);
            while hold.len() >= HOLD_MAX {
                hold.remove(0);
            }
            hold.push((project.map(str::to_owned), now, doc.clone()));
        }
        doc
    }
}

pub fn read(root: &Path, sources: &Sources, s: &Settings, project: Option<&str>, now: f64) -> Map<String, Value> {
    let mut doc = pull(sources, project);
    // One read of the free lanes and one of the register serve the pool section and the picks, so both say one instant.
    let seats = crate::reading::fresh_headroom(root, now);
    let mut register = crate::capacity::read_register_with_front(root, s);
    if let Ok(ref mut reg) = register {
        crate::capacity::check_recorded_families(reg, s);
    }
    let custody = json!({"state": "UNKNOWN", "why": "custody is not bound", "active": null});
    let digest = sources.digest.as_ref()
        .map_or_else(|| json!({"state": "UNKNOWN", "why": "actuator receipts are not bound", "items": null}), |d| d());
    for (key, value) in [
        ("headroom", headroom(root, s, &seats, &register, now)),
        ("picks", picks(sources, s, &seats, &register, project, now)),
        ("big_asks", json!({"state": "UNKNOWN", "why": GOAL_UNREAD, "records": null})),
        ("gates", json!({"state": "UNKNOWN", "why": GOAL_UNREAD, "items": [], "source": null})),
        ("custody", custody),
        ("feedback", feedback(s)),
        ("reliability", reliability(s)),
        ("observed", Value::Null),
        ("observed_state", json!({"states": false, "why": "no observed-states reader is bound in fleet 0.1 yet"})),
        ("resurfaced", json!({"state": "UNKNOWN", "why": "custody is not bound", "items": null})),
        ("digest", digest),
        ("meld_share", json!({"state": "UNKNOWN", "why": "no meld-share reader is bound to this fleetd", "asks": null, "meld_asks": null, "share": null})),
    ] {
        doc.insert(key.into(), value);
    }
    doc
}

fn pull(sources: &Sources, project: Option<&str>) -> Map<String, Value> {
    let Some(read) = sources.pull.as_ref() else {
        return json!({"state": "UNKNOWN", "why": "no task ledger is bound", "items": null}).as_object().cloned().unwrap_or_default();
    };
    let mut doc = match read(usize::MAX) {
        Value::Object(doc) => doc,
        other => return json!({"state": "UNKNOWN", "why": format!("the task pull answered no document: {other}"), "items": null})
            .as_object().cloned().unwrap_or_default(),
    };
    if let (Some(project), Some(Value::Array(items))) = (project, doc.get_mut("items")) {
        items.retain(|r| r.get("project").and_then(Value::as_str) == Some(project));
    }
    doc
}

fn feedback(s: &Settings) -> Value {
    if s.get("alive.feedback") == Value::Bool(false) {
        return json!({"state": "off", "why": "the feedback control is off (`fleet toggle feedback on`)", "slugs": null});
    }
    json!({"state": "UNKNOWN", "why": "no resident feedback projection is mounted here", "slugs": null})
}

fn reliability(s: &Settings) -> Value {
    let window = s.number("plan.reliability_window_s").filter(|w| w.is_finite() && *w > 0.0).unwrap_or(3600.0);
    let low = s.number("plan.reliability_low").filter(|l| l.is_finite()).unwrap_or(0.75);
    json!({"state": "UNKNOWN", "why": "no reliability reader is bound", "window_s": window, "low": low, "seats": {}})
}

/// What [`crate::reading::fresh_headroom`] answers: the fresh memos and each seat's headroom, or why none read.
type Seats = Result<(Vec<crate::reading::Memo>, std::collections::BTreeMap<String, crate::reading::SeatHeadroom>), String>;
/// The seat register as crate::capacity reads it (each seat's record: its explicit pool, its role).
type Register = Result<std::collections::BTreeMap<String, crate::capacity::Seat>, String>;

/// A seat's register record, when the register read and holds one.
fn record<'a>(register: &'a Register, seat: &str) -> Option<&'a Map<String, Value>> {
    register.as_ref().ok()?.get(seat)?.record.as_ref()?.as_object()
}

fn headroom(root: &Path, s: &Settings, seats: &Seats, register: &Register, now: f64) -> Value {
    let says = crate::rooms::ReaderSays::new(|| crate::usageread::reader_says(s, now));
    let pools = crate::pools::read_pools(&s.path(root, "planner.pace_record"), now,
                                         s.number("planner.pace_record_max_bytes").unwrap_or_default() as u64,
                                         s.number("vendorread.max_age_s").unwrap_or(2400.0), Some(&says));
    let pools = match pools {
        Err(why) => return json!({"state": "UNKNOWN", "rooms": null, "unpooled": null, "why": why, "projected_at": now}),
        Ok(pools) => crate::offboard::drop_pools(pools, s).0,
    };
    let rooms: Vec<&Map<String, Value>> = pools.iter().map(|p| &p.room).collect();
    let mut by_pool: Vec<Vec<Value>> = vec![Vec::new(); rooms.len()];
    let mut unpooled = Vec::new();
    if let Ok((memos, head)) = seats {
        for memo in memos {
            let reg_seat = register.as_ref().ok().and_then(|r| r.get(&memo.name));
            let pool = record(register, &memo.name).and_then(|r| r.get("pool")).and_then(Value::as_str).filter(|p| !p.is_empty());
            let family = memo.family.as_deref().or_else(|| reg_seat.and_then(|x| x.family.as_deref().ok()));
            let project = memo.project.as_deref().or_else(|| reg_seat.and_then(|x| x.project.as_deref()));
            let lane = seat_lane(&memo.name, head.get(&memo.name));
            match window_pool(&memo.name, family, project, pool, &rooms, s) {
                Some(i) => by_pool[i].push(lane),
                None => unpooled.push(lane),
            }
        }
    }
    let rooms: Vec<Value> = rooms.iter().zip(by_pool).map(|(room, lanes)| pool_headroom(room, lanes)).collect();
    json!({"state": "OK", "rooms": rooms, "unpooled": unpooled, "why": null, "projected_at": now,
           "seats_why": seats.as_ref().err()})
}

fn window_pool(name: &str, family: Option<&str>, project: Option<&str>, pool: Option<&str>, rooms: &[&Map<String, Value>],
               s: &Settings) -> Option<usize> {
    let family = family.filter(|f| !f.is_empty())?;
    let canon = crate::modes::family_word(family, s);
    let text = |r: &Map<String, Value>, k: &str| r.get(k).and_then(Value::as_str).map(str::to_owned);
    let claims = |r: &Map<String, Value>, who: &str| r.get("seats").and_then(Value::as_array).is_some_and(|a| a.iter().any(|v| v == who));
    let same_family = |r: &Map<String, Value>| {
        let theirs = text(r, "family");
        theirs.as_deref() == Some(family)
            || theirs.as_deref().is_some_and(|f| crate::modes::family_word(f, s) == canon)
            || claims(r, family)
            || claims(r, &canon)
            || claims(r, name)
    };
    let candidates: Vec<usize> = (0..rooms.len())
        .filter(|&i| rooms[i].get("pool_id").is_some_and(truthy) && !rooms[i].get("quota_group").is_some_and(truthy))
        .collect();
    let homed: Vec<usize> = candidates.iter().copied().filter(|&i| {
        rooms[i].get("homed") == Some(&Value::Bool(true)) && project.is_some_and(|p| text(rooms[i], "project").as_deref() == Some(p))
            && same_family(rooms[i])
    }).collect();
    let mut matches: Vec<usize> = candidates.iter().copied().filter(|&i| match pool {
        Some(p) => text(rooms[i], "pool_id").as_deref() == Some(p) || text(rooms[i], "name").as_deref() == Some(p),
        None => text(rooms[i], "scope").as_deref() == Some("shared") && same_family(rooms[i]),
    }).collect();
    if pool.is_none() && !homed.is_empty() {
        matches = homed;
    }
    if matches.len() > 1 {
        let named: Vec<usize> = matches.iter().copied().filter(|&i| claims(rooms[i], name)).collect();
        let fam: Vec<usize> = matches.iter().copied().filter(|&i| claims(rooms[i], family) || claims(rooms[i], &canon)).collect();
        matches = if !named.is_empty() { named } else if !fam.is_empty() { fam } else { matches };
    }
    match matches.as_slice() {
        [one] if same_family(rooms[*one]) => Some(*one),
        _ => None,
    }
}

fn seat_lane(seat: &str, head: Option<&crate::reading::SeatHeadroom>) -> Value {
    let free = head.and_then(|h| h.free_lanes);
    json!({"seat": seat, "free": free, "running": head.and_then(|h| h.running), "cap": head.and_then(|h| h.cap),
           "why": free.is_none().then_some("no free-lane reading (the resident's slots memo did not read)")})
}

fn picks(sources: &Sources, s: &Settings, seats: &Seats, register: &Register, project: Option<&str>, now: f64) -> Value {
    let unknown = |why: String| json!({"state": "UNKNOWN", "why": why, "items": null, "unpicked": null, "unswitched": null});
    let (memos, head) = match seats {
        Ok((memos, head)) => (memos, head),
        Err(why) => return unknown(format!("no seat's free lanes read ({why})")),
    };
    let Some(read) = sources.tasks.as_ref() else { return unknown("no task fold is bound".into()) };
    let rows = match crate::familyboard::rank_rows(read) {
        Ok(rows) => rows,
        Err(why) => return unknown(format!("the task fold did not read ({why})")),
    };
    let rank = fleetd_tasks::placer::FoldRank::new(&rows, now);
    let (on, _) = fleetd_tasks::placer::switched_on(&s.words("places.projects"));
    let title = |id: &str| rows.iter().find(|r| r["id"].as_str() == Some(id)).map_or(Value::Null, |r| r["title"].clone());
    let seat_project = |seat: &str| {
        memos.iter().find(|m| m.name == seat).and_then(|m| m.project.as_deref())
            .or_else(|| register.as_ref().ok().and_then(|r| r.get(seat)).and_then(|x| x.project.as_deref()))
    };
    let (mut taken, mut items, mut unpicked, mut unswitched) = (std::collections::BTreeSet::new(), Vec::new(), Vec::new(), Vec::new());
    struct PickSeat<'a> {
        seat: &'a str,
        free: i64,
        pos: (usize, usize),
        projects: Vec<String>,
    }
    let mut candidates: Vec<PickSeat<'_>> = Vec::new();
    for (seat, h) in head {
        let Some(free) = h.free_lanes.filter(|f| *f > 0) else { continue };
        let matched: Vec<(usize, usize, String)> = on.iter().enumerate()
            .filter_map(|(pi, (p, names))| names.iter().position(|n| n == seat).map(|si| (pi, si, p.clone())))
            .collect();
        if matched.is_empty() {
            if project.is_none_or(|want| seat_project(seat).is_none_or(|p| p == want)) {
                unswitched.push(json!({"seat": seat, "free": free}));
            }
            continue;
        }
        let scoped: Vec<(usize, usize, String)> = matched.into_iter()
            .filter(|(_, _, p)| project.is_none_or(|want| want == p.as_str()))
            .collect();
        let Some(&(pi, si, _)) = scoped.first() else { continue };
        let projects: Vec<String> = scoped.into_iter().map(|(_, _, p)| p).collect();
        candidates.push(PickSeat { seat: seat.as_str(), free, pos: (pi, si), projects });
    }
    // Match Placer::order: seats with the most free lanes first, ties broken by `places.projects` word order.
    candidates.sort_by(|a, b| b.free.cmp(&a.free).then(a.pos.cmp(&b.pos)).then(a.seat.cmp(b.seat)));
    for PickSeat { seat, free, projects, .. } in candidates {
        // The placer's role test (placer.rs `role_eligible`): an unread register record or role, or a non-worker role,
        // fails closed and is never a build slot.
        let role = match register {
            Err(why) => Err(format!("its role did not read (the register: {why})")),
            Ok(reg) => match reg.get(seat) {
                None => Err("its role did not read (no register record)".to_owned()),
                Some(entry) => match entry.record.as_ref().and_then(Value::as_object) {
                    None => Err("its role did not read (the register record did not read)".to_owned()),
                    Some(rec) => match rec.get("role") {
                        None | Some(Value::Null) => Ok(String::new()),
                        Some(Value::String(r)) => Ok(r.trim().to_owned()),
                        Some(other) => Err(format!("its role did not read (role is not text: {other})")),
                    },
                },
            },
        };
        let why = match role {
            Err(why) => Some(why),
            Ok(role) if !(role.is_empty() || role.eq_ignore_ascii_case("worker")) => Some(format!("its role is {role}, not a worker's (not a build slot)")),
            Ok(_) => None,
        };
        if let Some(why) = why {
            unpicked.push(json!({"seat": seat, "free": free, "why": why}));
            continue;
        }
        match rank.next_up(seat, &projects).into_iter().find(|id| !taken.contains(id)) {
            Some(id) => {
                items.push(json!({"row": id, "seat": seat, "title": title(&id), "free": free}));
                taken.insert(id);
            }
            None => unpicked.push(json!({"seat": seat, "free": free,
                "why": format!("no listed row: no open place:listed row of {} is feasible for it and untaken", projects.join(", "))})),
        }
    }
    json!({"state": "OK", "why": null, "items": items, "unpicked": unpicked, "unswitched": unswitched})
}

fn num(v: Option<&Value>) -> Option<f64> {
    v.filter(|v| v.is_number()).and_then(Value::as_f64).filter(|x| x.is_finite())
}

/// A text member, as Python's `room.get(k) or default` reads it: an absent, null or empty text is the default.
fn text_or<'a>(room: &'a Map<String, Value>, key: &str, default: &'a str) -> &'a str {
    room.get(key).and_then(Value::as_str).filter(|t| !t.is_empty()).unwrap_or(default)
}

fn pool_headroom(room: &Map<String, Value>, seats: Vec<Value>) -> Value {
    let quota = room.get("quota_known") == Some(&Value::Bool(true));
    let left = num(room.get("left_pct")).filter(|_| quota);
    let room_why = left.is_none().then(|| text_or(room, "says", "no pool reading").to_owned());
    let takeable = room.get("takeability_known") == Some(&Value::Bool(true));
    let takeability_why = (!takeable).then(|| text_or(room, "takeability_why", "no account takeability read").to_owned());
    let burn = num(room.get("burn_pct_h"));
    let pace_why = burn.is_none().then(|| text_or(room, "pace_why", "no measured slope").to_owned());
    let mut why = Vec::new();
    if let Some(w) = &room_why {
        why.push(format!("room UNKNOWN ({w})"));
    }
    if let Some(w) = &takeability_why {
        why.push(format!("takeability UNKNOWN ({w})"));
    }
    if let Some(w) = &pace_why {
        why.push(format!("burn pace UNKNOWN ({w})"));
    }
    let reset_h = num(room.get("pace_reset_h")).or_else(|| num(room.get("reset_h")));
    let field = |k: &str| room.get(k).cloned().unwrap_or(Value::Null);
    let pool = room.get("name").filter(|n| truthy(n)).cloned().unwrap_or_else(|| field("pool_id"));
    json!({"pool": pool, "family": field("family"), "scope": field("scope"),
           "room_pct": left, "room_why": room_why,
           "takeability": if room.contains_key("takeability_known") { json!(takeable) } else { Value::Null },
           "takeability_why": takeability_why, "burn_pct_h": burn, "pace_why": pace_why, "reset_h": reset_h,
           "seats": seats, "why": if why.is_empty() { Value::Null } else { json!(why.join("; ")) },
           "says": field("says"), "source": field("source"), "accounts": field("accounts_said")})
}

fn say(v: Option<&Value>) -> String {
    match v {
        None | Some(Value::Null) => "None".into(),
        Some(Value::String(t)) => t.clone(),
        Some(Value::Bool(b)) => if *b { "True" } else { "False" }.into(),
        Some(other) => other.to_string(),
    }
}

/// The first `n` characters, Python's `text[:n]`.
fn cut(text: &str, n: usize) -> String {
    text.chars().take(n).collect()
}

fn pool_lines(headroom: &Value) -> Vec<String> {
    let mut out = vec!["Pool headroom (room, takeability, burn pace per pool; seats' free lanes under their pool):".to_owned()];
    if headroom["state"] != "OK" {
        out.push(format!("  UNKNOWN: {}", headroom.get("why").filter(|w| truthy(w)).map_or("no capacity projection".to_owned(), |w| say(Some(w)))));
        return out;
    }
    let seats_why = headroom.get("seats_why").filter(|w| truthy(w));
    if let Some(w) = seats_why {
        out.push(format!("  seats UNKNOWN ({}): no seat's free lanes were read", say(Some(w))));
    }
    let rooms = headroom["rooms"].as_array().cloned().unwrap_or_default();
    if rooms.is_empty() {
        out.push("  UNKNOWN: the capacity projection holds no pool".into());
    }
    for room in &rooms {
        let label = [&room["pool"], &room["family"]].into_iter().find(|v| truthy(v)).map_or("?".to_owned(), |v| say(Some(v)));
        let room_s = if room["room_why"].is_null() {
            num(room.get("room_pct")).map_or("UNKNOWN".to_owned(), |p| format!("{}%", crate::rooms::g(p)))
        } else {
            format!("UNKNOWN ({})", say(room.get("room_why")))
        };
        let take_s = match room["takeability"] {
            Value::Bool(true) => "takeable".to_owned(),
            Value::Bool(false) => format!("UNKNOWN ({})", say(room.get("takeability_why"))),
            _ => "UNKNOWN".to_owned(),
        };
        let pace_s = if room["pace_why"].is_null() {
            num(room.get("burn_pct_h")).map_or("UNKNOWN".to_owned(), |b| format!("{b:.2}%/h"))
        } else {
            format!("UNKNOWN ({})", say(room.get("pace_why")))
        };
        let reset_s = num(room.get("reset_h")).map_or(String::new(), |h| format!(", reset in {}", fleetd_infra::time::span_hours(h)));
        out.push(format!("  {label}: room {room_s}, takeability {take_s}, burn pace {pace_s}{reset_s}"));
        if truthy(&room["accounts"]) {
            out.push(format!("    accounts: {}", say(room.get("accounts"))));
        }
        let lanes = room["seats"].as_array().cloned().unwrap_or_default();
        out.extend(lanes.iter().map(|lane| format!("    {}: {}", say(lane.get("seat")), lane_text(lane))));
        if lanes.is_empty() && seats_why.is_none() {
            out.push("    no seat draws this pool (a shared family pool)".into());
        }
    }
    for lane in headroom["unpooled"].as_array().into_iter().flatten() {
        out.push(format!("  {} (no single pool is proven its own): {}", say(lane.get("seat")), lane_text(lane)));
    }
    out
}

fn lane_text(lane: &Value) -> String {
    let Some(free) = lane["free"].as_i64() else {
        return format!("UNKNOWN free lanes ({})", say(lane.get("why")));
    };
    let of = |k: &str| lane[k].as_i64().map_or("UNKNOWN".to_owned(), |n| n.to_string());
    format!("{free} free lane{} (running {} of cap {})", if free == 1 { "" } else { "s" }, of("running"), of("cap"))
}

fn pick_lines(picks: &Value) -> Vec<String> {
    if picks["state"] != "OK" {
        return vec![format!("Picks (the placer's claim): UNKNOWN: {}", say(picks.get("why")))];
    }
    let mut out = vec!["Picks (the placer's claim: one listed row per seat with free lanes, in its rank; it places each at its next \
                        pass where places.projects switches the seat on):".to_owned()];
    let items = picks["items"].as_array().cloned().unwrap_or_default();
    for p in &items {
        let title = p["title"].as_str().map_or(String::new(), |t| cut(t, 70));
        out.push(format!("  {} -> {} [{} free] {title}", say(p.get("row")), say(p.get("seat")), say(p.get("free"))));
    }
    if items.is_empty() {
        out.push("  No seat with free width has an eligible queued row.".into());
    }
    for u in picks["unpicked"].as_array().into_iter().flatten() {
        out.push(format!("  {}: {} free, no pick: {}", say(u.get("seat")), say(u.get("free")), say(u.get("why"))));
    }
    let off: Vec<String> = picks["unswitched"].as_array().into_iter().flatten()
        .map(|u| format!("{} ({})", say(u.get("seat")), say(u.get("free")))).collect();
    if !off.is_empty() {
        out.push(format!("  free lanes on seats places.projects does not switch on: {}", off.join(", ")));
    }
    out
}

pub fn lines(doc: &Map<String, Value>) -> Vec<String> {
    let section = |k: &str| doc.get(k).cloned().unwrap_or_else(|| json!({"state": "UNKNOWN", "why": "not read"}));
    let planner = section("planner");
    let mut out = vec![format!("Planner (main's read-out): {}: {}", say(planner.get("state")), say(planner.get("why")))];
    out.extend(pick_lines(&section("picks")));
    out.extend(pool_lines(&section("headroom")));
    let asks = section("big_asks");
    let asks_why = asks.get("why").filter(|w| truthy(w)).map_or(String::new(), |w| format!(": {}", cut(&say(Some(w)), 240)));
    out.push(format!("Big asks (re-checked with the gates, not a gate): {}{asks_why}", say(asks.get("state"))));
    let gates = section("gates");
    out.push(format!("Gates:{}", gates.get("source").filter(|s| truthy(s)).map_or(String::new(), |s| format!(" ({})", say(Some(s))))));
    if gates["state"] == "UNKNOWN" && gates["items"].as_array().is_none_or(Vec::is_empty) {
        out.push(format!("  UNKNOWN: {}", say(gates.get("why"))));
    }
    let rel = section("reliability");
    let rel_why = rel.get("why").filter(|w| truthy(w)).map_or(String::new(), |w| format!(": {}", say(Some(w))));
    out.push(format!("Seat reliability: {}{rel_why}", say(rel.get("state"))));
    let fb = section("feedback");
    out.push(format!("Agent feedback: {}: {}", say(fb.get("state")), say(fb.get("why"))));
    out.push("Priority queue:".into());
    if doc.get("state").and_then(Value::as_str) != Some("ok") {
        out.push(format!("  UNKNOWN: {}", say(doc.get("why"))));
    } else {
        let items = doc.get("items").and_then(Value::as_array).cloned().unwrap_or_default();
        for r in &items {
            let id = r.get("id").map_or("?".to_owned(), |v| say(Some(v)));
            let title = r.get("title").map_or(String::new(), |v| say(Some(v)));
            out.push(format!("  {id} {title}"));
        }
        if items.is_empty() {
            out.push("  No queued work.".into());
        }
        let observed = section("observed_state");
        if !truthy(&observed["states"]) {
            let why = observed.get("why").filter(|w| truthy(w)).map_or("not read".to_owned(), |w| say(Some(w)));
            out.push(format!("Observed: UNKNOWN: {why}"));
        }
    }
    for (label, key, field) in [("Resurfaced deficit rows", "resurfaced", "items"), ("Active custody", "custody", "active"),
                                ("Actuators / digest", "digest", "items")] {
        let part = section(key);
        out.push(format!("{label}:"));
        if part["state"] != "OK" {
            out.push(format!("  UNKNOWN: {}", say(part.get("why"))));
            continue;
        }
        let rows = part[field].as_array().cloned().unwrap_or_default();
        out.extend(rows.iter().map(|row| format!("  {}", dumps_value(row, None, true))));
        if rows.is_empty() {
            out.push("  None.".into());
        }
    }
    let share = section("meld_share");
    out.push(format!("meld share: UNMEASURED ({})", say(share.get("why"))));
    out
}
