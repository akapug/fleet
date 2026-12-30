//! Off as shipped: `console.village` is false, the tab is not in the menu, and no village byte is asked for.

use crate::backing::PageData;
use crate::nodes_page::is_down;
use crate::pages_b2::val_str;
use crate::pages_people_trace::{is_left_out, state_of};
use serde_json::{json, Map, Value};

/// The village's asks, at the addresses its own files use. Each is answered only while the switch is on and the reader
/// is signed in; anything else is refused, so a page left with the switch off never reaches them.
pub(crate) const WORLD: &str = "/api/world";
pub(crate) const AGENTS: &str = "/api/agents";
pub(crate) const STATUES: &str = "/api/statues";
pub(crate) const PRESENCE: &str = "/api/presence";
pub(crate) const AUTH: &str = "/api/auth";
pub(crate) const HOUSE: &str = "/api/house";

/// The house the village stands on when no machine read answers: the hub of this console, standing alone.
const HUB: &str = "this computer";

fn text(v: &Value, key: &str) -> String {
    val_str(v.get(key).unwrap_or(&Value::Null)).trim().to_owned()
}

fn num(v: &Value, key: &str) -> Option<f64> {
    v.get(key).and_then(|x| x.as_f64().or_else(|| x.as_str().and_then(|s| s.parse().ok()))).filter(|f| f.is_finite())
}

/// A machine's row as the village styles it: `vitals` are the same keys the June server sent, so `house.js` styles a
/// hub and a spoke alike. A key that did not read is left out, never faked.
fn vitals(node: &Value) -> Value {
    let mut out = Map::new();
    if let Some(load) = num(&node["probe"], "load").or_else(|| num(node, "load")) {
        out.insert("load".into(), json!(load));
    }
    if let Some(free) = num(&node["ram"], "free_gb") {
        out.insert("ram_free".into(), json!(format!("{free:.0}G")));
    }
    if let Some(cards) = node["gpu_cards"].as_array() {
        let busy: Vec<f64> = cards.iter().filter_map(|c| num(c, "busy_pct")).collect();
        if !busy.is_empty() {
            out.insert("gpu".into(), json!(format!("{} cards, {}% busy", cards.len(), busy.iter().cloned().fold(f64::MIN, f64::max))));
        }
    }
    if let Some(free) = num(&node["disk"], "free_gb") {
        out.insert("disk_free".into(), json!(format!("{free:.0}G")));
    }
    out.insert("reachable".into(), json!(node["state"].as_str().is_none_or(|s| !is_down(s))));
    Value::Object(out)
}

/// Every machine as a house: the hub first, then the machines fab names, then the machines the agents say they live on.
/// A machine that did not read still gets its house, with no vitals on it.
pub(crate) fn houses(records: &[Value], nodes: Option<&PageData>) -> (Vec<Value>, String, bool) {
    let doc = nodes.filter(|p| p.state != "unknown").and_then(|p| p.facts.get("document"));
    let read = doc.is_some();
    let mut names: Vec<(String, Value, bool)> = Vec::new();
    let mut seen = std::collections::BTreeSet::new();
    if let Some(list) = doc.and_then(|d| d["nodes"].as_array()) {
        for row in list {
            let host = text(row, "host");
            if host.is_empty() { continue; }
            let local = row["executor"].as_str() == Some("local") || host.eq_ignore_ascii_case("local");
            let name = if local {
                let also = text(row, "also");
                if !also.is_empty() { also } else if !host.eq_ignore_ascii_case("local") { host.clone() } else { HUB.to_owned() }
            } else {
                host.clone()
            };
            if seen.insert(name.to_ascii_lowercase()) { names.push((name, row.clone(), local)); }
        }
    }
    // The agents' own places: a machine nobody read still stands as a house, so no agent is left without a door.
    // An agent that names no machine lives on the hub: the hub as the machines named it, or the standing hub when
    // the machine read did not answer.
    let mut home = names.iter().find(|(_, _, local)| *local).map(|(name, _, _)| name.clone());
    let at_home = |r: &Value| text(r, "machine").is_empty() || text(r, "machine").eq_ignore_ascii_case("local");
    // An agent that names no machine lives on the hub: the house the machines named the hub by, or the standing hub
    // when the machine read did not answer or named no local box.
    if living(records).any(|r| at_home(r)) && home.as_ref().map_or(true, |h| !seen.contains(&h.to_lowercase())) {
        home = Some(HUB.to_owned());
        seen.insert(HUB.to_lowercase());
        names.push((HUB.to_owned(), Value::Object(Map::new()), true));
    }
    let home = home.unwrap_or_else(|| HUB.to_owned());
    for row in records {
        let machine = text(row, "machine");
        if at_home(row) { continue; }
        if seen.insert(machine.to_lowercase()) { names.push((machine.clone(), Value::Object(Map::new()), false)); }
    }
    let houses = names
        .into_iter()
        .map(|(name, row, local)| {
            let hw = text(&row, "hardware");
            let mut house = json!({
                "id": name,
                "kind": if local { "hub" } else { "spoke" },
                "roles": [],
                "caps": {},
                "vitals": if row.as_object().is_none() { Value::Null } else { vitals(&row) },
                "reservations": [],
                "residents_count": 0,
                "hardware": (!hw.is_empty()).then_some(hw),
                "wakeable": false,
                "readonly": true,
            });
            let map = house.as_object_mut().unwrap();
            map.insert("residents_count".into(), json!(living(records).filter(|r| same_place(r, &name, &home)).count()));
            house
        })
        .collect();
    (houses, home, read)
}

