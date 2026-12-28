//! `"choice": {"group", "title", "code", "says": [{"value", "button", "says"}], "other", "unit"}`. A number offers a few values and
//! takes any other: "other" is its sentence, "{}" the value with its unit, and an offered number without words of its own
//! uses it. A number without "other" takes only what it offers, each with its own words. An offer with "ends": [1, 4] is pressed for
//! one of these many hours and never without an end. `"choice": {"group", "code", "note", "none"}` on a words key is no choice but a line under the group: "note", "{}"
//! its words, or "none" while it has none.

use std::collections::BTreeMap;

use fleetd_infra::crypto::{hex_encode, sha256};
use serde_json::{json, Value as Json};

use super::catalog::{self, Catalog};
use super::products::{self, Layer, Product, Resolved};
use super::val::{self, Value};

/// Whether the reader may put the second value where the first one is, by the judges the write itself asks.
pub type May<'a> = &'a dyn Fn(&str, &Value, &Value) -> Result<(), String>;

fn text<'v>(of: &'v Value, field: &str) -> &'v str {
    of.get(field).and_then(Value::as_str).map(str::trim).unwrap_or_default()
}

fn offers(block: &Value) -> &[Value] {
    block.get("says").and_then(val::as_list).unwrap_or_default()
}

/// A value as a person reads it: "1 hour", "6 hours"; a word stays the word.
fn amount(block: &Value, value: &Value) -> String {
    let unit = text(block, "unit");
    match val::as_f64(value) {
        Some(n) if unit == "seconds" && n > 0.0 && n % 3600.0 == 0.0 => format!("{} hours", n / 3600.0),
        Some(n) if !unit.is_empty() => format!("{} {}", val::repr_py(value), if n == 1.0 { unit.trim_end_matches('s') } else { unit }),
        _ => value.as_str().map_or_else(|| val::repr_py(value), str::to_owned),
    }
}

/// The sentence that holds while the key has this value; empty when the block has none for it.
fn sentence(block: &Value, value: &Value) -> String {
    let own = offers(block).iter().find(|o| o.get("value").is_some_and(|v| val::py_eq(v, value))).map(|o| text(o, "says")).unwrap_or_default();
    let other = if block.get("other").is_some() { text(block, "other") } else { "It is {}, set by a command." };
    if own.is_empty() { other.replace("{}", &amount(block, value)) } else { own.to_owned() }
}

/// Why an entry's "choice" block may not be shown to a person: a value without its sentence, or an offer the key refuses.
pub(super) fn entry_error(key: &str, entry: &Value) -> Option<String> {
    let block = entry.get("choice")?;
    let bad = |why: String| Some(format!("{key} choice {why}"));
    let kind = text(entry, "type");
    if let Some(field) = ["group", "code"].into_iter().find(|f| text(block, f).is_empty()) {
        return bad(format!("needs {field:?}"));
    }
    if kind == "words" {
        let (note, none) = (text(block, "note"), text(block, "none"));
        return if note.contains("{}") || note.is_empty() && !none.is_empty() { None } else { bad("needs \"note\", one line with {} for its words, or \"none\", the line while it has none".into()) };
    }
    if text(block, "title").is_empty() {
        return bad("needs \"title\"".into());
    }
    let (offered, free) = (offers(block), !matches!(kind, "bool" | "choice") && block.get("other").is_some());
    let must: Vec<Value> = match kind {
        "bool" => vec![Value::Bool(true), Value::Bool(false)],
        "choice" => entry.get("choices").and_then(val::as_list).unwrap_or_default().to_vec(),
        "int" | "number" | "text" if text(block, "other").contains("{}") => entry.get("default").filter(|d| d.as_str() == Some("")).cloned().into_iter().collect(),
        "int" | "number" if !free => entry.get("default").cloned().into_iter().collect(),
        "int" | "number" | "text" => return bad("needs \"other\", its sentence for any value, with {} for it".into()),
        _ => return bad(format!("does not take a key of type {kind}")),
    };
    if let Some(v) = must.iter().find(|v| !offered.iter().any(|o| o.get("value").is_some_and(|w| val::py_eq(w, v)))) {
        return bad(format!("says nothing for {}", val::repr_py(v)));
    }
    if offered.is_empty() {
        return bad("offers no value".into());
    }
    offered.iter().find_map(|o| {
        let Some(v) = o.get("value") else { return bad("has an offer with no value".into()) };
        let worded = !text(o, "says").is_empty() && !text(o, "button").is_empty();
        if !(worded || free && val::as_f64(v).is_some()) {
            return bad(format!("says nothing for {}", val::repr_py(v)));
        }
        if o.get("ends").is_some_and(|e| val::as_list(e).is_none_or(|all| all.is_empty() || all.iter().any(|h| val::as_f64(h).is_none_or(|h| h < 1.0)))) {
            return bad(format!("has no hours in the \"ends\" of {}", val::repr_py(v)));
        }
        catalog::value_error(key, v, entry, None).and_then(|why| bad(format!("offers a value the key refuses: {why}")))
    })
}

