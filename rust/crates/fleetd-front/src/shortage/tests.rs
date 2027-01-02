use super::*;
use fleetd_infra::duty::{Call, Duty, Roster};
use std::{fs, time::{Duration, Instant}};

fn fixture(tag: &str) -> Arc<Tasks> {
    let root = std::env::temp_dir().join(format!("lane-shortage-{tag}-{}", std::process::id()));
    fs::create_dir_all(root.join("fab")).unwrap();
    fs::write(root.join("settings.json"), json!({"tasks.fab_home": root.join("fab")}).to_string()).unwrap();
    Arc::new(Tasks::open(&root))
}

// danger: refusal: an unread ledger tail can hide a hold; a stale open row must not authorize another launch.
#[test]
fn shortage_passed_over_refuses_corrupt_tail() {
    let tasks = fixture("corrupt");
    fs::write(tasks.root().join("follow.jsonl"), "{\"id\":\"task/5\",\"kind\":\"task\",\"state\":\"open\"}\n{corrupt\n").unwrap();
    assert!(crate::lane_row(Arc::clone(&tasks))("task/5").is_err());
    assert!(!may_file(&tasks, "local", 9000.).unwrap());
    fs::remove_dir_all(tasks.root()).unwrap();
}

#[test]
fn shortage_needs_ten_known_minutes_and_resets_on_recovery() {
    let mut watch = Watch::default();
    let mut sample = json!({"under":true,"headless_helpers":true,"free":18});
    assert_eq!(gap(&sample, 2), Some(16));
    for now in [0., 300., 599.] { assert!(!watch.due("local", now, 300., true)); }
    assert!(watch.due("local", 600., 300., true));
    assert_eq!(gap(&sample, 18), None);
    sample["under"] = json!(false);
    assert!(!watch.due("local", 601., 300., gap(&sample, 2).is_some()));
    assert!(!watch.due("local", 900., 300., true));
    assert!(!watch.due("local", 1500., 300., true));
    assert!(!watch.due("local", 1800., 300., true));
    sample["under"] = json!(true);
    for free in [json!(3), Value::Null, json!(-1)] {
        sample["free"] = free;
        assert_eq!(gap(&sample, 0), None);
    }
    sample["free"] = json!(8);
    sample["headless_helpers"] = json!(false);
    assert_eq!(gap(&sample, 0), None);
}

#[test]
fn shortage_zero_is_not_unknown_or_stopped() {
    let tasks = fixture("zero");
    let root = tasks.root();
    let mut sample = json!({"seat":"local","headless_helpers":true,"under":true,"queued_n":0,"startable":[],"startable_unread":false,"headless_fail_stop":3});
    let path = root.join(".state/lanefill/local.json");
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    for broken in ["", "{", "null", "{\"fails\":3}"] {
        fs::write(&path, broken).unwrap();
        assert_eq!(lanefill::shortage_offer(root, &sample, None), None);
    }
    fs::write(&path, "{}").unwrap();
    assert_eq!(lanefill::shortage_offer(root, &sample, None), Some((0, vec![])));
    sample["startable_unread"] = json!(true);
    assert_eq!(lanefill::shortage_offer(root, &sample, None), None);
    fs::remove_dir_all(root).unwrap();
}

#[test]
fn shortage_only_public_lending_and_funded_writers() {
    let tasks = fixture("projects");
    let root = tasks.root();
    let s = Settings::from_doc(json!({"runnext.lend_projects":["public=qwen4:5","private=qwen4:12","other=codex:4"],
        "capacity.private_projects":["private"],"runnext.move_seats":["local"]}).as_object().unwrap().clone());
    let lenders = lend::move_seats(root, None, None, &s, 0.0, false).0;
    assert_eq!(projects(root, &s, "local", "qwen4", &json!({}), &lenders), ["public"]);
    assert!(projects(root, &s, "else", "qwen4", &json!({}), &lenders).is_empty());
    assert!(projects(root, &s, "local", "qwen4", &json!({"chats_to_training":true}), &lenders).is_empty());
    assert!(projects(root, &Settings::empty(), "local", "qwen4", &json!({}), &[]).is_empty());
    assert_eq!(credit_rank(true, false, None), Some(CreditRank { tier: 0, pct_inv: 1001 }));
    assert_eq!(credit_rank(false, true, Some(("BURN", Some(80.0)))), Some(CreditRank { tier: 1, pct_inv: 200 }));
    assert_eq!(credit_rank(false, false, Some(("MIDDLE", Some(99.0)))), Some(CreditRank { tier: 2, pct_inv: 10 }));
    assert!(credit_rank(false, false, Some(("MIDDLE", Some(99.0)))) < credit_rank(false, false, Some(("MIDDLE", Some(71.0)))));
    assert_eq!(credit_rank(false, false, None), None);
    let default_tiers = tier_brief_words(&Settings::empty());
    for strong in ["claude", "codex", "gemini-agy", "antigravity", "gemini", "anthropic-api-opus", "anthropic-api-sonnet"] {
        assert!(strong_family(strong, &default_tiers), "{strong} should be strong");
    }
    for weak in ["qwen4", "deepseek", "devin", "savant", "grok", "unlisted", "", "unknown", "?"] {
        assert!(!strong_family(weak, &default_tiers), "{weak} should not be strong");
    }
    assert!(!strong_family("claude", &[]), "disabled tier_briefs fails closed");
    fs::remove_dir_all(root).unwrap();
}

