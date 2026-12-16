//! `fleet plan [ID...] [--project NAME] [--json]` (gen3 fleetd/queue_pull.py at a760f49072: `plan_args` 334,
//! `cmd_plan` 354, `full_plan` 422, `plan` 1046, `_plan_read` 1084, `full_lines` 490, `text_lines` 1163, `pool_lines` 1116;
//! fleetd/capacity.py `_pool_headroom` 3330; the compat route fleetd/compat_verbs.py:25 and :177, the owner.run route
//! fleetd/ownerops.py:467). One read surface whose sections keep their own three-valued evidence: what reads is printed,
//! what does not says UNKNOWN with its reason, in gen3's order and words.
//!
//! COMPOSED, never reimplemented: the priority queue is duty 8's `pull` (fleetd-tasks custodyserve.rs `Custody::pull`,
//! gen3 queue_pull.pull: board order, owner requests first), the actuator receipts are duty 8's `custody_digest` (gen3
//! `digest_read`), both bound by the front into this duty's sources; the pool headroom is this duty's own pool rooms
//! (crate::pools `read_pools` over `planner.pace_record`, crate::rooms `room`, the same read the lead's hourly row takes in
//! crate::planlead) folded through gen3's `_pool_headroom`.
//!
//! UNBOUND here, each answering gen3's own unbound answer (what gen3 prints with that reader unbound): main's planner
//! read-out (planner.current), custody's census and picks (bind_custody), seat reliability (bind_reliability), the agent
//! feedback projection (bones/feedback.py), the observed states (planobserved), the resurfaced deficit rows
//! (lane_advisor.resurface), the meld share (chatread/meldshare.py), each seat's free lanes under its pool
//! (capacity._seats_room), and the goal loop's gates and big asks (bones/goal.py read_summary), whose UNKNOWN is said
//! as one. ledger/divergences.jsonl `fleet-plan-sections-unbound` records the difference from gen3's composed fleetd.
//!
//! A READ: it claims, files and moves nothing. The answer is held for `plan.hold_s` per project (gen3 task/11843): gen5 has
//! no custody fingerprint bound here, so the hold keys on the project and the TTL alone, gen3's own fallback for a store
//! that cannot say (`_hold_key`).

use crate::board::Sources;
use crate::settings::Settings;
use fleetd_infra::duty::CliAnswer;
use fleetd_infra::json::truthy;
use fleetd_infra::pyjson::dumps_value;
use serde_json::{json, Map, Value};
use std::path::Path;
use std::sync::Mutex;

/// gen3 queue_pull.USAGE.
pub const USAGE: &str = "usage: fleet plan [ID...] [--project NAME] [--json]";
/// gen3 compat_verbs COMPAT_ROUTES' spelling and its replacement, which the compat route's refusal names.
const SPELLING: &str = "fleet plan";
/// gen3 `_HOLD_MAX`: how many held answers (one per project) stand at once. Each holds a whole answer, so the bound is
/// memory, not policy (gen3's own reading).
const HOLD_MAX: usize = 2;
/// gen3 `plan.hold_s`'s shipped bound, kept when the setting does not read as a number (gen3 `plan`: "an unreadable hold
/// setting keeps the shipped bound; it never denies a read").
const HOLD_SHIPPED_S: f64 = 15.0;
/// The declared divergence that owns the sections this duty has no reader for (ledger/divergences.jsonl).
const DIVERGENCE: &str = "ledger/divergences.jsonl fleet-plan-sections-unbound";
/// The goal loop's gates and big asks: gen3 reads them in the same reading (bones/goal.py read_summary), gen5 has no
/// reader of them yet, and the plan says so rather than printing an empty gate list.
const GOAL_UNREAD: &str = "the goal loop's gates and big asks have no reader in fleet 0.1 yet";
/// Each seat's free lanes under its pool (gen3 capacity._seats_room over the free-slots memos): unjoined here.
const SEATS_UNREAD: &str = "no free-slots reader is joined to the plan's pools in fleet 0.1 yet";

