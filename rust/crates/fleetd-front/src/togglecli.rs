//! `fleet seat toggle [NAME [on|off]] [--json] [--because TEXT]` (gen3 `fleetd/seats/verbs.py:416 toggle` over
//! `fleetd/alive_toggles.py` `api`/`inspect`): the alive switches, read and written through the one fleet settings product
//! (`fleetd-store::settings::products_write::set_key`), so every write takes its catalog check, file lock and
//! `settings-changes.jsonl` ledger line. Bound into duty 2 by the front (`with_toggle`); the seats crate cannot reach the
//! settings writer on its own.
//!
//! `hook.<rung>` toggles are membership of `judge.rungs`, inserted before the first of the catalog default's later rungs
//! (gen3's ordering rule) and removed by exact name.

use fleetd_infra::argv::asks_help;
use fleetd_infra::duty::{Call, CliAnswer, Duty, Refusal, Writes, WORDS_OP};
use fleetd_store::settings::products_write::{SetOpts, WriteResult};
use fleetd_store::settings::{catalog::Catalog, products::Product, val};
use serde_json::{json, Map, Value};
use std::collections::BTreeSet;
use std::path::Path;

const USAGE: &str = "usage: fleet seat toggle [NAME [on|off]] [--json] [--because TEXT]";

struct Spec {
    name: &'static str,
    key: &'static str,
    /// `away.ending_mode`'s "on" word; None means a bool switch.
    on_str: Option<&'static str>,
    producers: &'static [&'static str],
}

const REGISTRY: [Spec; 14] = [
    Spec { name: "headline", key: "away.ending_mode", on_str: Some("headline"), producers: &["hooks:away"] },
    Spec { name: "stop_ending", key: "away.ending_enforced", on_str: None, producers: &["hooks:away"] },
    Spec { name: "notifications", key: "alive.notifications", on_str: None, producers: &["owner-notify"] },
    Spec { name: "mood", key: "alive.mood", on_str: None, producers: &["seats:verbs", "bones:mood"] },
    Spec { name: "teammates", key: "alive.teammates", on_str: None, producers: &["bones:feedback"] },
    Spec { name: "statusline", key: "alive.statusline", on_str: None, producers: &["seat-hooks"] },
    Spec { name: "feedback", key: "alive.feedback", on_str: None, producers: &["queue-pull"] },
    Spec { name: "culture_store", key: "inject.enabled", on_str: None, producers: &["hooks:whisper"] },
    Spec { name: "actuators", key: "actuators.enabled", on_str: None, producers: &["actuators:learn"] },
    Spec { name: "actuators.learn", key: "actuators.learn.enabled", on_str: None, producers: &["actuators:learn"] },
    Spec { name: "actuators.repeat_ask", key: "actuators.repeat_ask.enabled", on_str: None, producers: &["actuators:learn"] },
    Spec { name: "actuators.friction", key: "actuators.friction.enabled", on_str: None, producers: &["actuators:learn"] },
    Spec { name: "actuators.compaction", key: "actuators.compaction.enabled", on_str: None, producers: &["hooks:compaction"] },
    Spec { name: "actuators.recovery", key: "actuators.recovery.enabled", on_str: None, producers: &["bones:feedback"] },
];

fn spec(name: &str) -> Option<&'static Spec> { REGISTRY.iter().find(|s| s.name == name) }

/// gen3 `alive_toggles.enabled`: the switch's own value, and for `actuators.*` the global `actuators.enabled` too.
fn enabled(product: &Product, name: &str) -> Result<bool, String> {
    if let Some(member) = hook_member(name) {
        let value = read(product, "judge.rungs")?;
        let words = value.as_array().ok_or("hook list is not a list of rung names")?;
        return Ok(words.iter().any(|v| v.as_str() == Some(member)));
    }
    let s = spec(name).ok_or("unknown toggle")?;
    let value = read(product, s.key)?;
    let own = match s.on_str { Some(on) => value.as_str() == Some(on), None => value.as_bool() == Some(true) };
    if !own { return Ok(false); }
    if name.starts_with("actuators.") { return Ok(read(product, "actuators.enabled")?.as_bool() == Some(true)); }
    Ok(true)
}