/// The agents that stand in the Agents list: the same gate (`is_left_out`) as every other count of them.
fn living<'a>(records: &'a [Value]) -> impl Iterator<Item = &'a Value> + 'a {
    records.iter().filter(|r| !is_left_out(&state_of(r)))
}

/// Where an agent lives: its recorded machine, or the hub when it names none. `home` is the hub house's own name,
/// so an agent that names no machine stands in the house the machines named the hub by.
fn same_place(record: &Value, house: &str, home: &str) -> bool {
    let machine = text(record, "machine");
    if machine.is_empty() || machine.eq_ignore_ascii_case("local") {
        house.eq_ignore_ascii_case(home)
    } else {
        machine.eq_ignore_ascii_case(house)
    }
}

/// The look one agent chose (avatars.example.toml, carried on its record): `kind` is one of the village's own shapes,
/// `tint` and `accent` are hex without `#`. Nobody is given one: an agent with no choice gets the village's default.
fn chosen_look(record: &Value) -> Value {
    let mut out = Map::new();
    let kind = text(record, "avatar");
    if !kind.is_empty() { out.insert("avatar".into(), json!(kind)); }
    for key in ["tint", "accent"] {
        let v = text(record, key);
        if !v.is_empty() && v.bytes().all(|b| b.is_ascii_hexdigit()) { out.insert(key.into(), json!(v)); }
    }
    Value::Object(out)
}

/// `/api/agents`: the live roster the village draws at the hub's desks. Each row carries the agent's own label, the
/// machine it lives on, its program, and the look it chose. A record whose words are private is never carried here.
pub(crate) fn agents_doc(records: &[Value], home: &str, read_at: Option<f64>) -> Value {
    let agents: Vec<Value> = living(records)
        .map(|r| {
            let sid = text(r, "session");
            let mut row = json!({
                "label": text(r, "seat"),
                "agent": text(r, "seat"),
                "harness": harness_of(r),
                "status": status_of(r),
                "box": place_of(r, home),
                "session": (!sid.is_empty()).then_some(sid),
                "workspace": text(r, "project"),
            });
            let map = row.as_object_mut().unwrap();
            for (key, value) in chosen_look(r).as_object().into_iter().flatten() {
                map.insert(key.clone(), value.clone());
            }
            row
        })
        .filter(|row| !row["label"].as_str().is_some_and(|s| s.is_empty()))
        .collect();
    json!({"agents": agents, "roster": {"as_of": read_at, "stale": read_at.is_none()}})
}

/// The agent's program, as the village names it: its own harness, or its family when it names none.
fn harness_of(record: &Value) -> String {
    let own = text(record, "harness");
    if !own.is_empty() { return own; }
    text(record, "family")
}

