use super::*;

    #[test]
    fn unset_plan_project_skips_cleanly_once_and_set_project_sends() {
        let dir = std::env::temp_dir().join(format!("g5-planlead-unset-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        // Default settings: runnext.plan_project="" and runnext.tick_seat=""
        let s = Settings::load(&dir).unwrap();
        let told = std::sync::Arc::new(std::sync::Mutex::new(Vec::<String>::new()));
        let told_c = told.clone();
        let mut tick = Tick::new(&dir, Reads {
            lead_of: Some(Arc::new(|proj| Ok(format!("{proj}-lead")))),
            tell: Some(Arc::new(move |seat, _row, _key| {
                told_c.lock().unwrap().push(seat.to_owned());
                Ok(())
            })),
            // One live seat with a free place holding one open row, so a pair is nameable once the pass is configured.
            seats: Some(Arc::new(|_| json!({"state": "ok", "seats": [
                {"name": "seat-free", "project": "alpha", "room": 2, "running": 1, "cap": 3, "live": true}]}))),
            rows: Some(Arc::new(|select: &fleetd_tasks::Select<'_>| {
                Ok(select(&|keep: &fleetd_tasks::Keep<'_>| {
                    [json!({"id": "task/1", "owner": "seat-free", "status": "open", "title": "held", "project": "alpha"})]
                        .into_iter().filter(|r| r.as_object().is_some_and(keep)).collect()
                }))
            })),
            ..Reads::default()
        });
        tick.first_tick_s = 0.0;
        tick.pair_empty_s = 0.0;
        assert_eq!(tick.poll(&s, 1000.0), None, "unset plan_project must skip cleanly (not fail)");
        assert!(tick.skipped_unset_said);
        assert!(tick.last.as_ref().unwrap().1.contains("runnext.plan_project"));
        assert_eq!(tick.every_s(&s), 3600.0, "unset skip backs off to hourly tick_s");
        assert_eq!(tick.poll(&s, 4600.0), None);
        assert!(told.lock().unwrap().is_empty());

        // Configured plan_project sends to the project's lead and clears the skip latch.
        std::fs::write(
            dir.join(crate::settings::OVERRIDES),
            json!({"runnext.plan_project": "alpha"}).to_string(),
        )
        .unwrap();
        let s2 = Settings::load(&dir).unwrap();
        assert_eq!(tick.poll(&s2, 8200.0), Some(true));
        assert!(!tick.skipped_unset_said);
        assert_eq!(told.lock().unwrap().as_slice(), &["alpha-lead"]);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Whether `row` names `seat` as a whole word (seat names are [A-Za-z0-9_-] runs), not as part of a path or hash.
    fn names_seat(row: &str, seat: &str) -> bool {
        row.split(|c: char| !(c.is_ascii_alphanumeric() || c == '-' || c == '_')).any(|t| t == seat)
    }

    #[test]
    fn runnext_offers_go_to_each_projects_own_lead() {
        // The dir name holds "b1" on purpose: a row quotes its capacity record's path, so a substring check for a seat
        // name reads that path as the seat. Seats match as tokens.
        let dir = std::env::temp_dir().join(format!("g5-planlead-proj-xb1x-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join(crate::settings::OVERRIDES),
            json!({"runnext.tick_s": 3600, "runnext.plan_project": "alpha"}).to_string()).unwrap();
        let s = Settings::load(&dir).unwrap();
        let told = std::sync::Arc::new(std::sync::Mutex::new(Vec::<(String, String)>::new()));
        let fail_beta = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let reads = |told: &std::sync::Arc<std::sync::Mutex<Vec<(String, String)>>>,
                     fail_beta: &std::sync::Arc<std::sync::atomic::AtomicBool>| -> Reads {
            let told = told.clone();
            let fail_beta = fail_beta.clone();
            Reads {
                lead_of: Some(Arc::new(move |project: &str| match project {
                    "alpha" => Ok("alpha-lead".to_owned()),
                    "beta" if !fail_beta.load(std::sync::atomic::Ordering::Relaxed) => Ok("beta-lead".to_owned()),
                    _ => Err(format!("project {project} has no authored team")),
                })),
                tell: Some(Arc::new(move |seat: &str, row: &str, _key: &str| {
                    told.lock().unwrap().push((seat.to_owned(), row.to_owned()));
                    Ok(())
                })),
                // One free live seat per project, each holding one ready open row.
                seats: Some(Arc::new(|_| json!({"state": "ok", "seats": [
                    {"name": "a1", "project": "alpha", "room": 2, "running": 1, "cap": 3, "live": true},
                    {"name": "b1", "project": "beta", "room": 2, "running": 0, "cap": 2, "live": true}]}))),
                rows: Some(Arc::new(|select: &fleetd_tasks::Select<'_>| {
                    Ok(select(&|keep: &fleetd_tasks::Keep<'_>| {
                        [json!({"id": "task/1", "owner": "a1", "status": "open", "title": "alpha held", "project": "alpha"}),
                         json!({"id": "task/2", "owner": "b1", "status": "open", "title": "beta held", "project": "beta"})]
                            .into_iter().filter(|r| r.as_object().is_some_and(keep)).collect()
                    }))
                })),
                ..Reads::default()
            }
        };
        let mut tick = Tick::new(&dir, reads(&told, &fail_beta));
        tick.first_tick_s = 0.0;
        tick.pair_empty_s = 0.0;
        assert_eq!(tick.poll(&s, 1000.0), Some(true));
        {
            let dms = told.lock().unwrap();
            let alpha = dms.iter().find(|(to, _)| to == "alpha-lead").expect("alpha-lead is told");
            assert!(alpha.1.contains("a1 <- task/1"), "alpha's row names a1: {}", alpha.1);
            assert!(!names_seat(&alpha.1, "b1"), "alpha's row never names beta's seat: {}", alpha.1);
            let beta = dms.iter().find(|(to, _)| to == "beta-lead").expect("beta-lead is told its own project's row");
            assert!(beta.1.contains("b1 <- task/2"), "beta's row names b1: {}", beta.1);
            assert!(!names_seat(&beta.1, "a1"), "beta's row never names alpha's seat: {}", beta.1);
        }
        // beta's lead unresolvable: its group is dropped from every row, its why in `last`, never folded into alpha's.
        fail_beta.store(true, std::sync::atomic::Ordering::Relaxed);
        let _ = std::fs::remove_file(dir.join(".state/planlead.json"));
        let mut tick = Tick::new(&dir, reads(&told, &fail_beta));
        tick.first_tick_s = 0.0;
        tick.pair_empty_s = 0.0;
        let before = told.lock().unwrap().len();
        assert_eq!(tick.poll(&s, 2000.0), Some(true), "alpha's group still goes out");
        {
            let dms = told.lock().unwrap();
            assert!(dms[before..].iter().all(|(_, row)| !names_seat(row, "b1")),
                "no DM names beta's seat once its lead is unread: {:?}", &dms[before..]);
            let alpha = dms[before..].iter().find(|(to, _)| to == "alpha-lead").expect("alpha-lead still told");
            assert!(alpha.1.contains("a1 <- task/1"), "{}", alpha.1);
        }
        let last = tick.last.as_ref().unwrap().1.clone();
        assert!(last.contains("beta") && last.contains("no authored team"), "the drop's why is in last: {last}");
        let beta_only = |forgotten: Forgotten| -> Reads {
            Reads {
                lead_of: Some(Arc::new(|project: &str| Err(format!("project {project} is not in the registry")))),
                tell: Some(Arc::new(|_seat, _row, _key| Ok(()))),
                seats: Some(Arc::new(|_| json!({"state": "ok", "seats": [
                    {"name": "b1", "project": "beta", "room": 2, "running": 0, "cap": 2, "live": true}]}))),
                rows: Some(Arc::new(|select: &fleetd_tasks::Select<'_>| {
                    Ok(select(&|keep: &fleetd_tasks::Keep<'_>| {
                        [json!({"id": "task/2", "owner": "b1", "status": "open", "title": "beta held", "project": "beta"})]
                            .into_iter().filter(|r| r.as_object().is_some_and(keep)).collect()
                    }))
                })),
                forgotten: Some(forgotten),
                ..Reads::default()
            }
        };
        let forgotten_true: Forgotten = Arc::new(|p| Ok(p == "beta"));
        let _ = std::fs::remove_file(dir.join(".state/planlead.json"));
        let mut kept_tick = Tick::new(&dir, beta_only(Arc::clone(&forgotten_true)));
        kept_tick.first_tick_s = 0.0;
        kept_tick.pair_empty_s = 0.0;
        assert_eq!(kept_tick.poll(&s, 3000.0), Some(false), "a forgotten project's drop sends no row");
        let note = kept_tick.last.as_ref().unwrap().1.clone();
        assert!(note.contains("beta") && note.contains("is in the registry only as forgotten"), "the forgotten drop is a note: {note}");
        assert!(kept_tick.forgotten_noted, "the pass is a note, not a failure");
        let forgotten_false: Forgotten = Arc::new(|_| Ok(false));
        let mut unknown_tick = Tick::new(&dir, beta_only(forgotten_false));
        unknown_tick.first_tick_s = 0.0;
        unknown_tick.pair_empty_s = 0.0;
        let _ = std::fs::remove_file(dir.join(".state/planlead.json"));
        assert_eq!(unknown_tick.poll(&s, 4000.0), Some(false));
        assert!(!unknown_tick.forgotten_noted, "a project neither listed nor forgotten stays a failure as before");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn tier_fill_skips_unbriefed_and_floor_alarm_pages_once() {
        let dir = std::env::temp_dir().join(format!("g5-15046-lead-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let s = Settings::load(&dir).unwrap();
        let clear = crate::rowmove::Clear::of(&dir, &s).unwrap();
        let now = 1_800_000_000.0;
        let _ = fleetd_tasks::brief::live_since(&dir, now - 10.0);
        let qwen = SeatRoom {
            name: "worker-q".into(), project: Some("project-a".into()),
            room: Some(2), running: Some(0), parked: None, cap: Some(2),
            live: Some(true), family: Some("qwen4".into()), no_offers: false, posture: crate::board::LoadPosture::open(),
        };
        let unbriefed = json!({
            "id": "task/9201", "kind": "task", "state": "open", "project": "project-a",
            "title": "Unbriefed job", "next": "fix it", "criteria": ["done"], "refs": ["rust/crates/foo/src/a.rs"],
            "created": now - 600.0, "due": now + 3600.0
        });
        let briefed = json!({
            "id": "task/9202", "kind": "task", "state": "open", "project": "project-a",
            "title": "Briefed job for parser", "next": "patch parser", "criteria": ["done"], "refs": ["rust/crates/foo/src/a.rs:10"],
            "created": now, "due": now + 7200.0,
            "comments": [{"by": "lead-a", "text": "wrong: hangs\ncause: rust/crates/foo/src/a.rs:10\nkeep: keep error codes\ntest: fab test --crate foo\nask: if format differs"}]
        });
        let m = match_pairs(std::slice::from_ref(&qwen), None, Some(&[unbriefed.clone(), briefed]), &s, &clear, 2, now + 5.0, &BTreeSet::new(), &BTreeMap::new(), &Default::default());
        assert_eq!(m.pairs.len(), 1);
        assert_eq!(m.pairs[0].id, "task/9202", "unbriefed task/9201 skipped on tier 2 qwen4");

        let no_brief = fleetd_tasks::brief::BriefCheck {
            read_only: false, has_wrong: false, has_cause_file_line: false, has_input_path: false,
            has_must_not_change: false, has_test_or_cmd: false, has_when_to_ask: false, has_draft_test: false,
            has_same_shape: false, self_brief_ignored: false,
        };
        fleetd_tasks::brief::record_code_start(&dir, now, "worker-q", "qwen4", "project-a", "task/9201", &no_brief, true).unwrap();
        let told = Arc::new(std::sync::Mutex::new(Vec::<(String, String)>::new()));
        let told_c = Arc::clone(&told);
        let tick = Tick::new(&dir, Reads {
            lead_of: Some(Arc::new(|_| Ok("lead-a".into()))),
            tell: Some(Arc::new(move |to, line, _| {
                told_c.lock().unwrap().push((to.to_owned(), line.to_owned()));
                Ok(())
            })),
            ..Reads::default()
        });
        let cured = |id: &str| json!({"id": id, "kind": "task", "state": "open", "project": "project-a", "owner": "worker-q",
            "next": "cured on main by d88a8fb9c63: the pin now reads null", "criteria": ["green on main"], "created": now});
        let mut waits = cured("task/26302");
        waits["after"] = json!(["live:d88a8fb9c632dca79e51d5f7b3b049b3c1992ddc"]);
        let mut open = cured("task/9203");
        open["id"] = json!("task/9203");
        let mut unbriefed_held = unbriefed.clone();
        unbriefed_held["owner"] = json!("worker-q");
        let asked = Tick::new(&dir, Reads::default()).needs_brief_lines(&s, now + 5.0, std::slice::from_ref(&qwen), None,
            &[waits, open, unbriefed_held], &BTreeSet::new(), &fleetd_tasks::finished::Finished::empty(&dir, now + 5.0));
        assert_eq!(asked.iter().map(|(id, ..)| id.as_str()).collect::<Vec<_>>(), ["task/9201"], "a cured row is asked no brief");

        tick.check_tier_brief_floor(&s, now + 10.0);
        tick.check_tier_brief_floor(&s, now + 20.0);
        let dms = told.lock().unwrap();
        assert_eq!(dms.len(), 1, "below-80% floor alarm fires once per day: {dms:?}");
        assert!(dms[0].1.contains("under 80%"));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_live_freed_row_the_owner_answered_is_no_pair_but_a_task_freed_one_is() {
        let dir = std::env::temp_dir().join(format!("g5-16851-livewait-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let s = Settings::load(&dir).unwrap();
        let clear = crate::rowmove::Clear::of(&dir, &s).unwrap();
        let now = 1_800_000_000.0;
        let seat = SeatRoom {
            name: "worker".into(), project: Some("project-a".into()),
            room: Some(2), running: Some(0), parked: None, cap: Some(2),
            live: Some(true), family: None, no_offers: false, posture: crate::board::LoadPosture::open(),
        };
        let freed = |id: &str, after: Value| json!({
            "id": id, "kind": "task", "state": "open", "owner": "worker", "project": "project-a",
            "title": id, "created": now - 7200.0, "due": now + 3600.0,
            "after": after, "after_repo": "/tmp/repo", "after_freed": now - 600.0,
            "ev": "update", "by": "fleetd", "at": now - 600.0,
            "comments": [{"by": "worker", "at": now - 3000.0, "text": "landed; to look at once it is live"}],
        });
        let live_freed = freed("task/9601", json!(["live:d88a8fb9c632dca79e51d5f7b3b049b3c1992ddc"]));
        let task_freed = freed("task/9602", json!(["task/9999"]));
        let m = match_pairs(std::slice::from_ref(&seat), Some(&[live_freed, task_freed]), Some(&[]),
            &s, &clear, 2, now, &BTreeSet::new(), &BTreeMap::new(), &Default::default());
        assert_eq!(m.pairs.iter().map(|p| p.id.as_str()).collect::<Vec<_>>(), ["task/9602"],
            "the live:-freed row owes only its look; the task/-freed row has work to start: {:?}", m.pairs);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_live_freed_row_acted_on_after_the_freeing_is_named_again() {
        let dir = std::env::temp_dir().join(format!("g5-16851-livewait2-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let s = Settings::load(&dir).unwrap();
        let clear = crate::rowmove::Clear::of(&dir, &s).unwrap();
        let now = 1_800_000_000.0;
        let seat = SeatRoom {
            name: "worker".into(), project: Some("project-a".into()),
            room: Some(3), running: Some(0), parked: None, cap: Some(3),
            live: Some(true), family: None, no_offers: false, posture: crate::board::LoadPosture::open(),
        };
        let base = |id: &str| json!({
            "id": id, "kind": "task", "state": "open", "owner": "worker", "project": "project-a",
            "title": id, "created": now - 7200.0, "due": now + 3600.0,
            "after": ["live:d88a8fb9c632dca79e51d5f7b3b049b3c1992ddc"], "after_repo": "/tmp/repo",
            "after_freed": now - 600.0,
            "comments": [{"by": "worker", "at": now - 3000.0, "text": "landed; to look at once it is live"}],
        });
        // Another seat's "NOT SEEN" after the version went live: new work, the row is named again.
        let mut commented = base("task/9603");
        commented["comments"].as_array_mut().unwrap().push(json!({"by": "reviewer", "at": now - 300.0, "text": "NOT SEEN, fix it"}));
        commented["ev"] = json!("comment");
        commented["by"] = json!("reviewer");
        commented["at"] = json!(now - 300.0);
        // fleetd's own later stamp is bookkeeping, not an act: still only the look is left.
        let mut stamped = base("task/9604");
        stamped["ev"] = json!("update");
        stamped["by"] = json!("fleetd");
        stamped["at"] = json!(now - 300.0);
        let m = match_pairs(std::slice::from_ref(&seat), Some(&[commented, stamped]), Some(&[]),
            &s, &clear, 3, now, &BTreeSet::new(), &BTreeMap::new(), &Default::default());
        assert_eq!(m.pairs.iter().map(|p| p.id.as_str()).collect::<Vec<_>>(), ["task/9603"],
            "the post-freeing comment revives the offer; the fleetd stamp does not: {:?}", m.pairs);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn run_next_surfaces_oldest_look_owed_first_for_another_family() {
        let dir = std::env::temp_dir().join(format!("g5-15459-look-next-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let s = Settings::load(&dir).unwrap();
        let clear = crate::rowmove::Clear::of(&dir, &s).unwrap();
        let now = 1_800_000_000.0;
        let same_fam = SeatRoom {
            name: "peer-gem".into(), project: Some("project-a".into()),
            room: Some(2), running: Some(0), parked: None, cap: Some(2),
            live: Some(true), family: Some("gemini".into()), no_offers: false, posture: crate::board::LoadPosture::open(),
        };
        let codex_fam = SeatRoom {
            name: "rev-codex".into(), project: Some("project-a".into()),
            room: Some(2), running: Some(0), parked: None, cap: Some(2),
            live: Some(true), family: Some("codex".into()), no_offers: false, posture: crate::board::LoadPosture::open(),
        };
        let other_fam = SeatRoom {
            name: "rev-claude".into(), project: Some("project-a".into()),
            room: Some(2), running: Some(0), parked: None, cap: Some(2),
            live: Some(true), family: Some("claude".into()), no_offers: false, posture: crate::board::LoadPosture::open(),
        };
        let mk_owed = |id: &str, at: f64| json!({
            "id": id, "kind": "task", "state": "done", "project": "project-a", "title": id,
            "closed": {"look": {"state": "ended, look owed", "by": "seat-gem", "family": "gemini", "at": at, "due_by": at + 86_400.0}}
        });
        let open_row = json!({"id": "task/9300", "kind": "task", "state": "open", "owner": "rev-claude", "project": "project-a", "title": "open", "created": now, "due": now + 3600.0});
        let looks = [mk_owed("task/9302", now - 100.0), mk_owed("task/9301", now - 500.0)];
        let m_same = match_pairs_with_looks(&[same_fam], Some(&[]), Some(&[]), &looks, &s, &clear, 2, now, &BTreeSet::new(), &BTreeMap::new(), &Default::default());
        assert!(m_same.look_pairs.is_empty(), "same-family seat must not be paired for look owed: {:?}", m_same.look_pairs);
        let m_codex = match_pairs_with_looks(&[codex_fam], Some(&[]), Some(&[]), &looks, &s, &clear, 2, now, &BTreeSet::new(), &BTreeMap::new(), &Default::default());
        assert!(m_codex.look_pairs.is_empty(), "codex must get no look owed: {:?}", m_codex.look_pairs);
        let m_other = match_pairs_with_looks(std::slice::from_ref(&other_fam), Some(std::slice::from_ref(&open_row)), Some(&[]), &looks, &s, &clear, 2, now, &BTreeSet::new(), &BTreeMap::new(), &Default::default());
        assert_eq!(m_other.pairs.len(), 1);
        assert_eq!(m_other.pairs[0].id, "task/9300", "lead run-next keeps open work without looks: {:?}", m_other.pairs);
        assert_eq!(m_other.look_pairs[0].id, "task/9301", "oldest look-owed row must come first for another family: {:?}", m_other.look_pairs);
        assert_eq!(m_other.look_pairs[0].closer, "seat-gem", "must name closer from slimmed look.by: {:?}", m_other.look_pairs[0]);
        let p1 = json!({"id": "task/9309", "kind": "task", "state": "open", "owner": "rev-claude", "project": "project-a", "priority": "P1", "title": "urgent", "created": now, "due": now + 3600.0});
        let m_p1 = match_pairs_with_looks(std::slice::from_ref(&other_fam), Some(std::slice::from_ref(&p1)), Some(&[]), &looks, &s, &clear, 2, now, &BTreeSet::new(), &BTreeMap::new(), &Default::default());
        assert_eq!(m_p1.pairs[0].id, "task/9309");
        assert_eq!(m_p1.look_pairs[0].id, "task/9301");
        let ev = "waits for next real account switch";
        let ev_row = json!({"id": "task/9310", "kind": "task", "state": "done", "project": "project-a", "title": "switch",
            "closed": {"by": "seat-gem", "at": now, "look": {"state": "ended, look owed", "by": "seat-gem", "family": "gemini", "at": now, "due_by": now + 30.0 * 86_400.0, "look_event": ev}}});
        // Event-waiting row must NEVER be paired before "EVENT CAME: ..." or closer SEEN:.
        let m_29 = match_pairs_with_looks(std::slice::from_ref(&other_fam), Some(std::slice::from_ref(&open_row)), Some(&[]), std::slice::from_ref(&ev_row), &s, &clear, 2, now + 29.0 * 86_400.0, &BTreeSet::new(), &BTreeMap::new(), &Default::default());
        assert!(m_29.pairs.len() == 1 && m_29.pairs[0].id == "task/9300" && m_29.look_pairs.is_empty(), "{:?}", m_29.look_pairs);
        let mut ev_came = ev_row.clone();
        ev_came["comments"] = json!([{"by": "seat-gem", "at": now + 100.0, "text": "note\nevent came: switched to acct2"}]);
        let m_came = match_pairs_with_looks(std::slice::from_ref(&other_fam), Some(std::slice::from_ref(&open_row)), Some(&[]), std::slice::from_ref(&ev_came), &s, &clear, 2, now + 200.0, &BTreeSet::new(), &BTreeMap::new(), &Default::default());
        assert!(m_came.look_pairs[0].id == "task/9310" && m_came.look_pairs[0].event.as_deref() == Some(ev), "{:?}", m_came.look_pairs);
        let mut ev_seen = ev_row.clone();
        ev_seen["comments"] = json!([{"by": "seat-gem", "at": now + 100.0, "text": "SEEN: I ran `fleet q switch`, it said \"wall rest ended\""}]);
        let m_seen = match_pairs_with_looks(std::slice::from_ref(&other_fam), Some(std::slice::from_ref(&open_row)), Some(&[]), std::slice::from_ref(&ev_seen), &s, &clear, 2, now + 200.0, &BTreeSet::new(), &BTreeMap::new(), &Default::default());
        assert_eq!(m_seen.look_pairs[0].id, "task/9310", "ending agent SEEN unlocks look pairing: {:?}", m_seen.look_pairs);
        let m_30 = match_pairs_with_looks(std::slice::from_ref(&other_fam), Some(&[]), Some(&[]), std::slice::from_ref(&ev_row), &s, &clear, 2, now + 30.0 * 86_400.0, &BTreeSet::new(), &BTreeMap::new(), &Default::default());
        assert!(m_30.look_pairs.is_empty(), "{:?}", m_30.look_pairs);
        let mut prose = mk_owed("task/9311", now - 60.0);
        prose["comments"] = json!([{"by": "seat-gem", "at": now - 50.0, "text": "SEEN: I ran `fleet seat stop fleet-x` and `systemctl restart fleetd`"}]);
        assert!(extract_look_info(&prose).command.is_none() && !extract_look_info(&prose).qwen_devin_runnable);
        let mut explicit = mk_owed("task/9312", now - 60.0);
        explicit["look"] = json!("question stack");
        let ei = extract_look_info(&explicit);
        assert!(ei.command.as_deref() == Some("`fleet q stack`") && ei.qwen_devin_runnable);
        let mut moment = mk_owed("task/9313", now - 60.0);
        moment["look"] = json!("question idle-seat");
        moment["look_must"] = json!("seat idle now");
        let m_info = extract_look_info(&moment);
        assert!(m_info.command.as_deref() == Some("`fleet q idle-seat` (must hold \"seat idle now\")"), "{:?}", m_info.command);
        let mut by_name = moment.clone();
        by_name["look_must"] = json!("fleet-demovc-qwen-2");
        assert!(extract_look_info(&by_name).command.is_none(), "a must that is a seat's name proves the clock, not the work");
        // (2)(3)(4)(5)(6) Per-seat cap, single-seat retry/escalation, fail-closed full_rows & state, look settings.
        std::fs::write(dir.join(crate::settings::OVERRIDES), json!({"runnext.plan_project": "project-a"}).to_string()).unwrap();
        let sl = Settings::load(&dir).unwrap();
        let t1 = BTreeMap::from([("task/9301".into(), LookTry { last_at: now - 10.0, seats: vec!["rev-claude".into()], escalated: false })]);
        let f = std::slice::from_ref(&other_fam);
        let (e, b) = (BTreeSet::new(), BTreeMap::new());
        assert!(match_pairs_with_looks_and_tries(f, Some(&[]), Some(&[]), &looks[1..], &sl, &clear, 2, now, &e, &e, &t1, None, &b, &Default::default(), None).look_pairs.is_empty());
        let again = match_pairs_with_looks_and_tries(f, Some(&[]), Some(&[]), &looks[1..], &sl, &clear, 2, now + 10_800.0, &e, &e, &t1, None, &b, &Default::default(), None);
        let asked = |m: &Match| m.look_pairs.iter().map(|p| (p.seat.clone(), p.id.clone())).collect::<Vec<_>>();
        assert_eq!(asked(&again), [("rev-claude".into(), "task/9301".into())], "a try with no answer does not use up the only agent");
        let two = [other_fam.clone(), SeatRoom { name: "peer-claude".into(), ..other_fam.clone() }];
        let next = match_pairs_with_looks_and_tries(&two, Some(&[]), Some(&[]), &looks[1..], &sl, &clear, 2, now + 10_800.0, &e, &e, &t1, None, &b, &Default::default(), None);
        assert_eq!(asked(&next), [("peer-claude".into(), "task/9301".into())], "another agent comes first");
        // Three looks left unanswered past the repeat time do not shut the agent's door: with one try no longer the end, they would forever.
        let stale: BTreeMap<String, LookTry> = ["task/1", "task/2", "task/3"].into_iter()
            .map(|id| (id.into(), LookTry { last_at: now - 11_000.0, seats: vec!["rev-claude".into()], escalated: false })).collect();
        let fresh = match_pairs_with_looks_and_tries(f, Some(&[]), Some(&[]), &looks[1..], &sl, &clear, 2, now, &e, &e, &stale, None, &b, &Default::default(), None);
        assert_eq!(fresh.look_pairs.len(), 1, "an unanswered look past the repeat time holds no place");
        let told = Arc::new(Mutex::new(Vec::<(String, String)>::new()));
        let tc = Arc::clone(&told);
        let mut tk = Tick::new(&dir, Reads {
            lead_of: Some(Arc::new(|_| Ok("lead-a".into()))),
            tell: Some(Arc::new(move |to, r, _| { tc.lock().unwrap().push((to.into(), r.into())); Ok(()) })),
            seats: Some(Arc::new(|_| json!({"state": "ok", "seats": [{"name": "rev-claude", "project": "project-a", "room": 1, "running": 0, "cap": 2, "live": true, "family": "claude"}]}))),
            rows: Some(Arc::new(move |sel| Ok(sel(&|k| [mk_owed("task/9301", now - 500.0)].into_iter().filter(|r| r.as_object().is_some_and(k)).collect())))),
            full_rows: Some(Arc::new(|_| Err("io".into()))),
            ..Reads::default()
        });
        tk.first_tick_s = 0.0;
        tk.pair_empty_s = 0.0;
        assert!(tk.poll(&sl, now).is_none() && told.lock().unwrap().is_empty() && tk.last.as_ref().unwrap().1.contains("look full rows UNKNOWN"));
        tk.kept.look_tries.insert("task/9301".into(), LookTry { last_at: now - 11_000.0, seats: vec!["rev-claude".into()], escalated: false });
        let row = mk_owed("task/9301", now - 500.0);
        tk.reads.full_rows = Some(Arc::new(move |_| Ok([("task/9301".to_owned(), row.clone())].into_iter().collect())));
        let free = tk.reads.seats.replace(Arc::new(|_| json!({"state": "ok", "seats": [{"name": "rev-claude", "project": "project-a", "room": 0, "running": 2, "cap": 2, "live": true, "family": "claude"}]})));
        assert!(tk.poll(&sl, now + 5.0) != Some(true) && told.lock().unwrap().is_empty(), "one try does not end the search: {:?}", told.lock().unwrap());
        tk.reads.seats = free;
        assert!(tk.poll(&sl, now + 10.0) == Some(true) && told.lock().unwrap().iter().all(|(to, _)| to == "rev-claude"), "the agent is asked again, the lead not yet: {:?}", told.lock().unwrap());
        assert_eq!(tk.kept.look_tries["task/9301"].seats, ["rev-claude", "rev-claude"]);
        assert!(tk.poll(&sl, now + 11_000.0) == Some(true) && told.lock().unwrap().iter().any(|(to, r)| to == "lead-a" && r.contains("task/9301 (ended by") && r.contains("unanswered after 2 tries: rev-claude, rev-claude")));
        // On money (and logins, deletes, the owner's asks) the lead still hears after one try.
        let mut money = mk_owed("task/9301", now - 500.0);
        money["title"] = json!("the money page");
        tk.reads.full_rows = Some(Arc::new(move |_| Ok([("task/9301".to_owned(), money.clone())].into_iter().collect())));
        tk.kept.look_tries.insert("task/9301".into(), LookTry { last_at: now + 19_000.0, seats: vec!["rev-claude".into()], escalated: false });
        assert!(tk.poll(&sl, now + 30_000.0) == Some(true) && told.lock().unwrap().iter().any(|(to, r)| to == "lead-a" && r.contains("nobody free after 1 try")));
        std::fs::create_dir_all(dir.join(".state")).unwrap();
        std::fs::write(dir.join(".state/actors.json"), json!({"by_name": {"gem-old": "g", "claude-old": "c"},
            "actors": {"g": {"canonical_name": "seat-gem"}, "c": {"canonical_name": "rev-claude"}}}).to_string()).unwrap();
        let mut renamed = mk_owed("task/9301", now - 500.0);
        renamed["title"] = json!("the money page");
        renamed["closed"]["look"]["by"] = json!("gem-old");
        tk.reads.full_rows = Some(Arc::new(move |_| Ok([("task/9301".to_owned(), renamed.clone())].into_iter().collect())));
        tk.kept.look_tries.insert("task/9301".into(), LookTry { last_at: now + 49_000.0, seats: vec!["claude-old".into()], escalated: false });
        told.lock().unwrap().clear();
        assert_eq!(tk.poll(&sl, now + 60_000.0), Some(true));
        let said = told.lock().unwrap().iter().map(|(_, r)| r.clone()).collect::<Vec<_>>().join("\n");
        assert!(said.contains("task/9301 (ended by seat-gem; nobody free after 1 try: rev-claude)") && !said.contains("-old"), "{said}");
        let non_owner_prop = json!({
            "id": "task/9320", "kind": "task", "state": "open", "owner": "seat-qwen", "project": "project-a",
            "title": "non-owner prop", "ev": "comment", "by": "seat-qwen",
            "close_proposal": {"by": "seat-gem", "project": "project-a", "at": now - 20_000.0, "reason": "met", "hold_until": now + 86_400.0}
        });
        let legacy_prop = json!({
            "id": "task/9321", "kind": "task", "status": "open", "owner": "seat-gem", "project": "project-a",
            "title": "legacy prop",
            "close_proposal": {"by": "seat-gem", "project": "project-a", "at": now - 20_000.0, "reason": "met", "hold_until": now + 86_400.0}
        });
        let claude_prop = json!({
            "id": "task/9322", "kind": "task", "state": "open", "owner": "rev-claude", "project": "project-a",
            "title": "claude prop", "ev": "close_proposal", "by": "rev-claude",
            "close_proposal": {"by": "rev-claude", "project": "project-a", "at": now - 20_000.0, "reason": "met", "hold_until": now + 86_400.0}
        });
        let ca = close_asks(&[non_owner_prop.clone(), legacy_prop.clone(), claude_prop.clone()], &dir, &b);
        let ca_ids: Vec<&str> = ca.iter().map(|a| a.id.as_str()).collect();
        assert_eq!(ca_ids, ["task/9320", "task/9321", "task/9322"], "non-owner and legacy close_proposals must enter close_asks: {ca_ids:?}");
        let gem_worker = SeatRoom {
            name: "peer-gem".into(), project: Some("project-a".into()),
            room: Some(2), running: Some(0), parked: None, cap: Some(2),
            live: Some(true), family: Some("gemini".into()), no_offers: false, posture: crate::board::LoadPosture::open(),
        };
        let m_prop = match_pairs_with_looks_and_tries(&[gem_worker, other_fam.clone()], Some(&[]), Some(&[]), std::slice::from_ref(&claude_prop), &sl, &clear, 2, now, &e, &e, &BTreeMap::new(), None, &b, &Default::default(), None);
        assert_eq!(m_prop.look_pairs.len(), 1, "claude proposal must route to cross-family FirstRank seat when no non-claude expert exists: {:?}", m_prop.look_pairs);
        assert_eq!((m_prop.look_pairs[0].seat.as_str(), m_prop.look_pairs[0].id.as_str()), ("peer-gem", "task/9322"));
        let cp = claude_prop.clone();
        tk.reads.rows = Some(Arc::new(move |sel| Ok(sel(&|k| [cp.clone()].into_iter().filter(|r| r.as_object().is_some_and(k)).collect()))));
        tk.kept.look_tries.clear();
        tk.kept.last_sent = None;
        told.lock().unwrap().clear();
        assert_eq!(tk.poll(&sl, now), Some(true));
        assert!(told.lock().unwrap().iter().any(|(to, r)| to == "lead-a" && r.contains("task/9322") && r.contains("Looks now yours") && r.contains("fab task comment ID 'SEEN: I ran ")), "0-try proposal standing >= look_repeat_s with nobody eligible must escalate to lead: {:?}", told.lock().unwrap());
        std::fs::create_dir_all(dir.join(".state")).unwrap();
        std::fs::write(dir.join(".state/planlead.json"), "{cut").unwrap();
        let mut bad = Tick::new(&dir, Reads { tell: Some(Arc::new(|_, _, _| panic!("no send"))), ..Reads::default() });
        bad.first_tick_s = 0.0;
        bad.pair_empty_s = 0.0;
        assert!(read_state(&dir).is_err() && bad.poll(&sl, now) == Some(false) && std::fs::read_to_string(dir.join(".state/planlead.json")).unwrap() == "{cut");
        let _ = std::fs::remove_dir_all(&dir);
    }
