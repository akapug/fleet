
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
const SEATS_UNREAD: &str = "no free-slots reader is joined to the plan's pools in fleet 0.1 yet";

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
        doc.insert("picks".into(), json!({"state": "UNKNOWN", "why": format!("custody is not bound ({DIVERGENCE})"), "items": null, "trust": null}));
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
    let custody = json!({"state": "UNKNOWN", "why": "custody is not bound", "active": null});
    let digest = sources.digest.as_ref()
        .map_or_else(|| json!({"state": "UNKNOWN", "why": "actuator receipts are not bound", "items": null}), |d| d());
    for (key, value) in [
        ("headroom", headroom(root, s, now)),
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

fn headroom(root: &Path, s: &Settings, now: f64) -> Value {
    let says = crate::rooms::ReaderSays::new(|| crate::usageread::reader_says(s, now));
    let pools = crate::pools::read_pools(&s.path(root, "planner.pace_record"), now,
                                         s.number("planner.pace_record_max_bytes").unwrap_or_default() as u64,
                                         s.number("vendorread.max_age_s").unwrap_or(2400.0), Some(&says));
    match pools {
        Err(why) => json!({"state": "UNKNOWN", "rooms": null, "unpooled": null, "why": why, "projected_at": now}),
        Ok(pools) => json!({"state": "OK", "rooms": crate::offboard::drop_pools(pools, s).0.iter().map(|p| pool_headroom(&p.room)).collect::<Vec<_>>(),
                            "unpooled": [], "why": null, "projected_at": now, "seats_why": SEATS_UNREAD}),
    }
}

fn num(v: Option<&Value>) -> Option<f64> {
    v.filter(|v| v.is_number()).and_then(Value::as_f64).filter(|x| x.is_finite())
}

/// A text member, as Python's `room.get(k) or default` reads it: an absent, null or empty text is the default.
fn text_or<'a>(room: &'a Map<String, Value>, key: &str, default: &'a str) -> &'a str {
    room.get(key).and_then(Value::as_str).filter(|t| !t.is_empty()).unwrap_or(default)
}

fn pool_headroom(room: &Map<String, Value>) -> Value {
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
           "seats": [], "why": if why.is_empty() { Value::Null } else { json!(why.join("; ")) },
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
        if seats_why.is_none() {
            out.push("    no seat draws this pool (a shared family pool)".into());
        }
    }
    out
}

pub fn lines(doc: &Map<String, Value>) -> Vec<String> {
    let section = |k: &str| doc.get(k).cloned().unwrap_or_else(|| json!({"state": "UNKNOWN", "why": "not read"}));
    let planner = section("planner");
    let picks = section("picks");
    let mut out = vec![
        format!("Planner (main's read-out): {}: {}", say(planner.get("state")), say(planner.get("why"))),
        format!("Picks (custody's claim): UNKNOWN: {}", say(picks.get("why"))),
    ];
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
