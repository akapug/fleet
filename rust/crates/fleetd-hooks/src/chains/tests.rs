use super::*;
use crate::call::Decode as _;
use std::sync::atomic::{AtomicU64, Ordering};

static SEQ: AtomicU64 = AtomicU64::new(1);

fn scratch_dir(label: &str) -> PathBuf {
    let n = SEQ.fetch_add(1, Ordering::Relaxed);
    let dir = std::env::temp_dir().join(format!("failopen-w4-chains-{label}-{}-{n}", std::process::id()));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).unwrap();
    dir
}

#[test]
fn stop_ending_reads_live_settings_when_idle_act_toggled_off() {
    let dir = scratch_dir("stop-live-settings");
    let session = "sess-stop-live";
    let settings_path = dir.join("settings.json");
    fs::write(&settings_path, json!({ "away.ending_mode": "headline" }).to_string()).unwrap();

    let transcript = dir.join(format!("{session}.jsonl"));
    let wake = json!({
        "type": "user", "sessionId": session, "isSidechain": false, "promptId": "p-wake",
        "origin": {"kind": "task-notification", "producer": "session-task"},
        "timestamp": "2026-12-21T11:26:06Z",
        "message": {"role": "user", "content": "<task-notification>\n<event>[fleet chat #meld-0 → seat-a @2026-12-21T11:26:06Z] dispatches: (a fleet service, not the owner) [ACT] @seat-a review abc123</event>\n</task-notification>"}
    });
    fs::write(&transcript, format!("{wake}\n")).unwrap();

    let mut cfg = crate::rulewall::chain(&dir);
    cfg.settings = BTreeMap::from([("away.ending_mode".to_string(), json!("headline"))]);
    let host = ProductionRuleHost::from_parts(cfg, None, None, "test").expect("host");

    let stop_body = serde_json::to_vec(&json!({
        "session_id": session,
        "transcript_path": transcript.to_string_lossy(),
        "last_assistant_message": "ACL82 // idle headline"
    }))
    .unwrap();
    let call1 = Call::decode(Event::Stop, &stop_body).expect("call1");
    let eval1 = host.evaluate_call(&call1, "stop-live-1", SelectionMode::Full).expect("eval1");
    assert!(
        matches!(&eval1.judgment.verdict, Verdict::Refuse { reason } if reason.starts_with("[fleet stop-guard] AWAY(idleact)")),
        "expected idleact refusal while setting is on, got {:?}",
        eval1.judgment.verdict
    );

    // Live-flip away.ending_refuses_idle_act off via atomic settings.json replacement (new inode).
    let tmp = dir.join("settings.json.tmp");
    fs::write(
        &tmp,
        json!({ "away.ending_mode": "headline", "away.ending_refuses_idle_act": false }).to_string(),
    )
    .unwrap();
    fs::rename(&tmp, &settings_path).unwrap();

    let call2 = Call::decode(Event::Stop, &stop_body).expect("call2");
    let eval2 = host.evaluate_call(&call2, "stop-live-2", SelectionMode::Full).expect("eval2");
    assert!(
        matches!(eval2.judgment.verdict, Verdict::Allow { .. }),
        "turning away.ending_refuses_idle_act off in settings.json must take effect live, got {:?}",
        eval2.judgment.verdict
    );
    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn angle_wait_ignores_killed_and_terminal_fab_jobs_14939() {
    use std::os::unix::net::UnixListener;

    let dir = scratch_dir("angle-wait-14939");
    let sock_dir = dir.join("state/run");
    let cred_dir = dir.join("state/credentials");
    fs::create_dir_all(&sock_dir).unwrap();
    fs::create_dir_all(&cred_dir).unwrap();
    let sock_path = sock_dir.join("fabd.sock");
    fs::write(cred_dir.join("domain-admin.token"), "test-tok\n").unwrap();

    let listener = UnixListener::bind(&sock_path).unwrap();
    let server = std::thread::spawn(move || {
        for _ in 0..8 {
            let Ok((mut stream, _)) = listener.accept() else { break };
            let _ = stream.set_read_timeout(Some(std::time::Duration::from_secs(2)));
            let _ = stream.set_write_timeout(Some(std::time::Duration::from_secs(2)));
            let Ok(hello) = fleetd_infra::frame::read_frame::<_, Value>(&mut stream, 1 << 20) else { continue };
            let ok_tok = hello.get("token").and_then(Value::as_str) == Some("test-tok");
            let _ = fleetd_infra::frame::write_frame(&mut stream, &json!({"ok": ok_tok}), 1 << 20);
            if !ok_tok { continue; }
            let Ok(req) = fleetd_infra::frame::read_frame::<_, Value>(&mut stream, 1 << 20) else { continue };
            let jid = req.get("job").and_then(Value::as_str).unwrap_or("");
            let state = match jid {
                "job_dead00000000000000000001" => "CANCELLED",
                "job_a1b2c3d4e5f6000000000002" | "job_c96bf44a7fd65cdaee110ea5" | "job_4fd54b91ddac187689f2d885" => "RUNNING",
                _ => "SUCCEEDED",
            };
            let _ = fleetd_infra::frame::write_frame(&mut stream, &json!({"ok": true, "job": {"job_id": jid, "state": state}}), 1 << 20);
        }
    });

    let rules_dir = dir.join("rules");
    fs::create_dir_all(&rules_dir).unwrap();
    let src_rule = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../../rules/angle_wait.ts");
    fs::copy(&src_rule, rules_dir.join("angle_wait.ts")).unwrap();

    let mut cfg = crate::rulewall::chain(&dir);
    let state_root = cfg.state_root.clone();
    cfg.rules_dir = Some(rules_dir);
    cfg.rungs = vec!["angle-wait".to_owned()];
    cfg.descriptors.clear();
    cfg.settings = BTreeMap::from([
        ("fabd_node.root".to_owned(), json!(dir.to_string_lossy())),
        ("fabd_node.admin_token".to_owned(), json!("state/credentials/domain-admin.token")),
    ]);
    let host = ProductionRuleHost::open(cfg).expect("host");
    let seed_wait = |session: &str, job: &str, age_s: f64| {
        let now = fleetd_infra::time::now_epoch();
        let p = state_root.join("session-state/angle-wait").join(format!("{session}.json"));
        fs::create_dir_all(p.parent().unwrap()).unwrap();
        let tmp = p.with_extension("json.tmp");
        fs::write(
            &tmp,
            json!({
                "version": 1,
                "state": {
                    "seen": {},
                    "asked": {},
                    "jobs": { job: [now - age_s, now - 5.0] },
                    "said": [],
                    "red_at": now - 30.0
                }
            })
            .to_string(),
        )
        .unwrap();
        fs::rename(&tmp, &p).unwrap();
    };
    let run_bash = |session: &str, id: &str, cmd: &str| {
        let body = serde_json::to_vec(&json!({
            "session_id": session,
            "tool_name": "Bash",
            "tool_use_id": id,
            "tool_input": {"command": cmd}
        }))
        .unwrap();
        let call = Call::decode(Event::PreToolUse, &body).unwrap();
        let eval = host.evaluate_call(&call, id, SelectionMode::Full).unwrap();
        host.apply_after(&eval.call_id, &eval.after, &|_| false).unwrap();
        eval
    };

    seed_wait("sess-live", "job_a1b2c3d4e5f6000000000002", 18.0 * 60.0);
    let live_eval = run_bash("sess-live", "l2", "fab job wait job_a1b2c3d4e5f6000000000002");
    assert!(
        live_eval.judgment.notes.iter().any(|n| n.contains("[fleet angles]") && n.contains("job_a1b2c3d4e5f6000000000002")),
        "RUNNING job in fabd must still fire angle-wait note: {:?}",
        live_eval.judgment.notes
    );

    // 1) Local `fab kill` must clear the tracked job in angle_wait.ts even if fabd still says RUNNING,
    // and a chained wait tracks the new job rather than the killed one.
    seed_wait("sess-kill", "job_c96bf44a7fd65cdaee110ea5", 18.0 * 60.0);
    let _ = run_bash("sess-kill", "k2", "fab kill node-a job_c96bf44a7fd65cdaee110ea5");
    let after_kill = run_bash("sess-kill", "k3", "fab job wait job_c96bf44a7fd65cdaee110ea5");
    assert!(
        after_kill.judgment.notes.is_empty(),
        "killed job must not fire angle-wait note: {:?}",
        after_kill.judgment.notes
    );
    seed_wait("sess-chain", "job_c96bf44a7fd65cdaee110ea5", 18.0 * 60.0);
    let chain_eval = run_bash(
        "sess-chain",
        "c2",
        "fab kill node-a job_c96bf44a7fd65cdaee110ea5 && fab job wait job_5a1e11415f085db3becda7d2",
    );
    assert!(
        chain_eval.judgment.notes.is_empty(),
        "chained kill+wait must not fire for the killed job: {:?}",
        chain_eval.judgment.notes
    );
    let chain_state: Value = serde_json::from_str(
        &fs::read_to_string(state_root.join("session-state/angle-wait/sess-chain.json")).unwrap(),
    )
    .unwrap();
    assert!(chain_state.pointer("/state/jobs/job_5a1e11415f085db3becda7d2").is_some());
    assert!(chain_state.pointer("/state/jobs/job_c96bf44a7fd65cdaee110ea5").is_none());

    // 2) A job cancelled/finished in fabd (without local `fab kill`) must be read before speaking,
    // suppressed, and cleared from session state.
    seed_wait("sess-dead", "job_dead00000000000000000001", 18.0 * 60.0);
    let dead_eval = run_bash("sess-dead", "d2", "fab job wait job_dead00000000000000000001");
    assert!(
        dead_eval.judgment.notes.is_empty(),
        "CANCELLED job in fabd must not fire angle-wait note: {:?}",
        dead_eval.judgment.notes
    );
    let dead_state: Value = serde_json::from_str(
        &fs::read_to_string(state_root.join("session-state/angle-wait/sess-dead.json")).unwrap(),
    )
    .unwrap();
    assert!(dead_state.pointer("/state/jobs/job_dead00000000000000000001").is_none());

    let project = dir.join("projects/p");
    let own = project.join("sess-bg/subagents/agent-h1.jsonl");
    let state_of = |task: &str| format!("{task}__h1");
    fs::create_dir_all(own.parent().unwrap()).unwrap();
    let told = |id: &str, status: &str| {
        let ts = fleetd_infra::time::UtcTimestamp::from_unix_parts(fleetd_infra::time::now_epoch() as i64 - 780, 0).unwrap().format_utc_seconds();
        let text = format!("<task-notification>\n<task-id>{id}</task-id>\n{status}\n</task-notification>");
        json!({"type": "user", "timestamp": ts, "message": {"role": "user", "content": text}}).to_string() + "\n"
    };
    let done = "<status>completed</status>\n<summary>Background command \"build\" completed (exit code 0)</summary>";
    fs::write(&own, told("bended001", done) + &told("bevent003", "<event>one more line</event>")).unwrap();
    let wait_on = |task: &str| {
        seed_wait(&state_of(task), &format!("tasks/{task}.output"), 14.0 * 60.0);
        let body = json!({
            "session_id": task, "agent_id": "h1", "transcript_path": project.join("sess-bg.jsonl"),
            "tool_name": "Bash", "tool_use_id": task, "tool_input": {"command": format!("fab job wait /tasks/{task}.output")}
        });
        let call = Call::decode(Event::PreToolUse, &serde_json::to_vec(&body).unwrap()).unwrap();
        let eval = host.evaluate_call(&call, task, SelectionMode::Full).unwrap();
        host.apply_after(&eval.call_id, &eval.after, &|_| false).unwrap();
        eval.judgment.notes
    };
    for running in ["brunning2", "bevent003"] {
        assert!(wait_on(running).iter().any(|n| n.contains("[fleet angles]") && n.contains(running)), "{running} still runs");
    }
    assert!(wait_on("bended001").is_empty(), "an ended background task is no wait");
    let ended = fs::read_to_string(state_root.join(format!("session-state/angle-wait/{}.json", state_of("bended001")))).unwrap();
    let ended: Value = serde_json::from_str(&ended).unwrap();
    assert!(ended.pointer("/state/jobs/tasks/bended001.output").is_none(), "{ended}");

    seed_wait("sess-quote", "job_4fd54b91ddac187689f2d885", 50.0 * 60.0);
    let quoted = run_bash(
        "sess-quote",
        "q2",
        "fab task update task/26014 --criterion \"... fab job wait ...\"",
    );
    assert!(
        quoted.judgment.notes.is_empty(),
        "a quoted `fab job wait` must not make an ended job a wait: {:?}",
        quoted.judgment.notes
    );
    seed_wait("sess-quote-named", "job_4fd54b91ddac187689f2d885", 50.0 * 60.0);
    let named = run_bash("sess-quote-named", "q3", "fab job wait job_4fd54b91ddac187689f2d885");
    assert!(
        named
            .judgment
            .notes
            .iter()
            .any(|n| n.contains("[fleet angles]") && n.contains("job_4fd54b91ddac187689f2d885")),
        "a `fab job wait` that names its job is a wait, so the note must be due: {:?}",
        named.judgment.notes
    );


    seed_wait("sess-wait-ended", "job_4fd54b91ddac187689f2d885", 5.0);
    let post = serde_json::to_vec(&json!({
        "session_id": "sess-wait-ended",
        "tool_name": "Bash",
        "tool_use_id": "w1",
        "tool_input": {"command": "fab job wait job_4fd54b91ddac187689f2d885"},
        "tool_response": {"stdout": "job job_4fd54b91ddac187689f2d885 state=SUCCEEDED exit_code=0\n"}
    }))
    .unwrap();
    let post_call = Call::decode(Event::PostToolUse, &post).unwrap();
    let post_eval = host.evaluate_call(&post_call, "w1", SelectionMode::Full).unwrap();
    host.apply_after(&post_eval.call_id, &post_eval.after, &|_| false).unwrap();
    assert!(post_eval.judgment.notes.is_empty(), "an ended job is no wait: {:?}", post_eval.judgment.notes);
    let ended_state: Value = serde_json::from_str(
        &fs::read_to_string(state_root.join("session-state/angle-wait/sess-wait-ended.json")).unwrap(),
    )
    .unwrap();
    assert!(
        ended_state.pointer("/state/jobs/job_4fd54b91ddac187689f2d885").is_none(),
        "a `fab job wait` whose output says the job ended must drop it from angle-wait state: {ended_state}"
    );
    for (n, cmd) in ["while ! fab job wait job_4fd54b91ddac187689f2d885; do sleep 60; done"].iter().enumerate() {
        let sess = format!("sess-var{n}");
        seed_wait(&sess, "job_4fd54b91ddac187689f2d885", 50.0 * 60.0);
        let eval = run_bash(&sess, "v1", cmd);
        assert!(eval.judgment.notes.iter().any(|x| x.contains("[fleet angles]")), "{cmd}: counted as no wait: {:?}", eval.judgment.notes);
    }
    for _ in 0..8 {
        if std::os::unix::net::UnixStream::connect(&sock_path).is_err() {
            break;
        }
    }
    let _ = server.join();
    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn angle_wait_requires_red_job_or_failed_cure_in_hour_14939() {
    use std::os::unix::net::UnixListener;

    let dir = scratch_dir("angle-wait-red-gate-14939");
    let sock_dir = dir.join("state/run");
    let cred_dir = dir.join("state/credentials");
    fs::create_dir_all(&sock_dir).unwrap();
    fs::create_dir_all(&cred_dir).unwrap();
    let sock_path = sock_dir.join("fabd.sock");
    fs::write(cred_dir.join("domain-admin.token"), "test-tok\n").unwrap();

    let listener = UnixListener::bind(&sock_path).unwrap();
    let server = std::thread::spawn(move || {
        for _ in 0..8 {
            let Ok((mut stream, _)) = listener.accept() else { break };
            let _ = stream.set_read_timeout(Some(std::time::Duration::from_secs(2)));
            let _ = stream.set_write_timeout(Some(std::time::Duration::from_secs(2)));
            let Ok(hello) = fleetd_infra::frame::read_frame::<_, Value>(&mut stream, 1 << 20) else { continue };
            let ok_tok = hello.get("token").and_then(Value::as_str) == Some("test-tok");
            let _ = fleetd_infra::frame::write_frame(&mut stream, &json!({"ok": ok_tok}), 1 << 20);
            if !ok_tok { continue; }
            let Ok(req) = fleetd_infra::frame::read_frame::<_, Value>(&mut stream, 1 << 20) else { continue };
            let jid = req.get("job").and_then(Value::as_str).unwrap_or("");
            let state = match jid {
                "job_333333333333333333333333" | "job_444444444444444444444444" | "job_555555555555555555555555" => "RUNNING",
                _ => "SUCCEEDED",
            };
            let _ = fleetd_infra::frame::write_frame(&mut stream, &json!({"ok": true, "job": {"job_id": jid, "state": state}}), 1 << 20);
        }
    });

    let rules_dir = dir.join("rules");
    fs::create_dir_all(&rules_dir).unwrap();
    fs::copy(PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../../rules/angle_wait.ts"), rules_dir.join("angle_wait.ts")).unwrap();

    let mut cfg = crate::rulewall::chain(&dir);
    let state_root = cfg.state_root.clone();
    cfg.rules_dir = Some(rules_dir);
    cfg.rungs = vec!["angle-wait".to_owned()];
    cfg.descriptors.clear();
    cfg.settings = BTreeMap::from([
        ("fabd_node.root".to_owned(), json!(dir.to_string_lossy())),
        ("fabd_node.admin_token".to_owned(), json!("state/credentials/domain-admin.token")),
    ]);
    let host = ProductionRuleHost::open(cfg).expect("host");
    let now = fleetd_infra::time::now_epoch();
    let seed = |sess: &str, job: &str, red_at: Option<f64>| {
        let p = state_root.join("session-state/angle-wait").join(format!("{sess}.json"));
        fs::create_dir_all(p.parent().unwrap()).unwrap();
        let mut st = json!({"seen": {}, "asked": {}, "jobs": { job: [now - 1080.0, now - 5.0] }, "said": []});
        if let Some(at) = red_at { st["red_at"] = json!(at); }
        fs::write(&p, json!({"version": 1, "state": st}).to_string()).unwrap();
    };
    let run = |ev: Event, sess: &str, id: &str, cmd: &str, resp: Value| {
        let mut pl = json!({"session_id": sess, "tool_name": "Bash", "tool_use_id": id, "tool_input": {"command": cmd}});
        if !resp.is_null() { pl["tool_response"] = resp; }
        let call = Call::decode(ev, &serde_json::to_vec(&pl).unwrap()).unwrap();
        let out = host.evaluate_call(&call, id, SelectionMode::Full).unwrap();
        host.apply_after(&out.call_id, &out.after, &|_| false).unwrap();
        out.judgment.notes
    };

    seed("s-clean", "job_111111111111111111111111", None);
    assert!(run(Event::PreToolUse, "s-clean", "c1", "sleep 30", Value::Null).is_empty());
    seed("s-old", "job_222222222222222222222222", Some(now - 7200.0));
    assert!(run(Event::PreToolUse, "s-old", "o1", "sleep 30", Value::Null).is_empty());

    seed("s-fail", "job_333333333333333333333333", None);
    let _ = run(Event::PostToolUseFailure, "s-fail", "f1", "cargo test", json!({"exit_code": 1}));
    assert!(run(Event::PreToolUse, "s-fail", "f2", "fab job wait job_333333333333333333333333", Value::Null).iter().any(|n| n.contains("[fleet angles]") && n.contains("job_333333333333333333333333")));

    seed("s-fab", "job_444444444444444444444444", None);
    let _ = run(Event::PostToolUse, "s-fab", "r1", "fab job status job_999999999999999999999999", json!({"stdout": "job_999999999999999999999999 state=FAILED exit_code=101\n"}));
    assert!(run(Event::PreToolUse, "s-fab", "r2", "fab job wait job_444444444444444444444444", Value::Null).iter().any(|n| n.contains("[fleet angles]") && n.contains("job_444444444444444444444444")));

    // 3) Read-only `git grep FAILED` does not arm angles.
    seed("s-grep", "job_555555555555555555555555", None);
    let _ = run(Event::PostToolUse, "s-grep", "g1", "git grep -n FAILED src/", json!({"stdout": "src/lib.rs:10: state=FAILED\n"}));
    assert!(run(Event::PreToolUse, "s-grep", "g2", "fab job wait job_555555555555555555555555", Value::Null).is_empty());
    for _ in 0..8 {
        if std::os::unix::net::UnixStream::connect(&sock_path).is_err() {
            break;
        }
    }
    let _ = server.join();
    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn angle_wait_post_rule_order_and_readonly_log_readers_43763a75() {
    use std::os::unix::net::UnixListener;
    use std::sync::{Arc, Mutex};

    let dir = scratch_dir("angle-wait-43763a75");
    fs::create_dir_all(dir.join("state/run")).unwrap();
    fs::create_dir_all(dir.join("state/credentials")).unwrap();
    let sock_path = dir.join("state/run/fabd.sock");
    fs::write(dir.join("state/credentials/domain-admin.token"), "test-tok\n").unwrap();

    let queried: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
    let queried_srv = Arc::clone(&queried);
    let listener = UnixListener::bind(&sock_path).unwrap();
    let server = std::thread::spawn(move || {
        for _ in 0..16 {
            let Ok((mut s, _)) = listener.accept() else { break };
            let _ = s.set_read_timeout(Some(std::time::Duration::from_secs(2)));
            let _ = s.set_write_timeout(Some(std::time::Duration::from_secs(2)));
            let Ok(h) = fleetd_infra::frame::read_frame::<_, Value>(&mut s, 1 << 20) else { continue };
            let ok = h.get("token").and_then(Value::as_str) == Some("test-tok");
            let _ = fleetd_infra::frame::write_frame(&mut s, &json!({"ok": ok}), 1 << 20);
            if !ok { continue; }
            let Ok(req) = fleetd_infra::frame::read_frame::<_, Value>(&mut s, 1 << 20) else { continue };
            let jid = req.get("job").and_then(Value::as_str).unwrap_or("").to_owned();
            queried_srv.lock().unwrap().push(jid.clone());
            let state = match jid.as_str() {
                "job_111111111111111111111111" | "job_222222222222222222222222" | "job_444444444444444444444444" => "FAILED",
                "job_333333333333333333333333" => "RUNNING",
                _ => "SUCCEEDED",
            };
            let _ = fleetd_infra::frame::write_frame(&mut s, &json!({"ok": true, "job": {"job_id": jid, "state": state}}), 1 << 20);
        }
    });

    let rules_dir = dir.join("rules");
    fs::create_dir_all(&rules_dir).unwrap();
    fs::copy(PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../../rules/angle_wait.ts"), rules_dir.join("angle_wait.ts")).unwrap();

    let mut cfg = crate::rulewall::chain(&dir);
    let state_root = cfg.state_root.clone();
    cfg.rules_dir = Some(rules_dir);
    cfg.rungs = vec!["angle-wait".to_owned()];
    cfg.descriptors.clear();
    cfg.settings = BTreeMap::from([
        ("fabd_node.root".to_owned(), json!(dir.to_string_lossy())),
        ("fabd_node.admin_token".to_owned(), json!("state/credentials/domain-admin.token")),
    ]);
    let host = ProductionRuleHost::open(cfg).expect("host");
    let now = fleetd_infra::time::now_epoch();
    let write_state = |sess: &str, st: Value| {
        let p = state_root.join("session-state/angle-wait").join(format!("{sess}.json"));
        fs::create_dir_all(p.parent().unwrap()).unwrap();
        fs::write(&p, json!({"version": 1, "state": st}).to_string()).unwrap();
    };
    let read_state = |sess: &str| -> Value {
        serde_json::from_str(&fs::read_to_string(state_root.join("session-state/angle-wait").join(format!("{sess}.json"))).unwrap()).unwrap()
    };
    let run = |ev: Event, sess: &str, id: &str, cmd: &str, resp: Value| {
        let mut pl = json!({"session_id": sess, "tool_name": "Bash", "tool_use_id": id, "tool_input": {"command": cmd}});
        if !resp.is_null() { pl["tool_response"] = resp; }
        let call = Call::decode(ev, &serde_json::to_vec(&pl).unwrap()).unwrap();
        let out = host.evaluate_call(&call, id, SelectionMode::Full).unwrap();
        host.apply_after(&out.call_id, &out.after, &|_| false).unwrap();
        out.judgment.notes
    };

    // Case 1a: long `fab test` whose own output first names its job, already FAILED -> silent, dropped, red_at stamped, 0 fabd queries.
    write_state("s-long-fab", json!({"seen": {}, "asked": {}, "jobs": {}, "said": []}));
    queried.lock().unwrap().clear();
    let notes_1a = run(Event::PostToolUse, "s-long-fab", "u-long-1", "fab test -- cargo test -p demo",
        json!({"stdout": "job_111111111111111111111111\ntest result: FAILED. 0 passed; 1 failed\n", "exit_code": 101}));
    assert!(notes_1a.is_empty(), "case 1a: {notes_1a:?}");
    assert!(queried.lock().unwrap().is_empty(), "case 1a fabd: {:?}", *queried.lock().unwrap());
    let st_1a = read_state("s-long-fab");
    assert!(st_1a.pointer("/state/jobs/job_111111111111111111111111").is_none() && st_1a.pointer("/state/red_at").and_then(Value::as_f64).is_some(), "{st_1a}");

    write_state("s-long-fab-fabd", json!({"seen": {}, "asked": {}, "jobs": {}, "said": []}));
    queried.lock().unwrap().clear();
    let notes_1b = run(Event::PostToolUse, "s-long-fab-fabd", "u-long-2", "fab test -- cargo test -p demo",
        json!({"stdout": "submitted job_444444444444444444444444\nerror: could not compile `demo`\n", "exit_code": 101}));
    assert!(notes_1b.is_empty(), "case 1b: {notes_1b:?}");
    assert!(queried.lock().unwrap().is_empty(), "case 1b fabd: {:?}", *queried.lock().unwrap());
    assert!(read_state("s-long-fab-fabd").pointer("/state/jobs/job_444444444444444444444444").is_none());

    write_state("s-old-fail", json!({
        "seen": {}, "asked": {},
        "jobs": { "job_222222222222222222222222": [now - 1200.0, now - 1100.0], "job_333333333333333333333333": [now - 900.0, now - 5.0] },
        "said": []
    }));
    queried.lock().unwrap().clear();
    assert!(run(Event::PreToolUse, "s-old-fail", "w2", "fab job wait job_333333333333333333333333", Value::Null).is_empty());
    assert_eq!(*queried.lock().unwrap(), vec!["job_333333333333333333333333".to_owned()]);
    assert!(read_state("s-old-fail").pointer("/state/red_at").is_none());
    queried.lock().unwrap().clear();
    let _ = run(Event::PostToolUse, "s-old-fail", "ls1", "ls", json!({"stdout": "README.md\n"}));
    assert!(queried.lock().unwrap().is_empty(), "non-waiting call queried fabd");

    for (idx, cmd) in ["sed -n '1,50p' /tmp/job.log", "awk '/FAILED/ {print $0}' /tmp/job.log", "cat /tmp/job.log | sed -n '1,50p'"].into_iter().enumerate() {
        let sess = format!("s-log-{idx}");
        write_state(&sess, json!({"seen": {}, "asked": {}, "jobs": { "job_333333333333333333333333": [now - 900.0, now - 5.0] }, "said": []}));
        let _ = run(Event::PostToolUse, &sess, &format!("r{idx}"), cmd, json!({"stdout": "test result: FAILED. 0 passed; 1 failed\n"}));
        assert!(run(Event::PreToolUse, &sess, &format!("w{idx}"), "fab job wait job_333333333333333333333333", Value::Null).is_empty(), "case 3 ({cmd})");
    }

    for _ in 0..16 { if std::os::unix::net::UnixStream::connect(&sock_path).is_err() { break; } }
    let _ = server.join();
    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn angle_wait_four_cases() {
    use std::os::unix::net::UnixListener;

    let dir = scratch_dir("angle-wait-16810");
    let sock_dir = dir.join("state/run");
    let cred_dir = dir.join("state/credentials");
    fs::create_dir_all(&sock_dir).unwrap();
    fs::create_dir_all(&cred_dir).unwrap();
    let sock_path = sock_dir.join("fabd.sock");
    fs::write(cred_dir.join("domain-admin.token"), "test-tok\n").unwrap();
    // The registry the project lens reads (store_scope.rs:108): one project whose path is this scratch dir, so the
    // call's cwd resolves to it and the hook sends that project with job.get, the way a real call does.
    fs::write(dir.join("registry.json"), json!({"projects": {"p": {"path": dir.to_string_lossy()}}}).to_string()).unwrap();

    let listener = UnixListener::bind(&sock_path).unwrap();
    let server = std::thread::spawn(move || {
        for _ in 0..16 {
            let Ok((mut stream, _)) = listener.accept() else { break };
            let _ = stream.set_read_timeout(Some(std::time::Duration::from_secs(2)));
            let _ = stream.set_write_timeout(Some(std::time::Duration::from_secs(2)));
            let Ok(hello) = fleetd_infra::frame::read_frame::<_, Value>(&mut stream, 1 << 20) else { continue };
            let ok_tok = hello.get("token").and_then(Value::as_str) == Some("test-tok");
            let _ = fleetd_infra::frame::write_frame(&mut stream, &json!({"ok": ok_tok}), 1 << 20);
            if !ok_tok { continue; }
            let Ok(req) = fleetd_infra::frame::read_frame::<_, Value>(&mut stream, 1 << 20) else { continue };
            if req.get("project").and_then(Value::as_str) != Some("p") {
                let _ = fleetd_infra::frame::write_frame(&mut stream, &json!({"ok": false, "error": "DENIED"}), 1 << 20);
                continue;
            }
            let jid = req.get("job").and_then(Value::as_str).unwrap_or("");
            let state = match jid {
                "job_aaaa00000000000000000001" => "SUCCEEDED",
                "job_bbbb00000000000000000002" => "RUNNING",
                _ => "SUCCEEDED",
            };
            let _ = fleetd_infra::frame::write_frame(&mut stream, &json!({"ok": true, "job": {"job_id": jid, "state": state}}), 1 << 20);
        }
    });

    let rules_dir = dir.join("rules");
    fs::create_dir_all(&rules_dir).unwrap();
    fs::copy(PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../../rules/angle_wait.ts"), rules_dir.join("angle_wait.ts")).unwrap();

    let mut cfg = crate::rulewall::chain(&dir);
    let state_root = cfg.state_root.clone();
    cfg.rules_dir = Some(rules_dir);
    cfg.rungs = vec!["angle-wait".to_owned()];
    cfg.descriptors.clear();
    cfg.settings = BTreeMap::from([
        ("fabd_node.root".to_owned(), json!(dir.to_string_lossy())),
        ("fabd_node.admin_token".to_owned(), json!("state/credentials/domain-admin.token")),
    ]);
    let host = ProductionRuleHost::open(cfg).expect("host");
    let now = fleetd_infra::time::now_epoch();

    let seed_wait = |session: &str, job: &str, age_s: f64, red_at: Option<f64>| {
        let p = state_root.join("session-state/angle-wait").join(format!("{session}.json"));
        fs::create_dir_all(p.parent().unwrap()).unwrap();
        // `current` is the base's field for "the job this session last waited on"; the cure removes it, so a
        // session that has waited before is seeded the way a real one is.
        let mut st = json!({"seen": {}, "asked": {}, "jobs": { job: [now - age_s, now - 5.0] }, "current": job, "said": []});
        if let Some(at) = red_at { st["red_at"] = json!(at); }
        fs::write(&p, json!({"version": 1, "state": st}).to_string()).unwrap();
    };

    let run_bash = |session: &str, id: &str, cmd: &str| {
        let body = serde_json::to_vec(&json!({
            "session_id": session,
            "tool_name": "Bash",
            "tool_use_id": id,
            "cwd": dir.to_string_lossy(),
            "tool_input": {"command": cmd}
        }))
        .unwrap();
        let call = Call::decode(Event::PreToolUse, &body).unwrap();
        let eval = host.evaluate_call(&call, id, SelectionMode::Full).unwrap();
        host.apply_after(&eval.call_id, &eval.after, &|_| false).unwrap();
        eval
    };

    // (a) The 6:41 command shape: `fab task add` with "sleep 2" in --act, a tracked job, says nothing.
    // The command names no literal job id, so waitsOn returns null and no note is drawn.
    seed_wait("s-641", "job_cccc00000000000000000003", 18.0 * 60.0, Some(now - 30.0));
    let eval_641 = run_bash("s-641", "t641", "fab task add --act 'sleep 2' task/99999");
    assert!(eval_641.judgment.notes.is_empty(), "(a) 6:41 shape must say nothing: {:?}", eval_641.judgment.notes);

    // (b) A returned long shell call with no job says nothing.
    // The command names no literal job id, so waitsOn returns null and no note is drawn.
    seed_wait("s-njob", "job_dddd00000000000000000004", 18.0 * 60.0, Some(now - 30.0));
    let eval_njob = run_bash("s-njob", "tnj", "sleep 3600");
    assert!(eval_njob.judgment.notes.is_empty(), "(b) no-job call must say nothing: {:?}", eval_njob.judgment.notes);

    // (c) A finished job says nothing through the real fabd read.
    // The command names a literal job id, but fabd reports SUCCEEDED, so the job is dropped and no note is drawn.
    seed_wait("s-done", "job_aaaa00000000000000000001", 18.0 * 60.0, Some(now - 30.0));
    let eval_done = run_bash("s-done", "tdn", "fab job wait job_aaaa00000000000000000001");
    assert!(eval_done.judgment.notes.is_empty(), "(c) finished job must say nothing: {:?}", eval_done.judgment.notes);
    let done_state: Value = serde_json::from_str(
        &fs::read_to_string(state_root.join("session-state/angle-wait/s-done.json")).unwrap(),
    )
    .unwrap();
    assert!(done_state.pointer("/state/jobs/job_aaaa00000000000000000001").is_none());

    // (d) Control: a PreToolUse `fab job wait job_X` on a running job past 600 s with a recent red still speaks.
    seed_wait("s-live", "job_bbbb00000000000000000002", 18.0 * 60.0, Some(now - 30.0));
    let eval_live = run_bash("s-live", "tlv", "fab job wait job_bbbb00000000000000000002");
    assert!(
        eval_live.judgment.notes.iter().any(|n| n.contains("[fleet angles]") && n.contains("job_bbbb00000000000000000002")),
        "(d) running job past 600 s with recent red must speak: {:?}",
        eval_live.judgment.notes
    );

    for _ in 0..16 { if std::os::unix::net::UnixStream::connect(&sock_path).is_err() { break; } }
    let _ = server.join();
    let _ = fs::remove_dir_all(&dir);
}