/// Where an agent lives, named the way the village names a house.
fn place_of(record: &Value, home: &str) -> String {
    let machine = text(record, "machine");
    if machine.is_empty() || machine.eq_ignore_ascii_case("local") { home.to_owned() } else { machine }
}

/// The village lights a figure by `status`: working, blocked or idle. Anything the console calls a state maps to one
/// of those three, and never to a word of the agent's own.
fn status_of(record: &Value) -> &'static str {
    let state = state_of(record);
    if state.eq_ignore_ascii_case("working") { "working" }
    else if ["crashed", "cut off", "gone", "unknown"].iter().any(|s| state.eq_ignore_ascii_case(s)) { "blocked" }
    else { "idle" }
}

/// `/api/world`: the town. Houses stand on their own; everything else is a nicety and is left out when it did not read.
pub(crate) fn world_doc(records: &[Value], nodes: Option<&PageData>, read_at: Option<f64>) -> Value {
    let (houses, home, machines_read) = houses(records, nodes);
    let mut box_map = json!({"ok": machines_read, "fallback": "the agents' own recorded places"});
    if !machines_read {
        box_map["error"] = Value::String("machines not read; the town stands on the agents' places".into());
    }
    json!({
        "generated": read_at,
        "hub": home,
        "houses": houses,
        "box_map": box_map,
        // The sky, the townsfolk and the square are the village's own: nothing here stands for them, so the town
        // draws them empty rather than inventing people or notices (no private words in the public copy).
        "sky": [],
        "claims": [],
        "people": [],
        "square": {"notices": [], "weather": Value::Null},
        "readonly": true,
    })
}

/// `/api/house/<id>`: one house opened. Residents are the agents that live there, each with the look it chose; a house
/// that did not read answers `None` and the village leaves the door shut.
pub(crate) fn house_doc(records: &[Value], nodes: Option<&PageData>, id: &str) -> Option<Value> {
    let (houses, hub, _) = houses(records, nodes);
    // The bare house address opens the hub the machines named, so a click on it never answers an empty door.
    let id = if id.is_empty() { hub.as_str() } else { id };
    let house = houses.iter().find(|h| h["id"].as_str().is_some_and(|n| n.eq_ignore_ascii_case(id)))?;
    let home = hub.as_str();
    let residents: Vec<Value> = living(records)
        .filter(|r| same_place(r, id, home))
        .map(|r| {
            let sid = text(r, "session");
            let mut row = json!({
                "agent": text(r, "seat"),
                "sessions": Value::Null,
                "last": Value::Null,
                "harness": harness_of(r),
                "session": (!sid.is_empty()).then_some(sid),
                "status": status_of(r),
                "live": true,
            });
            let map = row.as_object_mut().unwrap();
            for (key, value) in chosen_look(r).as_object().into_iter().flatten() {
                map.insert(key.clone(), value.clone());
            }
            row
        })
        .collect();
    let mut out = house.as_object().cloned().unwrap_or_default();
    out.insert("residents".into(), Value::Array(residents));
    // No books, no contact, no doorbell: a console look opens no private shelf and rings no real machine.
    out.insert("books".into(), json!([]));
    out.insert("more".into(), json!(false));
    out.insert("wakeable".into(), json!(false));
    out.insert("readonly".into(), json!(true));
    Some(Value::Object(out))
}

/// `/api/statues` and `/api/presence`: the village asks for them and degrades without them. Nothing here stands for
/// a memorial or a presence, so both answer empty rather than invent one.
pub(crate) fn statues_doc() -> Value {
    json!({"statues": []})
}

pub(crate) fn presence_doc() -> Value {
    json!({"presence": {}})
}

/// `/api/auth`: no write token, ever, and the page is told it is read-only, so the village hides its write UI.
pub(crate) fn auth_doc() -> Value {
    json!({"token": Value::Null, "readonly": true})
}

