//! Off as shipped: `console.village` is false, the tab is not in the menu, and no village byte is asked for.

use crate::backing::PageData;
use crate::nodes_page::is_down;
use crate::pages_b2::val_str;
use crate::pages_people_trace::{village_agents, VillageAgent};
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

#[cfg(test)]
fn records_page(records: &[Value]) -> PageData {
    let mut facts = Map::new();
    facts.insert("records".into(), Value::Array(records.to_vec()));
    PageData { state: "ok".into(), sources: Vec::new(), facts }
}

/// A machine's row as the village styles it: `vitals` are the same keys the June server sent, so `house.js` styles a
/// hub and a spoke alike. A key that did not read is left out, never faked; a machine with neither a known state nor
/// probe numbers answers `Null` so the client marks it `unknown`.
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
    if let Some(state) = node["state"].as_str().map(str::trim).filter(|s| !s.is_empty() && !s.eq_ignore_ascii_case("unknown")) {
        out.insert("reachable".into(), json!(!is_down(state)));
    }
    if out.is_empty() { Value::Null } else { Value::Object(out) }
}

fn at_home(machine: &str) -> bool {
    machine.is_empty() || machine.eq_ignore_ascii_case("local")
}

/// Where an agent lives: its recorded machine, or the hub when it names none. `home` is the hub house's own name,
/// so an agent that names no machine stands in the house the machines named the hub by.
fn same_place(agent: &VillageAgent, house: &str, home: &str) -> bool {
    if at_home(&agent.machine) {
        house.eq_ignore_ascii_case(home)
    } else {
        agent.machine.eq_ignore_ascii_case(house)
    }
}

/// Where an agent lives, named the way the village names a house.
fn place_of(machine: &str, home: &str) -> String {
    if at_home(machine) { home.to_owned() } else { machine.to_owned() }
}

fn insert_look(map: &mut Map<String, Value>, a: &VillageAgent) {
    if !a.avatar.is_empty() { map.insert("avatar".into(), json!(a.avatar)); }
    if !a.face.is_empty() { map.insert("face".into(), json!(a.face)); }
    if !a.tint.is_empty() { map.insert("tint".into(), json!(a.tint)); }
    if !a.accent.is_empty() { map.insert("accent".into(), json!(a.accent)); }
}

/// Every machine as a house: the hub first, then the machines fab names, then the machines living agents say they live
/// on. Left-out seats (`agents_of`) never spawn phantom houses.
fn houses_from_agents(agents: &[VillageAgent], nodes: Option<&PageData>) -> (Vec<Value>, String, bool) {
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
    let mut home = names.iter().find(|(_, _, local)| *local).map(|(name, _, _)| name.clone());
    if agents.iter().any(|a| at_home(&a.machine)) && home.as_ref().map_or(true, |h| !seen.contains(&h.to_lowercase())) {
        home = Some(HUB.to_owned());
        seen.insert(HUB.to_lowercase());
        names.push((HUB.to_owned(), Value::Object(Map::new()), true));
    }
    let home = home.unwrap_or_else(|| HUB.to_owned());
    for a in agents {
        if at_home(&a.machine) { continue; }
        if seen.insert(a.machine.to_lowercase()) { names.push((a.machine.clone(), Value::Object(Map::new()), false)); }
    }
    let houses = names
        .into_iter()
        .map(|(name, row, local)| {
            let hw = text(&row, "hardware");
            let here: Vec<&VillageAgent> = agents.iter().filter(|a| same_place(a, &name, &home)).collect();
            let active = here.iter().filter(|a| a.active).count();
            let needs_help = here.iter().filter(|a| a.needs_help).count();
            let resting = here.iter().filter(|a| a.resting).count();
            json!({
                "id": name,
                "kind": if local { "hub" } else { "spoke" },
                "roles": [],
                "caps": {},
                "vitals": if row.as_object().is_none_or(|m| m.is_empty()) { Value::Null } else { vitals(&row) },
                "reservations": [],
                "residents_count": here.len(),
                "active_count": active,
                "needs_help_count": needs_help,
                "resting_count": resting,
                "blocked_count": needs_help,
                "awake_count": active,
                "asleep_count": resting,
                "hardware": (!hw.is_empty()).then_some(hw),
                "wakeable": false,
                "readonly": true,
            })
        })
        .collect();
    (houses, home, read)
}

