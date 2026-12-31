//! A row does not say beforehand that its change will be big, and there one try fails most (over 40 new program lines 58 of 100,
//! 10 to 40 33, under 10 11): a finished first try over 10 asks for the second one itself, in [`ASKS`], and waits for it ([`mount`]).
//!
//! Here is only the start: which rows ([`fits`]), which of them by turns ([`by_turn`]), and whether a card has a place for it now
//! ([`place_for_seat`], the seat's own local gate says so). Where the two meet, at the hand-in, the seat's own hook judges them. A second try that does not start costs nothing: the first runs as it always did.

use fleetd_seats::duty::HelperTarget;
use serde_json::{json, Map, Value};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::Arc;

/// The seats whose rows get a second try, `SEAT=on`. Empty: every row has one try.
pub(crate) const SETTING: &str = "lanefill.second_try";
/// One line for each fitting row that was started, with one try or two, for whoever counts what the second is worth.
const BOOK: &str = "second-try.jsonl";
/// Where the hook of a seat asks for the second try of a first one over 10 new program lines: `<helper's lane>.json`, taken away with the answer.
const ASKS: &str = "second-try-ask";
/// The ways a row comes to its second try, as [`BOOK`] names them.
pub(crate) const HURTS: &str = "hurts";
const BIG: &str = "big";
const MID: &str = "mid";

/// Which kind of change an ask names, so that each kind is counted by itself: the hook that counted its lines says it, and an ask
/// that names no known kind is big, as every ask was before there were two.
fn way_of(ask: &Path) -> &'static str {
    match fleetd_infra::fs::read_regular(ask).and_then(|raw| Ok(serde_json::from_slice::<Value>(&raw)?)) {
        Ok(doc) if doc["way"] == MID => MID,
        Ok(_) => BIG,
        Err(why) => {
            eprintln!("second try: {} did not read, so it counts as a big one: {why}", ask.display());
            BIG
        }
    }
}
/// How often the asks are looked at: the first try's hand-in waits for the answer, three minutes at most.
const ASKED_EVERY: std::time::Duration = std::time::Duration::from_secs(15);

/// Starts the second try of a seat's row if its turn, a card and the login allow it, and says on which card, or why not.
pub(crate) type Start = Arc<dyn Fn(&str, &str, f64) -> Result<String, String> + Send + Sync>;
pub(crate) type On = Arc<dyn Fn(&str) -> bool + Send + Sync>;
/// Beside P0 and P1, what a row's own words must name: money, logins, lost data.
const WORDS: &[&str] = &[
    "money", "spending", "billing", "credits", "login", "logins", "password", "passwords", "credential", "credentials", "secret", "secrets",
    "signed in", "signed out", "logged in", "logged out", "data loss", "lost data", "loses data", "lost work", "loses work", "lost row", "lost rows", "loses rows",
    "lost message", "lost messages", "loses messages", "lost write", "lost writes", "loses writes", "lost commit", "lost commits", "loses commits",
];

/// Whether a wrong change for this row would hurt: its priority, or its own title, next act and criteria.
pub(crate) fn fits(row: &Map<String, Value>) -> bool {
    let text = |key: &str| row.get(key).and_then(Value::as_str).unwrap_or_default().to_owned();
    if matches!(text("priority").as_str(), "P0" | "P1") {
        return true;
    }
    let criteria = row.get("criteria").and_then(Value::as_array).into_iter().flatten().filter_map(Value::as_str);
    let said = [text("title"), text("next")].iter().map(String::as_str).chain(criteria).collect::<Vec<_>>().join(" ").to_lowercase();
    let words: Vec<&str> = said.split(|c: char| !c.is_alphanumeric()).filter(|w| !w.is_empty()).collect();
    let said = format!(" {} ", words.join(" "));
    WORDS.iter().any(|word| said.contains(&format!(" {word} ")))
}

/// Fitting rows take turns so that both ways run in the same days: an odd number gets two tries, an even one one.
pub(crate) fn by_turn(row: &str) -> bool {
    row.bytes().last().is_some_and(|b| b.is_ascii_digit() && b % 2 == 1)
}

fn place_doc(doc: &Value) -> Result<String, String> {
    if doc.get("now").and_then(Value::as_str).is_some_and(|n| n.eq_ignore_ascii_case("paused")) {
        return Err("the gate is paused".to_owned());
    }
    match doc.get("second").map(|second| &second["place"]) {
        Some(Value::String(card)) if !card.is_empty() => Ok(card.clone()),
        Some(_) => Err("no card has a place for it now".to_owned()),
        None => Err("the gate names no place for second tries".to_owned()),
    }
}