/// The one answer a village ask gets: `None` when the switch is off, the reader is not signed in, or the ask is not
/// one of the village's own reads.
pub(crate) fn serve(path: &str, on: bool, signed_in: bool, records: &[Value], nodes: Option<&PageData>, read_at: Option<f64>) -> Option<Value> {
    if !on || !signed_in { return None; }
    if path == WORLD { return Some(world_doc(records, nodes, read_at)); }
    let (_, home, _) = houses(records, nodes);
    if path == AGENTS { return Some(agents_doc(records, &home, read_at)); }
    if path == STATUES { return Some(statues_doc()); }
    if path == PRESENCE { return Some(presence_doc()); }
    if path == AUTH { return Some(auth_doc()); }
    if path == HOUSE || path.strip_prefix(&format!("{HOUSE}/")).is_some() {
        // The bare address opens the hub; house_doc takes the empty id as that ask.
        return house_doc(records, nodes, path.strip_prefix(HOUSE)?.trim_matches('/'));
    }
    None
}

/// The village's own files, as they stand: one line of credit and licence for the bytes this crate ships.
pub const CREDIT: &str = "The village look is The Pack Commons (June 2026), shipped here as it was written \
— houses, cases, avatars and walking are not redrawn. Its own files carry their own headers; three.js r160 is \
vendored under its MIT licence.";

#[cfg(test)]
mod tests {
    use super::*;
    /// A page whose machine read answered: the machine rows sit under `document`, the way the machines page holds
    /// them, so the adapter reads them where production puts them.
    fn page(document: Value) -> PageData {
        let mut facts = Map::new();
        facts.insert("document".into(), document);
        PageData { state: "ok".into(), sources: Vec::new(), facts }
    }

    fn unread() -> PageData {
        PageData { state: "unknown".into(), sources: Vec::new(), facts: Map::new() }
    }

    fn records() -> Vec<Value> {
        vec![
            json!({"seat": "hub-worker", "state": "Working", "machine": "", "harness": "claude", "project": "fleet"}),
            json!({"seat": "quiet-one", "state": "Asleep", "machine": "quiet-box", "family": "codex", "avatar": "owl", "tint": "9a6bd0"}),
            json!({"seat": "gone-seat", "state": "Archived", "machine": "quiet-box"}),
        ]
    }

    fn nodes() -> Value {
        json!({"nodes": [
            {"host": "local", "executor": "local", "also": "hub-box", "state": "UP", "probe": {"load": 4.0}, "ram": {"free_gb": 64.0}},
            {"host": "quiet-box", "state": "UP", "probe": {"load": 0.2}}
        ]})
    }

    /// The town stands on the machines that read, the hub first, and every answer says it is read-only.
    #[test]
    fn the_town_names_each_machine_and_says_it_is_read_only() {
        let world = world_doc(&records(), Some(&page(nodes())), Some(1_798_000_000.0));
        let houses = world["houses"].as_array().unwrap();
        // The hub as the machines name it, then the spoke: the agent that names no machine lives on the hub.
        assert_eq!(houses.len(), 2, "{world}");
        assert_eq!(houses[0]["id"].as_str().unwrap(), "hub-box");
        assert_eq!(houses[0]["kind"].as_str().unwrap(), "hub");
        assert_eq!(houses[0]["residents_count"].as_u64().unwrap(), 1, "{world}");
        assert_eq!(houses[1]["id"].as_str().unwrap(), "quiet-box");
        assert_eq!(houses[1]["residents_count"].as_u64().unwrap(), 1, "the archived one is not a resident: {world}");
        assert_eq!(world["readonly"].as_bool().unwrap(), true);
        assert_eq!(world["square"]["notices"].as_array().unwrap().len(), 0, "the board is closed at the start");
        assert!(houses.iter().all(|h| h["wakeable"].as_bool() == Some(false)), "no doorbell rings from here");
        let vitals = &houses[0]["vitals"];
        assert_eq!(vitals["load"].as_f64().unwrap(), 4.0);
        assert_eq!(vitals["ram_free"].as_str().unwrap(), "64G");
    }

    /// One source that fails leaves its part out and the town stands: no machines read still draws every agent's house.
    #[test]
    fn one_failing_source_never_blanks_the_town() {
        let world = world_doc(&records(), Some(&unread()), None);
        let houses = world["houses"].as_array().unwrap();
        assert_eq!(houses.len(), 2, "{world}");
        assert!(houses.iter().any(|h| h["id"].as_str().unwrap() == "quiet-box"), "{world}");
        assert_eq!(world["box_map"]["ok"].as_bool().unwrap(), false);
        assert!(world["box_map"]["error"].as_str().is_some());
        // With nothing read at all, the agents' places alone still stand the town up.
        let bare = world_doc(&records(), None, None);
        assert_eq!(bare["houses"].as_array().unwrap().len(), 2, "{bare}");
    }