/// The switch's value as the settings product folds it (override, else the catalog default). A read that fails is Err,
/// never the default: an unreadable settings file must not read as the owner's approval (gen3 `_read_shared`'s fault).
fn read(product: &Product, key: &str) -> Result<Value, String> {
    settings_fault(product)?;
    let (doc, fault) = fleetd_store::settings::products::read_file_shared(&product.own_path);
    if let Some(why) = fault { return Err(why); }
    let now = Product::now_secs();
    if let Some(doc) = doc {
        let current = fleetd_store::settings::timed::view(&doc, key, now);
        if current.malformed { return Err("malformed timed override".into()); }
        if let Some(raw) = current.value {
            let entry = product.cat.entry(key).ok_or("unknown toggle key")?;
            if let Some(why) = fleetd_store::settings::catalog::value_error(key, &raw, entry, Some(&product.state_root)) {
                return Err(why);
            }
        }
    }
    product.lookup_at(key, None, now).map(|(v, _)| val::to_serde(&v)).ok_or_else(|| format!("toggle settings unreadable ({key})"))
}

/// Ok when the product's own file is absent (catalog defaults stand) or a JSON object; Err when it is unreadable or not
/// an object, so neither an inspect nor a write treats a broken file as "every switch at its default".
fn settings_fault(product: &Product) -> Result<(), String> {
    match fleetd_infra::fs::read_no_follow(&product.own_path, 4 * 1024 * 1024, false) {
        Ok((bytes, _)) => match serde_json::from_slice::<Value>(&bytes) {
            Ok(Value::Object(_)) => Ok(()),
            _ => Err("toggle settings unreadable".to_owned()),
        },
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(_) => Err("toggle settings unreadable".to_owned()),
    }
}

fn hook_member(name: &str) -> Option<&str> {
    name.strip_prefix("hook.").filter(|r| !r.is_empty() && r.bytes().all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-'))
}

fn entry(product: &Product, name: &str) -> Value {
    if hook_member(name).is_some() {
        return match read(product, "judge.rungs") {
            Ok(value) if value.is_array() => json!({
                "key": "judge.rungs", "value": value, "enabled": enabled(product, name).ok(),
                "status": "observed", "producer": ["fleetd/hooks/rungs"],
            }),
            _ => json!({"key": "judge.rungs", "value": null, "enabled": null, "status": "UNKNOWN"}),
        };
    }
    let Some(s) = spec(name) else { return json!({"value": null, "enabled": null, "status": "UNKNOWN"}) };
    match enabled(product, name) {
        Ok(on) => match read(product, s.key) {
            Ok(value) => json!({"key": s.key, "value": value, "enabled": on, "status": "observed", "producer": s.producers}),
            Err(_) => json!({"key": s.key, "value": null, "enabled": null, "status": "UNKNOWN"}),
        },
        Err(_) => json!({"key": s.key, "value": null, "enabled": null, "status": "UNKNOWN"}),
    }
}

fn inspect(product: &Product, name: Option<&str>) -> Value {
    let mut out = Map::new();
    for s in REGISTRY.iter().filter(|s| name.is_none_or(|n| n == s.name)) {
        out.insert(s.name.to_owned(), entry(product, s.name));
    }
    if let Some(n) = name.filter(|n| hook_member(n).is_some()) {
        out.insert(n.to_owned(), entry(product, n));
    }
    Value::Object(out)
}

/// `judge.rungs` with `member` added (before the first rung the catalog default puts later, gen3's order rule) or removed.
fn rungs_after(current: &Value, member: &str, on: bool, default: &[String]) -> Result<Value, String> {
    let words: Vec<String> = current.as_array().ok_or("hook list is not a list of rung names")?
        .iter().filter_map(|v| v.as_str().map(str::to_owned)).collect();
    if current.as_array().is_some_and(|a| a.len() != words.len()) { return Err("hook list is not a list of rung names".into()); }
    if !on { return Ok(json!(words.into_iter().filter(|w| w != member).collect::<Vec<_>>())); }
    if words.contains(&member.to_owned()) { return Ok(json!(words)); }
    let mut words = words;
    let later: Vec<&str> = match default.iter().position(|d| d == member) { Some(i) => default[i + 1..].iter().map(String::as_str).collect(), None => Vec::new() };
    let at = words.iter().position(|w| later.contains(&w.as_str())).unwrap_or(words.len());
    words.insert(at, member.to_owned());
    Ok(json!(words))
}

fn json_line(v: &Value) -> CliAnswer {
    CliAnswer::out(0, vec![serde_json::to_string(v).unwrap_or_default()])
}

/// `fleet seat toggle` over the fleet settings product at `global` (its `settings.json`).
pub fn seat_toggle(global: &Path, caps: Option<&BTreeSet<String>>, who: &str, args: &[String]) -> CliAnswer {
    let usage = |why: &str| CliAnswer::refuse(2, format!("{why}\n{USAGE}"));
    let (mut words, mut because) = (Vec::new(), None);
    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--because" => {
                let Some(v) = args.get(i + 1) else { return usage("--because wants one value") };
                because = Some(v.clone());
                i += 2;
            }
            "--json" => i += 1,
            w if w.starts_with('-') => return usage(&format!("unknown flag {w}")),
            w => { words.push(w.to_owned()); i += 1; }
        }
    }
    if words.len() > 2 { return usage("name one switch and on|off"); }
    let product = Product::fleet(global, None, Catalog::shipped_fleet());
    let name = words.first().map(String::as_str);
    let action = words.get(1).map(String::as_str).unwrap_or("inspect");
    serve(&product, caps, who, name, action, because.as_deref())
}