struct Estate;
impl Roster for Estate {
    fn known(&self, name: &str) -> Option<bool> { Some(matches!(name, "admin" | "writer" | "lead")) }
}

#[test]
fn shortage_one_report_one_inbox_even_after_restart() {
    let tasks = fixture("inbox");
    let root = tasks.root();
    let caller = json!({"principal_id":"principal-admin","name":"admin","project_id":"p","session_id":"session-admin"});
    let file = request("local", 16, &["public".into()], ("writer".into(), "public".into()), &["task/12: 2 helpers in a row brought nothing to main".into()], 900.);
    let args = json!({"args":crate::landtasks::report_args(&file)});
    let call = Call { op:"task.report", request:args.as_object().unwrap(), caller:Some(&caller), roster:&Estate, deadline:Instant::now()+Duration::from_secs(30) };
    assert!(may_file(&tasks, "local", 900.).unwrap());
    for _ in 0..2 {
        let answer = tasks.call(&call).unwrap();
        assert_eq!(answer["exit"], 0, "{answer}");
    }
    let reopened = Tasks::open(root);
    assert!(!may_file(&reopened, "local", 9e9).unwrap());
    let row = reopened.row_strict("task/1").unwrap().unwrap();
    assert_eq!(row["owner"], "writer");
    let brief = row["next"].as_str().unwrap();
    assert!(brief.contains("up to 16"));
    assert!(brief.contains("about N lines"));
    assert!(row["comments"][0]["text"].as_str().unwrap().contains("task/12"));
    let store = reopened.chat_store();
    let inbox = |name| fs::read_to_string(store.room_path(&fleetd_chat::store::dm_room(name))).unwrap_or_default();
    assert_eq!(inbox("writer").matches("is yours now").count(), 1);
    assert!(inbox("lead").is_empty());
    assert!(!clear(&[json!({"state":"done"})], 9000.));
    let done = [json!({"state":"done","created":100.})];
    assert!(!clear(&done, 3699.));
    assert!(clear(&done, 3700.));
    fs::remove_dir_all(root).unwrap();
}

#[test]
fn shortage_full_empty_look_cancels_but_other_seat_event_does_not() {
    let mut watch = Watch::default();
    for now in [0., 300.] { assert!(!watch.due("local", now, 300., true)); }
    watch.begin(&[], 400., 300., false);
    assert!(watch.due("local", 600., 300., true));
    watch.begin(&[], 601., 300., true);
    assert!(!watch.due("local", 602., 300., true));
}

#[test]
fn shortage_prefers_idle_with_much_credit_then_working_and_skips_deaf_and_unknown() {
    let live: fleetd_planner::board::LiveReader = Arc::new(|_| BTreeMap::from([
        ("busy_rich".into(), Ok("Working".into())), ("busy_poor".into(), Ok("Working".into())),
        ("deaf".into(), Ok("Not listening".into())), ("unknown".into(), Err("no answer".into())),
        ("idle_rich".into(), Ok("Listening".into())), ("idle_poor".into(), Ok("Listening".into())),
    ]));
    let rich = CreditRank { tier: 2, pct_inv: 10 };
    let poor = CreditRank { tier: 2, pct_inv: 290 };
    let deaf_only = vec![(rich, "deaf".into(), "p".into()), (rich, "unknown".into(), "p".into()), (rich, "missing".into(), "p".into())];
    assert!(choose(deaf_only.clone(), &live).is_none());
    let mut with_working = deaf_only;
    with_working.extend([(poor, "busy_poor".into(), "p".into()), (rich, "busy_rich".into(), "p".into())]);
    assert_eq!(choose(with_working.clone(), &live), Some(("busy_rich".into(), "p".into())));
    let mut with_idle = with_working;
    with_idle.extend([(poor, "idle_poor".into(), "p".into()), (rich, "idle_rich".into(), "p".into())]);
    assert_eq!(choose(with_idle, &live), Some(("idle_rich".into(), "p".into())));
}