/// `/api/agents`: the exact living roster from the Agents page (`pages_people_trace::agents_of` and `AgentRow::word()`),
/// with exact matching counts (`all`, `active`, `needs_help`, `resting`).
fn agents_doc_from(agents: &[VillageAgent], home: &str, read_at: Option<f64>) -> Value {
    let active_n = agents.iter().filter(|a| a.active).count();
    let help_n = agents.iter().filter(|a| a.needs_help).count();
    let resting_n = agents.iter().filter(|a| a.resting).count();
    let rows: Vec<Value> = agents
        .iter()
        .map(|a| {
            let mut row = json!({
                "label": a.seat,
                "agent": a.seat,
                "harness": a.harness,
                "state": a.state_word,
                "status": a.state_word,
                "active": a.active,
                "needs_help": a.needs_help,
                "working": a.working,
                "resting": a.resting,
                "awake": a.active,
                "blocked": a.needs_help,
                "box": place_of(&a.machine, home),
                "session": (!a.session.is_empty()).then_some(a.session.as_str()),
                "project": a.project,
                "workspace": a.project,
            });
            insert_look(row.as_object_mut().unwrap(), a);
            row
        })
        .collect();
    json!({
        "agents": rows,
        "counts": { "all": agents.len(), "active": active_n, "needs_help": help_n, "resting": resting_n },
        "roster": {"as_of": read_at, "stale": read_at.is_none()},
    })
}

/// `/api/world`: the town. Houses stand on their own; everything else is a nicety and is left out when it did not read.
fn world_doc_from(agents: &[VillageAgent], nodes: Option<&PageData>, read_at: Option<f64>) -> Value {
    let (houses, home, machines_read) = houses_from_agents(agents, nodes);
    let mut box_map = json!({"ok": machines_read, "fallback": "the agents' own recorded places"});
    if !machines_read {
        box_map["error"] = Value::String("machines not read; the town stands on the agents' places".into());
    }
    json!({
        "generated": read_at,
        "hub": home,
        "houses": houses,
        "box_map": box_map,
        "sky": [],
        "claims": [],
        "people": [],
        "square": {"notices": [], "weather": Value::Null},
        "readonly": true,
    })
}

/// `/api/house/<id>`: one house opened. Residents are the living agents that live there, carrying the Agents page's
/// exact state words; a house that did not read answers `None` and the village leaves the door shut.
fn house_doc_from(agents: &[VillageAgent], nodes: Option<&PageData>, id: &str) -> Option<Value> {
    let (houses, hub, _) = houses_from_agents(agents, nodes);
    let id = if id.is_empty() { hub.as_str() } else { id };
    let house = houses.iter().find(|h| h["id"].as_str().is_some_and(|n| n.eq_ignore_ascii_case(id)))?;
    let home = hub.as_str();
    let residents: Vec<Value> = agents
        .iter()
        .filter(|a| same_place(a, id, home))
        .map(|a| {
            let mut row = json!({
                "agent": a.seat,
                "sessions": Value::Null,
                "last": Value::Null,
                "harness": a.harness,
                "session": (!a.session.is_empty()).then_some(a.session.as_str()),
                "state": a.state_word,
                "status": a.state_word,
                "active": a.active,
                "needs_help": a.needs_help,
                "working": a.working,
                "resting": a.resting,
                "awake": a.active,
                "blocked": a.needs_help,
                "live": a.active,
                "project": a.project,
            });
            insert_look(row.as_object_mut().unwrap(), a);
            row
        })
        .collect();
    let mut out = house.as_object().cloned().unwrap_or_default();
    out.insert("residents".into(), Value::Array(residents));
    out.insert("books".into(), json!([]));
    out.insert("more".into(), json!(false));
    out.insert("wakeable".into(), json!(false));
    out.insert("readonly".into(), json!(true));
    Some(Value::Object(out))
}