pub(super) fn any(cat: &Catalog) -> bool {
    cat.keys.values().any(|e| e.get("choice").is_some())
}

/// Every choice by group, for all of fleet or, with `project`, the ones a project may answer for itself.
pub fn read(product: &Product, project: Option<&str>, may: May<'_>) -> Result<Json, String> {
    let layers = product.preload_layers(project);
    let of_project = project.and_then(|p| product.project_override_path(p)).and_then(|path| products::read_file_shared(&path).1);
    if let Some(why) = layers.unread().map(str::to_owned).or(of_project) {
        return Err(format!("the settings file {why}"));
    }
    let now = Product::now_secs();
    let mut groups: BTreeMap<&str, (Vec<Json>, Vec<String>)> = BTreeMap::new();
    for (key, entry) in product.cat.keys.iter().filter(|(k, _)| project.is_none() || product.cat.is_project_scoped(k)) {
        let Some(block) = entry.get("choice").filter(|_| entry_error(key, entry).is_none()) else { continue };
        let Some((value, source)) = product.lookup_with_layers(key, project, Some(&layers), now) else { continue };
        let group = groups.entry(text(block, "group")).or_default();
        if let Some(words) = val::as_list(&value) {
            let words: Vec<&str> = words.iter().filter_map(Value::as_str).collect();
            // A word that is itself a list with commas (a group of names) is set apart from the next.
            let line = if words.is_empty() { text(block, "none").to_owned() } else { text(block, "note").replace("{}", &words.join(if words.iter().any(|w| w.contains(',')) { "; " } else { ", " })) };
            if !line.is_empty() { group.1.push(line); }
            continue;
        }
        group.0.push(one(product, project, (key, entry, block), (value, source), may));
    }
    Ok(json!({"groups": groups.into_iter().map(|(group, (choices, notes))| json!({"group": group, "choices": choices, "notes": notes})).collect::<Vec<_>>()}))
}

fn one(product: &Product, project: Option<&str>, (key, entry, block): (&str, &Value, &Value), (value, source): (Value, String), may: May<'_>) -> Json {
    let now = Resolved::of(key, value.clone(), source);
    // What "Take back" takes out is the value this very layer holds, never one that came from beneath it.
    let here = match project { Some(_) => now.layer == Layer::Project, None => now.source.starts_with("override") };
    let after = here.then(|| product.without_layer(key, project)).flatten();
    let after = after.map(|v| json!({"value": val::to_serde(&v), "says": sentence(block, &v)}));
    let rows = |of: Option<&str>| super::swings::changes_of(&product.changes_path(), product.name, key, of);
    let mut changes = rows(project);
    if project.is_some() && now.layer != Layer::Project { changes.extend(rows(None)); }
    let field = |row: &Json, names: [&str; 2]| names.iter().find_map(|n| row[*n].as_str()).unwrap_or_default().to_owned();
    let changed = changes.iter().max_by_key(|r| field(r, ["ts", "ts"])).map(|r| json!({"by": field(r, ["who", "by"]), "at": field(r, ["ts", "ts"])}));
    let offered = offers(block).iter().filter_map(|o| o.get("value").map(|v| (o, v)));
    let allowed = offered.clone().any(|(_, v)| !val::py_eq(v, &value) && may(key, &value, v).is_ok());
    let offered: Vec<Json> = offered.map(|(o, v)| {
        let button = Some(text(o, "button")).filter(|b| !b.is_empty()).map_or_else(|| amount(block, v), str::to_owned);
        json!({"value": val::to_serde(v), "button": button, "says": sentence(block, v), "ends": o.get("ends").map(val::to_serde)})
    }).collect();
    let limit = |f: &str| entry.get(f).map_or(Json::Null, val::to_serde);
    let free = block.get("other").map(|_| json!({"type": text(entry, "type"), "unit": text(block, "unit"), "min": limit("min"), "max": limit("max")}));
    // What he saw: the value, where it comes from with its end, and what taking it back would leave.
    let seen = json!([now.value, now.source, after]).to_string();
    let owner = product.lookup("chat.owner_names", None).and_then(|(v, _)| Some(val::as_list(&v)?.first()?.as_str()?.to_owned())).unwrap_or_else(|| "The owner".to_owned());
    let who = match product.cat.authority_of(key).and_then(|a| a.get("write")).and_then(Value::as_str) {
        Some("seats.manage") => format!("{owner}, or an agent with the right seats.manage,"),
        Some(right) if !matches!(right, "identity.add" | "settings.set") => format!("An agent with the right {right}"),
        _ => owner,
    };
    json!({
        "key": key, "title": text(block, "title"), "says": sentence(block, &value), "value": now.value,
        "source": match now.layer { Layer::Project => "project", Layer::Host => "host", _ => "shipped" },
        "project": project.filter(|_| now.layer == Layer::Project), "until": now.until, "version": hex_encode(&sha256(&[seen.as_bytes()]))[..12],
        "changed": changed, "may": allowed, "who": who, "after": after, "offers": offered, "other": free,
    })
}