#[test]
fn shortage_counts_only_fresh_rows_and_names_two_empty_waits() {
    let tasks = fixture("waits");
    let root = tasks.root();
    fs::create_dir_all(root.join(".state/lanefill")).unwrap();
    fs::write(root.join(".state/lanefill/local.json"), json!({"ran":{"task/3":{"rest":"r3","empty":2}}}).to_string()).unwrap();
    let active: lanefill::HelperOwners = Arc::new(|_| Ok(BTreeMap::from([("task/4".into(), "helper".into())])));
    let sample = json!({"seat":"local", "queued":true,"headless_helpers":true,"under":true,"queued_n":4,
        "startable":["task/1","task/2","task/3","task/4"], "revs":{"task/1":"r1","task/2":"r2","task/3":"r3","task/4":"r4"},
        "startable_unread":false,"headless_fail_stop":3});
    assert_eq!(lanefill::shortage_offer(root, &sample, Some(&active)), Some((2, vec![("task/3".into(), "2 helpers in a row brought nothing to main".into())])));
    fs::remove_dir_all(root).unwrap();
}

#[test]
fn shortage_no_request_on_full_paused_or_unread_card_or_family() {
    use doorb::CardRoom::*;
    let open = Open { engine: "a".into(), free_tokens: 500, min_helper_tokens: 100 };
    assert_eq!(headroom(Some(&open), Some(26), 16), Some(16));
    assert_eq!(headroom(Some(&open), Some(8), 16), Some(8));
    assert_eq!(headroom(Some(&open), Some(0), 16), None);
    assert_eq!(headroom(Some(&open), None, 16), None);
    assert_eq!(headroom(None, Some(26), 16), None);
    for card in [Full { engine: "a".into(), free_tokens: None, min_helper_tokens: 100 },
        Paused { engine: "a".into(), seat: "local".into() }, Unread { url: "".into(), why: "bad sample".into() }] {
        assert_eq!(headroom(Some(&card), Some(26), 16), None);
    }
}

#[test]
fn shortage_sequential_stop_requires_two_proved_empty_launches() {
    let tasks = fixture("sequential");
    let root = tasks.root();
    let path = root.join(".state/lanefill/local.json");
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    let sample = json!({"seat":"local","queued":true,"headless_helpers":true,"headless_per_look":4,"under":true,
        "queued_n":1,"startable":["task/1"],"revs":{"task/1":"stable/latest"},"startable_unread":false,"headless_fail_stop":3});
    let observe = |doc: &Value, busy: bool| {
        fs::write(&path, doc.to_string()).unwrap();
        let active: lanefill::HelperOwners = Arc::new(move |_| Ok(if busy { BTreeMap::from([("task/1".into(), "helper".into())]) } else { BTreeMap::new() }));
        lanefill::shortage_offer(root, &sample, Some(&active)).map(|(_, waits)| waits)
    };
    let done = json!({"ran":{"task/1":{"at":100.,"empty":1}},"tried":{"task/1":{"at":100.,"rev":"stable/latest","retried":true,"empty":true}}});
    assert_eq!(observe(&done, false), Some(vec![("task/1".into(), "second attempt stopped: last helper left nothing".into())]));
    assert_eq!(observe(&done, true), Some(vec![]));
    let mut commented = done.clone();
    commented["tried"]["task/1"]["rev"] = json!("stable/before-comment");
    assert_eq!(observe(&commented, false), Some(vec![("task/1".into(), "second attempt stopped: last helper only commented".into())]));
    for (key, value) in [("rev", json!("changed/other")), ("at", json!(99.)), ("empty", json!(false)), ("retried", json!(false)), ("trial", json!(true))] {
        let mut other = done.clone();
        other["tried"]["task/1"][key] = value;
        assert_eq!(observe(&other, false), Some(vec![]), "{key}");
    }
    let mut interrupted = done.clone();
    interrupted["tried"]["task/1"].as_object_mut().unwrap().remove("empty");
    assert_eq!(observe(&interrupted, false), Some(vec![]));
    let mut unknown = done;
    unknown["tried"]["task/1"]["unread"] = json!("untrusted helper words");
    assert_eq!(observe(&unknown, false), None);
    fs::remove_dir_all(root).unwrap();
}