/// Pick `seat`'s own local gate across `capacity.door_b.card_gates` and read its `second.place`.
/// Matches `spec.family` case-insensitively and scans `spec.urls` for `fleet_seat == seat` (mirroring
/// `fleetd_planner::doorb::gate_room`), falling back to an unattributed answer only when no URL names `seat`.
pub(crate) fn place_for_seat(
    s: &fleetd_planner::settings::Settings,
    seat_family: Option<&str>,
    seat: &str,
    fetch: &dyn Fn(&str) -> Result<String, String>,
) -> Result<String, String> {
    let gate = seat_family
        .and_then(|family| {
            fleetd_planner::doorb::parse_card_gates(s)
                .into_iter()
                .find(|spec| spec.family.eq_ignore_ascii_case(family))
        })
        .ok_or("its family has no card gate")?;
    if gate.urls.is_empty() {
        return Err("its family has no card gate".to_owned());
    }
    let mut unattributed: Option<Value> = None;
    let mut last_err: Option<String> = None;
    for url in &gate.urls {
        let raw = match fetch(url) {
            Ok(body) => body,
            Err(why) => {
                last_err = Some(why);
                continue;
            }
        };
        let doc: Value = match serde_json::from_str(&raw) {
            Ok(v) => v,
            Err(e) => {
                last_err = Some(format!("the gate's answer did not read: {e}"));
                continue;
            }
        };
        match doc.get("fleet_seat").and_then(Value::as_str).map(str::trim).filter(|s| !s.is_empty()) {
            Some(owner) if owner.eq_ignore_ascii_case(seat) => return place_doc(&doc),
            Some(_) => continue,
            None => {
                if unattributed.is_none() {
                    unattributed = Some(doc);
                }
            }
        }
    }
    if let Some(doc) = unattributed {
        return place_doc(&doc);
    }
    Err(last_err.unwrap_or_else(|| format!("no card gate for seat {seat}")))
}

/// The target of the second helper's start.
pub(crate) fn target(first: Option<HelperTarget>) -> HelperTarget {
    HelperTarget { second: true, ..first.unwrap_or_default() }
}

pub(crate) fn wants_work(row: &str, live: Result<Option<fleetd_tasks::record::Row>, String>) -> Result<(), String> {
    match live {
        Ok(Some(rec)) if !fleetd_tasks::record::closed(&rec) => Ok(()),
        Ok(Some(rec)) => Err(format!("{row} is closed ({})", fleetd_tasks::record::s(&rec, "state"))),
        Ok(None) => Err(format!("{row} is not in the record")),
        Err(why) => Err(format!("{row} did not read: {why}")),
    }
}

/// What the second helper is told beside its order.
pub(crate) const NOTE: &str = "This is a SECOND, SEPARATE TRY: another helper builds the same row in a lane of its own, and one of the two changes lands. Work it out yourself: do not read, name or change the other lane, and leave the row itself alone (no claim, comment or close) until your hand-in is through. Commit, run your own new test, then hand in as below; the answer says which of the two goes. If it is the other one, stop with one line.";

/// Write down that this fitting row was started, with two tries or one and why. A line that does not write is said and dropped.
pub(crate) fn record(global: &Path, seat: &str, row: &str, now: f64, way: &str, second: &Result<String, String>) {
    let (two, why) = match second { Ok(card) => (true, card), Err(why) => (false, why) };
    let line = json!({"at": now, "seat": seat, "row": row, "way": way, "two": two, "why": why});
    let path = global.join(".state").join(BOOK);
    let wrote = fleetd_infra::fs::open_no_follow(&path, std::fs::OpenOptions::new().create(true).append(true), false).and_then(|mut f| f.write_all(format!("{line}\n").as_bytes()));
    if let Err(why) = wrote {
        eprintln!("second try: {row}: {} did not write: {why}", path.display());
    }
}

/// The seat and row of a helper's own lane, `helper-SEAT-task-N`; None for any other name.
fn asker(lane: &str) -> Option<(&str, String)> {
    let (seat, number) = lane.strip_prefix("helper-")?.rsplit_once("-task-")?;
    let row = format!("task/{number}");
    (number.bytes().all(|b| b.is_ascii_digit()) && fleetd_seats::duty::helper_lane(seat, &row).as_deref() == Some(lane)).then_some((seat, row))
}