fn serve(product: &Product, caps: Option<&BTreeSet<String>>, who: &str, name: Option<&str>, action: &str, because: Option<&str>) -> CliAnswer {
    let usage = |why: &str| CliAnswer::refuse(2, format!("{why}\n{USAGE}"));
    let defaults = product.cat.entry("judge.rungs").and_then(|e| e.get("default")).and_then(val::as_list).unwrap_or_default();
    if let Some(rung) = name.and_then(hook_member) {
        // Every listed rule the release carries, also one it ships off the list (the description of judge.rungs names this door).
        if !defaults.iter().any(|v| v.as_str() == Some(rung)) && !fleetd_hooks::chains::is_listed_rung(rung) {
            return CliAnswer::refuse(2, "unknown toggle".into());
        }
    }
    if action == "inspect" {
        if let Some(n) = name {
            if spec(n).is_none() && hook_member(n).is_none() { return CliAnswer::refuse(2, "unknown toggle".into()); }
        }
        return json_line(&inspect(product, name));
    }
    if action != "on" && action != "off" { return usage("use inspect, on or off with a toggle name"); }
    let Some(n) = name else { return usage("name one switch and on|off") };
    let member = hook_member(n);
    let s = spec(n);
    if s.is_none() && member.is_none() { return CliAnswer::refuse(2, "unknown toggle".into()); }
    if let Err(why) = settings_fault(product) { return CliAnswer::refuse(2, format!("{why}; nothing was written")); }
    let key = s.map_or("judge.rungs", |s| s.key);
    let grant = product.cat.authority_of(key).and_then(|a| a.get("write")).and_then(val::Value::as_str).unwrap_or("settings.set");
    if !fleetd_seats::identity::has_capability(caps, grant) {
        let refusal = json!({"status": "refused", "reason": format!("missing capability {grant}")});
        return CliAnswer::out(1, vec![refusal.to_string()]);
    }
    // Do not overwrite an intervening edit to the shared list computed below.
    let expected_version = member.map(|_| product.version());
    let (key, value) = match (s, member) {
        (Some(s), _) => {
            let v = match s.on_str { Some(on) => json!(if action == "on" { on } else { "off" }), None => json!(action == "on") };
            (s.key, v)
        }
        (None, Some(member)) => {
            let default: Vec<String> = defaults.iter().filter_map(|v| v.as_str().map(str::to_owned)).collect();
            let current = match read(product, "judge.rungs") { Ok(v) => v, Err(why) => return CliAnswer::refuse(2, why) };
            match rungs_after(&current, member, action == "on", &default) {
                Ok(v) => ("judge.rungs", v),
                Err(why) => return CliAnswer::refuse(2, why),
            }
        }
        (None, None) => return CliAnswer::refuse(2, "unknown toggle".into()),
    };
    let opts = SetOpts { expected_version, because: because.unwrap_or("explicit optional-feature toggle"), ends_elsewhere: true, ..SetOpts::default() };
    let admit = |_k: &str| if fleetd_seats::identity::has_capability(caps, grant) { Ok(()) } else { Err(format!("missing capability {grant}")) };
    let result = product.set_key(key, val::from_serde(&value), who, &opts, &admit);
    let (status, rc, lines, notes) = match result {
        WriteResult::Wrote { rc, out, err, .. } => (if rc == 0 { "observed" } else { "refused" }, rc.min(i64::from(i32::MAX)) as i32, out, err),
        WriteResult::Unchanged(line) => ("observed", 0, vec![line], Vec::new()),
        WriteResult::Refused(why) | WriteResult::AdmitDenied(why) => ("refused", 1, Vec::new(), vec![why]),
        WriteResult::VersionConflict => ("refused", 1, Vec::new(), vec!["version conflict".to_owned()]),
        WriteResult::UnknownKey(k) => ("refused", 1, Vec::new(), vec![format!("{k} is not a settings key")]),
    };
    let mut body = Map::new();
    body.insert("status".into(), json!(status));
    if !lines.is_empty() { body.insert("lines".into(), json!(lines)); }
    if !notes.is_empty() { body.insert("notes".into(), json!(notes)); }
    body.insert("toggles".into(), inspect(product, Some(n)));
    CliAnswer::out(rc, vec![serde_json::to_string(&Value::Object(body)).unwrap_or_default()])
}