#[test]
fn shortage_does_not_ask_again_while_no_work_has_comed_since_the_answer() {
    let tasks = fixture("answered");
    let root = tasks.root();
    let ask = || json!({"id":"task/1","kind":"task","state":"done","created":1000.,"at":1001.,"ev":"close","by":"lead",
        "cause":"lane-fill/briefs/local","title":"local has room for 16 more approved pieces","closed":{"at":1001.}});
    let write = |rows: &[Value]| {
        let text = rows.iter().map(|row| serde_json::to_string(row).unwrap()).collect::<Vec<_>>().join("\n");
        fs::write(root.join("follow.jsonl"), format!("{text}\n")).unwrap();
    };
    // No ask yet: the first one is never gated on supply having come.
    assert!(may_file(&tasks, "local", 1000.).unwrap());
    // One ask, filed at 1000 and answered at 1001 with nothing. Its hour is over at 4600, yet nothing came since.
    write(&[ask()]);
    assert!(!clear(&[json!({"state":"done","created":1000.})], 4599.));
    assert!(clear(&[json!({"state":"done","created":1000.})], 4600.));
    assert!(!may_file(&tasks, "local", 4600.).unwrap(), "an empty answer earns no second ask");
    // A row comes in at 5002: the next ask may go out.
    let later = json!({"id":"task/2","kind":"task","state":"open","created":5002.,"at":5002.,"ev":"add","by":"lead"});
    write(&[ask(), later]);
    assert!(may_file(&tasks, "local", 5003.).unwrap());
    // A row that only closes an old one is no new work.
    let old = json!({"id":"task/3","kind":"task","state":"open","created":900.,"at":5002.,"ev":"close","by":"lead","closed":{"at":5002.}});
    write(&[ask(), old]);
    assert!(!may_file(&tasks, "local", 5003.).unwrap());
    let gate = |tag: &str, rows: &[Value]| {
        let tasks = fixture(tag);
        let text = rows.iter().map(|row| serde_json::to_string(row).unwrap()).collect::<Vec<_>>().join("\n");
        fs::write(tasks.root().join("follow.jsonl"), format!("{text}\n")).unwrap();
        let got = may_file(&tasks, "local", 5003.).unwrap();
        fs::remove_dir_all(tasks.root()).unwrap();
        got
    };
    let supply = |id: &str, text: &str, at: f64| json!({"id":id,"kind":"task","state":"open","created":900.,"at":at,"ev":"comment","by":"lead",
        "comments":[{"by":"lead","at":at,"text":text}]});
    assert!(gate("unblocked", &[ask(), supply("task/5", "UNBLOCKED: v0.1.2 is live", 5002.)]), "an unblock after the answer is work that came");
    assert!(gate("landed", &[ask(), supply("task/6", "landed on main by d92362e", 5002.)]), "a landing after the answer is work that came");
    // chatter on an old row is no supply, and work that came while the ask was still being answered was in its sight.
    assert!(!gate("chatter", &[ask(), supply("task/7", "still on it, nothing to report", 5002.)]), "a plain comment is no new supply");
    assert!(!gate("early", &[ask(), supply("task/8", "UNBLOCKED: v0.1.2 is live", 1000.5)]), "an unblock before the answer was in its sight");
    // One ask whose row says nothing of when it was filed: it is not answered, so no ask may go out at all.
    let blind = json!({"id":"task/4","kind":"task","state":"open","at":1001.,"ev":"add","by":"lead",
        "cause":"lane-fill/briefs/local","title":"local has room for 16 more approved pieces"});
    write(&[blind]);
    assert!(!may_file(&tasks, "local", 9e9).unwrap(), "an unanswered ask still waits");
    fs::remove_dir_all(root).unwrap();
}

