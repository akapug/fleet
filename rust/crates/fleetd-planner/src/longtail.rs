
use crate::board;
use crate::capacity::Inputs;
use crate::modes::family_word;
use crate::settings::Settings;
use crate::Verb;
use fleetd_infra::duty::CliAnswer;
use fleetd_infra::json::truthy;
use serde_json::{json, Value};
use std::collections::BTreeMap;
use std::path::Path;

const SEAT_COL: usize = 24;
const FAMILY_COL: usize = 12;
const HEAD: &str = "fleet capacity longtail (basic) — every seat outside the baseload families on the board's read: \
family, running lanes, load; not read here: the credential account and the vendor wall";
const PRESENT: &str = "PRESENT";
const ABSENT: &str = "ABSENT";
const UNKNOWN: &str = "UNKNOWN";

pub fn serve(call: &Verb, rest: &[String]) -> CliAnswer {
    let flags = match crate::capverbs::guard("longtail", rest, &["--json"], &[]) {
        Ok(f) => f,
        Err(refused) => return refused,
    };
    let json_out = flags.contains_key("--json");
    let inputs = Inputs::load(call.state_root, call.now);
    let s = match &inputs.settings {
        Ok(s) => s,
        Err(why) => {
            return crate::capverbs::refuse(
                1,
                "settings_unread",
                format!("fleet capacity longtail: UNKNOWN: settings unread ({why}); nothing read"),
                json_out,
            )
        }
    };
    let got = match board::doc(call, &inputs, s, true) {
        Ok(got) => got,
        Err(why) => json!({"at": call.now, "projects": {}, "unread": [why], "seats_read": false}),
    };
    let doc = longtail(call.state_root, &inputs, s, &got);
    if json_out {
        return CliAnswer::out(0, vec![
            String::from_utf8_lossy(&fleetd_infra::json::encode(&doc).unwrap_or_default()).into(),
        ]);
    }
    CliAnswer::out(0, lines(&doc))
}

pub(crate) fn serve_budgeted(
    call: &Verb,
    rest: &[String],
    usage_slot: Option<board::UsageSlot>,
    pace: Option<Value>,
    go_slot: Option<board::GoSlot>,
    budget: &board::Budget,
) -> CliAnswer {
    let flags = match crate::capverbs::guard("longtail", rest, &["--json"], &[]) {
        Ok(f) => f,
        Err(refused) => return refused,
    };
    let json_out = flags.contains_key("--json");
    let s_caller = match Settings::load(call.state_root) {
        Ok(s) => s,
        Err(why) => {
            return crate::capverbs::refuse(
                1,
                "settings_unread",
                format!("fleet capacity longtail: UNKNOWN: settings unread ({why}); nothing read"),
                json_out,
            )
        }
    };
    let budget_s = board::board_budget_s(&s_caller);
    let shape = board::Shape { verb: "longtail", project: None, all: true };
    let (root, caller, now, deadline) = (call.state_root.to_path_buf(), call.caller.clone(), call.now, call.deadline);
    let sources = call.sources.clone();
    let compute = move |stage: board::Stage<'_>| -> Result<Value, String> {
        stage("the estate reads (Inputs::load)");
        let (inputs, shared) = Inputs::load_with_shared(&root, now);
        let s = match &inputs.settings {
            Ok(s) => s,
            Err(why) => return Err(format!("settings unread ({why})")),
        };
        let verb = Verb { state_root: &root, caller, stdin: None, now, sources: &sources, deadline };
        stage("the board (the task fold and the seat reads)");
        let got = match board::doc_staged(&verb, &inputs, shared, s, true, usage_slot.as_deref(), pace.as_ref(), go_slot.as_deref(), Some(stage)) {
            Ok(got) => got,
            Err(why) => json!({"at": now, "projects": {}, "unread": [why], "seats_read": false}),
        };
        Ok(longtail(&root, &inputs, s, &got))
    };
    match budget.run(shape, budget_s, now, compute) {
        board::Bounded::Done(Ok(doc)) => emit_longtail(&doc, None, json_out),
        board::Bounded::Done(Err(why)) => {
            crate::capverbs::refuse(1, "roster_unread", format!("fleet capacity longtail: UNKNOWN: {why}"), json_out)
        }
        board::Bounded::Stale { mut got, stale } => {
            got["stale"] = stale.clone();
            emit_longtail(&got, Some(&stale), json_out)
        }
        board::Bounded::Warming { cause, .. } => crate::capverbs::refuse(
            1,
            "board_warming",
            format!("fleet capacity longtail: UNKNOWN: the board is warming: {cause}"),
            json_out,
        ),
    }
}

