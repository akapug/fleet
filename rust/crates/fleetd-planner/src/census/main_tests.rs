use super::*;
use super::tests::{knobs, temp_dir, PrefixFixture, plant_pid};

    #[test]
    fn rest_reader_counts_real_child_transcripts_and_keeps_unread_distinct() {
        let root = std::env::temp_dir().join(format!("fleet-rest-census-{}", std::process::id()));
        let session = format!("rest-fixture-{}", std::process::id());
        let parent = root.join(format!("projects/p/{session}.jsonl"));
        let subs = parent.with_extension("").join("subagents");
        fs::create_dir_all(&subs).unwrap();
        let child = subs.join("agent-a.jsonl");
        let read = rest_reader(&root);
        let path = parent.to_str().unwrap();
        let write = |reason: &str, content: Value| {
            let line = json!({"type": "assistant", "message": {"stop_reason": reason, "content": [content]}});
            fs::write(&child, format!("{line}\n")).unwrap();
        };
        write("tool_use", json!({"type": "tool_use"}));
        assert_eq!(read(&session, path, 30.0), Ok(1));
        write("end_turn", json!({"type": "text", "text": "done"}));
        assert_eq!(read(&session, path, 30.0), Ok(0));
        assert!(read(&session, path, 0.0).unwrap_err().contains("budget"));
        for bad in [-1.0, f64::NAN, f64::INFINITY, 1e308] {
            assert!(read(&session, path, bad).is_err());
        }
        fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn helpers_lists_each_running_helper_by_its_own_words_and_state() {
        let root = std::env::temp_dir().join(format!("fleet-helpers-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        let session = format!("helpers-fixture-{}", std::process::id());
        let parent = root.join(format!("projects/p/{session}.jsonl"));
        let subs = parent.with_extension("").join("subagents");
        fs::create_dir_all(&subs).unwrap();
        let stamp = "2026-12-26T00:00:00Z";
        let now = fleetd_infra::time::UtcTimestamp::parse_rfc3339(stamp).unwrap().as_unix_f64() + 660.0;

        // Waits for a job: an open background shell, never told it ended.
        let job = subs.join("agent-job.jsonl");
        fs::write(&job, format!("{}\n{}\n",
            json!({"type": "user", "timestamp": stamp, "toolUseResult": {"backgroundTaskId": "shell-42"},
                   "message": {"content": [{"type": "tool_result"}]}}),
            json!({"type": "assistant", "timestamp": stamp, "message": {"stop_reason": "end_turn",
                   "content": [{"type": "text", "text": "I will watch the job and report back."}]}}))).unwrap();

        // Silent 11 minutes: last wrote at `stamp`, still running, no shell, no question.
        let silent = subs.join("agent-silent.jsonl");
        fs::write(&silent, format!("{}\n",
            json!({"type": "assistant", "timestamp": stamp, "message": {"stop_reason": "tool_use",
                   "content": [{"type": "tool_use", "id": "c1", "name": "Bash",
                                "input": {"description": "check the log", "command": "tail -f out.log"}}]}})))
            .unwrap();

        // Asks the agent: a script stands at a permission question.
        let asked = subs.join("agent-asked.jsonl");
        fs::write(&asked, format!("{}\n{}\n\n",
            json!({"type": "assistant", "timestamp": stamp, "message": {"stop_reason": "tool_use",
                   "content": [{"type": "tool_use", "id": "q1", "name": "Eval",
                                "input": {"description": "run the build script"}}]}}),
            json!({"type": "user", "timestamp": stamp, "message": {"content": [
                {"type": "tool_result", "tool_use_id": "q1",
                 "content": format!("Poll <event kind=\"repl-status\">eval #7 started after 60s {PROMPT_WORDS}")}]}})))
            .unwrap();

        let payload = json!({"session_id": session, "transcript_path": parent.to_string_lossy()});
        let mut k = knobs();
        k.live_max_age_s = f64::INFINITY;
        let lines = Census::default().helpers(&payload, now, &k).unwrap();
        assert_eq!(lines.len(), 3, "{lines:?}");
        let find = |id: &str| lines.iter().find(|l| l["id"].as_str() == Some(id)).unwrap_or_else(|| panic!("no {id}: {lines:?}"));

        let job = find("job");
        assert_eq!(job["state"], json!("waits for its background shell"), "{job:?}");
        assert_eq!(job["act"], json!("I will watch the job and report back."), "{job:?}");

        let silent = find("silent");
        assert_eq!(silent["state"], json!("working"), "{silent:?}");
        assert_eq!(silent["act"], json!("check the log"), "{silent:?}");
        assert_eq!(silent["age_s"], json!(660.0), "{silent:?}");

        let asked = find("asked");
        assert_eq!(asked["state"], json!("stands at a permission question"), "{asked:?}");
        assert_eq!(asked["act"], json!("run the build script"), "{asked:?}");

        // The criterion's order: the one that waits for the agent first; then the one with no act over ten minutes
        // (660s) and nothing it waits for; then the rest - the job waiter is old too, but waits for its shell, not
        // the agent, so it stays last. RED ON THE UNSORTED LIST: the walk's own id order reads asked, job, silent.
        let at = |id: &str| lines.iter().position(|l| l["id"].as_str() == Some(id)).unwrap_or_else(|| panic!("no {id}: {lines:?}"));
        assert!(at("asked") < at("silent") && at("silent") < at("job"), "{lines:?}");

        fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn an_agy_helper_that_only_waits_for_a_fab_job_is_said_so_and_no_other() {
        let root = std::env::temp_dir().join(format!("fleet-helpers-job-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        let brain = root.join(".gemini/antigravity-cli/brain");
        let parent = agy_transcript(&brain, "parent-job");
        fs::create_dir_all(parent.parent().unwrap()).unwrap();
        let wrapped = |cmd: &str| format!("bash /g/.state/hooks/.state/hub-cost/scripts/call_9f3a01.sh {}", fleetd_infra::shell::quote(cmd));
        let pushed = "cd /room && \\\nfab test -- bash -lc 'set -e\npnpm test'";
        let mine = "WT=/room\nfab test --repo \"$WT\" --cores 2:8 -- bash -c 'go test ./...'";
        let cases: [(&str, Vec<String>, bool); 8] = [
            ("wait", vec![wrapped("fab job wait job_0123456789abcdef01234567")], true),
            ("test", vec![wrapped(pushed), wrapped(mine), wrapped("env -u GIT_CONFIG_GLOBAL timeout 600 fab test -- true 2>&1 | tail -40")], true),
            ("timer", vec!["Timer: 300s, Prompt: look at the job".to_owned()], false),
            ("chain", vec![wrapped("fab test -- true && git push")], false),
            ("beside", vec![wrapped("fab job wait job_0123456789abcdef01234567"), wrapped("cargo build")], false),
            ("cancel", vec![wrapped("fab test --cancel-on-exit -- true")], false),
            ("cut", vec![wrapped("fab test -- true")], false),
            ("inside", vec![wrapped("fab test -- true")], false),
        ];
        let mut spawned = String::new();
        for (cid, tasks, _) in &cases {
            spawned += &format!("{}\n", json!({"type": "GENERIC", "content": format!("Created the following subagent: {}", json!({"conversationId": cid}))}));
            let child = agy_transcript(&brain, cid);
            fs::create_dir_all(child.parent().unwrap()).unwrap();
            let mut lines = String::new();
            for (n, task) in tasks.iter().enumerate() {
                let mut rec = json!({"type": "GENERIC", "status": "RUNNING", "content": format!(
                    "Tool is running as a background task with task id: {cid}/task-{n}\nTask Description: {task}\nTask logs are available at: file:///x")});
                if *cid == "cut" { rec["truncated_fields"] = json!(["content"]); }
                lines += &format!("{rec}\n");
            }
            let last = if *cid == "inside" {
                json!({"type": "PLANNER_RESPONSE", "status": "DONE", "tool_calls": [{"name": "run_command"}]})
            } else {
                json!({"type": "PLANNER_RESPONSE", "status": "DONE", "content": "I wait."})
            };
            fs::write(&child, format!("{lines}{last}\n")).unwrap();
        }
        fs::write(&parent, spawned).unwrap();

        let mut k = knobs();
        k.live_max_age_s = f64::INFINITY;
        let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_secs_f64();
        let lines = Census::default().helpers(&json!({"transcript_path": parent.to_string_lossy()}), now, &k).unwrap();
        for (cid, _, job_only) in &cases {
            let line = lines.iter().find(|l| l["id"] == json!(cid)).unwrap_or_else(|| panic!("no {cid}: {lines:?}"));
            assert_eq!(line["job_only"], json!(job_only), "{cid}: {line}");
        }
        fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn an_agy_helper_the_account_refused_is_not_counted_at_work() {
        let root = std::env::temp_dir().join(format!("fleet-helpers-refused-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        let brain = root.join(".gemini/antigravity-cli/brain");
        let parent = agy_transcript(&brain, "parent-refused");
        fs::create_dir_all(parent.parent().unwrap()).unwrap();
        let (later, before) = ("2099-01-01T00:00:00Z", "2020-01-01T00:00:00Z");
        let quota = "RESOURCE_EXHAUSTED (code 429): Individual quota reached.";
        let notice = |cid: &str, at: &str, kind: &str, sender: &str, error: &str| json!({"type": kind, "status": "DONE", "created_at": at, "content": format!(
            "The following is a <SYSTEM_MESSAGE> not actually sent by the user.\n\n<SYSTEM_MESSAGE>\n[Message] timestamp={at} sender={sender} priority=MESSAGE_PRIORITY_HIGH content=The subagent Build (self) with id \"{cid}\" encountered an error and has either stopped or failed to start execution: {error}\n</SYSTEM_MESSAGE>")});
        let cases = [
            ("refused", notice("refused", later, "SYSTEM_MESSAGE", "system", quota), false),
            ("resumed", notice("resumed", before, "SYSTEM_MESSAGE", "system", quota), true),
            ("quoted", notice("quoted", later, "SYSTEM_MESSAGE", "quoted", quota), true),
            ("shown", notice("shown", later, "GENERIC", "system", quota), true),
            ("other", notice("other", later, "SYSTEM_MESSAGE", "system", "UNAVAILABLE (code 503)."), true),
        ];
        let mut said = String::new();
        for (cid, record, _) in &cases {
            said += &format!("{}\n", json!({"type": "GENERIC", "content": format!("Created the following subagent: {}", json!({"conversationId": cid}))}));
            said += &format!("{record}\n");
            let child = agy_transcript(&brain, cid);
            fs::create_dir_all(child.parent().unwrap()).unwrap();
            fs::write(&child, format!("{}\n", json!({"type": "GENERIC", "status": "DONE", "content": "a tool's answer"}))).unwrap();
        }
        fs::write(&parent, said).unwrap();

        let mut k = knobs();
        k.live_max_age_s = f64::INFINITY;
        let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_secs_f64();
        let payload = json!({"transcript_path": parent.to_string_lossy()});
        let lines = Census::default().helpers(&payload, now, &k).unwrap();
        for (cid, _, runs) in &cases {
            assert_eq!(lines.iter().any(|l| l["id"] == json!(cid)), *runs, "{cid}: {lines:?}");
        }
        assert_eq!(Census::default().live(&payload, None, now, &k)["live"], json!(4));
        fs::remove_dir_all(&root).unwrap();
    }

    /// Whole-second RFC3339 refusal timestamp (`YYYY-MM-DDTHH:MM:SSZ`) must treat a child whose
    /// nanosecond mtime falls in that same second (`T + 0.5`) as refused, while a later second
    /// (`T + 1.0`) or a write past a fractional timestamp (`T + 0.25` vs `T + 0.5`) still runs.
    #[test]
    fn an_agy_helper_refused_in_the_same_second_as_its_nanosecond_mtime_is_refused() {
        let root = std::env::temp_dir().join(format!("fleet-helpers-refused-samesec-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        let brain = root.join(".gemini/antigravity-cli/brain");
        let parent = agy_transcript(&brain, "parent-refused-samesec");
        fs::create_dir_all(parent.parent().unwrap()).unwrap();
        let t_secs: i64 = 1_767_096_000;
        let whole_ts = fleetd_infra::time::epoch_ts(t_secs);
        let frac_ts = whole_ts.replace('Z', ".250Z");
        let quota = "RESOURCE_EXHAUSTED (code 429): Individual quota reached.";
        let notice = |cid: &str, at: &str| json!({"type": "SYSTEM_MESSAGE", "status": "DONE", "created_at": at, "content": format!(
            "The following is a <SYSTEM_MESSAGE> not actually sent by the user.\n\n<SYSTEM_MESSAGE>\n[Message] timestamp={at} sender=system priority=MESSAGE_PRIORITY_HIGH content=The subagent Build (self) with id \"{cid}\" encountered an error and has either stopped or failed to start execution: {quota}\n</SYSTEM_MESSAGE>")});
        let cases = [
            ("same-sec", &whole_ts, t_secs as f64 + 0.5, false),
            ("next-sec", &whole_ts, t_secs as f64 + 1.0, true),
            ("frac-after", &frac_ts, t_secs as f64 + 0.5, true),
            ("frac-before", &frac_ts, t_secs as f64 + 0.1, false),
        ];
        let mut said = String::new();
        for (cid, ts, child_mtime, _) in &cases {
            said += &format!("{}\n", json!({"type": "GENERIC", "content": format!("Created the following subagent: {}", json!({"conversationId": cid}))}));
            said += &format!("{}\n", notice(cid, ts));
            let child = agy_transcript(&brain, cid);
            fs::create_dir_all(child.parent().unwrap()).unwrap();
            fs::write(&child, format!("{}\n", json!({"type": "GENERIC", "status": "DONE", "content": "a tool's answer"}))).unwrap();
            fs::File::options().write(true).open(&child).unwrap().set_modified(fleetd_infra::time::safe_system_time(*child_mtime)).unwrap();
        }
        fs::write(&parent, said).unwrap();

        let mut k = knobs();
        k.live_max_age_s = f64::INFINITY;
        let payload = json!({"transcript_path": parent.to_string_lossy()});
        let lines = Census::default().helpers(&payload, t_secs as f64 + 10.0, &k).unwrap();
        for (cid, _, _, runs) in &cases {
            assert_eq!(lines.iter().any(|l| l["id"] == json!(cid)), *runs, "{cid}: {lines:?}");
        }
        fs::remove_dir_all(&root).unwrap();
    }

    /// A helper whose last call is a wait keeps the act it last said in its own words.
    ///
    /// RED ON THE OLD SOURCE: `tail_walk` overwrites `last_desc` on every `tool_use`, so a last call without a
    /// description (the wait) wipes the described call's act and `last_act` reads empty although the helper said words.
    /// The fix keeps the last described call's description and the last written sentence instead of wiping them.
    #[test]
    fn a_helper_whose_last_call_is_a_wait_keeps_its_last_act_in_its_own_words() {
        let root = std::env::temp_dir().join(format!("fleet-helpers-wait-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        let session = format!("helpers-wait-{}", std::process::id());
        let parent = root.join(format!("projects/p/{session}.jsonl"));
        let subs = parent.with_extension("").join("subagents");
        fs::create_dir_all(&subs).unwrap();
        let stamp = "2026-12-27T00:00:00Z";
        let now = fleetd_infra::time::UtcTimestamp::parse_rfc3339(stamp).unwrap().as_unix_f64() + 30.0;

        // A described call, then a last call that is a wait: no description, no text of its own.
        let waiter = subs.join("agent-wait.jsonl");
        fs::write(&waiter, format!("{}\n{}\n",
            json!({"type": "assistant", "timestamp": stamp, "message": {"stop_reason": "tool_use",
                   "content": [{"type": "tool_use", "id": "c1", "name": "Bash",
                                "input": {"description": "check the log", "command": "tail -f out.log"}}]}}),
            json!({"type": "assistant", "timestamp": stamp, "message": {"stop_reason": "tool_use",
                   "content": [{"type": "tool_use", "id": "c2", "name": "Bash",
                                "input": {"command": "sleep 30"}}]}}))).unwrap();

        // A written sentence, then a last call that is a wait: the sentence is the last act in its own words and the
        // wait record carries no text of its own to reset it to.
        let said = subs.join("agent-said.jsonl");
        fs::write(&said, format!("{}\n{}\n",
            json!({"type": "assistant", "timestamp": stamp, "message": {"stop_reason": "tool_use",
                   "content": [{"type": "text", "text": "I am waiting for the job"}]}}),
            json!({"type": "assistant", "timestamp": stamp, "message": {"stop_reason": "tool_use",
                   "content": [{"type": "tool_use", "id": "c3", "name": "Bash",
                                "input": {"command": "sleep 30"}}]}}))).unwrap();

        // An injected note (a user record's text) is not the helper's own words: a described call after it is the act,
        // and the note does not stand over it.
        let noted = subs.join("agent-noted.jsonl");
        fs::write(&noted, format!("{}\n{}\n",
            json!({"type": "user", "timestamp": stamp, "message": {"content": [
                   {"type": "text", "text": "<task-notification>a note from outside</task-notification>"}]}}),
            json!({"type": "assistant", "timestamp": stamp, "message": {"stop_reason": "tool_use",
                   "content": [{"type": "tool_use", "id": "c4", "name": "Bash",
                                "input": {"description": "read the result", "command": "cat out"}}]}}))).unwrap();

        let payload = json!({"session_id": session, "transcript_path": parent.to_string_lossy()});
        let mut k = knobs();
        k.live_max_age_s = f64::INFINITY;
        let lines = Census::default().helpers(&payload, now, &k).unwrap();
        assert_eq!(lines.len(), 3, "{lines:?}");
        let find = |id: &str| lines.iter().find(|l| l["id"].as_str() == Some(id)).unwrap_or_else(|| panic!("no {id}: {lines:?}"));
        // The act stays the last one said in its own words; the later wait does not wipe it.
        assert_eq!(find("wait")["act"], json!("check the log"), "{lines:?}");
        // A written sentence is the last act in its own words; the later wait does not reset it to empty.
        assert_eq!(find("said")["act"], json!("I am waiting for the job"), "{lines:?}");
        // The injected note is not the helper's own words; the described call after it is the act.
        assert_eq!(find("noted")["act"], json!("read the result"), "{lines:?}");

        fs::remove_dir_all(&root).unwrap();
    }

    /// RED ON THE OLD SOURCE: the takes are counted only when the knobs name their root (`reserving`). A census built
    /// from the plain `Knobs::of` reads the disk alone (1, not 3), which is the snapshot a concurrent launch saw.
    #[test]
    fn the_spawn_door_takes_count_beside_the_census_and_an_unread_one_is_unknown() {
        let root = std::env::temp_dir().join(format!("reserve-census-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        let session = format!("reserve-fixture-{}", std::process::id());
        let parent = root.join(format!("projects/p/{session}.jsonl"));
        let subs = parent.with_extension("").join("subagents");
        fs::create_dir_all(&subs).unwrap();
        let child = subs.join("agent-a.jsonl");
        let line = json!({"type": "assistant", "message": {"stop_reason": "tool_use", "content": [{"type": "tool_use"}]}});
        fs::write(&child, format!("{line}\n")).unwrap();
        let payload = json!({"session_id": session, "transcript_path": parent.to_string_lossy()});
        let now = SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_secs_f64();
        let k = knobs().reserving(&root);
        let mut census = Census::default();
        assert_eq!(census.live(&payload, None, now, &k)["live"], json!(1), "the disk count alone");
        // Two launches have taken lanes and their subagent records are not on disk yet.
        let path = fleetd_infra::spawnreserve::path(&root);
        let take = |id: &str| fleetd_infra::spawnreserve::Take { id: id.into(), at: now, session: None, seat: None, root: Some(subs.to_string_lossy().into_owned()), rows: Vec::new(), kind: None };
        fleetd_infra::spawnreserve::under_lock(&path, |takes| {
            takes.insert("toolu_1".into(), take("toolu_1"));
            takes.insert("toolu_2".into(), take("toolu_2"));
        })
        .unwrap();
        let counted = census.live(&payload, None, now, &k);
        assert_eq!(counted["live"], json!(3), "1 live + 2 reserved: {counted}");
        assert_eq!(counted["parts"]["reserved"], json!(2));
        // The same record under a census that names no root is the snapshot a launch used to judge on: the disk alone.
        assert_eq!(census.live(&payload, None, now, &knobs())["live"], json!(1), "no root: the takes are invisible");
        // Past the TTL a take holds no lane.
        assert_eq!(census.live(&payload, None, now + 10_000.0, &k)["live"], json!(1));
        // A corrupt record is UNKNOWN with its reason, never a confident zero.
        fs::write(&path, "{not json").unwrap();
        let unread = census.live(&payload, None, now, &k);
        assert_eq!(unread["live"], Value::Null, "{unread}");
        assert_eq!(unread["why"]["reader"], json!("spawn-reservation"));
        // A census that does not reserve (the rest reader, every non-door reader) counts the disk alone.
        assert_eq!(census.live(&payload, None, now, &knobs())["live"], json!(1));
        fs::remove_dir_all(&root).unwrap();
    }

    /// Two censuses in one window take one pass, and a pass over processes that did not change reads no command line a
    /// second time.
    #[cfg(target_os = "linux")]
    #[test]
    fn an_unchanged_process_table_is_not_read_again() {
        const SHELLS: usize = 20;
        const ARGV: usize = 6000;
        let dir = std::env::temp_dir().join(format!("census-held-once-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let tasks = dir.join("sess-held-once/tasks");
        fs::create_dir_all(&tasks).unwrap();
        let mut kids: Vec<std::process::Child> = (0..SHELLS)
            .map(|i| {
                std::process::Command::new("sh")
                    .args(["-c", "read line", "sh", &"x".repeat(ARGV)])
                    .stdin(std::process::Stdio::piped())
                    .stdout(fs::File::create(tasks.join(format!("b{i:08}.output"))).unwrap())
                    .spawn()
                    .unwrap()
            })
            .collect();
        let read = |c: &mut Census, window: f64| {
            let k = Knobs { shell_snapshot_s: window, ..knobs() };
            let before = fleetd_infra::proc::thread_read_bytes().expect("rchar");
            let seen = c.held_shells("sess-held-once", &k).expect("/proc reads").len();
            (seen, fleetd_infra::proc::thread_read_bytes().expect("rchar") - before)
        };
        let (mut one, mut two) = (Census::default(), Census::default());
        let first = read(&mut one, 0.0);
        let again = read(&mut one, 0.0);
        let other = read(&mut two, 60.0);
        for kid in &mut kids {
            let _ = kid.kill();
            let _ = kid.wait();
        }
        let _ = fs::remove_dir_all(&dir);
        println!("held shells and bytes read: first {first:?}, the next pass {again:?}, another census in the window {other:?}");
        assert_eq!((first.0, again.0, other.0), (SHELLS, SHELLS, SHELLS), "every pass sees every shell");
        assert!(again.1 < (SHELLS * ARGV / 4) as u64, "the next pass read {} bytes: the command lines again", again.1);
        assert!(other.1 < ARGV as u64, "another census in the window read {} bytes: a pass of its own", other.1);
    }

    /// A fold, a relaunch and a rest each end a harness, so each must see a shell started since the pass every other census
    /// of the window still answers from: a stale answer here ends running work.
    #[cfg(target_os = "linux")]
    #[test]
    fn a_fold_and_a_rest_see_a_shell_started_since_the_shared_pass() {
        let root = temp_dir("fresh-pass");
        let sid = format!("fresh-pass-{}", std::process::id());
        // A process of its own stands in for the harness that holds the session: this test's would claim the shells the
        // tests beside it start, which descend from it.
        let mut harness = std::process::Command::new("sleep").arg("60").spawn().unwrap();
        let pid = i64::from(harness.id());
        let born = stat_field(Path::new("/proc"), pid, 19).unwrap();
        fs::create_dir_all(root.join("sessions")).unwrap();
        fs::write(root.join(format!("sessions/{pid}.json")), json!({
            "sessionId": sid, "pid": pid, "procStart": born, "startedAt": 1000
        }).to_string()).unwrap();
        // A finished subagent that started the shell, marked finished in meta.json (as Claude Code writes on turn end)
        // so only the process table says its shell lives once spawned below.
        let transcript = root.join(format!("projects/p/{sid}.jsonl"));
        let subs = transcript.with_extension("").join("subagents");
        fs::create_dir_all(&subs).unwrap();
        fs::write(&transcript, "").unwrap();
        let start = json!({"type": "user", "toolUseResult": {"backgroundTaskId": "bfresh001"}, "message": {"content": [{"type": "tool_result"}]}});
        let busy = json!({"type": "assistant", "message": {"stop_reason": "tool_use", "content": [{"type": "text", "text": "x".repeat(4000)}]}});
        let end = json!({"type": "assistant", "message": {"stop_reason": "end_turn", "content": [{"type": "text", "text": "done"}]}});
        fs::write(subs.join("agent-a.jsonl"), format!("{start}\n{}{end}\n", format!("{busy}\n").repeat(75))).unwrap();
        fs::write(subs.join("agent-a.meta.json"), json!({"finished": true}).to_string()).unwrap();

        let (rest, fold) = (rest_reader(&root), background_censuses(&root));
        let own = BTreeSet::from([sid.clone()]);
        let ask = || (rest(&sid, transcript.to_str().unwrap(), 30.0), (fold.settle)(&transcript, &own));
        assert_eq!(ask(), (Ok(0), Some(Vec::new())), "nothing runs yet, and each census now holds a pass good for 60 s");

        let tasks = root.join(format!("out/{sid}/tasks"));
        fs::create_dir_all(&tasks).unwrap();
        let mut shell = std::process::Command::new("sleep")
            .arg("60")
            .stdout(fs::File::create(tasks.join("bfresh001.output")).unwrap())
            .spawn()
            .unwrap();
        let (rested, settled) = ask();
        let shell_pid = shell.id();
        for child in [&mut shell, &mut harness] {
            let _ = child.kill();
            let _ = child.wait();
        }
        assert_eq!(rested, Ok(1), "a rest counts the shell started since");
        assert_eq!(settled, Some(vec![format!("shell bfresh001 of session {sid} (pid {shell_pid})")]), "a fold and a relaunch name it");
        let _ = fs::remove_dir_all(&root);
    }

    /// What a pass keeps of a command line is the process image's: an exec under the same pid and start, and a reused pid,
    /// are read again, and a process that is gone is forgotten.
    #[test]
    fn a_kept_command_line_ends_with_its_process_image() {
        let dir = temp_dir("holder-image");
        let out = dir.join("sess/tasks/b1.output");
        fs::create_dir_all(out.parent().unwrap()).unwrap();
        fs::write(&out, b"").unwrap();
        let proc = dir.join("proc");
        fs::create_dir_all(proc.join("400/fd")).unwrap();
        fs::create_dir_all(proc.join("400/task/400")).unwrap();
        fs::create_dir_all(proc.join("401")).unwrap();
        fs::write(proc.join("stat"), "btime 1700000000\n").unwrap();
        std::os::unix::fs::symlink(&out, proc.join("400/fd/1")).unwrap();
        fs::write(proc.join("400/task/400/children"), "401\n").unwrap();
        let put = |pid: i64, name: &str, born: u64, argv_at: u64, argv: &[u8]| {
            let zeros = |n: usize| " 0".repeat(n);
            // After the name: field 4 is the parent, 22 the start, 48 and 49 the argv's two ends.
            let line = format!("{pid} ({name}) S 1{} {born}{} {argv_at} {}\n", zeros(17), zeros(25), argv_at + argv.len() as u64);
            fs::write(proc.join(format!("{pid}/stat")), line).unwrap();
            fs::write(proc.join(format!("{pid}/cmdline")), argv).unwrap();
        };
        let wrapper: &[u8] = b"bash\0/tmp/shell-snapshots/snapshot-bash-1.sh\0";
        let mut told = HashMap::new();
        let mut live = || held_shell_snapshot(&proc, &mut told).unwrap().contains_key("sess");
        put(400, "bash", 500, 9000, wrapper);
        put(401, "bash", 600, 8000, b"bash\0work.sh\0");
        assert!(live(), "a wrapper whose child works is live");
        put(401, "bash", 600, 7000, b"sleep\x0060\0");
        assert!(!live(), "the child became a sleep by exec: its argv moved, so it is read again");
        put(401, "bash", 700, 7000, b"cargo\0");
        assert!(live(), "another process took the pid: its start moved, so it is read again");
        // Kept while the image holds: the file's own bytes moved and nothing says so.
        fs::write(proc.join("401/cmdline"), b"sleep\x0060\0").unwrap();
        assert!(live(), "an unchanged image is not read again");
        fs::write(proc.join("400/task/400/children"), "").unwrap();
        assert!(!live());
        assert_eq!(told.keys().copied().collect::<Vec<_>>(), [400], "a process no pass met is forgotten");
        let _ = fs::remove_dir_all(&dir);
    }

    /// Work per count is bounded: N counts inside `shell_snapshot_s` take one pass over /proc, not N.
    #[test]
    fn counts_inside_the_snapshot_window_share_one_proc_pass() {
        let mut k = knobs();
        k.shell_snapshot_s = 60.0;
        let mut c = Census::default();
        for _ in 0..50 {
            c.held_shells("no-such-session", &k).expect("/proc reads");
        }
        assert_eq!(c.walks, 1, "50 counts in one window walked /proc {} times", c.walks);
        k.shell_snapshot_s = 0.0;
        for _ in 0..3 {
            c.held_shells("no-such-session", &k).expect("/proc reads");
        }
        assert_eq!(c.walks, 4, "a window of 0 walks /proc at every count (the rollback)");
    }

    #[test]
    fn resume_index_bounds_non_harness_cmdlines_and_keeps_long_claude_cmdline() {
        let root = std::env::temp_dir().join(format!("resume-bounded-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        let home = root.join("home");
        let proc = root.join("proc");
        fs::create_dir_all(&home).unwrap();
        fs::create_dir_all(&proc).unwrap();
        fs::write(proc.join("stat"), "btime 1700000000\n").unwrap();

        // 10 non-harness `ssh` processes with 64 KiB cmdlines (640 KiB total).
        let big_ssh = format!("ssh\0-o\0BatchMode=yes\0{}\0", "p".repeat(65_536));
        for pid in 100..110 {
            let pdir = proc.join(pid.to_string());
            fs::create_dir_all(&pdir).unwrap();
            fs::write(pdir.join("cmdline"), big_ssh.as_bytes()).unwrap();
        }
        // 1 Claude harness whose argv[0] names `claude` with a >4 KiB prompt flag BEFORE `--resume`.
        let pdir = proc.join("200");
        fs::create_dir_all(&pdir).unwrap();
        let long_claude = format!(
            "/opt/claude/versions/2.1.348\0--append-system-prompt\0{}\0--resume\0sid-long\0",
            "x".repeat(6_000)
        );
        fs::write(pdir.join("cmdline"), long_claude.as_bytes()).unwrap();
        fs::write(pdir.join("environ"), format!("CLAUDE_CONFIG_DIR={}\0PAD={}\0", home.display(), "e".repeat(12_000))).unwrap();
        fs::write(pdir.join("stat"), "200 (2.1.348) S 0 0 0 0 0 0 0 0 0 0 0 0 0 0 0 0 0 0 200 0\n").unwrap();

        let own_uid = current_effective_uid();
        let r0 = fleetd_infra::proc::thread_read_bytes().expect("rchar");
        let by_sid = scan_resume_index_with_prev(&proc, own_uid, &HashMap::new()).expect("scan succeeds");
        let read = fleetd_infra::proc::thread_read_bytes().expect("rchar").saturating_sub(r0);
        assert_eq!(by_sid.get("sid-long").map(Vec::len), Some(1), "long claude cmdline must still be matched");
        assert!(
            read < 160_000,
            "scan_resume_index over 10 x 64 KiB ssh cmdlines read {read} B (expected < 160 KiB)"
        );
        // Re-scanning with prev_envs populated reuses config_dir without re-reading the 12 KiB environ.
        let mut prev_envs = HashMap::new();
        for rp in by_sid.values().flatten() {
            prev_envs.insert((rp.pid, rp.ticks.clone()), rp.config_dir.clone());
        }
        let r1 = fleetd_infra::proc::thread_read_bytes().expect("rchar");
        let by_sid2 = scan_resume_index_with_prev(&proc, own_uid, &prev_envs).expect("second scan succeeds");
        let read2 = fleetd_infra::proc::thread_read_bytes().expect("rchar").saturating_sub(r1);
        assert_eq!(by_sid2.get("sid-long").map(Vec::len), Some(1));
        assert!(
            read2 + 10_000 < read,
            "second scan with prev_envs should skip 12 KiB environ: first={read} B second={read2} B"
        );
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn a_tail_reads_working_finished_parked_and_interrupted_states() {
        let k = knobs();
        let lines = |v: &[Value]| v.iter().map(|x| x.to_string()).collect::<Vec<_>>();
        let tool = json!({"type": "assistant", "timestamp": "t1", "message": {"stop_reason": "tool_use", "content": [{"type": "tool_use"}]}});
        let end = json!({"type": "assistant", "timestamp": "t2", "message": {"stop_reason": "end_turn", "content": [{"type": "text", "text": "done"}]}});
        let think = json!({"type": "assistant", "timestamp": "t2", "message": {"stop_reason": "end_turn", "content": [{"type": "thinking"}]}});
        let bg = json!({"type": "user", "toolUseResult": {"backgroundTaskId": "b1"}, "message": {"content": [{"type": "tool_result"}]}});
        let stop = json!({"type": "user", "message": {"content": "[Request interrupted by user]"}});
        assert!(tail_walk(&lines(std::slice::from_ref(&tool)), &k).running);
        assert!(!tail_walk(&lines(&[tool.clone(), end.clone()]), &k).running);
        assert!(tail_walk(&lines(&[think]), &k).running, "a thinking-only end_turn is no finish");
        let parked = tail_walk(&lines(&[bg.clone(), end.clone()]), &k);
        assert!(parked.running && parked.waiting, "a turn ended over its own running shell waits");
        let note = json!({"type": "user", "message": {"content": format!("{NOTE}<task-id>b1</task-id>")}}).to_string();
        let mut reported = lines(&[bg, end]);
        reported.insert(1, note);
        assert!(!tail_walk(&reported, &k).running, "a reported shell parks nothing");
        assert!(!tail_walk(&lines(&[tool, stop]), &k).running);
        assert!(tail_walk(&[String::new()], &k).running, "a tail with no whole record proves nothing");
    }

    #[test]
    fn a_legacy_envelope_names_its_shell_and_quoted_output_names_none() {
        use fleetd_seats::followers::bg_start;
        assert_eq!(bg_start("Command running in background with ID: abc_1.").as_deref(), Some("abc_1"));
        assert_eq!(
            bg_start("Command did not complete within its 120.5s timeout and was moved to the background (ID: x9). Output is being written to: /t/x9.output").as_deref(),
            Some("x9")
        );
        assert_eq!(bg_start("echo Command running in background with ID: abc."), None);
        assert_eq!(task_ids("<task-id>a/b-c</task-id> <task-id>x y</task-id>"), vec!["a/b-c".to_owned()]);
    }

    #[test]
    fn the_carried_reader_counts_with_the_hourly_budget_and_the_door_keeps_its_own() {
        let root = temp_dir("carried-budget");
        let subs = root.join("sess-budget/subagents");
        fs::create_dir_all(&subs).unwrap();
        fs::write(
            subs.join("agent-budget.jsonl"),
            r#"{"type":"assistant","message":{"stop_reason":null,"content":[{"type":"tool_use","name":"Bash"}]}}"#,
        )
        .unwrap();
        // A budget past in any eye: the door's far too small to open one transcript, the hourly list's generous.
        fs::write(
            root.join("settings.json"),
            json!({
                "subagent_cap.count_budget_s": 1e-9,
            })
            .to_string(),
        )
        .unwrap();
        let (_census, carried) = helper_census_with_carried(&root);
        let door = helper_door_reader(&root);
        let rows = carried(&subs).expect("the carried reader counts with runnext.count_budget_s");
        assert_eq!(rows.len(), 1, "the carried reader read the one subagent");
        let why = door(&subs).expect_err("the spawn door still counts on its own budget");
        assert!(
            why.contains("subagent_cap.count_budget_s"),
            "the door's unread names its own budget, not the hourly list's: {why}"
        );
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn offer_uses_bound_caller_budget_but_hourly_pass_keeps_its_own() {
        use fleetd_tasks::resident::offer::Rules;
        let root = temp_dir("offer-budget");
        for folder in ["chat", ".state", "fleetd-front/panes", "parent/subagents"] {
            fs::create_dir_all(root.join(folder)).unwrap();
        }
        fs::write(root.join("settings.json"), r#"{"subagent_cap.count_budget_s": 0.000000001}"#).unwrap();
        fs::write(root.join("chat/.claims.json"), r#"{"_fence":1}"#).unwrap();
        fs::write(root.join("parent.jsonl"), "{}\n").unwrap();
        fs::write(root.join("parent/subagents/agent-budget.jsonl"), "{}\n").unwrap();
        let now = 1_798_100_000.0;
        let memo = json!({"v":1, "seat":"seat-0", "at":now, "free":2, "running":0, "effective":2,
            "subagents":{"transcript_path":root.join("parent.jsonl")}});
        fs::write(root.join(".state/stopguard-slots-seat-0.json"), memo.to_string()).unwrap();
        let row = json!({"id":"task/55555", "owner":"seat-0", "status":"open", "refs":[], "criteria":["done"]});
        let (_, carried) = helper_census_with_carried(&root);
        fleetd_tasks::lane_census::bind_claude_census(&root, carried);
        let offer = || Rules::of_root(&root).why_not_offer(&row, now);
        let refused = Some("living helpers did not read: passed subagent_cap.count_budget_s (0.000000001 s)".to_owned());
        assert_eq!(offer(), refused);
        assert_eq!(with_count_budget(HOURLY_COUNT_BUDGET_S, offer), None);
        assert_eq!(offer(), refused);
        let _ = fs::remove_dir_all(&root);
    }

    /// A Workflow helper that hands back its answer by a tool ends on that tool's result, which reads as running; the
    /// run's own journal says it ended, or failed. One it only started still lives, whatever other ids the journal ends.
    #[test]
    fn a_workflow_helper_its_run_journal_ended_is_not_alive() {
        let fixture = PrefixFixture::new();
        fixture.write_child("tool_use");
        let journal = |rows: &[(&str, &str)]| {
            let text: String = rows.iter().map(|(kind, id)| format!("{}\n", json!({"type": kind, "agentId": id, "key": "k"}))).collect();
            fs::write(fixture.flow.join("journal.jsonl"), text).unwrap();
        };
        journal(&[("launched", ""), ("started", "worker"), ("started", "other"), ("result", "other")]);
        let live = fixture.work_and_count();
        for end in ["result", "failed"] {
            fixture.census.borrow_mut().settled.clear();
            journal(&[("launched", ""), ("started", "worker"), (end, "worker")]);
            assert_eq!((live, fixture.work_and_count()), ((Some(1), Some(1)), (Some(0), Some(0))), "{end}");
        }
    }

    // danger: reached-people: a Workflow helper that keeps writing turns after an earlier journal result/failed row was marked dead forever.
    /// When the helper's transcript is newer than the Workflow journal (past META_SLACK_S), the helper is still alive.
    #[test]
    fn a_workflow_helper_written_after_its_journal_result_stays_alive() {
        let fixture = PrefixFixture::new();
        let jpath = fixture.flow.join("journal.jsonl");
        let text = format!("{}\n{}\n", json!({"type": "started", "agentId": "worker"}), json!({"type": "result", "agentId": "worker"}));
        fs::write(&jpath, text).unwrap();
        let old = std::time::SystemTime::now() - std::time::Duration::from_secs(30);
        fs::OpenOptions::new().write(true).open(&jpath).unwrap().set_modified(old).unwrap();
        fixture.write_child("tool_use");
        assert_eq!(fixture.work_and_count(), (Some(1), Some(1)), "transcript newer than journal must stay alive");
    }

    #[test]
    fn prefix_settle_counts_live_workflow_and_releases_when_completed() {
        let fixture = PrefixFixture::new();
        assert_eq!(fixture.work_and_count(), (Some(0), Some(0)), "empty is a clean settle control");
        fixture.write_child("tool_use");
        let live = fixture.work_and_count();
        fixture.write_child("end_turn");
        assert_eq!((live, fixture.work_and_count()), ((Some(1), Some(1)), (Some(0), Some(0))), "live work is named, not UNKNOWN");
    }

    #[test]
    fn prefix_settle_holds_unread_workflow_entry_and_directory() {
        let fixture = PrefixFixture::new();
        let child = fixture.flow.join("agent-worker.jsonl");
        // A dangling entry and a non-listable directory path work even under privileged test runners.
        std::os::unix::fs::symlink(fixture.flow.join("missing"), &child).unwrap();
        let unread_entry = fixture.work_and_count();
        let workflows = fixture.flow.parent().unwrap();
        fs::remove_dir_all(workflows).unwrap();
        fs::write(workflows, b"not a directory").unwrap();
        assert_eq!((unread_entry, fixture.work_and_count()), ((None, None), (None, None)));
    }

    #[test]
    fn a_wrapped_waiter_does_not_hold_a_fold_prefix_and_other_wrapped_work_does() {
        let fixture = PrefixFixture::new();
        let sid = fixture.folded.file_stem().unwrap().to_string_lossy().into_owned();
        let script = "/g/.state/hooks/.state/hub-cost/scripts/call_9f3a01.sh";
        plant_pid(&fixture.proc, 7, &["bash", script, "fleet chat wait --seat alice"]);
        let mut shells = BTreeMap::new();
        shells.insert("sh1".to_owned(), Shell { pids: vec![7], started: None, ..Shell::default() });
        let mut holders = BTreeMap::new();
        holders.insert(sid, shells);
        fixture.census.borrow_mut().procs = Some((Instant::now(), Arc::new(holders)));
        assert_eq!(fixture.work_and_count().1, Some(0), "a wrapped fleet chat wait is the seat's waiter, so the prefix settles");
        plant_pid(&fixture.proc, 7, &["bash", script, "fab gate --join job_1"]);
        assert_eq!(fixture.work_and_count().1, Some(1), "a wrapped command that is not a waiter still holds the prefix");
    }