#[test]
fn shortage_unanswered_ask_handed_on_once() {
    struct Said(std::sync::Mutex<Vec<(String, String)>>);
    impl TaskDoor for Said {
        fn state(&self, _: &str) -> Option<String> { None }
        fn report(&self, _: &Filing) -> Result<String, String> { Err("no reports".into()) }
        fn observed(&self, _: &str, _: &str, _: bool, _: Option<&Path>) -> Result<(), String> { Ok(()) }
        fn comment(&self, id: &str, text: &str) -> Result<(), String> {
            self.0.lock().unwrap().push((id.to_owned(), text.to_owned()));
            Ok(())
        }
    }
    let tasks = fixture("handover");
    let root = tasks.root().to_path_buf();
    let ask = |id: &str, owner: &str, comments: Vec<Value>, refs: Vec<Value>| json!({
        "id": id, "kind": "task", "state": "open", "created": 1000., "at": 1000., "ev": "add", "by": "admin",
        "cause": "lane-fill/briefs/local", "title": "local has room for 16 more approved pieces",
        "owner": owner, "due": 4600., "priority": "P2", "project": "public", "rev": 1,
        "next": "supply briefs", "refs": refs, "comments": comments,
    });
    let filed = json!({"by":"admin","at":1000.,"text":"Short for ten minutes. Look in existing approved open work."});
    let rows = [
        ask("task/1", "mute", vec![filed.clone()], vec![json!("lane-fill/briefs/local")]),
        ask("task/2", "chatty", vec![filed.clone(), json!({"by":"chatty","at":2000.,"text":"on it"})], vec![]),
        ask("task/3", "claimer", vec![filed], vec![json!("claimed:claimer")]),
    ];
    let text = rows.iter().map(|row| serde_json::to_string(row).unwrap()).collect::<Vec<_>>().join("\n");
    fs::write(root.join("follow.jsonl"), format!("{text}\n")).unwrap();
    // The hand the run-next mover makes, as a stub that writes the same revision shape `revise_owner` leaves.
    let hand = {
        let root = root.clone();
        move |row: &Value, to: &str, because: &str| -> Result<(), String> {
            let obj = row.as_object().unwrap();
            let from = obj["owner"].as_str().unwrap_or_default();
            let mut new = obj.clone();
            for (k, v) in [("owner", json!(to)), ("ev", json!("handoff")), ("by", json!("fleetd")),
                ("note", json!(format!("{from} to {to}: {because}"))), ("at", json!(5000.)), ("ts", json!("2027-01-01T00:00:00Z")),
                ("rev", json!(obj["rev"].as_u64().unwrap_or(1) + 1)), ("touched", json!(5000.))] {
                new.insert(k.into(), v);
            }
            use std::io::Write as _;
            let mut f = fs::OpenOptions::new().append(true).open(root.join("follow.jsonl")).unwrap();
            writeln!(f, "{}", serde_json::to_string(&Value::Object(new)).unwrap()).unwrap();
            Ok(())
        }
    };
    let said = Said(std::sync::Mutex::new(Vec::new()));
    let pick = |_seat: &str, _owner: &str| Some(("writer".to_owned(), "public".to_owned()));
    handovers(&tasks, &said, &hand, &pick, 5000.).unwrap();
    let row = tasks.row_strict("task/1").unwrap().unwrap();
    assert_eq!(row["owner"], "writer");
    assert_eq!(row["ev"], "handoff");
    assert!(row["note"].as_str().unwrap().contains("no word from mute for an hour"));
    assert_eq!(said.0.lock().unwrap().as_slice(), &[("task/1".to_owned(), "no word from mute for an hour".to_owned())]);
    // The owner who commented and the row already claimed stay put.
    assert_eq!(tasks.row_strict("task/2").unwrap().unwrap()["owner"], "chatty");
    assert_eq!(tasks.row_strict("task/3").unwrap().unwrap()["owner"], "claimer");
    // A second pass does nothing: the stamp the hand left already says it went.
    handovers(&tasks, &said, &hand, &pick, 5000.).unwrap();
    assert_eq!(said.0.lock().unwrap().len(), 1);
    assert_eq!(tasks.row_strict("task/1").unwrap().unwrap()["rev"], 2);
    fs::remove_dir_all(&root).unwrap();
}