fn emit_longtail(doc: &Value, stale: Option<&Value>, json_out: bool) -> CliAnswer {
    if json_out {
        return CliAnswer::out(0, vec![
            String::from_utf8_lossy(&fleetd_infra::json::encode(doc).unwrap_or_default()).into(),
        ]);
    }
    let mut said = lines(doc);
    if let Some(st) = stale {
        let note = format!(
            "  UNKNOWN NOW: this is the board completed {}s ago; {}",
            st["age_s"],
            st["why"].as_str().unwrap_or_default()
        );
        if said.is_empty() { said.push(note); } else { said.insert(1, note); }
    }
    CliAnswer::out(0, said)
}

fn longtail(root: &Path, inputs: &Inputs, s: &Settings, got: &Value) -> Value {
    let base: Vec<String> = s.words("capacity.baseload_families").iter().map(|f| family_word(f, s)).collect();
    let mut rows: Vec<Value> = Vec::new();
    let mut family_why: BTreeMap<String, String> = BTreeMap::new();
    let mut projects: Vec<&String> = got["projects"].as_object().map(|p| p.keys().collect()).unwrap_or_default();
    projects.sort();
    for key in projects {
        for row in got["projects"][key.as_str()]["seats"].as_array().into_iter().flatten() {
            let seat = row["seat"].as_str().unwrap_or_default().to_owned();
            let (family, why) = seat_family(root, inputs, s, row);
            if let Some(why) = why {
                family_why.insert(seat, why);
            }
            let mut held = row.clone();
            held["family"] = family.map_or(Value::Null, Value::String);
            rows.push(held);
        }
    }
    let family_of = |r: &Value| r["family"].as_str().unwrap_or_default().to_owned();
    let mut seats: Vec<Value> = rows.iter().filter(|r| !base.contains(&family_of(r))).cloned().collect();
    seats.sort_by_key(|r| (family_of(r), r["seat"].as_str().unwrap_or_default().to_owned()));
    let (floors, malformed) = presence_floors(&s.words("capacity.presence_floor"), |f| family_word(f, s));
    let (mut live, mut unknown, mut unread_load) = (BTreeMap::new(), BTreeMap::new(), BTreeMap::new());
    for r in &rows {
        let family = family_of(r);
        if !floors.contains_key(&family) {
            continue;
        }
        match presence(r) {
            PRESENT => {
                *live.entry(family.clone()).or_insert(0_i64) += 1;
                if r["load"] == "UNKNOWN" {
                    *unread_load.entry(family).or_insert(0_i64) += 1;
                }
            }
            UNKNOWN => *unknown.entry(family).or_insert(0_i64) += 1,
            _ => {}
        }
    }
    let unfamilied: Vec<String> = family_why.iter().map(|(seat, why)| format!("{seat}: {why}")).collect();
    let board_unread = got["seats_read"] == json!(false);
    let mut judged: Vec<Value> = Vec::new();
    for (family, floor) in &floors {
        let here = live.get(family).copied().unwrap_or(0);
        let unread = unknown.get(family).copied().unwrap_or(0);
        let blind = unread_load.get(family).copied().unwrap_or(0);
        let readable = here - blind;
        // A seat whose family did not read may belong to this floor: that is UNKNOWN, never a deficit.
        let (state, deficit) = if board_unread {
            ("UNKNOWN", None)
        } else if readable >= *floor {
            // The seats whose load READ already meet the floor: the unread ones cannot take that away.
            ("MET", Some(0))
        } else if blind > 0 || unread > 0 || !unfamilied.is_empty() {
            ("UNKNOWN", None)
        } else {
            ("UNDER FLOOR", Some(floor - here))
        };
        let why = if board_unread {
            Some("the board's seat read did not read".to_owned())
        } else {
            (!unfamilied.is_empty()).then(|| format!("family unread for {}", unfamilied.join("; ")))
        };
        judged.push(json!({"family": family, "floor": floor, "live": here, "unknown": unread, "unread_load": blind,
                           "state": state, "deficit": deficit, "why": why}));
    }
    let mut unread: Vec<Value> = got["unread"].as_array().cloned().unwrap_or_default();
    unread.extend(malformed.iter().map(|w| json!(format!("capacity.presence_floor: malformed word '{w}'"))));
    unread.extend(family_why.iter().map(|(seat, why)| json!(format!("{seat} family unread: {why}"))));
    json!({"at": got["at"], "seats": seats, "unread": unread, "floors": judged})
}