/// gen3 `plan_args`: the ids, the project, and the switches; Err names what it refused.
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
    /// The compat route the client takes (`fleet plan` is gen3's alias onto `fleet q compat fleet plan`, compat_verbs.py:177):
    /// a refused argument is one stderr line naming --help at exit 2, `--json` is the answer as one sorted line, and the
    /// exit is 0 when the queue read, else 1.
    pub fn compat(&self, root: &Path, sources: &Sources, args: &[String], now: f64) -> CliAnswer {
        let args = match parse(args) {
            Ok(args) => args,
            Err(why) => return CliAnswer::refuse(2, format!("{SPELLING}: {why}; use {SPELLING} --help")),
        };
        self.answer(root, sources, &args, now)
    }

    /// The owner.run route (gen3 ownerops.py:467 `queue_pull.cmd_plan`): a refused argument names itself and the usage
    /// at exit 2; otherwise the compat route's answer.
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

    /// gen3 `full_plan`: the pull's sections plus the planner's read-out and custody's picks. The held answer is copied
    /// before `ids` narrows it, so a filtered call never narrows the answer the next caller is served.
    pub fn full(&self, root: &Path, sources: &Sources, s: &Settings, ids: &[String], project: Option<&str>, now: f64)
                -> Map<String, Value> {
        let mut doc = self.held(root, sources, s, project, now);
        if !ids.is_empty() {
            let kept: Vec<Value> = doc.get("items").and_then(Value::as_array).into_iter().flatten()
                .filter(|r| r.get("id").and_then(Value::as_str).is_some_and(|id| ids.iter().any(|w| w == id)))
                .cloned().collect();
            doc.insert("items".into(), Value::Array(kept));
        }
        // The two clauses gen5 has no reader for yet are declared in ledger/divergences.jsonl (fleet-plan-sections-unbound):
        // the line says so, pointing at the row, so the reason is on record (task/13852).
        doc.insert("planner".into(), json!({"state": "UNKNOWN", "why": format!("no planner is bound to this fleetd ({DIVERGENCE})")}));
        doc.insert("picks".into(), json!({"state": "UNKNOWN", "why": format!("custody is not bound ({DIVERGENCE})"), "items": null, "trust": null}));
        doc
    }

    /// gen3 `plan`: `read` held for `plan.hold_s` under the project. 0 (or less) reads every call.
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

/// gen3 `_plan_read`: one read surface, each section with its own evidence.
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

/// gen3 `queue_pull.pull(project=)` through duty 8's bound pull: the open rows in its order, those of `project` kept (the
/// filter is per row, so it commutes with duty 8's stable order).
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

/// gen3 `feedback_read`: off when the `feedback` control (`alive.feedback`) is off, else the resident projection's ranking,
/// which no gen5 resident mounts.
fn feedback(s: &Settings) -> Value {
    if s.get("alive.feedback") == Value::Bool(false) {
        return json!({"state": "off", "why": "the feedback control is off (`fleet toggle feedback on`)", "slugs": null});
    }
    json!({"state": "UNKNOWN", "why": "no resident feedback projection is mounted here", "slugs": null})
}

/// gen3 `reliability_read` with no reader bound: neutral scores for no seats, the window and the low line as set
/// (fleetd/reliability.py window_s, low: a window that is not positive reads the hour, an unread low reads 0.75).
fn reliability(s: &Settings) -> Value {
    let window = s.number("plan.reliability_window_s").filter(|w| w.is_finite() && *w > 0.0).unwrap_or(3600.0);
    let low = s.number("plan.reliability_low").filter(|l| l.is_finite()).unwrap_or(0.75);
    json!({"state": "UNKNOWN", "why": "no reliability reader is bound", "window_s": window, "low": low, "seats": {}})
}

/// gen3 `capacity.headroom` over this duty's pool rooms: {state, rooms, unpooled, why, projected_at, seats_why}.
fn headroom(root: &Path, s: &Settings, now: f64) -> Value {
    let says = crate::rooms::ReaderSays::new(|| crate::usageread::reader_says(s, now));
    let pools = crate::pools::read_pools(&s.path(root, "planner.pace_record"), now,
                                         s.number("planner.pace_record_max_bytes").unwrap_or_default() as u64,
                                         s.number("vendorread.max_age_s").unwrap_or(2400.0), Some(&says));
    match pools {
        Err(why) => json!({"state": "UNKNOWN", "rooms": null, "unpooled": null, "why": why, "projected_at": now}),
        Ok(pools) => json!({"state": "OK", "rooms": pools.iter().map(|p| pool_headroom(&p.room)).collect::<Vec<_>>(),
                            "unpooled": [], "why": null, "projected_at": now, "seats_why": SEATS_UNREAD}),
    }
}

/// gen3 capacity `_num`: a finite number (a bool is none).
fn num(v: Option<&Value>) -> Option<f64> {
    v.filter(|v| v.is_number()).and_then(Value::as_f64).filter(|x| x.is_finite())
}

/// A text member, as Python's `room.get(k) or default` reads it: an absent, null or empty text is the default.
fn text_or<'a>(room: &'a Map<String, Value>, key: &str, default: &'a str) -> &'a str {
    room.get(key).and_then(Value::as_str).filter(|t| !t.is_empty()).unwrap_or(default)
}

/// gen3 `_pool_headroom`: one pool's headroom as a value with its reasons. Pure.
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

/// Python's `str()` of a JSON value as gen3's lines print it: a text as is, null as None, a bool as True/False.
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

/// gen3 `pool_lines`: the plan's top section.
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

/// gen3 `full_lines`: the planner's read-out, custody's picks, then `text_lines`.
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