/// Answer every ask that lies there: started when its seat is on, written down, and taken away whatever the answer, so that nobody
/// waits for it.
fn answer(global: &Path, on: &On, start: &Start, now: f64) -> usize {
    let Ok(dir) = std::fs::read_dir(global.join(".state").join(ASKS)) else { return 0 };
    let asks: Vec<PathBuf> = dir.flatten().map(|e| e.path()).filter(|p| p.extension().is_some_and(|x| x == "json")).collect();
    asks.iter().filter(|path| {
        let Some((seat, row)) = path.file_stem().and_then(|s| s.to_str()).and_then(asker) else { return false };
        // Renamed first, so that a front that stops in between never starts a second helper in the same lane; taken away last,
        // because the hook then looks for the lane of the second try.
        let begun = path.with_extension("starting");
        if std::fs::rename(path, &begun).is_err() {
            return false;
        }
        if on(seat) {
            let way = way_of(&begun);
            record(global, seat, &row, now, way, &start(seat, &row, now));
        }
        std::fs::remove_file(begun).is_ok()
    }).count()
}

/// The clock that answers the asks (`timer:pass:second-try`).
pub(crate) fn mount(bones: &fleetd_bones::Bones, global: &Path, on: On, start: Start) -> Result<(), String> {
    use fleetd_bones::clock::{Body, Ctx, Mount, Outcome};
    struct Pass(PathBuf, On, Start);
    impl Body for Pass {
        fn run(&mut self, ctx: &mut Ctx) -> Outcome {
            let answered = answer(&self.0, &self.1, &self.2, fleetd_infra::time::now_epoch());
            ctx.wake_in(ASKED_EVERY);
            if answered == 0 { Outcome::Unchanged } else { Outcome::Changed }
        }
    }
    let doc = "a big first try that asks for its second, separate one is answered".to_owned();
    let body = Box::new(Pass(global.to_owned(), on, start));
    bones.mount("timer:pass:second-try", Mount { inputs: Vec::new(), due_in: Some(ASKED_EVERY), at_start: false, doc, body }).map_err(|e| format!("duty 8 second-try: {e}"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_second_try_stands_in_the_project_of_the_first() {
        let first = HelperTarget { project: Some("shop".into()), repo: Some("/srv/shop".into()), ..HelperTarget::default() };
        let second = target(Some(first));
        assert!(second.second);
        assert_eq!((second.project.as_deref(), second.repo.as_deref()), (Some("shop"), Some(Path::new("/srv/shop"))));
        assert!(target(None).second && target(None).project.is_none(), "a row of its own project stays at home");
    }

    // danger: money: an ask answered twice, or for a seat that is not on, pays for a helper nobody wants.
    #[test]
    fn an_ask_is_answered_once_and_taken_away_whatever_the_answer() {
        let root = std::env::temp_dir().join(format!("g5-second-ask-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let asks = root.join(".state").join(ASKS);
        std::fs::create_dir_all(&asks).unwrap();
        for (lane, ask) in [("helper-seat-n-task-17", "{}"), ("helper-seat-n-task-18", r#"{"way":"mid","lines":23}"#), ("helper-seat-off-task-19", "{}"), ("helper-seat-n-task-17-b", "{}"), ("somebodys", "{}")] {
            std::fs::write(asks.join(format!("{lane}.json")), ask).unwrap();
        }
        std::fs::write(asks.join("helper-seat-n-task-21.json.new"), "{").unwrap();
        let started = Arc::new(std::sync::Mutex::new(Vec::new()));
        let seen = Arc::clone(&started);
        let start: Start = Arc::new(move |seat, row, _| {
            seen.lock().unwrap().push(format!("{seat} {row}"));
            if by_turn(row) { Ok("c1".to_owned()) } else { Err("one try, by turns".to_owned()) }
        });
        let on: On = Arc::new(|seat| seat == "seat-n");
        assert_eq!((answer(&root, &on, &start, 5.0), answer(&root, &on, &start, 6.0)), (3, 0));
        started.lock().unwrap().sort();
        assert_eq!(*started.lock().unwrap(), ["seat-n task/17", "seat-n task/18"]);
        let mut book: Vec<Value> = std::fs::read_to_string(root.join(".state").join(BOOK)).unwrap().lines().map(|l| serde_json::from_str(l).unwrap()).collect();
        book.sort_by_key(|l| l["row"].to_string());
        assert_eq!(book, [json!({"at": 5.0, "seat": "seat-n", "row": "task/17", "way": "big", "two": true, "why": "c1"}), json!({"at": 5.0, "seat": "seat-n", "row": "task/18", "way": "mid", "two": false, "why": "one try, by turns"})]);
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn only_a_row_whose_mistake_hurts_gets_a_second_try_and_every_other_one_of_them() {
        let row = |doc: Value| doc.as_object().cloned().unwrap();
        for (doc, want) in [
            (json!({"priority": "P1", "title": "a colour"}), true),
            (json!({"priority": "P2", "title": "The gate counts Billing twice"}), true),
            (json!({"title": "x", "criteria": ["an agent that is signed out says so"]}), true),
            (json!({"title": "x", "next": "a restart loses rows"}), true),
            (json!({"priority": "P2", "title": "The loginless page and a secretary", "criteria": ["y"], "comments": [{"text": "money"}]}), false),
            (json!({}), false),
        ] {
            assert_eq!(fits(&row(doc.clone())), want, "{doc}");
        }
        assert_eq!(["task/16", "task/17", "task/x", ""].map(by_turn), [false, true, false, false]);
    }

    // danger: reached-people: a second helper was started for a row another seat had finished two hours before.
    #[test]
    fn a_row_that_is_closed_or_unread_starts_no_second_try() {
        let live = |state: &str| Ok(json!({"id": "task/17", "state": state}).as_object().cloned());
        assert_eq!(wants_work("task/17", live("active")), Ok(()));
        for (rec, word) in [(live("done"), "closed (done)"), (live("abandoned"), "closed (abandoned)"), (Ok(None), "not in the record"), (Err("x".to_owned()), "did not read: x")] {
            assert!(wants_work("task/17", rec).unwrap_err().contains(word), "{word}");
        }
    }

    #[test]
    fn a_place_is_what_the_gate_names_and_nothing_else() {
        // One gate URL; the fetch hands place_for_seat the answer, which it reads through place_doc.
        let doc = json!({"capacity.door_b.card_gates": ["qwen4=1000000:115000@http://127.0.0.1:45163/engine?for=runners"]});
        let s = fleetd_planner::settings::Settings::from_doc(doc.as_object().unwrap().clone());
        let run = |answer: Result<String, String>| -> Result<String, String> {
            let fetch = move |_url: &str| answer.clone();
            place_for_seat(&s, Some("qwen4"), "fleet-demovc-qwen-2", &fetch)
        };
        assert_eq!(run(Ok(json!({"second": {"place": "c1"}}).to_string())), Ok("c1".to_owned()));
        for answer in [Ok(json!({"second": {"place": null}}).to_string()), Ok(json!({"cards": []}).to_string()), Ok("no".to_owned()), Err("refused".to_owned())] {
            assert!(run(answer.clone()).is_err(), "{answer:?}");
        }
    }

    // danger: refusal: multi-gate family must query the seat's own gate URL (matching `fleet_seat`) and match family case-insensitively.
    #[test]
    fn place_for_seat_picks_matching_seat_gate_and_ignores_family_case() {
        let doc = json!({
            "capacity.door_b.card_gates": [
                "qwen4=1000000:115000@http://127.0.0.1:45163/engine?for=runners,http://127.0.0.1:45164/engine?for=runners"
            ]
        });
        let s = fleetd_planner::settings::Settings::from_doc(doc.as_object().unwrap().clone());
        let fetch_second_open = |url: &str| match url {
            "http://127.0.0.1:45163/engine?for=runners" => Ok(json!({"fleet_seat": "fleet-demotc-qwen-1", "second": {"place": null}}).to_string()),
            "http://127.0.0.1:45164/engine?for=runners" => Ok(json!({"fleet_seat": "fleet-demovc-qwen-2", "second": {"place": "c1"}}).to_string()),
            other => Err(format!("unexpected url {other}")),
        };
        assert_eq!(
            place_for_seat(&s, Some("Qwen4"), "fleet-demovc-qwen-2", &fetch_second_open),
            Ok("c1".to_owned()),
            "mixed-case family and URL 2 matching fleet_seat must select fleet-demovc-qwen-2's gate"
        );
        let fetch_second_full = |url: &str| match url {
            "http://127.0.0.1:45163/engine?for=runners" => Ok(json!({"fleet_seat": "fleet-demotc-qwen-1", "second": {"place": "c0"}}).to_string()),
            "http://127.0.0.1:45164/engine?for=runners" => Ok(json!({"fleet_seat": "fleet-demovc-qwen-2", "second": {"place": null}}).to_string()),
            other => Err(format!("unexpected url {other}")),
        };
        assert!(
            place_for_seat(&s, Some("qwen4"), "fleet-demovc-qwen-2", &fetch_second_full).is_err(),
            "must not borrow fleet-demotc-qwen-1's c0 when fleet-demovc-qwen-2's gate reports place: null"
        );
        assert!(
            place_for_seat(&s, Some("qwen4"), "fleet-demotc-qwen-3", &fetch_second_full).is_err(),
            "must not borrow another seat's gate when no URL matches fleet-demotc-qwen-3"
        );
    }
}