fn presence_floors(words: &[String], family_word: impl Fn(&str) -> String) -> (BTreeMap<String, i64>, Vec<String>) {
    let (mut floors, mut malformed) = (BTreeMap::new(), Vec::new());
    for word in words {
        let (name, value) = word.split_once('=').map_or(("", ""), |(n, v)| (n.trim(), v.trim()));
        match value.parse::<i64>() {
            Ok(n) if !name.is_empty() && n >= 0 => {
                floors.insert(family_word(name), n);
            }
            _ => malformed.push(word.clone()),
        }
    }
    (floors, malformed)
}

fn presence(row: &Value) -> &'static str {
    if truthy(&row["rested"]) || truthy(&row["stalled"]) {
        return ABSENT;
    }
    if truthy(&row["beacon_why"]) {
        return UNKNOWN;
    }
    PRESENT
}

fn seat_family(root: &Path, inputs: &Inputs, s: &Settings, row: &Value) -> (Option<String>, Option<String>) {
    let seat = row["seat"].as_str().unwrap_or_default();
    let record = inputs.register.as_ref().ok().and_then(|r| r.get(seat)).and_then(|x| x.record.clone());
    let Some(record) = record else {
        return match row["family"].as_str().filter(|f| !f.is_empty()) {
            Some(f) => (Some(family_word(f, s)), None),
            None => (None, Some("no family read for this seat".into())),
        };
    };
    match crate::reading::seat_family(&record, root, s) {
        Ok(Some(family)) => (Some(family), None),
        Ok(None) => {
            let model = record["upstream_model"].as_str().filter(|m| !m.is_empty());
            let why = match model {
                Some(model) => format!(
                    "the model {model} is on no provider card a family is read from, and the plan-pace \
collector is not read in fleet 0.1 yet"
                ),
                None => "no family read for this seat".into(),
            };
            (None, Some(why))
        }
        Err(why) => (None, Some(why)),
    }
}

fn lines(got: &Value) -> Vec<String> {
    let (sw, fw) = (SEAT_COL, FAMILY_COL);
    let seats = got["seats"].as_array().map(Vec::as_slice).unwrap_or_default();
    let mut out = vec![HEAD.to_owned()];
    if seats.is_empty() {
        out.push("  no non-baseload seats on the board".into());
    }
    out.push(format!("  {:<sw$} {:<fw$} {:>10}  {}", "seat", "family", "running", "load"));
    for row in seats {
        let family: String = row["family"].as_str().filter(|f| !f.is_empty()).unwrap_or("UNKNOWN").chars().take(FAMILY_COL).collect();
        let why = row["load_why"].as_str().filter(|w| !w.is_empty()).map_or_else(String::new, |w| format!(": {w}"));
        out.push(format!(
            "  {:<sw$} {:<fw$} {:>10}  {}{why}",
            board::seat_name(row["seat"].as_str().unwrap_or_default()),
            family,
            run_text(row),
            row["load"].as_str().unwrap_or(UNKNOWN),
        ));
    }
    let floors = got["floors"].as_array().map(Vec::as_slice).unwrap_or_default();
    let pick = |state: &str| -> Vec<Value> { floors.iter().filter(|f| f["state"] == state).cloned().collect() };
    let (under, unread, met) = (pick("UNDER FLOOR"), pick(UNKNOWN), pick("MET"));
    if !(under.is_empty() && unread.is_empty() && met.is_empty()) {
        let mut parts: Vec<String> = under
            .iter()
            .map(|f| format!("{} {}/{} live — UNDER FLOOR", text(&f["family"]), f["live"], f["floor"]))
            .collect();
        parts.extend(unread.iter().map(|f| {
            format!(
                "{} {}/{} live — UNKNOWN ({}, so the count is a lower bound)",
                text(&f["family"]),
                f["live"],
                f["floor"],
                proven(f)
            )
        }));
        parts.extend(met.iter().map(|f| {
            let blind = f["unread_load"].as_i64().unwrap_or(0);
            format!(
                "{} {}/{} live{}",
                text(&f["family"]),
                f["live"],
                f["floor"],
                if blind > 0 { format!(" ({blind} with unread load)") } else { String::new() }
            )
        }));
        out.push(format!("  presence floors (capacity.presence_floor): {}", parts.join("; ")));
    }
    if let Some(hidden) = got["hidden"].as_object().filter(|h| !h.is_empty()) {
        let total: i64 = hidden.values().filter_map(Value::as_i64).sum();
        let said: Vec<String> = hidden.iter().map(|(k, v)| format!("{k} {}", v.as_i64().unwrap_or_default())).collect();
        out.push(format!(
            "  hidden: {total} dead or asleep seat record{} ({}); --all lists them",
            if total == 1 { "" } else { "s" },
            said.join(", ")
        ));
    }
    for why in got["unread"].as_array().into_iter().flatten().filter_map(Value::as_str) {
        out.push(format!("  unread: {why}"));
    }
    out
}

