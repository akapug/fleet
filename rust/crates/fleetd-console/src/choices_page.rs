
use crate::backing::{PageData, SourceReport};
use crate::decisions::{stamp_epoch, DecisionStore};
use crate::owner_writes::{e400, e409, e503, owner_admit, set_setting, settings_product, take_back, WriteRes};
use crate::press::{form, END};
use crate::render::esc;
use fleetd_infra::time::{UtcTimestamp, Zone};
use fleetd_store::settings::products::Product;
use fleetd_store::settings::products_write::SetOpts;
use fleetd_store::settings::{choices, cli::parse_cli_value, val};
use serde_json::{json, Map, Value};
use std::fmt::Write as _;
use std::path::Path;

fn word<'a>(of: &'a Value, field: &str) -> &'a str { of[field].as_str().unwrap_or_default() }

fn list<'a>(of: &'a Value, field: &str) -> &'a [Value] { of[field].as_array().map_or(&[], Vec::as_slice) }

/// An offered value as a press sends it.
fn sent(offer: &Value) -> String { offer["value"].as_str().map_or_else(|| offer["value"].to_string(), str::to_owned) }

/// The choices as his own door may change them.
fn shown(product: &Product, project: Option<&str>) -> Result<Value, String> {
    let admit = owner_admit(product);
    choices::read(product, project, &|key, _, _| admit(key))
}

pub(crate) fn read(store: Option<&DecisionStore>, query: &Map<String, Value>) -> PageData {
    let project = query.get("project").and_then(Value::as_str).filter(|p| !p.is_empty());
    let doc = store.ok_or_else(|| "this console has no settings bound".to_owned())
        .and_then(|s| settings_product(s).map_err(|(_, why)| word(&why, "error").to_owned()))
        .and_then(|product| shown(&product, project));
    match doc {
        Ok(Value::Object(facts)) => PageData::ready(vec![SourceReport::ready("choices", Path::new("fleet settings"), true, 0)], facts),
        Ok(_) => PageData::unknown(SourceReport::unknown("choices", Path::new("fleet settings"), true, "no object")),
        Err(why) => PageData::unknown(SourceReport::unknown("choices", Path::new("fleet settings"), true, why)),
    }
}

