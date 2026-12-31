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
    assert_eq!(priority("api", true, false, false), Some(0));
    assert_eq!(priority("codex", false, true, true), Some(1));
    assert_eq!(priority("claude", false, false, true), Some(2));
    for family in ["api", "codex", "claude", "local"] { assert_eq!(priority(family, false, false, false), None); }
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
fn shortage_skips_busy_and_unknown_writers_and_picks_one() {
    let live: fleetd_planner::board::LiveReader = Arc::new(|_| BTreeMap::from([
        ("busy".into(), Ok("Working".into())), ("unknown".into(), Err("no answer".into())),
        ("first".into(), Ok("Listening".into())), ("second".into(), Ok("Listening".into())),
    ]));
    let mut choices = vec![(0, "busy".into(), "p".into()), (0, "unknown".into(), "p".into()), (1, "missing".into(), "p".into())];
    assert!(listening(choices.clone(), &live).is_none());
    choices.extend([(2, "second".into(), "p".into()), (1, "first".into(), "p".into())]);
    assert_eq!(listening(choices, &live), Some(("first".into(), "p".into())));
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