fn proven(f: &Value) -> String {
    let mut parts: Vec<String> = Vec::new();
    let blind = f["unread_load"].as_i64().unwrap_or(0);
    if blind > 0 {
        parts.push(format!("{blind} with unread load"));
    }
    let unknown = f["unknown"].as_i64().unwrap_or(0);
    if unknown > 0 {
        parts.push(format!("{unknown} seat{} unread", if unknown == 1 { "" } else { "s" }));
    }
    if let Some(why) = f["why"].as_str().filter(|w| !w.is_empty()) {
        parts.push(why.to_owned());
    }
    if parts.is_empty() {
        return "no readable seat".into();
    }
    parts.join(", ")
}

fn run_text(row: &Value) -> String {
    let Some(running) = row["running"].as_i64() else {
        return UNKNOWN.into();
    };
    let stale = row["stale"].as_i64().unwrap_or(0);
    format!("{running} observed{}", if stale > 0 { format!(" +{stale} stale") } else { String::new() })
}

fn text(v: &Value) -> String {
    v.as_str().map(str::to_owned).unwrap_or_else(|| v.to_string())
}

#[cfg(test)]
mod tests {
    use super::{longtail, presence_floors};
    use crate::capacity::Inputs;
    use crate::settings::Settings;
    use serde_json::{json, Value};

    fn judge(tag: &str, seats: &[(&str, Value)], rows: Value, settings: Value) -> Value {
        let root = std::env::temp_dir().join(format!("fleet-longtail-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(root.join("seats")).unwrap();
        std::fs::write(root.join("settings.json"), serde_json::to_string(&settings).unwrap()).unwrap();
        for (seat, record) in seats {
            std::fs::write(root.join(format!("seats/{seat}.json")), serde_json::to_string(record).unwrap()).unwrap();
        }
        let now = 1_800_000_000.0;
        let s = Settings::load(&root).unwrap();
        let inputs = Inputs::load(&root, now);
        let got = json!({"at": now, "unread": [], "seats_read": true, "projects": {"p": {"seats": rows}}});
        let out = longtail(&root, &inputs, &s, &got);
        let _ = std::fs::remove_dir_all(&root);
        out
    }

    #[test]
    fn a_provider_word_floor_counts_the_seats_of_its_family_word() {
        let out = judge("family-word", &[], json!([
            {"seat": "s-agy", "family": "gemini-agy", "load": "OK"},
            {"seat": "s-ag", "family": "antigravity", "load": "OK"}]),
            json!({"capacity.baseload_families": ["claude"], "capacity.presence_floor": ["gemini-agy=2"],
                   "capacity.provider_families": ["gemini-agy=antigravity"]}));
        let floor = &out["floors"][0];
        assert_eq!((floor["family"].as_str(), floor["live"].as_i64(), floor["state"].as_str(), floor["deficit"].as_i64()),
                   (Some("antigravity"), Some(2), Some("MET"), Some(0)), "{out}");
    }

    #[test]
    fn a_proxy_seat_on_no_card_reads_unknown_without_plan_pace_collector() {
        let record = json!({"v": 1, "seat": "p1", "family": "p1", "provider": "acme", "upstream_model": "acme-x1",
                            "harness": "claude-proxy"});
        let out = judge("no-plan-pace", &[("p1", record)], json!([
            {"seat": "p1", "family": "p1", "upstream_model": "acme-x1", "load": "OK"}]),
            json!({"capacity.baseload_families": ["claude"], "capacity.presence_floor": ["flash=1"]}));
        let seat = out["seats"].as_array().unwrap().iter().find(|r| r["seat"] == "p1").cloned().unwrap();
        let floor = &out["floors"][0];
        assert_eq!((seat["family"].as_str(), floor["live"].as_i64(), floor["state"].as_str()), (None, Some(0), Some("UNKNOWN")),
                   "{out}");
    }

    #[test]
    fn a_floor_names_the_family_word_its_seats_are_counted_in() {
        let words = vec!["gemini-agy=1".to_owned(), "flash=2".to_owned(), "bad".to_owned()];
        let (floors, malformed) = presence_floors(&words, |w| if w == "gemini-agy" { "antigravity".into() } else { w.into() });
        assert_eq!(floors.get("antigravity"), Some(&1), "{floors:?}");
        assert_eq!(floors.get("gemini-agy"), None, "{floors:?}");
        assert_eq!(floors.get("flash"), Some(&2));
        assert_eq!(malformed, vec!["bad".to_owned()]);
    }
}
