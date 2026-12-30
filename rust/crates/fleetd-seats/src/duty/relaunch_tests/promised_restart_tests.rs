//! The devin seat `me` of [`Env`] with its CLI's store; no live seat is read.

use super::*;
use std::sync::atomic::AtomicI64;

/// Its CLI's store, the conversation its process holds and the count of its helpers. No hook record and no quiet pane:
/// every other reading takes it for a turn.
pub(super) fn devin(tag: &str) -> (Env, rusqlite::Connection, Arc<AtomicI64>) {
    let mut env = Env::new(tag, "", true, false, json!({"seats.integrator_seat": "lead-a"}));
    let data = env.root.join("data");
    fs::create_dir_all(data.join("devin/cli/session_locks")).unwrap();
    fs::write(data.join("devin/cli/session_locks").join(format!("{SID}.lock")), OLD_PID.to_string()).unwrap();
    let con = rusqlite::Connection::open(data.join(crate::devinstore::STORE)).unwrap();
    con.execute_batch("create table sessions (id text, main_chain_id integer, working_directory text);
                       create table message_nodes (session_id text, node_id integer, parent_node_id integer, chat_message text, created_at integer);").unwrap();
    con.execute("insert into sessions values (?1, 0, '')", [SID]).unwrap();
    let path = env.root.join("_global/fleetd-front/seats/me.json");
    let mut rec: Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
    rec["agent_cmd"] = json!(format!("env XDG_DATA_HOME={} devin", data.display()));
    fs::write(&path, rec.to_string()).unwrap();
    let helpers = Arc::new(AtomicI64::new(0));
    let count = Arc::clone(&helpers);
    env.duty.devin_subagents = Some(Arc::new(move |_: &std::path::Path, _: &str, _: Option<f64>| Ok(count.load(Ordering::SeqCst) as _)));
    (env, con, helpers)
}

/// The head of the main chain: who spoke last, `ago` seconds back.
fn head(con: &rusqlite::Connection, node: i64, role: &str, ago: i64) {
    let at = fleetd_infra::time::UtcTimestamp::now().unwrap().as_unix_f64() as i64 - ago;
    con.execute("insert into message_nodes values (?1, ?2, null, ?3, ?4)", rusqlite::params![SID, node, json!({"role": role, "content": "x"}).to_string(), at]).unwrap();
    con.execute("update sessions set main_chain_id = ?1", [node]).unwrap();
}

#[test]
fn a_vendor_cli_whose_turn_ended_while_its_screen_draws_is_restarted() {
    let (env, con, _) = devin("drawing");
    let records = env.root.join("_global/fleetd-front/seats");
    head(&con, 1, "user", 90);
    let (rc, text) = env.relaunch(&[]);
    assert!(rc == 0 && text.contains("queued"), "{rc} {text}");
    // A reply this fresh may still be held by a Stop hook.
    head(&con, 2, "assistant", 1);
    env.duty.queued_relaunches_as_kernel();
    assert!(env.events().is_empty() && env.old_alive(), "{:?}", env.events());
    head(&con, 3, "assistant", 60);
    let said = env.duty.queued_relaunches_as_kernel();
    assert!(said.iter().any(|l| l.contains("fired at its turn end")), "{said:?} {:?}", env.events());
    assert!(crate::relaunchqueue::read(&records, "me").is_none(), "a restart ends the queue");
}

#[test]
fn a_queued_restart_past_its_deadline_takes_its_word_back_once_and_still_cuts_no_helper() {
    use crate::relaunchqueue as q;
    let (mut env, con, helpers) = devin("overdue");
    let records = env.root.join("_global/fleetd-front/seats");
    let told: Arc<Mutex<Vec<(String, String)>>> = Arc::default();
    let into = Arc::clone(&told);
    env.duty.seat_tell = Some(Arc::new(move |to: &str, text: &str, _: &str| { into.lock().unwrap().push((to.to_owned(), text.to_owned())); Ok(()) }));
    head(&con, 1, "user", 90);
    env.relaunch(&[]);
    head(&con, 2, "assistant", 60);
    helpers.store(1, Ordering::SeqCst);
    let said = env.duty.queued_relaunches_as_kernel();
    assert!(said.iter().any(|l| l.contains("waits for 1 helper") || l.contains("live subagent")), "{said:?}");
    assert!(q::promised(&records, "me") && told.lock().unwrap().is_empty(), "inside the bound the word stands");
    let mut doc = q::read(&records, "me").expect("queued");
    let quiet = doc.get(q::QUIET_AT).and_then(Value::as_f64).expect("the quiet turn is stamped");
    doc.insert(q::QUIET_AT.into(), json!(quiet - 601.0));
    q::write(&records, "me", &doc).unwrap();
    let door_path = crate::helperdoor::path(&records, "me");
    if let Ok(bytes) = fs::read(&door_path) {
        let mut door: Value = serde_json::from_slice(&bytes).unwrap();
        door["phase"] = json!("cut");
        door["until"] = json!(quiet - 601.0);
        fs::write(&door_path, door.to_string()).unwrap();
    }
    let said = env.duty.queued_relaunches_as_kernel();
    assert!(said.iter().any(|l| l.contains("took back its word")), "{said:?}");
    env.duty.queued_relaunches_as_kernel();
    // A re-ask of the same restart does not promise it again.
    env.relaunch(&[]);
    assert!(!q::promised(&records, "me") && q::read(&records, "me").is_some(), "the queue stays, the word is gone");
    let got = told.lock().unwrap().clone();
    assert_eq!(got.iter().filter(|(to, t)| to == "me" && t.contains("go on working")).count(), 1, "{got:?}");
    assert_eq!(got.iter().filter(|(to, t)| to != "me" && t.contains("took back its word")).count(), 1, "{got:?}");
    assert!(env.events().is_empty() && env.old_alive(), "no helper was cut: {:?}", env.events());
    helpers.store(0, Ordering::SeqCst);
    let said = env.duty.queued_relaunches_as_kernel();
    assert!(said.iter().any(|l| l.contains("fired at its turn end")), "{said:?}");
}

// danger: stuck: taking back a fresh-start queue at 10 minutes refills the seat before its helpers drain, or never ends if wedged
#[test]
fn a_fresh_start_relaunch_drains_past_ten_minutes_and_ends_its_pause_after_its_hours_bound() {
    use crate::relaunchqueue as q;
    let (mut env, con, helpers) = devin("fresh-drain-hours");
    let records = env.root.join("_global/fleetd-front/seats");
    let told: Arc<Mutex<Vec<(String, String)>>> = Arc::default();
    let into = Arc::clone(&told);
    env.duty.seat_tell = Some(Arc::new(move |to: &str, text: &str, _: &str| {
        into.lock().unwrap().push((to.to_owned(), text.to_owned()));
        Ok(())
    }));
    head(&con, 1, "user", 90);
    let (rc, text) = env.relaunch(&["--why", "memory bound: 25798 message nodes over 20000 (seat.devin_resume_max_nodes)"]);
    assert!(rc == 0 && text.contains("queued"), "{rc} {text}");
    head(&con, 2, "assistant", 60);
    helpers.store(1, Ordering::SeqCst);
    let _ = env.duty.queued_relaunches_as_kernel();

    // Past PROMISE_DEFAULT_S (600s) but inside FRESH_START_DRAIN_DEFAULT_H (4h): stays draining, NOT taken back.
    let mut doc = q::read(&records, "me").expect("queued");
    let quiet = doc.get(q::QUIET_AT).and_then(Value::as_f64).expect("quiet_at");
    doc.insert(q::QUIET_AT.into(), json!(quiet - 900.0));
    q::write(&records, "me", &doc).unwrap();
    let _ = env.duty.queued_relaunches_as_kernel();
    assert!(q::read(&records, "me").is_some_and(|d| !d.contains_key(q::TAKEN_BACK)), "fresh start must not take back at 10m");
    assert!(told.lock().unwrap().is_empty(), "must not tell seat to go on working inside hours bound: {:?}", told.lock().unwrap());

    // Past FRESH_START_DRAIN_DEFAULT_H (4h): pause ends and says so once.
    let mut doc = q::read(&records, "me").expect("queued");
    let queued_at = doc.get(q::QUEUED_AT).and_then(Value::as_f64).expect("queued_at");
    doc.insert(q::QUEUED_AT.into(), json!(queued_at - 4.0 * 3600.0 - 60.0));
    q::write(&records, "me", &doc).unwrap();
    let said = env.duty.queued_relaunches_as_kernel();
    assert!(said.iter().any(|l| l.contains("fresh-start drain pause ended after 4h")), "{said:?}");
    assert!(q::read(&records, "me").is_some_and(|d| d.contains_key(q::TAKEN_BACK) && d.contains_key(q::DRAIN_EXPIRED)));
    let got = told.lock().unwrap().clone();
    assert_eq!(got.iter().filter(|(to, t)| to == "me" && t.contains("go on working")).count(), 1, "{got:?}");
    assert_eq!(got.iter().filter(|(to, t)| to != "me" && t.contains("fresh-start drain pause ended")).count(), 1, "{got:?}");
}

/// The seat's own hooks date its turn: opened `ago` seconds back, ended `ended` seconds back.
fn turn(env: &Env, ago: f64, ended: Option<f64>) {
    let now = fleetd_infra::time::UtcTimestamp::now().unwrap().as_unix_f64();
    let dir = env.root.join("_global/.state/reflex-state").join(SID);
    fs::create_dir_all(&dir).unwrap();
    let mut rec = json!({"turn-opened-at": now - ago});
    if let Some(ended) = ended { rec["turn-ended-at"] = json!(now - ended); }
    fs::write(dir.join("counters.json"), rec.to_string()).unwrap();
}

#[test]
fn a_queued_restart_tells_a_long_turn_to_end_once() {
    let (mut env, con, helpers) = devin("long-turn");
    let told: Arc<Mutex<Vec<(String, String)>>> = Arc::default();
    let into = Arc::clone(&told);
    env.duty.seat_tell = Some(Arc::new(move |to: &str, text: &str, _: &str| { into.lock().unwrap().push((to.to_owned(), text.to_owned())); Ok(()) }));
    head(&con, 1, "user", 90);
    env.relaunch(&["--why", "memory bound: 25798 message nodes over 20000 (seat.devin_resume_max_nodes)"]);
    // A young turn, and one that ended with only its helpers left, are told nothing.
    helpers.store(1, Ordering::SeqCst);
    turn(&env, 600.0, None);
    env.duty.queued_relaunches_as_kernel();
    turn(&env, 7200.0, Some(30.0));
    env.duty.queued_relaunches_as_kernel();
    assert!(told.lock().unwrap().is_empty(), "{:?}", told.lock().unwrap());
    turn(&env, 7200.0, None);
    let said = env.duty.queued_relaunches_as_kernel();
    assert!(said.iter().any(|l| l.contains("told once to end it")), "{said:?}");
    env.duty.queued_relaunches_as_kernel();
    env.relaunch(&[]);
    env.duty.queued_relaunches_as_kernel();
    let got = told.lock().unwrap().clone();
    assert_eq!(got.len(), 1, "{got:?}");
    assert!(got[0].0 == "me" && got[0].1.contains("A fresh start of this seat waits") && got[0].1.contains("has run 2.0 hours"), "{got:?}");
    assert!(env.events().is_empty() && env.old_alive(), "nothing typed or ended: {:?}", env.events());
}

#[test]
fn a_long_turn_is_told_nothing_when_the_setting_is_off_or_the_owner_holds_the_seat() {
    for (tag, settings, held) in [("off", json!({"seats.restart_long_turn_s": 0}), false), ("held", json!({"chat.owner_names": ["owner-a"]}), true)] {
        let (mut env, con, _) = devin(&format!("long-turn-{tag}"));
        let told: Arc<Mutex<Vec<String>>> = Arc::default();
        let into = Arc::clone(&told);
        env.duty.seat_tell = Some(Arc::new(move |_: &str, text: &str, _: &str| { into.lock().unwrap().push(text.to_owned()); Ok(()) }));
        head(&con, 1, "user", 90);
        env.relaunch(&[]);
        let path = env.root.join("_global/settings.json");
        let mut doc: Value = fs::read(&path).ok().and_then(|b| serde_json::from_slice(&b).ok()).unwrap_or_else(|| json!({}));
        for (k, v) in settings.as_object().unwrap() { doc[k] = v.clone(); }
        fs::write(&path, doc.to_string()).unwrap();
        if held {
            let now = fleetd_infra::time::UtcTimestamp::now().unwrap().as_unix_f64();
            crate::wake::rest::mark(&env.root.join("_global"), "me", crate::wake::rest::HOLD_BECAUSE, "owner-a", "owner", None, now).unwrap();
        }
        turn(&env, 7200.0, None);
        env.duty.queued_relaunches_as_kernel();
        assert!(!told.lock().unwrap().iter().any(|t| t.contains("waits for the end of this turn")), "{tag}: {:?}", told.lock().unwrap());
    }
}

#[test]
fn a_stalled_folder_move_tells_the_lead_once_while_work_stays_held() {
    use crate::relaunchqueue as q;
    let (mut env, con, _) = devin("move-long-turn");
    let records = env.root.join("_global/fleetd-front/seats");
    let to = env.root.join("second");
    let third = env.root.join("third");
    fs::create_dir(&to).unwrap();
    fs::create_dir(&third).unwrap();
    let told: Arc<Mutex<Vec<(String, String, String)>>> = Arc::default();
    let into = Arc::clone(&told);
    env.duty.seat_tell = Some(Arc::new(move |to: &str, text: &str, key: &str| {
        into.lock().unwrap().push((to.to_owned(), text.to_owned(), key.to_owned()));
        Ok(())
    }));
    head(&con, 1, "user", 7200);
    turn(&env, 7200.0, None);
    let (rc, text) = env.relaunch(&["--cwd", to.to_str().unwrap()]);
    assert!(rc == 0 && text.contains("queued"), "{rc} {text}");
    env.duty.queued_relaunches_as_kernel();
    assert!(told.lock().unwrap().iter().all(|(who, _, _)| who == "me"));
    let mut doc = q::read(&records, "me").unwrap();
    let queued = doc[q::QUEUED_AT].as_f64().unwrap();
    doc.insert(q::QUEUED_AT.into(), json!(queued - 3601.0));
    q::write(&records, "me", &doc).unwrap();
    let said = env.duty.queued_relaunches_as_kernel();
    env.duty.queued_relaunches_as_kernel();
    env.relaunch(&["--cwd", to.to_str().unwrap()]);
    env.duty.queued_relaunches_as_kernel();
    let doc = q::read(&records, "me").expect("move stays queued");
    assert!(!q::is_fresh_start(&doc) && !doc.contains_key(q::QUIET_AT) && !doc.contains_key(q::TAKEN_BACK));
    assert!(doc["args"].as_array().unwrap().windows(2).any(|p| p[0] == "--cwd" && p[1] == json!(to)));
    assert!(env.events().is_empty() && env.old_alive());
    let first_key = {
        let got = told.lock().unwrap();
        let lead_rows: Vec<_> = got.iter().filter(|(who, _, _)| who == "lead-a").collect();
        assert_eq!(lead_rows.len(), 1, "{got:?} {said:?}");
        assert!(lead_rows[0].1.contains("me") && lead_rows[0].1.contains("held"));
        lead_rows[0].2.clone()
    };

    // Redirecting the stalled move to a new folder starts that move's own clock (does not fire immediately
    // on the old queued_at) and uses a distinct idempotency key so landtell::told never swallows it as KeyReused.
    let (rc, text) = env.relaunch(&["--cwd", third.to_str().unwrap()]);
    assert!(rc == 0 && text.contains("queued"), "{rc} {text}");
    env.duty.queued_relaunches_as_kernel();
    {
        let got = told.lock().unwrap();
        assert_eq!(
            got.iter().filter(|(who, _, _)| who == "lead-a").count(),
            1,
            "redirected move must wait its own long_turn_bound before telling lead again: {got:?}"
        );
    }
    let mut doc = q::read(&records, "me").unwrap();
    let move_at = doc.get("move_queued_at").and_then(Value::as_f64).unwrap_or_else(|| doc[q::QUEUED_AT].as_f64().unwrap());
    doc.insert("move_queued_at".into(), json!(move_at - 3601.0));
    q::write(&records, "me", &doc).unwrap();
    env.duty.queued_relaunches_as_kernel();
    env.duty.queued_relaunches_as_kernel();
    env.relaunch(&["--cwd", third.to_str().unwrap()]);
    env.duty.queued_relaunches_as_kernel();
    let got = told.lock().unwrap();
    let lead_rows: Vec<_> = got.iter().filter(|(who, _, _)| who == "lead-a").collect();
    assert_eq!(lead_rows.len(), 2, "redirected stalled move must tell lead once for third: {got:?}");
    assert!(lead_rows[1].1.contains(third.to_str().unwrap()), "{lead_rows:?}");
    assert_ne!(lead_rows[1].2, first_key, "redirected move must not reuse the prior move's idempotency key");
}
