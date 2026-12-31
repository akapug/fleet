use super::*;
use super::tests::{knobs, temp_dir, PrefixFixture, plant_pid, mkfifo, bounded, running_rec};

    #[test]
    fn a_missing_registry_file_is_recovered_from_resume_and_the_config_home() {
        let root = temp_dir("resume-harness");
        let sid = "11111111-2222-4333-8444-555555555555";
        let sess = root.join("projects/p").join(sid);
        fs::create_dir_all(&sess).unwrap();
        fs::create_dir_all(root.join("sessions")).unwrap();
        let proc = root.join("proc");
        fs::create_dir_all(&proc).unwrap();
        fs::write(proc.join("stat"), "btime 1700000000\n").unwrap();
        let home = root.to_string_lossy().into_owned();
        plant_pid(&proc, 7, &["claude", "--resume", sid]);
        let mut env = format!("CLAUDE_CONFIG_DIR={home}");
        env.push('\0');
        fs::write(proc.join("7/environ"), env.as_bytes()).unwrap();
        let got = live_harnesses(&sess, &proc).unwrap();
        assert_eq!(got, vec![(7, 1700000000.0 + 0.01)]);
        fs::write(proc.join("7/environ"), b"CLAUDE_CONFIG_DIR=/other\0").unwrap();
        assert_eq!(live_harnesses(&sess, &proc).unwrap(), Vec::<(i64, f64)>::new());
        // The harness still holds it.
        let other = root.join("profile-home");
        fs::create_dir_all(&other).unwrap();
        std::os::unix::fs::symlink(root.join("projects"), other.join("projects")).unwrap();
        fs::write(proc.join("7/environ"), format!("CLAUDE_CONFIG_DIR={}\0", other.display())).unwrap();
        assert_eq!(live_harnesses(&sess, &proc).unwrap(), vec![(7, 1700000000.0 + 0.01)], "a home sharing this projects folder holds it");
        assert_eq!(harness_started(&sess, &proc), Some(1700000000.0 + 0.01));
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn prefix_settle_requires_workflow_qualified_stop_id() {
        let fixture = PrefixFixture::new();
        fixture.write_child("tool_use");
        fixture.write_notice("worker");
        let other_id = fixture.work_and_count();
        fixture.write_notice("run-42/worker");
        assert_eq!((other_id, fixture.work_and_count()), ((Some(1), Some(1)), (Some(0), Some(0))));
    }

    #[test]
    fn symlink_and_fifo_are_refused_without_following_or_blocking() {
        use std::os::unix::fs::symlink;
        let dir = temp_dir("symfifo");
        let k = knobs();
        let now = fleetd_infra::time::UtcTimestamp::now().unwrap().as_unix_f64();

        // 1. tail() refuses symlinks and FIFOs without following or blocking.
        let ext = dir.join("external.jsonl");
        fs::write(&ext, format!("{}\n", running_rec())).unwrap();
        let link = dir.join("tail-link.jsonl");
        symlink(&ext, &link).unwrap();
        assert!(tail(&link, k.tail_bytes).is_none(), "tail must refuse symlinks");
        let fifo = dir.join("tail-fifo.jsonl");
        mkfifo(&fifo);
        let fifo_c = fifo.clone();
        assert!(bounded(&fifo, move || tail(&fifo_c, k.tail_bytes)).is_none(), "tail must refuse FIFO without blocking");

        // 2. transcripts() ignores symlinks and FIFOs without following or blocking.
        let main = dir.join("sess.jsonl");
        fs::write(&main, "{}\n").unwrap();
        let sub = dir.join("sess/subagents");
        fs::create_dir_all(&sub).unwrap();
        fs::write(sub.join("agent-real.jsonl"), format!("{}\n", running_rec())).unwrap();
        symlink(&ext, sub.join("agent-link.jsonl")).unwrap();
        let sub_fifo = sub.join("agent-fifo.jsonl");
        mkfifo(&sub_fifo);
        let payload = json!({"session_id": "sess", "transcript_path": main.to_string_lossy()});
        let (p_c, k_c) = (payload.clone(), k.clone());
        let rows = bounded(&sub_fifo, move || Census::default().running(&p_c, now, &k_c)).unwrap();
        assert_eq!(rows.get("real"), Some(&Some(true)), "real regular transcript runs: {rows:?}");
        assert!(!rows.contains_key("link"), "symlink transcript must not be followed: {rows:?}");
        assert!(!rows.contains_key("fifo"), "FIFO transcript must not be listed: {rows:?}");
        let _ = fs::remove_file(&sub_fifo);
        let _ = fs::remove_file(sub.join("agent-link.jsonl"));

        // 3. stop_ts() refuses symlink and FIFO parent transcripts without following or blocking.
        let stop_target = dir.join("stop-target.jsonl");
        let stop_line = json!({
            "type": "user",
            "timestamp": "2026-12-07T10:05:00Z",
            "message": {"content": format!("{NOTE}<task-id>real</task-id><status>completed</status>")}
        });
        fs::write(&stop_target, format!("{stop_line}\n")).unwrap();
        fs::remove_file(&main).unwrap();
        symlink(&stop_target, &main).unwrap();
        let rows = Census::default().running(&payload, now, &k).unwrap();
        assert_eq!(rows.get("real"), Some(&Some(true)), "stop_ts must not follow parent symlink: {rows:?}");
        fs::remove_file(&main).unwrap();
        mkfifo(&main);
        let (p_c, k_c) = (payload.clone(), k.clone());
        let rows = bounded(&main, move || Census::default().running(&p_c, now, &k_c)).unwrap();
        assert_eq!(rows.get("real"), Some(&Some(true)), "stop_ts must not block on parent FIFO: {rows:?}");
        fs::remove_file(&main).unwrap();
        fs::write(&main, "{}\n").unwrap();

        // 4. finished_record() refuses symlink and FIFO .meta.json without following or blocking.
        let meta_target = dir.join("meta-target.json");
        fs::write(&meta_target, r#"{"finished": true}"#).unwrap();
        let meta = sub.join("agent-real.meta.json");
        symlink(&meta_target, &meta).unwrap();
        let rows = Census::default().running(&payload, now, &k).unwrap();
        assert_eq!(rows.get("real"), Some(&Some(true)), "finished_record must not follow meta symlink: {rows:?}");
        fs::remove_file(&meta).unwrap();
        mkfifo(&meta);
        let (p_c, k_c) = (payload.clone(), k.clone());
        let rows = bounded(&meta, move || Census::default().running(&p_c, now, &k_c)).unwrap();
        assert_eq!(rows.get("real"), Some(&Some(true)), "finished_record must not block on meta FIFO: {rows:?}");
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn interleaved_warm_and_fresh_children_reuse_wider_scan_without_reloading() {
        use std::io::Write;
        let dir = temp_dir("scanreuse");
        let main = dir.join("sess.jsonl");
        let line = format!(
            "{}\n",
            json!({"type": "user", "timestamp": "2026-12-07T10:00:00Z", "message": {"content": "p".repeat(1000)}})
        );
        {
            let mut f = fs::File::create(&main).unwrap();
            for _ in 0..(4 << 20) / line.len() {
                f.write_all(line.as_bytes()).unwrap();
            }
        }
        let k = knobs();
        let mut census = Census::default();
        for id in ["w1", "w2", "w3"] {
            assert!(census.stop_ts(&main, id, &k).is_none());
        }
        let append = format!(
            "{}\n",
            json!({"type": "assistant", "timestamp": "2026-12-07T10:01:00Z", "message": {"content": "q".repeat(4000)}})
        );
        fs::OpenOptions::new().append(true).open(&main).unwrap().write_all(append.as_bytes()).unwrap();

        let before = fleetd_infra::proc::thread_read_bytes().expect("rchar");
        for id in ["w1", "f1", "w2", "f2", "w3", "f3"] {
            assert!(census.stop_ts(&main, id, &k).is_none());
        }
        let read = fleetd_infra::proc::thread_read_bytes().expect("rchar").saturating_sub(before);
        assert!(
            read < 6 << 20,
            "interleaved warm/fresh children must load the 4 MiB parent once, then only what it gained (read {read} bytes)"
        );
        let after = fleetd_infra::proc::thread_read_bytes().expect("rchar");
        assert!(census.stop_ts(&main, "w4", &k).is_none());
        let tail_read = fleetd_infra::proc::thread_read_bytes().expect("rchar").saturating_sub(after);
        assert!(
            tail_read < 16 * 1024,
            "the shared stop index has read the parent to its end (extra read {tail_read} B)"
        );
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn lanes_preserve_the_live_fold_and_attach_shells_to_their_ended_owner_once() {
        let dir = temp_dir("lane-holders");
        let subs = dir.join("sess/subagents");
        fs::create_dir_all(&subs).unwrap();
        let main = dir.join("sess.jsonl");
        // An end_turn with outstanding starts is parked, not ended, until the parent sees completion.
        let stop = json!({"type":"user", "timestamp":"2026-12-13T10:05:00Z", "message":{
            "content":"<task-notification><task-id>child</task-id><status>completed</status><result>ok</result></task-notification>"}});
        fs::write(&main, format!("{stop}\n")).unwrap();
        let start = |id| json!({"type":"user", "toolUseResult":{"backgroundTaskId":id},
                               "message":{"content":[{"type":"tool_result"}]}});
        let done = json!({"type":"assistant", "timestamp":"2026-12-13T09:50:00Z",
                          "message":{"role":"assistant", "stop_reason":"end_turn", "content":[{"type":"text", "text":"done"}]}});
        fs::write(subs.join("agent-child.jsonl"), format!("{}\n{}\n{done}\n", start("b1"), start("b2"))).unwrap();
        let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_secs_f64();
        let live = ["b1", "b2", "own"].into_iter().map(|id| (id.to_owned(), Shell { pids: vec![7], started: Some(now - 1000.0), ..Shell::default() })).collect();
        let mut census = Census {
            procs: Some((Instant::now(), Arc::new(BTreeMap::from([("sess".to_owned(), live)])))),
            ..Census::default()
        };
        let mut k = knobs();
        k.shell_snapshot_s = 60.0;
        let got = census.lanes(&json!({"session_id":"sess", "transcript_path":main}), now, &k);
        assert_eq!(got["shells"].as_array().unwrap().len(), 3, "{got}");
        assert_eq!(got["rows"][0]["running"], false, "{got}");
        assert_eq!(got["live"]["live"], 1, "{got}");
        assert_eq!(got["rows"][0]["shells"], json!(["b1", "b2"]), "{got}");
        let rows = [got["rows"][0].as_object().unwrap().clone()];
        let total = fleetd_tasks::lane_ledger::running_total(&rows, Some(&Default::default()));
        assert_eq!(got["live"]["live"], total, "{got}");
        let _ = fs::remove_dir_all(&dir);
    }

    /// Six shells met one count at a time read three 2 MiB transcripts once between them, and a start the transcript
    /// gains later is read alone.
    #[test]
    fn shells_met_one_count_at_a_time_read_each_transcript_once() {
        use std::io::Write;
        let dir = temp_dir("startindex");
        let sess = dir.join("sess");
        let subs = sess.join("subagents");
        fs::create_dir_all(&subs).unwrap();
        let pad = format!("{}\n", json!({"type": "assistant", "timestamp": "2026-12-12T22:00:00Z", "pad": "a".repeat(4000)}));
        for t in ["t1", "t2", "t3"] {
            let mut f = fs::File::create(subs.join(format!("agent-{t}.jsonl"))).unwrap();
            for _ in 0..(2 << 20) / pad.len() {
                f.write_all(pad.as_bytes()).unwrap();
            }
        }
        let mut k = knobs();
        k.shell_search_max = 8;
        let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_secs_f64();
        let live = |id: &str| BTreeMap::from([(id.to_owned(), Shell { pids: vec![1], started: Some(now - 1000.0), ..Shell::default() })]);
        let mut census = Census::default();
        let before = fleetd_infra::proc::thread_read_bytes().expect("rchar");
        for id in ["b1", "b2", "b3", "b4", "b5", "b6"] {
            let (owners, unproven) = census.shell_owners(&sess, &live(id), now, None, &k).unwrap_or_else(|_| panic!("{id} searched"));
            assert!(unproven.is_empty() && owners[id] == Some(PathBuf::new()), "{id}: no transcript started it, so it is the session's own: {owners:?}");
        }
        let read = fleetd_infra::proc::thread_read_bytes().expect("rchar").saturating_sub(before);
        assert!(read < 8 << 20, "six shells read the three 2 MiB transcripts {:.1} times ({read} bytes)", read as f64 / f64::from(6u32 << 20));
        // The control: a start one transcript gains is found, from the bytes it gained alone.
        let start = json!({"type": "user", "toolUseResult": {"backgroundTaskId": "b7"}, "message": {"content": [{"type": "tool_result"}]}});
        fs::OpenOptions::new().append(true).open(subs.join("agent-t2.jsonl")).unwrap().write_all(format!("{start}\n").as_bytes()).unwrap();
        let before = fleetd_infra::proc::thread_read_bytes().expect("rchar");
        let (owners, _) = census.shell_owners(&sess, &live("b7"), now, None, &k).unwrap_or_else(|_| panic!("b7 searched"));
        assert_eq!(owners["b7"], Some(subs.join("agent-t2.jsonl")), "b7's start is read");
        let read = fleetd_infra::proc::thread_read_bytes().expect("rchar").saturating_sub(before);
        assert!(read < 256 << 10, "a start a transcript gains is read alone, not the transcripts again ({read} bytes)");
        let _ = fs::remove_dir_all(&dir);
    }

    /// A room whose path is a PREFIX of another's must not be claimed by it: `fleet-demojc-glm-2` is a room of its own. A helper
    /// of `seat` whose open command names `fleet-demojc-glm-2`'s path is asked for the room `fleet-demojc-glm`: the room at the END of
    /// its path is the one answered, so the other room's pid is named as nobody's rather than as this helper's.
    #[test]
    fn a_room_of_its_own_is_not_named_as_a_shorter_room_it_starts_like() {
        let dir = temp_dir("roomend");
        let sess = dir.join("seat-room");
        let subs = sess.join("subagents");
        fs::create_dir_all(&subs).unwrap();
        // A running helper of the asker: its tail reads running, and its one open call names the longer room's path.
        let call = json!({"type": "assistant", "timestamp": "2026-12-23T19:00:00Z", "message": {"stop_reason": "tool_use",
            "content": [{"type": "tool_use", "id": "t1", "name": "Bash", "input": {"command": "tail -f <seat-root>/rooms/seat-room-2/chat.jsonl"}}]}});
        fs::write(subs.join("agent-h1.jsonl"), format!("{call}\n")).unwrap();
        let payload = json!({"transcript_path": with_ext(&sess, "jsonl").to_string_lossy(), "session_id": "seat-room"});
        let mut census = Census::default();
        let seats = [("seat-room".to_owned(), payload)];
        let k = knobs();
        let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_secs_f64();
        // The pid is no task of any counted session, so the ask falls to the mention rules and only a room at the END of
        // its path may answer. The control proves the rule really ran: asked for `seat-room-2`, the whole end of the path,
        // the same helper is named.
        let pid = std::process::id() as i64;
        assert_eq!(census.name_pid(&seats, "seat-room", pid, "<seat-root>/rooms/seat-room/chat.jsonl", now, &k), None,
            "seat-room-2 is a room of its own, and a helper naming it does not own this pid");
        assert!(census.name_pid(&seats, "seat-room", pid, "<seat-root>/rooms/seat-room-2/chat.jsonl", now, &k).is_some(),
            "the control: the helper's open command names seat-room-2's path whole at its end");
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn an_old_shell_whose_search_read_whole_does_not_read_the_sessions_own_transcript() {
        use std::io::Write;
        let dir = temp_dir("parentwindow");
        let sess = dir.join("sess");
        // The session's own transcript, big enough that one read of it is the whole difference the cure makes.
        let parent = with_ext(&sess, "jsonl");
        let pad = format!("{}\n", json!({"type": "assistant", "timestamp": "2026-12-15T14:00:00Z", "pad": "a".repeat(4000)}));
        let mut f = fs::File::create(&parent).unwrap();
        for _ in 0..((2 << 20) / pad.len()) {
            f.write_all(pad.as_bytes()).unwrap();
        }
        drop(f);
        let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_secs_f64();
        // No subagents folder: every_transcript lists none, so the search is whole. The shell is old.
        let live = BTreeMap::from([("b1".to_owned(), Shell { pids: vec![1], started: Some(now - 1000.0), ..Shell::default() })]);
        let mut census = Census::default();
        let before = fleetd_infra::proc::thread_read_bytes().expect("rchar");
        let (owners, unproven) = census.shell_owners(&sess, &live, now, None, &knobs()).unwrap_or_else(|_| panic!("searched"));
        let read = fleetd_infra::proc::thread_read_bytes().expect("rchar").saturating_sub(before);
        assert!(unproven.is_empty(), "no agent transcript to miss");
        assert_eq!(owners["b1"], Some(PathBuf::new()), "an old shell whose search read whole is the session's own by age");
        assert!(read < 256 << 10, "the session's own transcript must not be read for a shell the age proof already settles (read {read} bytes)");
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_young_shell_still_asks_the_sessions_transcript_and_is_attributed_at_once() {
        use std::io::Write;
        let dir = temp_dir("parentyoung");
        let sess = dir.join("sess");
        // The session's own transcript holds the shell's start, as the harness writes it when the call returns.
        let parent = with_ext(&sess, "jsonl");
        let start = json!({"type": "user", "toolUseResult": {"backgroundTaskId": "b1"}, "message": {"content": [{"type": "tool_result"}]}});
        fs::File::create(&parent).unwrap().write_all(format!("{start}\n").as_bytes()).unwrap();
        let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_secs_f64();
        // Young: started 10 s ago, under YOUNG_S. No agent transcripts.
        let live = BTreeMap::from([("b1".to_owned(), Shell { pids: vec![1], started: Some(now - 10.0), ..Shell::default() })]);
        let mut census = Census::default();
        let (owners, unproven) = census.shell_owners(&sess, &live, now, None, &knobs()).unwrap_or_else(|_| panic!("searched"));
        assert!(unproven.is_empty());
        // The age proof cannot fire for a young shell, so this owner can only come from the session's own transcript.
        assert_eq!(owners["b1"], Some(PathBuf::new()), "a young shell the session's own transcript started is attributed to it at once");
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn the_shell_owner_memo_holds_at_most_its_setting_and_every_owner_reads_right() {
        let dir = temp_dir("shellmemo");
        let sess = dir.join("sess");
        let subs = sess.join("subagents");
        fs::create_dir_all(&subs).unwrap();
        let transcript = |i: usize| subs.join(format!("agent-t{i}.jsonl"));
        for i in 1..=6 {
            let start = json!({"type": "user", "toolUseResult": {"backgroundTaskId": format!("b{i}")}, "message": {"content": [{"type": "tool_result"}]}});
            fs::write(transcript(i), format!("{start}\n")).unwrap();
        }
        let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_secs_f64();
        let live = |ids: std::ops::RangeInclusive<usize>| -> BTreeMap<String, Shell> {
            ids.map(|i| (format!("b{i}"), Shell { pids: vec![1], started: Some(now - 1000.0), ..Shell::default() })).collect()
        };
        let read = |census: &mut Census, ids: std::ops::RangeInclusive<usize>, k: &Knobs| {
            let (owners, unproven) = census.shell_owners(&sess, &live(ids.clone()), now, None, k).unwrap_or_else(|_| panic!("{ids:?} searched"));
            assert!(unproven.is_empty(), "{unproven:?}");
            let want: BTreeMap<String, Option<PathBuf>> = ids.map(|i| (format!("b{i}"), Some(transcript(i)))).collect();
            assert_eq!(owners, want, "each shell's owner is the transcript that started it");
        };
        let mut two = knobs();
        two.shell_memo_max = 2;
        let apart = || Census { starts: ShellStarts::apart(), ..Census::default() };
        let mut census = apart();
        for i in (1..=5).chain(1..=5) {
            read(&mut census, i..=i, &two);
            assert!(census.owners.len() <= 2, "the owner memo holds {} rows past its bound of 2", census.owners.len());
            assert!(census.starts.lock().len() <= 2, "the start indexes are held past the bound of 2");
        }
        read(&mut census, 1..=5, &two);
        assert_eq!((census.owners.len(), census.starts.lock().len()), (2, 2), "one count of five shells fills both tables to the bound");
        // The control: the shipped bound holds them all, and a bound lowered under a full memo is kept at the next row.
        let mut wide = apart();
        read(&mut wide, 1..=5, &knobs());
        assert_eq!(wide.owners.len(), 5);
        read(&mut wide, 6..=6, &two);
        assert!(wide.owners.len() <= 2 && wide.starts.lock().len() <= 2, "{} owners, or more start indexes", wide.owners.len());
        // Two censuses of one process: what the first read of a transcript, the second does not read again.
        let pad = json!({"type": "assistant", "message": {"content": "x".repeat(4000)}}).to_string() + "\n";
        for i in 1..=6 {
            let mut f = fs::OpenOptions::new().append(true).open(transcript(i)).unwrap();
            std::io::Write::write_all(&mut f, pad.repeat(200).as_bytes()).unwrap();
        }
        let spent = |census: &mut Census| {
            let from = fleetd_infra::proc::thread_read_bytes().expect("rchar");
            read(census, 1..=5, &knobs());
            fleetd_infra::proc::thread_read_bytes().expect("rchar") - from
        };
        let (first, second) = (spent(&mut Census::default()), spent(&mut Census::default()));
        assert!(first > 3_000_000 && second < first / 4, "the first census read {first} bytes, the second {second}");
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn the_shell_memo_bound_ships_at_4096() {
        assert_eq!(knobs().shell_memo_max, SHELL_MEMO_MAX);
        assert_eq!(SHELL_MEMO_MAX, 4096);
    }

    /// Eight children a parent spawned one after another, each first met by its own walk (`agent_alive`), read the
    /// parent's window once between them, and the parent's later growth once.
    #[test]
    fn children_met_one_walk_at_a_time_read_the_parents_window_once() {
        use std::io::Write;
        let dir = temp_dir("stopindex");
        let main = dir.join("sess.jsonl");
        let subs = dir.join("sess").join("subagents");
        fs::create_dir_all(&subs).unwrap();
        let pad = format!("{}\n", json!({"type": "assistant", "timestamp": "2026-12-12T19:00:00Z", "pad": "a".repeat(4000)}));
        {
            let mut f = fs::File::create(&main).unwrap();
            for _ in 0..(8 << 20) / pad.len() {
                f.write_all(pad.as_bytes()).unwrap();
            }
        }
        let running_child = "{\"type\":\"assistant\",\"timestamp\":\"2026-12-12T19:01:00Z\",\"message\":{\"stop_reason\":\"tool_use\",\"content\":[{\"type\":\"tool_use\"}]}}\n";
        let mut k = knobs();
        k.notify_window_bytes = 4 << 20;
        k.stop_statuses = vec!["completed".to_owned()];
        let mut census = Census::default();
        let before = fleetd_infra::proc::thread_read_bytes().expect("rchar");
        for i in 0..8 {
            let id = format!("c{i}");
            fs::write(subs.join(format!("agent-{id}.jsonl")), running_child).unwrap();
            let line = format!("{}\n", json!({"type": "assistant", "timestamp": "2026-12-12T19:02:00Z", "pad": format!("spawned {id}")}));
            fs::OpenOptions::new().append(true).open(&main).unwrap().write_all(line.as_bytes()).unwrap();
            assert_eq!(census.agent_alive(&main, Some(&id), &k), Some(true), "{id} runs: its parent recorded no stop");
        }
        let read = fleetd_infra::proc::thread_read_bytes().expect("rchar").saturating_sub(before);
        assert!(read < 6 << 20, "eight children met one walk at a time read the 4 MiB window {:.1} times ({read} bytes)", read as f64 / f64::from(4u32 << 20));
        // The control: a stop the parent records for one of them is found, from the bytes the parent gained alone.
        let stop = json!({"type": "user", "timestamp": "2026-12-12T19:03:00Z",
                          "message": {"content": format!("{NOTE}<task-id>c3</task-id><status>completed</status>")}});
        fs::OpenOptions::new().append(true).open(&main).unwrap().write_all(format!("{stop}\n").as_bytes()).unwrap();
        let before = fleetd_infra::proc::thread_read_bytes().expect("rchar");
        assert_eq!(census.agent_alive(&main, Some("c3"), &k), Some(false), "c3's stop is read");
        assert_eq!(census.agent_alive(&main, Some("c4"), &k), Some(true), "c4 still runs");
        // A message wakes the finished one only: not the one that runs, and not an address that is no helper's.
        let mut wakes = |to: &str| census.resumes(&json!({"transcript_path": main, "tool_input": {"to": to}}), &k);
        assert_eq!([wakes("c3"), wakes("c4"), wakes("main")], [true, false, false]);
        let read = fleetd_infra::proc::thread_read_bytes().expect("rchar").saturating_sub(before);
        assert!(read < 256 << 10, "a stop appended to the parent is read alone, not the window again ({read} bytes)");
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn r6_census_stop_scan_reuses_superset_window_across_mixed_children() {
        use std::io::Write;
        use std::time::{SystemTime, UNIX_EPOCH};

        let thread_rchar = || -> u64 {
            let io = fs::read_to_string("/proc/thread-self/io").expect("read /proc/thread-self/io");
            io.lines()
                .find_map(|l| l.strip_prefix("rchar:"))
                .expect("rchar line")
                .trim()
                .parse()
                .expect("parse rchar")
        };

        let root = std::env::temp_dir().join(format!(
            "fleet-census-r6-{}-{}",
            std::process::id(),
            SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_nanos()
        ));
        let _ = fs::remove_dir_all(&root);
        let sess = root.join("sess-r6");
        let subs = sess.join("subagents");
        fs::create_dir_all(&subs).unwrap();

        // Build a 4 MiB parent transcript so notify_window_bytes (2 MiB) is a large window.
        let parent = root.join("sess-r6.jsonl");
        {
            let mut f = fs::File::create(&parent).unwrap();
            let mut line = json!({
                "type": "assistant",
                "timestamp": "2026-12-08T00:00:00Z",
                "pad": "a".repeat(4000),
            })
            .to_string();
            line.push('\n');
            for _ in 0..1024 {
                f.write_all(line.as_bytes()).unwrap();
            }
        }
        let running_child = "{\"type\":\"assistant\",\"timestamp\":\"2026-12-08T00:01:00Z\",\"message\":{\"stop_reason\":\"tool_use\",\"content\":[{\"type\":\"tool_use\"}]}}\n";
        for i in (0..8).step_by(2) {
            fs::write(subs.join(format!("agent-c{i}.jsonl")), running_child).unwrap();
        }

        let mut k = knobs();
        k.notify_window_bytes = 2 << 20; // 2 MiB window
        k.shell_snapshot_s = 60.0;
        let payload = json!({
            "session_id": "sess-r6",
            "transcript_path": parent.to_string_lossy(),
        });
        let now = SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_secs_f64();
        let mut census = Census::default();
        // Warm /proc snapshot and seed cursors for even children (c0, c2, c4, c6).
        let first = census.live(&payload, None, now, &k);
        assert_eq!(first["live"], json!(4), "{first}");

        // Append 1 new line to parent so even children (c0, c2) have cursors 1 line behind EOF,
        // while odd children (c1, c3) are fresh (need the full 2 MiB notify window).
        {
            let mut f = fs::OpenOptions::new().append(true).open(&parent).unwrap();
            f.write_all(b"{\"type\":\"assistant\",\"timestamp\":\"2026-12-08T00:02:00Z\",\"pad\":\"tail\"}\n").unwrap();
        }
        for i in (1..8).step_by(2) {
            fs::write(subs.join(format!("agent-c{i}.jsonl")), running_child).unwrap();
        }

        // Interleave fresh (2 MiB window) and cursor-warmed (tail-only) children in one walk, PLUS
        // a 1-line append to the parent mid-walk: must load the 2 MiB parent window AT MOST ONCE.
        let rchar_before = thread_rchar();
        let _ = census.is_running(&sess, "c1", &subs.join("agent-c1.jsonl"), None, &k);
        let _ = census.is_running(&sess, "c0", &subs.join("agent-c0.jsonl"), None, &k);
        let _ = census.is_running(&sess, "c3", &subs.join("agent-c3.jsonl"), None, &k);
        let _ = census.is_running(&sess, "c2", &subs.join("agent-c2.jsonl"), None, &k);
        {
            let mut f = fs::OpenOptions::new().append(true).open(&parent).unwrap();
            f.write_all(b"{\"type\":\"assistant\",\"timestamp\":\"2026-12-08T00:03:00Z\",\"pad\":\"midwalk\"}\n").unwrap();
        }
        let _ = census.is_running(&sess, "c5", &subs.join("agent-c5.jsonl"), None, &k);
        let rchar_delta = thread_rchar().saturating_sub(rchar_before);
        assert!(
            rchar_delta < 2_800_000,
            "mixed + mid-walk-growing children read {rchar_delta} bytes (notify_window=2 MiB); scan cache thrashed"
        );

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn r6_codex_6378_same_length_inplace_rewrite_invalidates_scan_while_unchanged_reuses() {
        use std::io::Write;
        use std::time::{Duration, SystemTime, UNIX_EPOCH};

        let thread_rchar = || -> u64 {
            let io = fs::read_to_string("/proc/thread-self/io").expect("read /proc/thread-self/io");
            io.lines()
                .find_map(|l| l.strip_prefix("rchar:"))
                .expect("rchar line")
                .trim()
                .parse()
                .expect("parse rchar")
        };

        let root = std::env::temp_dir().join(format!(
            "fleet-census-r6-6378-{}-{}",
            std::process::id(),
            SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_nanos()
        ));
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(&root).unwrap();

        let parent = root.join("sess-6378.jsonl");
        let stop_prefix = "{\"type\":\"user\",\"timestamp\":\"2026-12-08T00:05:00Z\",\"message\":{\"content\":\"<task-notification><task-id>c2</task-id><status>completed</status></task-notification>\"},\"pad\":\"";
        let stop_line = format!("{stop_prefix}{}\"}}\n", "z".repeat(40));
        let init_prefix = "{\"type\":\"assistant\",\"timestamp\":\"2026-12-08T00:00:00Z\",\"pad\":\"";
        let init_pad = stop_line.len() - init_prefix.len() - 3; // "\"}\n"
        let init_line = format!("{init_prefix}{}\"}}\n", "p".repeat(init_pad));
        assert_eq!(init_line.len(), stop_line.len());

        let last_offset: u64;
        {
            let mut f = fs::File::create(&parent).unwrap();
            let mut pad_line = json!({
                "type": "assistant",
                "timestamp": "2026-12-08T00:00:00Z",
                "pad": "a".repeat(4000),
            })
            .to_string();
            pad_line.push('\n');
            for _ in 0..256 {
                f.write_all(pad_line.as_bytes()).unwrap();
            }
            last_offset = f.stream_position().unwrap();
            f.write_all(init_line.as_bytes()).unwrap();
        }
        let st_before = fs::metadata(&parent).unwrap();

        let mut k = knobs();
        k.notify_window_bytes = 2 << 20;
        k.notify_scan_max = 16;
        k.stop_statuses = vec!["completed".to_owned()];

        let mut census = Census::default();
        assert_eq!(census.stop_ts(&parent, "c1", &k), None);

        // Unchanged file (same full stamp): must reuse the cached superset window.
        let rchar_before = thread_rchar();
        assert_eq!(census.stop_ts(&parent, "c3", &k), None);
        let unchanged_rchar = thread_rchar().saturating_sub(rchar_before);
        assert!(
            unchanged_rchar < 64_000,
            "unchanged same-stamp read must reuse cached scan window, read {unchanged_rchar} bytes"
        );

        // In-place same-length rewrite on the same inode with a new mtime/stamp:
        // must NOT reuse the stale cached window.
        {
            let mut f = fs::OpenOptions::new().write(true).open(&parent).unwrap();
            f.seek(SeekFrom::Start(last_offset)).unwrap();
            f.write_all(stop_line.as_bytes()).unwrap();
            f.set_modified(SystemTime::now() + Duration::from_secs(10)).unwrap();
        }
        let st_after = fs::metadata(&parent).unwrap();
        assert_eq!(st_before.dev(), st_after.dev());
        assert_eq!(st_before.ino(), st_after.ino());
        assert_eq!(st_before.len(), st_after.len());
        assert_ne!(file_stamp(&st_before), file_stamp(&st_after));

        let found = census.stop_ts(&parent, "c2", &k);
        let _ = fs::remove_dir_all(&root);
        assert_eq!(
            found.as_deref(),
            Some("2026-12-08T00:05:00Z"),
            "same-length in-place rewrite with changed stamp must invalidate cached scan window"
        );
    }

    #[test]
    fn audit16_session_dir_rejects_traversal_and_absolute_session_id() {
        let abs = session_dir(&json!({"transcript_path": "/tmp/h/s.jsonl", "session_id": "/etc"}));
        assert_ne!(abs.as_deref(), Some(Path::new("/etc")), "absolute session_id must not replace parent dir");
        let trav = session_dir(&json!({"transcript_path": "/tmp/h/s.jsonl", "session_id": "../../etc"}));
        assert_ne!(
            trav.as_deref(),
            Some(Path::new("/tmp/h/../../etc")),
            "traversal session_id must not escape parent dir"
        );
    }

    #[test]
    fn a_fifo_or_link_named_like_a_transcript_never_hangs_or_ends_the_census() {
        let dir = temp_dir("fifo-subagents");
        let sub = dir.join("subagents");
        fs::create_dir_all(&sub).unwrap();
        fs::write(sub.join("agent-real.jsonl"), b"{}\n").unwrap();
        mkfifo(&sub.join("agent-fifo.jsonl"));
        std::os::unix::fs::symlink(dir.join("nowhere.jsonl"), sub.join("agent-dangling.jsonl")).unwrap();
        let got = every_transcript(&dir).expect("one dangling link does not end the enumeration");
        let names: Vec<String> = got.iter().map(|(p, _, _)| p.file_name().unwrap().to_string_lossy().into_owned()).collect();
        assert_eq!(names, vec!["agent-real.jsonl".to_owned()], "only the regular transcript is one");
        let fifo = sub.join("agent-fifo.jsonl");
        assert_eq!(unread_harness(fifo.to_str().unwrap()), None, "a FIFO is not read (and does not block)");
        assert_eq!(Census::default().shell_started(&fifo, u64::MAX, "bash", MEMO_MAX), None, "a FIFO is unread input, never searched");
        assert_eq!(Census::default().shell_started(&sub.join("agent-real.jsonl"), u64::MAX, "bash", MEMO_MAX), Some(false), "the control: a regular file is searched");
        let _ = fs::remove_dir_all(&dir);
    }

    /// The census read every one of those as live or unread. Here the same shape reads no work, and a real live
    /// subagent still refuses by name, as one of the fold's calls and as the prefix census's first item.
    #[test]
    fn a_folded_seat_whose_work_all_ended_relaunches_and_a_live_subagent_still_refuses_by_name() {
        use fleetd_seats::foldswitch::{Censuses, Running};
        use std::io::Write;
        let root = temp_dir("example-org-shape");
        let home = root.join("home");
        let own = "3f3444ad-e60f-4dd8-8451-d878e72a8718";
        let sources: Vec<String> = (0..9).map(|i| format!("dea006cd-cb19-4731-ae8d-0696679{i:05}")).collect();
        let folder = home.join("projects/-w-example-org");
        let subs = folder.join(own).join("subagents");
        fs::create_dir_all(&subs).unwrap();
        for sid in &sources {
            fs::create_dir_all(folder.join(sid).join("subagents")).unwrap();
        }
        let proc = root.join("proc");
        let plant = |pid: i64, argv: &[&str]| {
            let dir = proc.join(pid.to_string());
            fs::create_dir_all(dir.join("task")).unwrap();
            fs::write(dir.join("cmdline"), argv.iter().map(|w| format!("{w}\0")).collect::<String>()).unwrap();
            fs::write(dir.join("stat"), format!("{pid} (bash) S{} 99\n", " 0".repeat(18))).unwrap();
        };
        plant(42, &["claude", "--resume", own]);
        fs::create_dir_all(home.join("sessions")).unwrap();
        let started_ms = 1_796_843_373_858.0;
        fs::write(home.join("sessions/42.json"), json!({"sessionId": own, "pid": 42, "procStart": "99", "startedAt": started_ms}).to_string()).unwrap();
        // The seat's own waiter, wrapped as the hub's cost hook wraps it, and a source session's orphan shell.
        plant(2132826, &["/bin/bash", "-c", "source /h/shell-snapshots/snapshot-bash-1.sh 2>/dev/null || true && eval 'fleet chat wait --seat example-org-inc-claude'"]);
        plant(2132827, &["bash", "/g/.state/hooks/.state/hub-cost/scripts/repl_6dbf942e.sh", "fleet", "chat", "wait", "--seat", "example-org-inc-claude"]);
        plant(2132829, &["fleet", "chat", "wait", "--seat", "example-org-inc-claude"]);
        plant(77, &["bash", "-c", "fab tail gate-host-a job_d2d4feef4e22727e0b8045d2"]);
        let shell = |pids: Vec<i64>| BTreeMap::from([("b".to_owned(), Shell { pids, started: None, ..Shell::default() })]);
        let holders: Holders = BTreeMap::from([(own.to_owned(), shell(vec![2132826, 2132827, 2132829])), (sources[0].clone(), shell(vec![77]))]);

        let line = |v: Value| format!("{v}\n");
        let early = "2026-12-09T10:00:00Z";
        let at = |n: usize| format!("2026-12-11T{:02}:{:02}:00Z", n / 60, n % 60);
        let launch = |id: &str, ts: &str, name: &str, input: Value, result: Value| {
            line(json!({"timestamp": ts, "type": "assistant", "message": {"content": [{"type": "tool_use", "id": id, "name": name, "input": input}]}}))
                + &line(json!({"timestamp": ts, "type": "user", "message": {"content": [{"type": "tool_result", "tool_use_id": id, "content": "ok"}]}, "toolUseResult": result}))
        };
        let notice = |id: &str, ts: &str| line(json!({"timestamp": ts, "type": "queue-operation", "content":
            format!("<task-notification><task-id>{id}</task-id><status>completed</status><summary>done</summary></task-notification>")}));
        let lost = |id: &str| line(json!({"type": "user", "message": {"content": [{"type": "tool_result", "tool_use_id": id, "content": "ok"}]}, "toolUseResult": null}));
        let prefix = line(json!({"type": "user", "message": {"content": format!("[folded 1408 tool calls, source lines 1-1408 of {}]", sources[0])}}))
            + &lost("toolu_lost_1") + &lost("toolu_lost_2") + &lost("toolu_lost_3");
        let mut body = prefix.clone();
        body += &launch("toolu_beacons", early, "Bash", json!({"command": "fleet beacons --seat example-org-inc-claude", "run_in_background": true}), json!({"backgroundTaskId": "bho0rkt42"}));
        body += &launch("toolu_tail", early, "Bash", json!({"command": "fab tail gate-host-a job_d2d4feef4e22727e0b8045d2 2>&1 | tail -25", "run_in_background": true}), json!({"backgroundTaskId": "bu5xys31q"}));
        body += &launch("toolu_old_agent", early, "Agent", json!({"description": "old lane"}), json!({"isAsync": true, "agentId": "a52c6b7fb669567b5"}));
        body += &notice("a52c6b7fb669567b5", "2026-12-09T11:00:00Z");
        body += &launch("toolu_waiter", &at(0), "Bash", json!({"command": "fleet chat wait --seat example-org-inc-claude", "run_in_background": true}), json!({"backgroundTaskId": "bwait"}));
        let child = |id: &str, ts: &str| {
            fs::write(subs.join(format!("agent-{id}.jsonl")), line(json!({"timestamp": ts, "type": "assistant", "message": {"stop_reason": "tool_use", "content": [{"type": "tool_use"}]}}))).unwrap();
        };
        for n in 1..=54 {
            let id = format!("a{n:016x}");
            body += &launch(&format!("toolu_{n}"), &at(n), "Agent", json!({"description": format!("lane {n}")}), json!({"isAsync": true, "agentId": id}));
            child(&id, &at(n));
            body += &notice(&id, &at(n + 1));
        }
        let transcript = folder.join(format!("{own}.jsonl"));
        let sidecar = json!({"format": "cv-rewind", "sources": sources, "lines_written": prefix.matches('\n').count()});
        fs::write(folder.join(format!("{own}.rewind.json")), sidecar.to_string()).unwrap();
        fs::write(&transcript, &body).unwrap();

        let mut k = knobs();
        k.shell_snapshot_s = f64::INFINITY;
        k.stop_statuses = vec!["completed".into()];
        let census = std::sync::Arc::new(std::sync::Mutex::new(Census { procs: Some((Instant::now(), Arc::new(holders))), ..Census::default() }));
        let (a, s, kk, ks, pp, ps) = (census.clone(), census.clone(), k.clone(), k.clone(), proc.clone(), proc.clone());
        let censuses = Censuses {
            alive: std::sync::Arc::new(move |t, agent| a.lock().unwrap().agent_alive(t, agent, &kk)),
            settle: std::sync::Arc::new(move |t, sessions| s.lock().unwrap().prefix_census(t, sessions, &ks, &pp)),
            started: std::sync::Arc::new(move |t| harness_started(&t.with_extension(""), &ps)),
        };
        assert_eq!((censuses.started)(&transcript), Some(started_ms / 1000.0), "the stand-in harness is the live one");
        let record = json!({"config_home": home.display().to_string(), "session": own});
        let ask = || fleetd_seats::relaunchqueue::live_work(record.as_object().unwrap(), None, &[], Some(&censuses), Some((&proc, &[42])), false);
        let lineage: BTreeSet<String> = sources.iter().cloned().chain([own.to_owned()]).collect();
        let settle = || census.lock().unwrap().prefix_census(&transcript, &lineage, &k, &proc);
        assert_eq!(settle(), Some(Vec::new()), "the waiter, the notified subagents and the sources' orphan shell are not live work");
        assert_eq!(fleetd_seats::foldswitch::running_background_of(&transcript, Some(&censuses)).unwrap(), Some(Vec::new()));
        assert_eq!(ask(), Ok(()), "every call of the fold ended, so the seat relaunches");

        // A real live subagent: launched by this harness, no stop notice, its transcript still mid-call.
        let live_id = "a00000000000000live";
        fs::OpenOptions::new().append(true).open(&transcript).unwrap().write_all(
            launch("toolu_live", &at(200), "Agent", json!({"description": "example-org live lane"}), json!({"isAsync": true, "agentId": live_id})).as_bytes()).unwrap();
        child(live_id, &at(201));
        let first = format!("agent {live_id} of session {own}");
        assert_eq!(settle(), Some(vec![first.clone()]));
        let got = fleetd_seats::foldswitch::running_background_of(&transcript, Some(&censuses)).unwrap().unwrap();
        let names: Vec<(&str, &str)> = got.iter().map(|r: &Running| (r.id.as_str(), r.what.as_str())).collect();
        let prefix_item = format!("1 live call(s) of the copied prefix's sessions, first {first}");
        assert_eq!(names, [("toolu_live", "example-org live lane"), ("copied-prefix", prefix_item.as_str())]);
        let refused = ask().unwrap_err();
        assert!(refused.starts_with("live background work (agent example-org live lane; copied 1 live call(s)") && refused.contains(live_id), "{refused}");
        let _ = fs::remove_dir_all(&root);
    }

    // danger: stuck: a finished helper sent a SendMessage that never woke holds a seat's restart forever
    #[test]
    fn a_finished_helper_sent_a_message_releases_restart_unless_under_grace_or_log_moved() {
        use fleetd_infra::time::{epoch_ts_f64, now_epoch, safe_system_time};
        use fleetd_seats::foldswitch::Censuses;
        use std::io::Write;

        let root = temp_dir("send-unwoken-e2e");
        let (home, own, aid) = (root.join("home"), "4a4444ad-e60f-4dd8-8451-d878e72a8718", "aca3f1dc175d44d18");
        let folder = home.join("projects/-w-sample");
        let subs = folder.join(own).join("subagents");
        fs::create_dir_all(&subs).unwrap();
        let now = now_epoch();
        let ts = |d: f64| epoch_ts_f64(now + d);
        let ln = |v: Value| format!("{v}\n");
        let call = |at: &str, id: &str, name: &str, input: Value, res: Value| {
            ln(json!({"timestamp": at, "type": "assistant", "message": {"content": [{"type": "tool_use", "id": id, "name": name, "input": input}]}}))
                + &ln(json!({"timestamp": at, "type": "user", "message": {"content": [{"type": "tool_result", "tool_use_id": id, "content": "ok"}]}, "toolUseResult": res}))
        };
        let child_log = subs.join(format!("agent-{aid}.jsonl"));
        let child_meta = subs.join(format!("agent-{aid}.meta.json"));
        let end_ts = ts(-600.0);
        fs::write(&child_log, ln(json!({"timestamp": end_ts, "type": "assistant", "message": {"stop_reason": "end_turn", "content": [{"type": "text", "text": "done"}]}}))).unwrap();
        fs::write(&child_meta, json!({"description": "fault scan", "finished": true}).to_string()).unwrap();
        let touch = |p: &Path, d: f64| fs::File::options().write(true).open(p).unwrap().set_modified(safe_system_time(now + d)).unwrap();
        touch(&child_log, -600.0);
        touch(&child_meta, -600.0);

        let transcript = folder.join(format!("{own}.jsonl"));
        let note = ln(json!({"timestamp": end_ts, "type": "attachment", "attachment": {"type": "queued_command", "commandMode": "task-notification", "prompt":
            format!("<task-notification><task-id>{aid}</task-id><tool-use-id>toolu_h</tool-use-id><status>completed</status><summary>done</summary></task-notification>")}}));
        let base = call(&ts(-900.0), "toolu_h", "Agent", json!({"description": "fault scan"}), json!({"isAsync": true, "status": "async_launched", "agentId": aid})) + &note;
        let send = |d: f64| call(&ts(d), "toolu_sm", "SendMessage", json!({"to": aid, "message": "go on"}), json!({"success": true, "message": "Message queued"}));

        let mut k = knobs();
        k.stop_statuses = vec!["completed".into()];
        let census = std::sync::Arc::new(std::sync::Mutex::new(Census::default()));
        let censuses = Censuses {
            alive: std::sync::Arc::new(move |t, agent| census.lock().unwrap().agent_alive(t, agent, &k)),
            settle: std::sync::Arc::new(|_, _| Some(Vec::new())),
            started: std::sync::Arc::new(move |_| Some(now - 1200.0)),
        };
        let record = json!({"config_home": home.display().to_string(), "session": own});
        let ask = || fleetd_seats::relaunchqueue::live_work(record.as_object().unwrap(), None, &[], Some(&censuses), None, false);

        fs::write(&transcript, format!("{base}{}", send(-60.0))).unwrap();
        assert!(ask().unwrap_err().contains("fault scan"), "message under two minutes holds");

        fs::write(&transcript, format!("{base}{}", send(-300.0))).unwrap();
        assert_eq!(ask(), Ok(()), "untouched helper log past two minutes releases restart");

        fs::OpenOptions::new().append(true).open(&child_log).unwrap()
            .write_all(ln(json!({"timestamp": ts(-295.0), "type": "user", "message": {"role": "user", "content": "go on"}})).as_bytes()).unwrap();
        touch(&child_log, -295.0);
        assert!(ask().unwrap_err().contains("fault scan"), "helper whose own log moved after the message holds");
        let _ = fs::remove_dir_all(&root);
    }

    // danger: stuck: a helper that no longer exists holds its seat's restart to the end of the door's bounds
    /// The read is the one a restart takes: the bound censuses over the transcript.
    #[test]
    fn a_restart_waits_only_for_a_helper_with_no_end_record_and_a_sign_of_life() {
        use fleetd_infra::time::{epoch_ts_f64, now_epoch, safe_system_time};

        let root = temp_dir("dead-helper-restart");
        let (home, own, aid) = (root.join("home"), "62c8595f-2e8c-4b34-9d87-1702fecc5ced", "accc87d928b34c262");
        let folder = home.join("projects/-w-sample");
        let subs = folder.join(own).join("subagents");
        fs::create_dir_all(&subs).unwrap();
        let now = now_epoch();
        let ts = |d: f64| epoch_ts_f64(now + d);
        let ln = |v: Value| format!("{v}\n");
        let call = |at: &str, id: &str, name: &str, input: Value, res: Value| {
            ln(json!({"timestamp": at, "type": "assistant", "message": {"content": [{"type": "tool_use", "id": id, "name": name, "input": input}]}}))
                + &ln(json!({"timestamp": at, "type": "user", "message": {"content": [{"type": "tool_result", "tool_use_id": id, "content": "ok"}]}, "toolUseResult": res}))
        };
        let notice = |status: &str, summary: &str| ln(json!({"timestamp": ts(-90_000.0), "type": "attachment", "attachment": {"type": "queued_command", "commandMode": "task-notification", "prompt":
            format!("<task-notification><task-id>{aid}</task-id><tool-use-id>toolu_h</tool-use-id><status>{status}</status><summary>{summary}</summary></task-notification>")}}));
        let launch = call(&ts(-100_000.0), "toolu_h", "Agent", json!({"description": "decode lane"}), json!({"isAsync": true, "status": "async_launched", "agentId": aid}));
        let send = |id: &str, ok: bool| call(&ts(-80_000.0), id, "SendMessage", json!({"to": aid, "message": "go on"}), json!({"success": ok}));
        let transcript = folder.join(format!("{own}.jsonl"));
        fs::write(&transcript, format!("{launch}{}{}{}", notice("failed", "failed: API error"), send("toolu_s1", true), send("toolu_s2", false))).unwrap();

        let record = json!({"config_home": home.display().to_string(), "session": own});
        let censuses = background_censuses(&root.join("_global"));
        let ask = || fleetd_seats::relaunchqueue::live_work(record.as_object().unwrap(), None, &[], Some(&censuses), None, false);
        let meta = subs.join(format!("agent-{aid}.meta.json"));
        let log = subs.join(format!("agent-{aid}.jsonl"));
        let touch = |p: &Path, d: f64| fs::File::options().write(true).open(p).unwrap().set_modified(safe_system_time(now + d)).unwrap();
        let mut wrong = Vec::new();
        let mut want = |case: &str, held: bool| {
            let got = ask();
            if got.is_err() != held { wrong.push(format!("{case}: {got:?}")); }
        };

        fs::write(&meta, json!({"description": "decode lane", "finished": true}).to_string()).unwrap();
        want("its meta says finished and it has no transcript", false);

        fs::write(&meta, json!({"description": "decode lane"}).to_string()).unwrap();
        want("just messaged, no transcript yet, no end record", true);
        touch(&meta, -90_000.0);
        want("no end record, no transcript, nothing written for a day", false);

        // A helper that waited on its own work: held while it shows life.
        fs::write(&transcript, format!("{launch}{}", notice("completed", "is waiting on its own background work"))).unwrap();
        fs::write(&log, ln(json!({"timestamp": ts(-30.0), "type": "user", "message": {"role": "user", "content": "go on"}}))).unwrap();
        want("its transcript moved just now", true);
        touch(&log, -90_000.0);
        want("its transcript stood a day with no shell call open", false);
        fs::write(&log, ln(json!({"timestamp": ts(-90_000.0), "type": "assistant", "message": {"stop_reason": "tool_use", "content": [{"type": "tool_use", "id": "b1", "name": "Bash", "input": {"command": "make all"}}]}}))).unwrap();
        touch(&log, -90_000.0);
        want("its transcript stood a day inside a shell call", true);

        // A helper parked on its own background shell has closed tool_use (open is empty) and ended its turn waiting for
        // <task-notification>: it still works until that background shell ends, even past live_max_age_s (4 h).
        let bg_wait = ln(json!({"timestamp": ts(-90_000.0), "type": "assistant", "message": {"stop_reason": "tool_use", "content": [{"type": "tool_use", "id": "bg1", "name": "Bash", "input": {"command": "long-watch", "run_in_background": true}}]}}))
            + &ln(json!({"timestamp": ts(-90_000.0), "type": "user", "message": {"content": [{"type": "tool_result", "tool_use_id": "bg1", "content": "Command running in background with ID: bshell01."}]}, "toolUseResult": {"backgroundTaskId": "bshell01"}}))
            + &ln(json!({"timestamp": ts(-90_000.0), "type": "assistant", "message": {"stop_reason": "end_turn", "content": [{"type": "text", "text": "waiting for bshell01"}]}}));
        fs::write(&log, &bg_wait).unwrap();
        touch(&log, -90_000.0);
        want("its transcript stood a day parked on its own background shell", true);
        let bg_done = bg_wait
            + &ln(json!({"timestamp": ts(-90_000.0), "type": "user", "message": {"content": "<task-notification><task-id>bshell01</task-id><status>completed</status></task-notification>"}}))
            + &ln(json!({"timestamp": ts(-90_000.0), "type": "assistant", "message": {"stop_reason": "end_turn", "content": [{"type": "text", "text": "done"}]}}));
        fs::write(&log, bg_done).unwrap();
        touch(&log, -90_000.0);
        want("its background shell ended and it finished its turn", false);

        assert!(wrong.is_empty(), "{wrong:#?}");
        let _ = fs::remove_dir_all(&root);
    }