#[cfg(test)]
pub(crate) fn agents_doc(records: &[Value], home: &str, read_at: Option<f64>) -> Value {
    agents_doc_from(&village_agents(&records_page(records)), home, read_at)
}

#[cfg(test)]
pub(crate) fn world_doc(records: &[Value], nodes: Option<&PageData>, read_at: Option<f64>) -> Value {
    world_doc_from(&village_agents(&records_page(records)), nodes, read_at)
}

#[cfg(test)]
pub(crate) fn house_doc(records: &[Value], nodes: Option<&PageData>, id: &str) -> Option<Value> {
    house_doc_from(&village_agents(&records_page(records)), nodes, id)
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

/// The one answer a village ask gets from the console's own `seats` `PageData`: `None` when the switch is off, the
/// reader is not signed in, or the ask is not one of the village's own reads.
pub(crate) fn serve_page(
    path: &str,
    on: bool,
    signed_in: bool,
    seats: &PageData,
    nodes: Option<&PageData>,
    read_at: Option<f64>,
) -> Option<Value> {
    if !on || !signed_in { return None; }
    if path == STATUES { return Some(statues_doc()); }
    if path == PRESENCE { return Some(presence_doc()); }
    if path == AUTH { return Some(auth_doc()); }
    let agents = village_agents(seats);
    if path == WORLD { return Some(world_doc_from(&agents, nodes, read_at)); }
    let (_, home, _) = houses_from_agents(&agents, nodes);
    if path == AGENTS { return Some(agents_doc_from(&agents, &home, read_at)); }
    if path == HOUSE || path.strip_prefix(&format!("{HOUSE}/")).is_some() {
        return house_doc_from(&agents, nodes, path.strip_prefix(HOUSE)?.trim_matches('/'));
    }
    None
}

#[cfg(test)]
pub(crate) fn serve(path: &str, on: bool, signed_in: bool, records: &[Value], nodes: Option<&PageData>, read_at: Option<f64>) -> Option<Value> {
    serve_page(path, on, signed_in, &records_page(records), nodes, read_at)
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
            json!({"seat": "hub-worker", "state": "Working", "machine": "", "harness": "claude", "project": "fleet", "face": "(o_o)"}),
            json!({"seat": "quiet-one", "state": "Asleep", "machine": "quiet-box", "family": "codex", "avatar": "owl", "tint": "9a6bd0", "face": "(-_-)"}),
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
        assert_eq!(houses[0]["awake_count"].as_u64().unwrap(), 1, "{world}");
        assert_eq!(houses[0]["asleep_count"].as_u64().unwrap(), 0, "{world}");
        assert_eq!(houses[1]["id"].as_str().unwrap(), "quiet-box");
        assert_eq!(houses[1]["residents_count"].as_u64().unwrap(), 1, "the archived one is not a resident: {world}");
        assert_eq!(houses[1]["awake_count"].as_u64().unwrap(), 0, "{world}");
        assert_eq!(houses[1]["asleep_count"].as_u64().unwrap(), 1, "{world}");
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
        let worker = agents.iter().find(|a| a["label"].as_str().unwrap() == "hub-worker").unwrap();
        assert_eq!(worker["state"].as_str().unwrap(), "Burning");
        assert_eq!(worker["active"].as_bool().unwrap(), true);
        assert_eq!(worker["face"].as_str().unwrap(), "(o_o)");
        let owl = agents.iter().find(|a| a["label"].as_str().unwrap() == "quiet-one").unwrap();
        assert_eq!(owl["avatar"].as_str().unwrap(), "owl", "the look it chose rides along: {owl}");
        assert_eq!(owl["tint"].as_str().unwrap(), "9a6bd0");
        assert_eq!(owl["face"].as_str().unwrap(), "(-_-)");
        assert_eq!(owl["state"].as_str().unwrap(), "At rest");
        assert_eq!(owl["resting"].as_bool().unwrap(), true);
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
        let doc = agents_doc(&[json!({"seat": "a", "state": "Working", "avatar": "dog", "tint": "red<script>", "accent": "5fa86a"})], HUB, None);
        let look = &doc["agents"][0];
        assert_eq!(look["avatar"].as_str().unwrap(), "dog");
        assert_eq!(look["accent"].as_str().unwrap(), "5fa86a");
        assert!(look.get("tint").is_none(), "{look}");
    }

    #[test]
    fn blocked_not_asleep_and_unread_null_vitals() {
        let recs = vec![
            json!({"seat": "c", "state": "Crashed", "machine": "m"}),
            json!({"seat": "w", "state": "Working", "machine": "m"}),
            json!({"seat": "s", "state": "Asleep", "machine": "m"}),
        ];
        let hub = &world_doc(&recs, Some(&unread()), None)["houses"][0];
        assert!(hub["vitals"].is_null() && hub["needs_help_count"] == 1 && hub["active_count"] == 1 && hub["resting_count"] == 1, "{hub}");
        let c = &agents_doc(&recs, "m", None)["agents"][0];
        assert_eq!((&c["state"], &c["active"], &c["needs_help"]), (&json!("Down"), &json!(false), &json!(true)));
    }

    #[test]
    fn village_matches_agents_page_rows_filter_and_state_words() {
        let recs = vec![
            json!({"seat": "gone-sandbox-claude", "state": "Gone", "machine": "phantom-box", "project": "sandbox"}),
            json!({"seat": "old-archived", "state": "Archived", "machine": "phantom-box"}),
            json!({"seat": "old-retired", "state": "Retired", "machine": "phantom-box"}),
            json!({"seat": "democc", "state": "Unknown", "project": "fleet"}),
            json!({"seat": "hub-worker", "state": "Working", "project": "fleet", "harness": "claude-native"}),
            json!({"seat": "idle-recent", "state": "Listening", "last_turn_age": 120, "project": "ember"}),
            json!({"seat": "idle-old", "state": "Listening", "last_turn_age": 7200, "project": "ember"}),
            json!({"seat": "nap-seat", "state": "Asleep", "project": "fleet"}),
            json!({"seat": "pace-seat", "state": "Paused", "project": "fleet"}),
            json!({"seat": "crashed-seat", "state": "Crashed", "project": "infra"}),
        ];
        let world = world_doc(&recs, Some(&page(nodes())), Some(1_798_000_000.0));
        assert!(world["houses"].as_array().unwrap().iter().all(|h| h["id"].as_str() != Some("phantom-box")), "{world}");
        let doc = agents_doc(&recs, "hub-box", Some(1_798_000_000.0));
        let agents = doc["agents"].as_array().unwrap();
        assert_eq!(agents.len(), 7, "{doc}");
        assert!(agents.iter().all(|a| !matches!(a["label"].as_str(), Some("gone-sandbox-claude" | "old-archived" | "old-retired"))), "{doc}");
        assert_eq!(doc["counts"], json!({"all": 7, "active": 2, "needs_help": 1, "resting": 4}), "{doc}");
        let by = |name: &str| agents.iter().find(|a| a["label"].as_str() == Some(name)).unwrap();
        assert_eq!((&by("hub-worker")["state"], &by("hub-worker")["active"], &by("hub-worker")["resting"]), (&json!("Burning"), &json!(true), &json!(false)));
        assert_eq!((&by("idle-recent")["state"], &by("idle-recent")["active"]), (&json!("Idle"), &json!(true)));
        assert_eq!((&by("idle-old")["state"], &by("idle-old")["active"], &by("idle-old")["resting"]), (&json!("Idle"), &json!(false), &json!(true)));
        assert_eq!((&by("nap-seat")["state"], &by("pace-seat")["state"]), (&json!("At rest"), &json!("At rest")));
        assert_eq!((&by("democc")["state"], &by("democc")["needs_help"], &by("democc")["blocked"]), (&json!("Not read"), &json!(false), &json!(false)));
        assert_eq!((&by("crashed-seat")["state"], &by("crashed-seat")["needs_help"]), (&json!("Down"), &json!(true)));
    }
}
