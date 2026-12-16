//! `fleet capacity longtail [--json]` (gen3 fleetd/capboard.py `longtail`, `longtail_lines`, `presence_floors`,
//! `presence` and `seat_family`): every seat outside the baseload families on the board's own read — its family, its
//! running lanes and its load verdict — with each `capacity.presence_floor` word judged over them.
//!
//! THE ROWS ARE THE BOARD'S, read once (`board::doc`, gen3 `_compute`'s `got`), with the seats the board hides in, as
//! gen3's longtail reads them (`show_all = verb == "longtail" or "--all" in rest`). Nothing here re-reads a record the
//! board already read, folds nothing on the request and runs no process: this is a renderer over one document.
//!
//! THE FAMILY IS THE MODEL FAMILY (gen3 `seat_family`, the class cure of 11-15): the register family of a proxy seat is
//! the seat's own name, so a floor keyed by it could never say "one Flash seat". The record's upstream model is matched
//! against its provider card first (`reading::seat_family` -> `capacity.model_family`), the record's family second. Gen3
//! asks the plan-pace collector between the two; gen5 reads no plan collector, so a proxy seat whose card names no
//! family answers UNKNOWN naming that missing rung rather than keying the floor by the seat again.
//!
//! PRESENCE IS THE BEACON AND LOAD IS A SEPARATE READING (fleet/426, gen3 `presence`): a seat is ABSENT when it is
//! rested or stalled, UNKNOWN when its beacon did not read, else PRESENT. A present seat whose load did not read still
//! counts in the live numerator and is named separately, so a floor the readable seats alone do not meet prints UNKNOWN,
//! never MET (four answering beacons are not four measured seats), and a family under its floor whose count is a lower
//! bound prints UNKNOWN, never a deficit, because an unreadable seat is not an absent one.
//!
//! THE BEACON IS DUTY 9'S AND GEN5 DOES NOT READ IT YET: every board row that is not rested carries `beacon_why` (the
//! board's own unread note), so a floor judged here answers UNKNOWN naming that reason. The seat table below it is the
//! board's real reading and prints unchanged; the verb never turns an unread beacon into a deficit or a fake zero.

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

/// gen3 capboard SEAT_COL and the family column's width.
const SEAT_COL: usize = 24;
const FAMILY_COL: usize = 12;
/// gen3 capboard longtail's head line.
const HEAD: &str = "fleet capacity longtail (basic) — every seat outside the baseload families on the board's read: \
family, running lanes, load; not read here: the credential account and the vendor wall";
/// The three presence states a floor is judged on (gen3 capboard PRESENT / ABSENT / UNKNOWN).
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
    // gen3 `_compute` (capboard.py:1161-1167): every verb but this one refuses on a roster that does not read; the longtail
    // still answers, an unread seat read UNKNOWN on every floor, never a refusal and never a deficit.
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

/// gen3 `longtail(home, got)`: the board's rows outside the baseload families, and the presence floors judged on them.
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
    // gen3 `board_unread`: a board whose seat read did not read is UNREAD, not an empty fleet.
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

/// gen3 `presence_floors`: `({family: n}, [malformed word])` over `capacity.presence_floor`'s `family=N` words. Each floor
/// name goes through the same `family_word` a seat's family does (`seat_family` below), so a floor written as a provider
/// word (`gemini-agy=1`) judges the seats counted under its family word, never a family no seat is counted in.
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

/// gen3 `presence`: ABSENT when the seat is rested or stalled, UNKNOWN when its beacon did not read, else PRESENT. The
/// load reading is not part of it (a seat running ten lanes whose AVAILABLE did not read is plainly there).
fn presence(row: &Value) -> &'static str {
    if truthy(&row["rested"]) || truthy(&row["stalled"]) {
        return ABSENT;
    }
    if truthy(&row["beacon_why"]) {
        return UNKNOWN;
    }
    PRESENT
}

/// gen3 `seat_family(seat, record)`: (family, why it could not be read). The record's model family first (the one key
/// the placement door reads too), the record's family second; a proxy seat whose model family did not read is UNKNOWN.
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

/// gen3 `longtail_lines`.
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

/// gen3 `proven`: the count that can PROVE the floor — the reason the readable seats alone cannot be whole.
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

/// gen3 `_run_text`: the running column, `N observed`, or UNKNOWN when the seat's memo did not read (never 0).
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

    /// The longtail's judgement over `rows` on the board, with `settings` and the register records `seats` beneath a
    /// scratch root (the cases of divergences duty10-longtail-family-word-both-sides and duty10-longtail-no-plan-pace-rung;
    /// gen3's side is docs/gen3-runs/<id>.py over the same rows and settings).
    fn judge(tag: &str, seats: &[(&str, Value)], rows: Value, settings: Value) -> Value {
        let root = std::env::temp_dir().join(format!("gen5-longtail-{tag}-{}", std::process::id()));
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

    /// divergence duty10-longtail-family-word-both-sides: a floor written as a provider word judges both seats counted under
    /// its family word (gen3, raw words on both sides: gemini-agy 1/2 UNDER FLOOR, deficit 1).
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

    /// divergence duty10-longtail-no-plan-pace-rung: a proxy seat whose model is on no provider card reads family UNKNOWN,
    /// so the floor it may belong to is UNKNOWN (gen3 asks its plan-pace collector, which read flash: 1/1 MET).
    #[test]
    fn a_proxy_seat_on_no_card_reads_unknown_where_gen3_asked_its_plan_pace_collector() {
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

    /// A floor written as a provider word judges the family its seats are counted in (review of 1dcc613fc3: a seat
    /// registered `gemini-agy` counted under `antigravity` while its floor `gemini-agy=1` judged a family nobody was in,
    /// and printed UNDER FLOOR with a deficit where gen3 had the seat in the floor's family).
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