/// The choices as a terminal shows them: the page's own words, and the command that changes each.
pub(super) fn lines(product: &str, doc: &Json) -> Vec<String> {
    let said = |v: &Json, f: &str| v[f].as_str().unwrap_or_default().to_owned();
    let list = |v: &Json, f: &str| v[f].as_array().cloned().unwrap_or_default();
    let mut out = Vec::new();
    for group in list(doc, "groups") {
        out.push(said(&group, "group"));
        for c in list(&group, "choices") {
            out.push(format!("  {}: {}", said(&c, "title"), said(&c, "says")));
            if let Some(end) = c["until"].as_str() { out.push(format!("    Until {end}.")); }
            if let Some(p) = c["project"].as_str() { out.push(format!("    Only in {p}.")); }
            if c["changed"].is_object() { out.push(format!("    Last changed by {}, {}.", said(&c["changed"], "by"), said(&c["changed"], "at"))); }
            if c["after"].is_object() { out.push(format!("    Taken back: {}", said(&c["after"], "says"))); }
            let offers: Vec<String> = list(&c, "offers").iter().map(|o| format!("{} = {}{}", o["value"], said(o, "button"), if o["ends"].is_array() { ", with --until" } else { "" })).collect();
            out.push(match c["may"] == true {
                true => format!("    Change it: {product} settings set {} VALUE --because WHY ({}{})", said(&c, "key"), offers.join(", "), if c["other"].is_object() { ", or another" } else { "" }),
                false => format!("    {} can change this.", said(&c, "who")),
            });
            out.push(format!("    {} = {}, {}, version {}", said(&c, "key"), c["value"], said(&c, "source"), said(&c, "version")));
        }
        out.extend(list(&group, "notes").iter().filter_map(Json::as_str).map(|n| format!("  {n}")));
    }
    out
}

#[cfg(test)]
mod tests {
    use super::super::ops::{Fold, Server};
    use super::super::CallerGate;
    use super::*;
    use std::sync::Arc;

    /// danger: refusal: a seat that may give a new project its first gate command would be shown a button that replaces a
    /// standing one, or be told no where it may.
    #[test]
    fn a_seat_reads_its_own_right_in_each_project() {
        let root = std::env::temp_dir().join(format!("choices-right-{}", std::process::id()));
        for (project, held) in [("_global", "{}"), ("new", "{}"), ("old", r#"{"land.gate_cmd": "make check"}"#)] {
            std::fs::create_dir_all(root.join(project)).unwrap();
            std::fs::write(root.join(project).join("settings.json"), held).unwrap();
        }
        let cat = Catalog::from_json_str(r#"{"keys": {"land.gate_cmd": {"type": "text", "default": "", "empty_ok": true, "scope": "project", "authority": {"write": "identity.add"},
            "choice": {"group": "Landing", "title": "The check", "code": "x.rs:1", "other": "Runs {}.", "says": [{"value": "", "button": "None", "says": "No check."}, {"value": "make test", "button": "Tests", "says": "Runs the tests."}]}}}}"#).unwrap();
        assert!(cat.entry_warnings().is_empty(), "{:?}", cat.entry_warnings());
        let fold = Fold { fleet: None, fab: Some(Product::fab(&root, None, Arc::new(cat))) };
        let caller = json!({"name": "seat-a", "seat_id": "s-1", "capabilities": ["settings.set", "seats.manage"]});
        let gate = CallerGate::from_caller(&caller, &fold);
        let server = Server { fold: &fold, who: "seat-a", gate: Some(&gate) };
        let ask = |op: &str, more: Json| {
            let mut req = json!({"product": "fab"});
            req.as_object_mut().unwrap().extend(more.as_object().unwrap().clone());
            val::to_serde(&server.dispatch(op, &val::from_serde(&req)))
        };
        let shown = |project: &str| -> Json {
            let answer = ask("settings.cli_read", json!({"argv": ["--json", "--project", project]}));
            serde_json::from_str::<Json>(answer["data"]["out"][0].as_str().unwrap_or_else(|| panic!("{answer}"))).unwrap()["groups"][0]["choices"][0].clone()
        };
        let set = |project: &str| ask("settings.set", json!({"key": "land.gate_cmd", "value": "make test", "project": project, "because": "a test"}))["ok"] == true;
        assert_eq!((shown("new")["may"].clone(), shown("old")["may"].clone()), (json!(true), json!(false)));
        assert_eq!((set("new"), set("old")), (true, false), "the door answers as the choice said");
        assert_eq!(shown("new")["says"], "Runs the tests.");
        let _ = std::fs::remove_dir_all(root);
    }
}