#[test]
fn shortage_writer_skips_thin_credit() {
    let home = std::env::temp_dir().join(format!("ask-gate-{}", std::process::id()));
    let root = home.join("_global");
    fs::create_dir_all(root.join("seats")).unwrap();
    fs::write(root.join("settings.json"), json!({
        "capacity.api_credit_budgets": ["agent-seat=66@2020-01-01T00:00:00Z..2030-01-01T00:00:00Z,account=acct:88.23"],
        // The whole cycle inside the drain window keeps the banked allowance at the balance left, so
        // the credit gate itself says nothing at 2.77 remaining (the ask gate alone must see it).
        "capacity.api_credit_drain_days": 9999,
        "tokencost.model_prices": ["step-free:8/40/0.4/8/8"],
        "subagent_cap.default": 1,
    }).to_string()).unwrap();
    for seat in ["agent-seat", "other-seat"] {
        fs::write(root.join(format!("seats/{seat}.json")), json!({
            "v": 1, "seat": seat, "family": "api", "project": "proj-1", "harness": "vendor-cli",
            "directory": root.join(format!("work-{seat}")).display().to_string(), "minted": "2026-01-01T00:00:00Z", "pane_host": "fleet-panes",
            "updated": "2026-12-31T00:00:00Z", "imported_from": "roster",
        }).to_string()).unwrap();
    }
    // $63.23 of the key's own $66 spent an hour ago: 2.77 of its own left while acct holds $25 of 88.23.
    let now = fleetd_infra::time::now_epoch();
    let uncached = (63.23_f64 / 8.0 * 1e6).round() as u64;
    let row = json!({"kind": "request", "v": 1, "seat": "agent-seat", "family": "api", "model": "step-free",
        "at": now - 3600.0, "ts": now - 3600.0, "source": "cred:test",
        "token_breakdown": {"schema_version": 2, "quality": "complete",
            "input": {"uncached_tokens": uncached, "cache_read_tokens": 0, "cache_write_tokens": 0, "total_tokens": uncached},
            "output": {"non_reasoning_tokens": 0, "reasoning_tokens": 0, "total_tokens": 0}}});
    fs::write(root.join("proxy-usage.jsonl"), format!("{row}\n")).unwrap();

    let inputs = fleetd_planner::capacity::Inputs::load(&root, now);
    let left = inputs.credit.remaining("agent-seat", Some("api")).expect("the key's share reads");
    assert!((left - 2.77).abs() < 0.05 && left < 5.0, "the key's own 2.77, never the account's 25: {left}");
    assert!(inputs.credit_gate("agent-seat").is_none(), "the gate itself says nothing at 2.77 of 66");
    let why = inputs.ask_gate("agent-seat").expect("the ask gate sees the thin prepaid share");
    assert!(why.contains("prepaid credit"), "{why}");
    assert!(inputs.ask_gate("other-seat").is_none(), "a seat no key names is never left out");

    // The writer choice (Look::room, which Look::writer asks of every candidate) passes it over.
    let room = fleetd_planner::reading::Room::load(&root, &inputs.settings, now);
    let held = fleetd_planner::resident::Held { at: now, inputs, room, publication_fresh_until: None };
    let s = held.inputs.settings.as_ref().unwrap();
    let facts = Look { root: &root, held: &held, s, now, modes: BTreeMap::new() };
    assert!(facts.room("agent-seat", "api", "proj-1").is_none(), "the thin seat is no writer and no ask target");
    assert!(facts.room("other-seat", "api", "proj-1").is_some(), "a seat no key names keeps its room");

    // The landing door's pick of a reader reads it WALLED; a seat no key names keeps its mode.
    let reads = crate::seat_reads(&home);
    assert_eq!(reads("agent-seat", "api", None).mode.as_deref(), Some("WALLED"));
    assert_ne!(reads("other-seat", "api", None).mode.as_deref(), Some("WALLED"), "no mode change for one without a key");
    fs::remove_dir_all(&home).unwrap();
}

#[test]
fn shortage_quiet_answer_holds_four_hours() {
    let ask = |id: &str, at: f64, why: &str| json!({"id":id,"kind":"task","state":"done","created":at-1.,"at":at,"ev":"close","by":"lead",
        "cause":"lane-fill/briefs/local","title":"local has room for 16 more approved pieces","closed":{"at":at,"why":why}});
    let supply = json!({"id":"task/9","kind":"task","state":"open","created":2000.,"at":2000.,"ev":"add","by":"lead"});
    let gate = |tag: &str, rows: &[Value], now: f64| {
        let tasks = fixture(tag);
        let text = rows.iter().map(|row| serde_json::to_string(row).unwrap()).collect::<Vec<_>>().join("\n");
        fs::write(tasks.root().join("follow.jsonl"), format!("{text}\n")).unwrap();
        let got = may_file(&tasks, "local", now).unwrap();
        fs::remove_dir_all(tasks.root()).unwrap();
        got
    };
    // Answered "None qualify" at 1001; the row filed at 2000 is new supply, yet the ask waits four hours.
    assert!(!gate("quiet-held", &[ask("task/1", 1001., "None qualify, 0 briefs; reasons in chat"), supply.clone()], 1001. + QUIET - 1.));
    assert!(gate("quiet-done", &[ask("task/1", 1001., "None qualify, 0 briefs; reasons in chat"), supply.clone()], 1001. + QUIET + 1.));
    // An answer that brought pieces keeps today's rule: new supply re-arms the ask at once.
    assert!(gate("pieces", &[ask("task/1", 1001., "the five parts of task/28403 are free for local now"), supply], 4601.));
}