/// The two settings words routed through cli.run (settings.* has its own protocol).
pub(crate) struct Switches(pub std::sync::Arc<fleetd_store::SettingsDuty>);

const TOGGLE_USAGE: &str = "usage: fleet toggle [FEATURE [on|off|status]] [--json]";
const INJECT_CUT: &str = "usage: fleet injectbudget is cut 11-07; the calibration pass's morning file (arc/plans/rule-calibration-*.md, setting calibrate.morning_file) prices each whisper rule";

fn toggle_args(args: &[String]) -> impl Iterator<Item = &str> {
    args.iter().map(String::as_str).filter(|s| *s != "--json")
}

impl Duty for Switches {
    fn number(&self) -> u8 { 11 }
    fn ops(&self) -> &[&'static str] { &[] }
    fn verbs(&self) -> &[&'static str] { &["toggle", "injectbudget"] }
    fn writes(&self, op: &str) -> Option<Writes> {
        (op == WORDS_OP).then_some(|req| {
            let words = fleetd_infra::duty::words(req).unwrap_or_default();
            matches!(words.split_first(), Some((verb, args)) if verb == "toggle" && !asks_help(args)
                && matches!(toggle_args(args).nth(1), Some("on" | "off")))
        })
    }
    fn call(&self, call: &Call<'_>) -> Result<Value, Refusal> {
        let caller = call.caller.ok_or_else(|| Refusal::new("authentication_required"))?;
        let words = call.words();
        let Some((verb, args)) = words.split_first().filter(|_| call.op == WORDS_OP) else {
            return Err(Refusal::new("unsupported_operation"));
        };
        let reply = match verb.as_str() {
            "injectbudget" if asks_help(args) => CliAnswer::out(0, vec![INJECT_CUT.into()]),
            "injectbudget" => CliAnswer::refuse(2, INJECT_CUT.into()),
            "toggle" if asks_help(args) => CliAnswer::out(0, vec![TOGGLE_USAGE.into()]),
            "toggle" => {
                let Some(product) = self.0.fold().get("fleet") else {
                    return Ok(CliAnswer::refuse(1, "fleet toggle: settings unavailable".into()).to_value());
                };
                let caps = fleetd_seats::identity::capability_set(fleetd_seats::identity::Subject::Context(caller));
                let words: Vec<_> = toggle_args(args).collect();
                let (name, action) = match words.as_slice() {
                    [] => (None, "inspect"),
                    [name] | [name, "status"] => (Some(*name), "inspect"),
                    [name, action @ ("on" | "off")] => (Some(*name), *action),
                    _ => return Ok(CliAnswer::refuse(2, TOGGLE_USAGE.into()).to_value()),
                };
                let mut answer = serve(product, caps.as_ref(), call.caller_text("name").unwrap_or(""), name, action, None);
                // Gen3's actuator verb reports a refused mutation on stderr; seat toggle has its own envelope.
                if answer.rc != 0 && !answer.lines.is_empty() { answer.notes.append(&mut answer.lines); }
                answer
            }
            _ => return Err(Refusal::new("unsupported_operation")),
        };
        Ok(reply.to_value())
    }
}