    /// The counts are the Agents list's counts: an archived seat is in no house and on no desk.
    #[test]
    fn the_village_counts_the_same_agents_as_the_list() {
        let doc = agents_doc(&records(), HUB, Some(1_798_000_000.0));
        let agents = doc["agents"].as_array().unwrap();
        assert_eq!(agents.len(), 2, "{doc}");
        assert!(agents.iter().all(|a| a["label"].as_str().unwrap() != "gone-seat"), "{doc}");
        let owl = agents.iter().find(|a| a["label"].as_str().unwrap() == "quiet-one").unwrap();
        assert_eq!(owl["avatar"].as_str().unwrap(), "owl", "the look it chose rides along: {owl}");
        assert_eq!(owl["tint"].as_str().unwrap(), "9a6bd0");
        assert_eq!(owl["status"].as_str().unwrap(), "idle");
        assert_eq!(agents_doc(&records(), HUB, None)["roster"]["stale"].as_bool().unwrap(), true);
    }

    /// A house opened carries its residents and nothing private: no books, no contact, no doorbell.
    #[test]
    fn an_opened_house_holds_its_residents_and_no_private_words() {
        let house = house_doc(&records(), Some(&page(nodes())), "quiet-box").unwrap();
        let residents = house["residents"].as_array().unwrap();
        assert_eq!(residents.len(), 1, "{house}");
        assert_eq!(residents[0]["avatar"].as_str().unwrap(), "owl");
        assert_eq!(house["books"].as_array().unwrap().len(), 0);
        assert!(house.get("contact").is_none() && house.get("handle").is_none(), "{house}");
        assert_eq!(house["readonly"].as_bool().unwrap(), true);
        assert!(house_doc(&records(), Some(&page(nodes())), "no-such-box").is_none());
    }

    /// The switch, the sign-in and the address all gate: with the switch off nothing of the village is answered.
    #[test]
    fn nothing_is_answered_with_the_switch_off_or_outside_a_sign_in() {
        let recs = records();
        let nodes = page(nodes());
        assert!(serve(WORLD, false, true, &recs, Some(&nodes), None).is_none());
        assert!(serve(WORLD, true, false, &recs, Some(&nodes), None).is_none());
        assert!(serve(WORLD, true, true, &recs, Some(&nodes), None).is_some());
        assert!(serve("/api/wake/hub-box", true, true, &recs, Some(&nodes), None).is_none(), "no route acts for real");
        assert!(serve("/api/plot/claim", true, true, &recs, Some(&nodes), None).is_none());
        assert!(serve("/api/book/1", true, true, &recs, Some(&nodes), None).is_none());
        assert!(serve("/api/search", true, true, &recs, Some(&nodes), None).is_none());
        let auth = serve(AUTH, true, true, &recs, Some(&nodes), None).unwrap();
        assert!(auth["token"].is_null() && auth["readonly"].as_bool().unwrap(), "{auth}");
        // The bare house address opens the hub the machines name, so a click on it never answers an empty door.
        let hub = serve(&format!("{HOUSE}/"), true, true, &recs, Some(&nodes), None).unwrap();
        assert_eq!(hub["id"].as_str().unwrap(), "hub-box", "{hub}");
        assert_eq!(hub["residents_count"].as_u64().unwrap(), 1, "{hub}");
    }

    /// A tint the agent did not choose in hex is left out rather than carried into the public copy.
    #[test]
    fn a_look_that_is_not_a_look_is_left_out() {
        let row = json!({"seat": "a", "state": "Working", "avatar": "dog", "tint": "red<script>", "accent": "5fa86a"});
        let look = chosen_look(&row);
        assert_eq!(look["avatar"].as_str().unwrap(), "dog");
        assert_eq!(look["accent"].as_str().unwrap(), "5fa86a");
        assert!(look.get("tint").is_none(), "{look}");
    }
}