fn test_mode(family: &str, mode: &str, lanes: i64, read_pct: f64, now: f64) -> modes::Mode {
    modes::Mode {
        family: family.into(), pool: format!("{family} pool"), weekly_group: None, unspent: Vec::new(),
        mode: mode.into(), why: "test".into(), auto: true, lanes: Some(lanes), lanes_why: "test".into(),
        used: Some(0), members: Vec::new(), project: None, not_projects: Vec::new(), held: false, pending: None,
        since: now - 600.0, at: now, read_pct: Some(read_pct), promised_pct: 0.0, promised_notes: Vec::new(),
        aged_drawn_pct: 0.0, aged_drawn_why: None, events: Vec::new(), applied: serde_json::Map::new(),
        state: Value::Null, lead_model: None, until: None, pools: Vec::new(), states: serde_json::Map::new(),
        basis: String::new(), pace: None, window_lanes: Some(lanes), per_lane: None, free_share: None,
        reading: Some(read_pct), source: None, read_at: Some(now), burn_pct_h: None, capacity_pct: None,
        dry_at: None, dry_known: false, reset_at: None, by_pool: BTreeMap::new(), unproven: Vec::new(),
        paces: Vec::new(), pool_view: None, pending_since: None, lanes_since: None, lanes_asking: None,
        lanes_asking_since: None, waste: None, loop_test: None,
    }
}

fn write_seat_fixture(root: &Path, seat: &str, role: &str, family: &str, project: &str, running: i64, free: i64, now: f64, extra: Value) {
    fs::create_dir_all(root.join("seats")).unwrap();
    fs::create_dir_all(root.join(".state")).unwrap();
    let mut rec = json!({
        "v": 1, "seat": seat, "role": role, "family": family, "project": project, "harness": "vendor-cli",
        "directory": root.join(format!("work-{seat}")).display().to_string(), "minted": "2026-01-01T00:00:00Z",
        "pane_host": "orca", "updated": "2027-01-01T00:00:00Z", "imported_from": "roster",
    });
    if let (Some(dst), Some(src)) = (rec.as_object_mut(), extra.as_object()) {
        for (k, v) in src { dst.insert(k.clone(), v.clone()); }
    }
    fs::write(root.join(format!("seats/{seat}.json")), rec.to_string()).unwrap();
    fs::write(root.join(format!(".state/stopguard-slots-{seat}.json")), json!({
        "v": 1, "seat": seat, "family": family, "project": project, "at": now, "since": now - 60.0,
        "running": running, "free": free, "waiting": 0, "effective": running + free,
    }).to_string()).unwrap();
}

#[test]
fn shortage_picks_gemini_worker_when_only_gemini_is_free_and_qwen_is_dry() {
    let home = std::env::temp_dir().join(format!("shortage-gemini-only-{}", std::process::id()));
    let _ = fs::remove_dir_all(&home);
    let root = home.join("_global");
    fs::create_dir_all(&root).unwrap();
    fs::write(root.join("settings.json"), json!({
        "capacity.private_projects": [],
        "capacity.provider_families": ["anthropic=claude", "codex=codex", "gemini-agy=antigravity"],
    }).to_string()).unwrap();
    let now = fleetd_infra::time::now_epoch();
    write_seat_fixture(&root, "local-qwen", "worker", "qwen4", "public", 3, 29, now, json!({}));
    write_seat_fixture(&root, "team-lead", "lead", "claude", "public", 0, 1, now, json!({}));
    write_seat_fixture(&root, "team-expert", "expert", "claude", "public", 0, 2, now, json!({}));
    write_seat_fixture(&root, "weak-worker", "worker", "deepseek", "public", 0, 1, now, json!({}));
    write_seat_fixture(&root, "gemini-worker", "worker", "gemini-agy", "public", 0, 2, now, json!({}));

    let mut inputs = fleetd_planner::capacity::Inputs::load(&root, now);
    inputs.verdicts = Some(Arc::new(|names| {
        names.iter().map(|n| (n.clone(), Ok("Listening".into()))).collect()
    }));
    let room = fleetd_planner::reading::Room::load(&root, &inputs.settings, now);
    let held = fleetd_planner::resident::Held { at: now, inputs, room, publication_fresh_until: None };
    let s = held.inputs.settings.as_ref().unwrap();
    let modes = BTreeMap::from([
        ("antigravity".into(), test_mode("antigravity", "MIDDLE", 14, 99.0, now)),
        ("claude".into(), test_mode("claude", "MIDDLE", 29, 71.0, now)),
        ("deepseek".into(), test_mode("deepseek", "MIDDLE", 2, 100.0, now)),
    ]);
    let facts = Look { root: &root, held: &held, s, now, modes };
    assert_eq!(facts.writer("local-qwen", &[]), Some(("gemini-worker".into(), "public".into())));
    fs::remove_dir_all(&home).unwrap();
}