/// `press`: the reader is the owner, signed in, on a page that may write.
pub(crate) fn draw(data: &PageData, press: bool, project: &str, zone: &Zone) -> String {
    let time = |v: &Value| crate::look_feed::stamp(v.as_str().and_then(stamp_epoch).unwrap_or(f64::NAN), Product::now_secs(), zone);
    let choice = |c: &Value| {
        let (key, press) = (word(c, "key"), press && c["may"] == true);
        let mut out = format!(r#"<article class="gd" id="choice-{0}" data-choice="{0}"><h3>{1}</h3>"#, esc(key), esc(word(c, "title")));
        // A visitor's copy has no sentence and no name in it (signed::hide): only the title stands.
        if !word(c, "says").is_empty() { let _ = write!(out, "<p>{}</p>", esc(word(c, "says"))); }
        if !c["until"].is_null() { let _ = write!(out, r#"<p class="sub">Until {}.</p>"#, time(&c["until"])); }
        if let Some(p) = c["project"].as_str() { let _ = write!(out, r#"<p class="sub">Only in {}.</p>"#, esc(p)); }
        let open = |id: &str, more: Value| {
            let mut fixed = json!({"key": key, "expected": c["version"], "project": project});
            if let (Some(f), Value::Object(m)) = (fixed.as_object_mut(), more) { f.extend(m); }
            form("/api/owner/settings", &format!("choice{id}:{key}"), &fixed)
        };
        if press {
            out.push_str(&open("", json!({})));
            for o in list(c, "offers").iter().filter(|o| o["ends"].is_null()) {
                let _ = write!(out, r#"<button name="value" value="{}" data-empty aria-pressed="{}" title="{}">{}</button>"#, esc(&sent(o)), o["value"] == c["value"], esc(word(o, "says")), esc(word(o, "button")));
            }
            out.push_str(END);
            for o in list(c, "offers").iter().filter(|o| o["ends"].is_array()) {
                out.push_str(&open("-for", json!({"value": sent(o)})));
                for h in list(o, "ends") {
                    let _ = write!(out, r#"<button name="hours" value="{h}" data-as="number" title="{}">{} for {h} hour{}</button>"#, esc(word(o, "says")), esc(word(o, "button")), if *h == json!(1) { "" } else { "s" });
                }
                out.push_str(END);
            }
            if let Some(own) = c["other"].as_object() {
                let limit = |f: &str| own[f].as_f64().map_or_else(String::new, |n| format!(r#" {f}="{n}""#));
                let kind = match own["type"].as_str() { Some("int") => r#"type="number" step="1""#, Some("number") => r#"type="number" step="any""#, _ => r#"autocapitalize="off""# };
                let _ = write!(out, r#"{}<label>Another{} <input name="value" {kind}{}{} required></label><button>Set</button>{END}"#, open("-own", json!({})), Some(word(&c["other"], "unit")).filter(|u| !u.is_empty()).map_or_else(String::new, |u| format!(" number of {}", esc(u))), limit("min"), limit("max"));
            }
        } else if !word(c, "who").is_empty() {
            let _ = write!(out, r#"<p class="sub">{} can change this.</p>"#, esc(word(c, "who")));
        }
        if !word(&c["changed"], "by").is_empty() { let _ = write!(out, r#"<p class="sub">Last changed by {}, {}.</p>"#, esc(word(&c["changed"], "by")), time(&c["changed"]["at"])); }
        if press && c["after"].is_object() {
            let _ = write!(out, r#"{}<button>Take back</button><span class="sub">Then: {}</span>{END}"#, open("-back", json!({"value": null, "take_back": true})), esc(word(&c["after"], "says")));
        }
        out + "</article>"
    };
    let groups: String = data.facts.get("groups").and_then(Value::as_array).into_iter().flatten().map(|g| {
        let notes: String = list(g, "notes").iter().filter_map(Value::as_str).map(|n| format!(r#"<p class="sub">{}</p>"#, esc(n))).collect();
        format!(r#"<h2>{}</h2><div class="gds">{}{notes}</div>"#, esc(word(g, "group")), list(g, "choices").iter().map(choice).collect::<String>())
    }).collect();
    let unread = data.sources.iter().find_map(|s| s.why.as_deref()).map_or_else(String::new, |why| format!(r#"<p class="notice warn">The choices were not read: {}.</p>"#, esc(why)));
    format!(r#"<section class="panel" data-view="choices"><h1>Choices</h1>{unread}{groups}</section>"#)
}

/// One press: `expected` is the version of the choice his page showed; a choice that reads otherwise now stands as it is.
pub(crate) fn press(store: &DecisionStore, product: &Product, payload: &Map<String, Value>) -> WriteRes {
    let said = |field: &str| payload.get(field).and_then(Value::as_str).unwrap_or_default();
    let (key, project) = (said("key"), Some(said("project")).filter(|p| !p.is_empty()));
    // The settings' own version is read before the choice, so a write between this read and the lock is a conflict there.
    let version = product.version().map_err(e503)?;
    let now = || -> Result<Value, (u16, Value)> {
        let doc = shown(product, project).map_err(e503)?;
        let found = list(&doc, "groups").iter().flat_map(|g| list(g, "choices")).find(|c| c["key"] == key).cloned();
        found.ok_or_else(|| e400("That is not one of the choices; nothing was changed."))
    };
    let seen = now()?;
    if seen["version"] != said("expected") {
        return Err(e409("It changed since this page was read; nothing was changed.", "stale"));
    }
    let because = "his press on the Choices page";
    if payload.get("take_back") == Some(&json!(true)) {
        take_back(store, product, key, project, because, version)?;
    } else {
        let raw = payload.get("value").and_then(Value::as_str).ok_or_else(|| e400("A choice needs its value; nothing was changed."))?;
        let hours = payload.get("hours").filter(|h| !h.is_null());
        let offer = list(&seen, "offers").iter().find(|o| sent(o) == raw);
        if !offer.map_or(!seen["other"].is_null() && hours.is_none(), |o| hours.map_or(o["ends"].is_null(), |h| list(o, "ends").contains(h))) {
            return Err(e400("That is not one of the offered values; nothing was changed."));
        }
        let until = hours.and_then(Value::as_f64).and_then(|h| UtcTimestamp::from_unix_parts((Product::now_secs() + h * 3600.0) as i64, 0)).map(UtcTimestamp::format_utc_seconds);
        let kind = product.cat.entry(key).and_then(|e| e.get("type")).and_then(val::Value::as_str).unwrap_or("text");
        let opts = SetOpts { project, because, until: until.as_deref(), follow_default: true, expected_version: Some(version), ends_elsewhere: true, ..SetOpts::default() };
        set_setting(store, product, key, &val::to_serde(&parse_cli_value(kind, raw, false)), &opts)?;
    }
    let now = now()?;
    // The page draws the new sentence itself; beside the button one word is enough.
    Ok(json!({"ok": true, "key": key, "value": now["value"], "says": now["says"], "said": "Done."}))
}

#[cfg(test)]
mod tests {
    use super::*;
    use fleetd_store::settings::catalog::Catalog;
    use fleetd_store::settings::cli::cli_choices;
    use std::path::PathBuf;

    /// A fleet home with a catalog of the test's own: one key, a choice by its block alone.
    fn made_up(name: &str) -> (PathBuf, DecisionStore, Product) {
        let root = std::env::temp_dir().join(format!("choices-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        for dir in ["_global", "garden"] { std::fs::create_dir_all(root.join(dir)).unwrap(); }
        let cat = Catalog::from_json_str(r#"{"keys": {"hose.rest_h": {"type": "int", "default": 2, "min": 0, "max": 9, "scope": "project", "choice": {"group": "Watering", "title": "The hose",
            "code": "hose.rs:1", "says": [{"value": 0, "button": "Never", "says": "The hose never rests."}, {"value": 1}], "other": "The hose rests for {}.", "unit": "hours"}},
            "hose.open": {"type": "bool", "default": true, "authority": {"write": "seats.manage"}, "choice": {"group": "Water", "title": "The tap", "code": "tap.rs:1", "says": [{"value": true, "button": "Open", "says": "It runs."}, {"value": false, "button": "Shut", "says": "It is dry."}]}},
            "hose.path": {"type": "bool", "default": true, "authority": {"write": "seats.manage"}},
            "hose.key": {"type": "bool", "default": true, "authority": {"write": "tool_secrets.grant"}, "choice": {"group": "Water", "title": "The key", "code": "key.rs:1", "says": [{"value": true, "button": "On", "says": "It has one."}, {"value": false, "button": "Off", "says": "It has none."}]}},
            "hose.night": {"type": "bool", "default": true, "choice": {"group": "Water", "title": "At night", "code": "night.rs:1", "says": [{"value": true, "button": "On", "says": "It runs at night."}, {"value": false, "button": "Off", "ends": [1, 4], "says": "It rests at night."}]}}}}"#).unwrap();
        assert!(cat.entry_warnings().is_empty(), "{:?}", cat.entry_warnings());
        let global = root.join("_global");
        (root.clone(), DecisionStore::new(global.clone(), root.join("chat"), root), Product::fleet(&global, None, cat))
    }

    fn set(product: &Product, value: i64, project: Option<&str>, until: Option<&str>) {
        let opts = SetOpts { project, until, because: "a test", ..SetOpts::default() };
        let done = product.set_key("hose.rest_h", val::from_serde(&json!(value)), "seat-a", &opts, &|_| Ok(()));
        assert!(matches!(done, fleetd_store::settings::products_write::WriteResult::Wrote { .. }), "{done:?}");
    }

    fn page(product: &Product, project: &str) -> (Value, String) {
        let doc = shown(product, Some(project).filter(|p| !p.is_empty())).unwrap();
        let html = draw(&PageData::ready(Vec::new(), doc.as_object().unwrap().clone()), true, project, &Zone::local());
        (list(&doc, "groups").iter().find(|g| g["group"] == "Watering").unwrap()["choices"][0].clone(), html)
    }

    /// danger: refusal: a choice that reads one way on his page and another way in a seat's terminal is pressed on a wrong word.
    #[test]
    fn a_choice_declared_in_the_catalog_alone_reads_the_same_on_page_command_and_json() {
        let (root, _, product) = made_up("same");
        set(&product, 1, None, Some("2099-01-02T03:04:05Z"));
        let (choice, html) = page(&product, "");
        assert_eq!((&choice["value"], &choice["source"], &choice["until"]), (&json!(1), &json!("host"), &json!("2099-01-02T03:04:05Z")));
        let ask = |argv: &[&str]| cli_choices(&product, &argv.iter().map(|a| (*a).to_owned()).collect::<Vec<_>>(), &|_, _, _| Ok(())).unwrap().1.join("\n");
        let json: Value = serde_json::from_str(&ask(&["--json"])).unwrap();
        assert!(list(&json, "groups").iter().any(|g| g["choices"][0] == choice), "{json}");
        let (text, version) = (ask(&[]), word(&choice, "version"));
        for said in ["Watering", "The hose", "The hose rests for 1 hour.", "2099-01-02T03:04:05Z", "seat-a", version, "The hose rests for 2 hours."] {
            assert!(text.contains(said) && html.contains(said), "{said}: {text}\n{html}");
        }
        assert!(text.contains("hose.rest_h = 1, host") && html.contains(r#"value="1" data-empty aria-pressed="true""#), "{text}\n{html}");
        let _ = std::fs::remove_dir_all(root);
    }

    /// danger: refusal: his own page refuses him a choice of seats.manage, or hands him a key of it that is no choice, or a secret.
    #[test]
    fn he_may_press_a_choice_of_seats_manage_and_nothing_else_it_guards() {
        let (root, store, product) = made_up("right");
        let seen = |key: &str| list(&shown(&product, None).unwrap(), "groups").iter().flat_map(|g| list(g, "choices")).find(|c| c["key"] == key).cloned().unwrap_or_default();
        let shut = |key: &str| press(&store, &product, json!({"key": key, "expected": seen(key)["version"], "value": "false"}).as_object().unwrap());
        for key in ["hose.path", "hose.key"] {
            assert!(seen(key)["may"] != true && shut(key).is_err(), "{key}");
            assert!(set_setting(&store, &product, key, &json!(false), &SetOpts { because: "a test", ..SetOpts::default() }).is_err(), "{key}");
            assert_eq!(product.lookup(key, None).unwrap().0, val::from_serde(&json!(true)), "{key}");
        }
        assert_eq!(seen("hose.open")["may"], true);
        assert_eq!(shut("hose.open").unwrap()["says"], "It is dry.");
        // What is offered for some hours only is never set without its end, nor for other hours.
        let rest = |hours: Value| press(&store, &product, json!({"key": "hose.night", "expected": seen("hose.night")["version"], "value": "false", "hours": hours}).as_object().unwrap());
        assert!(shut("hose.night").is_err() && rest(json!(9)).is_err() && seen("hose.night")["value"] == true);
        assert_eq!(rest(json!(4)).unwrap()["says"], "It rests at night.");
        assert!(seen("hose.night")["until"].is_string() && seen("hose.night")["after"]["value"] == true, "{}", seen("hose.night"));
        let _ = std::fs::remove_dir_all(root);
    }

    /// danger: lost-data: taking a project's choice back would take the host's with it, or promise the shipped value.
    #[test]
    fn take_back_takes_out_one_layer() {
        let (root, store, product) = made_up("back");
        set(&product, 5, None, None);
        set(&product, 7, Some("garden"), None);
        let back = |project: &str| {
            let (choice, html) = page(&product, project);
            assert!(html.contains(&format!("Then: {}", word(&choice["after"], "says"))), "{html}");
            let body = json!({"key": "hose.rest_h", "expected": choice["version"], "project": project, "value": null, "take_back": true});
            let answer = press(&store, &product, body.as_object().unwrap()).unwrap();
            assert_eq!(answer["says"], choice["after"]["says"], "it reads what the page said it would");
            answer["value"].clone()
        };
        assert_eq!(back("garden"), 5);
        assert_eq!(product.lookup("hose.rest_h", None).unwrap().0, val::from_serde(&json!(5)), "the host's own value stands");
        // A trial over his standing value: the whole layer goes, not the trial alone.
        set(&product, 8, None, Some("2099-01-02T03:04:05Z"));
        assert_eq!(back(""), 2);
        assert!(page(&product, "").0["after"].is_null(), "nothing is left to take back");
        let _ = std::fs::remove_dir_all(root);
    }
}