#[test]
fn shortage_ranks_idle_high_credit_before_working_and_keeps_guards() {
    let home = std::env::temp_dir().join(format!("shortage-rank-{}", std::process::id()));
    let _ = fs::remove_dir_all(&home);
    let root = home.join("_global");
    fs::create_dir_all(root.join(".state/seat-rest")).unwrap();
    fs::write(root.join("settings.json"), json!({
        "capacity.private_projects": [],
        "capacity.provider_families": ["anthropic=claude", "codex=codex", "gemini-agy=antigravity"],
    }).to_string()).unwrap();
    let now = fleetd_infra::time::now_epoch();
    write_seat_fixture(&root, "local-qwen", "worker", "qwen4", "public", 3, 29, now, json!({}));
    write_seat_fixture(&root, "gemini-worker", "worker", "gemini-agy", "public", 1, 2, now, json!({}));
    write_seat_fixture(&root, "claude-worker", "builder", "claude", "public", 0, 6, now, json!({}));
    write_seat_fixture(&root, "codex-worker", "worker", "codex", "public", 0, 1, now, json!({}));
    write_seat_fixture(&root, "train-gemini", "worker", "gemini-agy", "public", 0, 2, now, json!({"chats_to_training": true}));
    write_seat_fixture(&root, "resting-gemini", "worker", "gemini-agy", "public", 0, 2, now, json!({}));
    fs::write(root.join(".state/seat-rest/resting-gemini.json"), json!({
        "v": 1, "seat": "resting-gemini", "at": now - 60.0, "until": now + 3600.0, "because": "resting", "by": "lead", "ended": null, "role": "owner",
    }).to_string()).unwrap();

    let run_with = |verdict_map: BTreeMap<String, Result<String, String>>, codex_mode: &str, skip: &[&str]| {
        let mut inputs = fleetd_planner::capacity::Inputs::load(&root, now);
        inputs.verdicts = Some(Arc::new(move |_| verdict_map.clone()));
        let room = fleetd_planner::reading::Room::load(&root, &inputs.settings, now);
        let held = fleetd_planner::resident::Held { at: now, inputs, room, publication_fresh_until: None };
        let s = held.inputs.settings.as_ref().unwrap();
        let modes = BTreeMap::from([
            ("antigravity".into(), test_mode("antigravity", "MIDDLE", 14, 99.0, now)),
            ("claude".into(), test_mode("claude", "MIDDLE", 29, 71.0, now)),
            ("codex".into(), test_mode("codex", codex_mode, 4, 95.0, now)),
        ]);
        let facts = Look { root: &root, held: &held, s, now, modes };
        facts.writer("local-qwen", skip)
    };

    // 1. All three eligible strong workers idle: highest remaining credit (99% > 95% > 71%) wins.
    let all_idle = BTreeMap::from([
        ("gemini-worker".into(), Ok("Listening".into())),
        ("claude-worker".into(), Ok("Listening".into())),
        ("codex-worker".into(), Ok("Listening".into())),
        ("train-gemini".into(), Ok("Listening".into())),
        ("resting-gemini".into(), Ok("Listening".into())),
    ]);
    assert_eq!(run_with(all_idle, "MIDDLE", &[]), Some(("gemini-worker".into(), "public".into())));

    // 2. Idle Codex in MIDDLE (not burning) beats Working Gemini (99%) and Working Claude (71%).
    let codex_idle = BTreeMap::from([
        ("gemini-worker".into(), Ok("Working".into())),
        ("claude-worker".into(), Ok("Working".into())),
        ("codex-worker".into(), Ok("Listening".into())),
    ]);
    assert_eq!(run_with(codex_idle.clone(), "MIDDLE", &[]), Some(("codex-worker".into(), "public".into())));

    // 3. When Codex is rationed (SIP) and the remaining strong workers are Working with free places:
    //    Gemini (99%) beats Claude (71%) instead of starving Qwen.
    assert_eq!(run_with(codex_idle.clone(), "SIP", &[]), Some(("gemini-worker".into(), "public".into())));

    // 4. With Gemini skipped and Codex in SIP, Working Claude with free places is asked (never dropped).
    assert_eq!(run_with(codex_idle, "SIP", &["gemini-worker"]), Some(("claude-worker".into(), "public".into())));

    // 5. Deaf / unreadable workers, training, resting, and SIP all stay out.
    let all_deaf = BTreeMap::from([
        ("gemini-worker".into(), Ok("Not listening".into())),
        ("claude-worker".into(), Err("unread".into())),
        ("codex-worker".into(), Ok("Listening".into())),
        ("train-gemini".into(), Ok("Listening".into())),
        ("resting-gemini".into(), Ok("Listening".into())),
    ]);
    assert_eq!(run_with(all_deaf, "SIP", &[]), None);
    fs::remove_dir_all(&home).unwrap();
}
