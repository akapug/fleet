    use super::*;
    use crate::release_follow_outputs::OutputsSettings;
    use std::sync::atomic::{AtomicU64, Ordering};

    static N: AtomicU64 = AtomicU64::new(0);
    const OLD: &str = "a5b2282dc9b43d55e33c5414a68383cec52fb483";
    const LIVE: &str = "bb5c95f30510b3544f290fd310cca6af4a9ce7c4";
    const MISSING: &str = "1111111111111111111111111111111111111111";
    const TIP: &str = "3c2e5d5fb1d7dbf0ceec1008f901187da4bde7aa";
    const NEXT: &str = "14ed566588aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
    const SKILL: &str = "contrib/cultures/arc/skills/best-practices/SKILL.md";

    struct HoldHost {
        main: &'static str,
        /// origin/main's tip; None reads as the candidate itself.
        tip: Option<&'static str>,
    }

    impl Host for HoldHost {
        fn run(&mut self, argv: &[String], _cwd: &Path) -> (i32, String) {
            let has = |w: &str| argv.iter().any(|a| a == w);
            if has("fetch") {
                return (0, String::new());
            }
            if has("merge-base") && has("--is-ancestor") { return (0, String::new()); }
            if has("rev-parse") {
                return (0, format!("{}\n", self.tip.unwrap_or(self.main)));
            }
            if has("rev-list") && has("--topo-order") { return (0, self.tip.unwrap_or(self.main).into()); }
            if has("rev-list") && has("--reverse") {
                return (0, format!("{NEXT}\n{}\n", self.tip.unwrap_or(self.main)));
            }
            if has("rev-list") && has("--first-parent") {
                return (0, format!("{}\n", self.main));
            }
            if has("rev-list") {
                return (0, if argv.iter().any(|a| a.ends_with(&format!("..{}", self.tip.unwrap_or("")))) { "18\n" } else { "0\n" }.to_owned());
            }
            if has("log") {
                return (0, if has(NEXT) { "5600\n" } else { "1000\n" }.to_owned());
            }
            if has("hook-certify") {
                let deny = argv.last().is_some_and(|e| e.contains("hook-probe-x"));
                return (0, if deny { "{\"hookSpecificOutput\":{\"permissionDecision\":\"deny\"}}".to_owned() } else { String::new() });
            }
            (1, format!("unexpected {argv:?}"))
        }
        fn sleep(&mut self, _secs: u64) {}
        front_process!(none);
    }

    fn test_dir() -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "release-follower-reconcile-{}-{}",
            std::process::id(),
            N.fetch_add(1, Ordering::Relaxed)
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("create test dir");
        dir
    }

    /// A release whose commands are fit for seats: an executable client, its sidecar, and the three entry points.
    fn ready_release(rel: &Path) {
        write_file(&rel.join(CLIENT_REL), "elf");
        std::fs::set_permissions(rel.join(CLIENT_REL), std::fs::Permissions::from_mode(0o755)).expect("chmod");
        write_file(&rel.join(CLIENT_SIDECAR), "{}");
        for fab in FAB_CLIENT_RELS {
            write_file(&rel.join(fab), "elf");
            std::fs::set_permissions(rel.join(fab), std::fs::Permissions::from_mode(0o755)).expect("chmod");
        }
        std::fs::create_dir_all(rel.join(ENTRY_POINTS_DIR)).expect("entry-points");
        for name in ["fleet", "lab", "fab"] {
            let _ = std::os::unix::fs::symlink("../bin/fleetc", rel.join(ENTRY_POINTS_DIR).join(name));
        }
    }

    #[test]
    fn a_hold_tick_never_reconciles_live_onto_a_release_unfit_for_seats() {
        let root = test_dir();
        let s = make_settings(&root, LIVE);
        ready_release(&s.estate_root.join("releases").join(OLD));
        ready_release(&s.estate_root.join("releases").join(LIVE));
        std::fs::set_permissions(s.estate_root.join("releases").join(LIVE).join(CLIENT_REL), std::fs::Permissions::from_mode(0o644)).expect("chmod");
        std::os::unix::fs::symlink(format!("releases/{OLD}"), s.estate_root.join(LIVE_LINK)).expect("live");
        let mut host = HoldHost { main: LIVE, tip: None };
        let said = run_tick(&s, &mut host, 6000).expect("a hold that says why live stayed");
        assert!(said.starts_with("hold:") && said.contains("live not reconciled") && said.contains("not an executable file"), "{said}");
        assert_eq!(std::fs::read_link(s.estate_root.join(LIVE_LINK)).expect("live"), PathBuf::from(format!("releases/{OLD}")));
        let _ = std::fs::remove_dir_all(&root);
    }

    fn write_file(path: &Path, body: &str) {
        std::fs::create_dir_all(path.parent().expect("parent")).expect("mkdir parent");
        std::fs::write(path, body).expect("write file");
    }

    struct ProofUnits(Vec<Vec<String>>);
    impl Host for ProofUnits {
        front_process!(none);
        fn sleep(&mut self, _: u64) {}
        fn run(&mut self, argv: &[String], _: &Path) -> (i32, String) {
            if argv[0] != "systemd-run" { return (3, "inactive".to_owned()); }
            self.0.push(argv.to_vec());
            (0, String::new())
        }
    }

    fn proof_estate(tag: &str) -> (PathBuf, ReleaseFollowerSettings, [String; 3]) {
        let root = std::env::temp_dir().join(format!("release-proof-{tag}-{}", std::process::id()));
        let mut s = make_settings(&root, &"a".repeat(40));
        (s.enabled, s.release_proof_per_day) = (true, 2);
        (root, s, ["a", "b", "c"].map(|x| x.repeat(40)))
    }

    fn proof_row(root: &Path, release: &str, at: u64, end: &str) {
        use std::io::Write;
        let row = serde_json::json!({"release": release, "at": at, "exit": i32::from(end != "pass"), "job": "job_1", "end": end});
        let mut f = std::fs::OpenOptions::new().create(true).append(true).open(root.join(crate::release_follow_proof::RECORD)).unwrap();
        writeln!(f, "{row}").unwrap();
    }

    fn proof_row_steps(root: &Path, release: &str, at: u64, steps: &[&str]) {
        use std::io::Write;
        let row = serde_json::json!({"release": release, "at": at, "exit": 1, "job": "job_1", "end": "red", "steps": steps});
        let mut f = std::fs::OpenOptions::new().create(true).append(true).open(root.join(crate::release_follow_proof::RECORD)).unwrap();
        writeln!(f, "{row}").unwrap();
    }

    /// One staging proof per promoted release and at most the day's number: 41 publish builds in a day came from proving
    /// every landed commit. A release the limit passes over is said once.
    #[test]
    fn a_release_is_proven_once_and_only_so_many_start_a_day() {
        use crate::release_follow_proof::{converge, Of, ReleaseProof, RECORD};
        let (root, s, [a, b, c]) = proof_estate("limit");
        let (mut host, mut state) = (ProofUnits(Vec::new()), ReleaseProof::default());
        let mut step = |live: &str, now: u64| converge(&s, &mut host, &mut state, &root, Of::Live(live), now, &mut |_| Ok(()));
        assert!(step(&a, 1_000).0.contains("started"));
        proof_row(&root, &a, 1_500, "pass");
        assert_eq!(step(&a, 2_000), (String::new(), None), "one run a release");
        assert!(step(&b, 3_000).0.contains("started"));
        proof_row(&root, &b, 3_500, "pass");
        assert!(step(&c, 4_000).0.contains("release_proof_per_day 2"), "the day's two are spent");
        assert_eq!(step(&c, 5_000), (String::new(), None), "passed over is said once");
        assert_eq!(std::fs::read_to_string(root.join(RECORD)).unwrap().matches("passed_over").count(), 1);
        assert!(step(&c, 1_000 + 86_400).0.contains("started"));
        assert_eq!(host.0.len(), 3);
        assert!(host.0[2].iter().any(|w| w.contains("launch.sh live")) && host.0[2].iter().any(|w| w.ends_with(&c)), "{:?}", host.0[2]);
        std::fs::remove_dir_all(root).unwrap();
    }

    /// A run of releases the day's limit passes over pages once, on its second: the line names the last release proven
    /// and how many releases ago, and the last run beside it when that run was not a pass. The first and third of the
    /// run stay silent.
    #[test]
    fn the_second_release_passed_over_in_a_row_is_paged_once() {
        use crate::release_follow_proof::{converge, Of, ReleaseProof};
        let (root, s, [a, b, c]) = proof_estate("run");
        let (d, e) = ("d".repeat(40), "e".repeat(40));
        let (mut host, mut state) = (ProofUnits(Vec::new()), ReleaseProof::default());
        let mut step = |live: &str, now: u64| converge(&s, &mut host, &mut state, &root, Of::Live(live), now, &mut |_| Ok(()));
        step(&a, 1_000);
        proof_row(&root, &a, 1_500, "pass");
        assert!(step(&b, 2_000).0.contains("started"), "the day's second start");
        proof_row(&root, &b, 2_500, "pass");
        assert_eq!(step(&c, 3_000).1, None, "the first pass-over of a run is silent");
        let page = step(&d, 4_000).1.expect("the second pass-over of a run pages");
        assert_eq!(page.0, d);
        assert!(page.1.contains(&format!("last proven release {}, 2 releases ago", short(&b))), "{page:?}");
        assert!(!page.1.contains("last run"), "the last run is the pass itself: {page:?}");
        assert_eq!(step(&e, 5_000).1, None, "the third pass-over of a run stays silent");
        std::fs::remove_dir_all(root).unwrap();

        // The last run was red, not a pass: the page names the last PROVEN release and the red run beside it.
        let (root, s, [a, b, c]) = proof_estate("run-red");
        let (d, e) = ("d".repeat(40), "e".repeat(40));
        let (mut host, mut state) = (ProofUnits(Vec::new()), ReleaseProof::default());
        let mut step = |live: &str, now: u64| converge(&s, &mut host, &mut state, &root, Of::Live(live), now, &mut |_| Ok(()));
        step(&a, 1_000);
        proof_row(&root, &a, 1_500, "pass");
        assert!(step(&b, 2_000).0.contains("started"));
        proof_row(&root, &b, 2_500, "red");
        assert!(step(&c, 3_000).1.is_some(), "b's red is paged on its own");
        assert_eq!(step(&d, 4_000).1, None, "the first pass-over of a run is silent");
        let page = step(&e, 5_000).1.expect("the second pass-over of a run pages");
        assert!(page.1.contains(&format!("last proven release {}, 3 releases ago", short(&a))), "{page:?}");
        assert!(page.1.contains(&format!("last run {} was red", short(&b))), "{page:?}");
        std::fs::remove_dir_all(root).unwrap();

        // No pass row at all: the page says so instead of naming a sha that does not exist.
        let (root, s, [a, b, c]) = proof_estate("run-none");
        let (d, e, f) = ("d".repeat(40), "e".repeat(40), "f".repeat(40));
        let (mut host, mut state) = (ProofUnits(Vec::new()), ReleaseProof::default());
        let mut step = |live: &str, now: u64| converge(&s, &mut host, &mut state, &root, Of::Live(live), now, &mut |_| Ok(()));
        step(&a, 1_000);
        proof_row(&root, &a, 1_500, "red");
        assert!(step(&b, 2_000).1.is_some(), "a's red is paged on its own");
        assert!(step(&c, 3_000).0.contains("started"), "the day's second start");
        proof_row(&root, &c, 3_500, "none");
        assert!(step(&d, 4_000).1.is_some(), "c's no-result is paged on its own");
        assert_eq!(step(&e, 5_000).1, None, "the first pass-over of a run is silent");
        let page = step(&f, 6_000).1.expect("the second pass-over of a run pages");
        assert!(page.1.contains("no release proven yet"), "{page:?}");
        assert!(page.1.contains(&format!("last run {} was none", short(&c))), "{page:?}");
        std::fs::remove_dir_all(root).unwrap();
    }

    /// A red that comes after the next switch is still its release's red.
    #[test]
    fn a_release_proof_red_after_the_next_switch_is_paged() {
        use crate::release_follow_proof::{converge, Of, ReleaseProof, RECORD};
        let (root, s, [a, b, _]) = proof_estate("late");
        let (mut host, mut state) = (ProofUnits(Vec::new()), ReleaseProof::default());
        let mut step = |live: &str, now: u64| converge(&s, &mut host, &mut state, &root, Of::Live(live), now, &mut |_| Ok(()));
        step(&a, 1_000);
        proof_row(&root, &a, 1_500, "red");
        std::fs::write(root.join(RECORD).with_extension("log"), "FAIL reach\nWHOSE a.rs: ada, 0123abc a change\n").unwrap();
        let page = step(&b, 2_000).1.expect("the red of a, with b live");
        assert!(page.0 == a && page.1.contains("went red") && page.1.contains("job_1"), "{page:?}");
        assert!(page.1.ends_with("; whose: a.rs: ada, 0123abc a change"), "{page:?}");
        assert!(step(&b, 3_000).0.contains("started"));
        std::fs::remove_dir_all(root).unwrap();
    }

    /// A unit that died (12 h limit, reboot, stop) leaves no row: one retry, then one page that blames no release.
    #[test]
    fn a_release_proof_with_no_row_is_retried_once_then_paged() {
        use crate::release_follow_proof::{converge, Of, ReleaseProof};
        let (root, s, [a, ..]) = proof_estate("lost");
        let (mut host, mut state) = (ProofUnits(Vec::new()), ReleaseProof::default());
        let mut step = |live: &str, now: u64| converge(&s, &mut host, &mut state, &root, Of::Live(live), now, &mut |_| Ok(()));
        step(&a, 1_000);
        assert!(step(&a, 2_000).0.contains("once more"));
        let page = step(&a, 3_000).1.expect("no result, after the retry");
        assert!(page.1.contains("no result") && !page.1.contains("went red"), "{page:?}");
        assert_eq!(step(&a, 4_000), (String::new(), None));
        assert_eq!(host.0.len(), 2);
        std::fs::remove_dir_all(root).unwrap();
    }

    /// The board reads "somebody was paged" from this row alone: it is written when the page arrives, never before.
    #[test]
    fn a_release_proof_page_that_arrives_is_recorded() {
        use crate::release_follow_proof::RECORD;
        struct Pager(Result<(), String>);
        impl Host for Pager {
            front_process!(none);
            fn sleep(&mut self, _: u64) {}
            fn run(&mut self, _: &[String], _: &Path) -> (i32, String) { (0, String::new()) }
            fn page_lag(&mut self, _: &str, _: &str, _: &str) -> Result<(), String> { self.0.clone() }
        }
        let (root, mut s, [a, ..]) = proof_estate("paged");
        s.page_seat = "lead".into();
        let mut state = FollowState::default();
        owe_page(&mut state, format!("release-proof:{a}"), "red".into(), 1);
        deliver_owed(&s, &mut Pager(Err("nobody".into())), &mut state);
        assert!(!s.estate_root.join(RECORD).exists(), "a page nobody got is no page");
        deliver_owed(&s, &mut Pager(Ok(())), &mut state);
        let row: serde_json::Value = serde_json::from_str(std::fs::read_to_string(s.estate_root.join(RECORD)).unwrap().trim()).unwrap();
        assert_eq!((row["release"].as_str(), row["end"].as_str()), (Some(a.as_str()), Some("paged")));
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn the_same_failing_steps_of_red_proofs_page_once_not_once_a_version() {
        use crate::release_follow_proof::{converge, Of, ReleaseProof};
        let (root, mut s, [a, b, c]) = proof_estate("dedup");
        s.release_proof_per_day = 100;
        let (d, e) = ("d".repeat(40), "e".repeat(40));
        let (mut host, mut state) = (ProofUnits(Vec::new()), ReleaseProof::default());
        let mut step = |live: &str, now: u64| converge(&s, &mut host, &mut state, &root, Of::Live(live), now, &mut |_| Ok(()));
        // red A: pages, and carries its steps as the last page's baseline.
        step(&a, 1_000);
        proof_row_steps(&root, &a, 1_500, &["reach"]);
        assert!(step(&a, 2_000).1.is_some(), "the first red pages");
        // red A again: the same steps as the last page, no pass between — pages nobody.
        step(&b, 3_000);
        proof_row_steps(&root, &b, 3_500, &["reach"]);
        assert_eq!(step(&b, 4_000).1, None, "the same steps page nobody");
        // red A+B: a new failing step pages, naming only the new step first.
        step(&c, 5_000);
        proof_row_steps(&root, &c, 5_500, &["reach", "seat-a enrols"]);
        let page = step(&c, 6_000).1.expect("a new failing step pages");
        assert!(page.1.contains("new failing step(s): seat-a enrols"), "{page:?}");
        // a pass between ends the comparison: the baseline is cleared.
        step(&d, 7_000);
        proof_row(&root, &d, 7_500, "pass");
        assert_eq!(step(&d, 8_000).1, None, "a pass pages nobody");
        // red A after the pass: the baseline was cleared, so it pages as today.
        step(&e, 9_000);
        proof_row_steps(&root, &e, 9_500, &["reach"]);
        assert!(step(&e, 10_000).1.is_some(), "a pass between resets the baseline");
        std::fs::remove_dir_all(root).unwrap();

        // An old row without the list counts as unknown: its red pages as today, never as the same cause.
        let (root, mut s, [a, b, _]) = proof_estate("dedup-old");
        s.release_proof_per_day = 100;
        let (mut host, mut state) = (ProofUnits(Vec::new()), ReleaseProof::default());
        let mut step = |live: &str, now: u64| converge(&s, &mut host, &mut state, &root, Of::Live(live), now, &mut |_| Ok(()));
        step(&a, 1_000);
        proof_row_steps(&root, &a, 1_500, &["reach"]); // a red that carried its steps pages
        assert!(step(&a, 2_000).1.is_some());
        step(&b, 3_000);
        proof_row(&root, &b, 3_500, "red"); // an old row: no steps list
        assert!(step(&b, 4_000).1.is_some(), "an old row without the list pages as unknown");
        std::fs::remove_dir_all(root).unwrap();
    }

    /// A lost run with the day's starts spent is paged at once, never left to block the next release in silence.
    #[test]
    fn a_release_proof_lost_with_the_day_spent_is_paged_at_once() {
        use crate::release_follow_proof::{converge, Of, ReleaseProof};
        let (root, s, [a, b, c]) = proof_estate("spent");
        let (mut host, mut state) = (ProofUnits(Vec::new()), ReleaseProof::default());
        let mut step = |live: &str, now: u64| converge(&s, &mut host, &mut state, &root, Of::Live(live), now, &mut |_| Ok(()));
        step(&a, 1_000);
        proof_row(&root, &a, 1_500, "pass");
        assert!(step(&b, 2_000).0.contains("started"));
        let page = step(&c, 3_000).1.expect("b left no row and no start is left for a retry");
        assert!(page.0 == b && page.1.contains("no result"), "{page:?}");
        assert!(step(&c, 4_000).0.contains("passed over"));
        assert_eq!(host.0.len(), 2);
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn a_release_proof_row_blames_the_release_only_on_its_own_verdict() {
        use crate::release_follow_proof::{start_argv, RECORD};
        let (root, s, [a, ..]) = proof_estate("row");
        let record = root.join(RECORD);
        let argv = start_argv(&s, &a, &record);
        let sh = &argv[argv.iter().position(|w| w == "--").unwrap() + 1..];
        for (body, end) in [
            ("echo 'fab: job job_0123456789abcdef01234567 ACCEPTED'; echo 'proof: release red'; exit 1", "red"),
            ("echo 'proof: release passed'", "pass"),
            ("echo 'proof: release passed'; exit 1", "none"),
            ("echo 'launch: refused'; exit 2", "none"),
        ] {
            write_file(&s.repo.join("go/staging/launch.sh"), body);
            std::process::Command::new(&sh[0]).args(&sh[1..]).current_dir(&s.repo).output().unwrap();
            let rows = std::fs::read_to_string(&record).unwrap();
            let row: serde_json::Value = serde_json::from_str(rows.lines().last().unwrap()).unwrap();
            assert_eq!(row["end"], end, "{body}: {row}");
            assert_eq!(row["job"] == "job_0123456789abcdef01234567", end == "red", "{row}");
        }
        write_file(&s.repo.join("go/staging/launch.sh"),
            "echo '  FAIL zeta-step b as admin    rc=2      22ms step \"x\"'\n\
             echo '  FAIL alpha-step a as admin    rc=2      46ms step \"y\"'\n\
             echo '  FAIL alpha-step a as admin    rc=2      47ms step \"y again\"'\n\
             echo 'proof: release red'; exit 1");
        std::process::Command::new(&sh[0]).args(&sh[1..]).current_dir(&s.repo).output().unwrap();
        let rows = std::fs::read_to_string(&record).unwrap();
        let row: serde_json::Value = serde_json::from_str(rows.lines().last().unwrap()).unwrap();
        assert_eq!(row["end"], "red", "{row}");
        assert_eq!(row["steps"], serde_json::json!(["alpha-step a as admin", "zeta-step b as admin"]), "{row}");
        // A FAIL line whose error text carries a backslash, a quote or a tab (the timers sweep's why) still writes a
        // row that parses: the row must stay readable, or a red pages as "no result" instead.
        write_file(&s.repo.join("go/staging/launch.sh"),
            "printf '  FAIL timers load error: \"C:\\\\\\\\Program\" tab\\there rc=1      5ms\n'\n\
             echo 'proof: release red'; exit 1");
        std::process::Command::new(&sh[0]).args(&sh[1..]).current_dir(&s.repo).output().unwrap();
        let rows = std::fs::read_to_string(&record).unwrap();
        let row: serde_json::Value = serde_json::from_str(rows.lines().last().unwrap()).unwrap();
        assert_eq!(row["end"], "red", "{row}");
        assert!(row["steps"].is_array() && !row["steps"].as_array().unwrap().is_empty(), "{row}");
        std::fs::remove_dir_all(root).unwrap();
    }

    fn make_settings(root: &Path, front_sha: &str) -> ReleaseFollowerSettings {
        let estate = root.join("estate/current");
        let units = root.join("units");
        let hub = root.join("skills-hub");
        let scratch = root.join("scratch");
        let repo = root.join("repo");
        for dir in [&estate, &units, &hub, &scratch, &repo] {
            std::fs::create_dir_all(dir).expect("mkdir");
        }
        write_file(
            &units.join("fleet-fleetd-current.service.d/30-front.conf"),
            &format!(
                "[Service]\nExecStart=\nExecStart=/usr/bin/env -u FLEET_RULES_DIR {}/releases/{front_sha}/bin/fleetd\n",
                estate.display()
            ),
        );
        ReleaseFollowerSettings {
            enabled: true,
            estate_root: estate,
            repo,
            front_unit: "fleet-fleetd-current.service".to_owned(),
            channel: CHANNEL_DEFAULT.to_owned(),
            unit_dir: units,
            route_unit_global: None,
            scratch,
            min_behind: 1,
            quiet_s: 1100,
            min_interval_s: 1800,
            flip_at_behind: 50,
            quiet_start: String::new(),
            quiet_end: String::new(),
            canary_s: 300,
            land_settings: root.join("land/fleet.json"),
            breakglass_ttl_s: 7200,
            client_root: root.join("clients"),
            hub_bin_dir: root.join("bin"),
            hub_bin_names: vec!["fleet".to_owned(), "lab".to_owned(), "fab".to_owned()],
            hook_sock: root.join("front.sock"),
            front_state_root: root.join("front-state"),
            watch: WatchSettings::off(),
            prebuild_during_watch: true,
            listed_reach_s: 1200,
            stop_reds: 5,
            stop_new_reds: 1,
            stop_reds_heads: 40,
            build_min_cores: BUILD_MIN_CORES_DEFAULT,
            build_strict: BUILD_STRICT_DEFAULT.to_owned(),
            build_priority: BUILD_PRIORITY_DEFAULT.to_owned(),
            build_avoid_hosts: String::new(),
            build_min_core_speed: BUILD_MIN_CORE_SPEED_DEFAULT,
            lag: LagPage::default(),
            hook_homes: None,
            page_seat: String::new(),
            project_room: String::new(),
            cost_cleanroom: false,
            hold_rehearsal_s: 0,
            outputs: OutputsSettings::off(),
            ready_every_s: 0,
            release_proof_per_day: 0,
            fab_home: None,
        }
    }

    /// The bound is the setting's, and a pass past it is killed while its parent still holds the lock it lent.
    #[test]
    fn the_seat_config_pass_is_killed_past_the_render_setting() {
        let root = test_dir();
        let (global, rel) = (root.join("_global"), root.join("release"));
        let lock = InheritedLock::try_exclusive(&root.join("follow.lock")).expect("lock");
        std::fs::create_dir_all(rel.join("bin")).expect("mkdir");
        // Written so that a sibling test's fork never holds the script open for writing when it is run.
        fleetd_infra::fs::replace_unsynced(&rel.join("bin/fleetd"), b"#!/bin/sh\necho half\nexec sleep 60\n", fleetd_infra::fs::ReplaceOptions { mode: 0o755 }).expect("script");
        struct Bounded<'a> { real: RealHost<'a>, asked: Vec<u64> }
        impl Host for Bounded<'_> {
            fn run(&mut self, argv: &[String], cwd: &Path) -> (i32, String) { self.real.run(argv, cwd) }
            fn run_fenced_within(&mut self, argv: &[String], cwd: &Path, lock: &InheritedLock, limit_s: u64) -> (i32, String) {
                self.asked.push(limit_s);
                self.real.run_fenced_within(argv, cwd, lock, limit_s.min(1))
            }
            fn sleep(&mut self, _secs: u64) {}
            front_process!(none);
        }
        let mut host = Bounded { real: RealHost { timeout_s: 600, lag_page: &|_, _, _| Ok(()) }, asked: Vec::new() };
        let said = converge_homes(&mut host, &lock, &rel, &global, CHANNEL_DEFAULT);
        assert!(said.starts_with("; seat config NOT converged: ") && said.contains("killed past its 1 s bound; said: half"), "{said}");
        assert_eq!(host.asked, vec![450], "the shipped render timeout");
        let _ = std::fs::remove_dir_all(&root);
    }

    /// The units door is bounded by the same render setting and names a killed or empty pass in the flip's line.
    #[test]
    fn the_units_pass_is_killed_past_the_render_setting() {
        let root = test_dir();
        let (global, rel) = (root.join("_global"), root.join("release"));
        let lock = InheritedLock::try_exclusive(&root.join("follow.lock")).expect("lock");
        std::fs::create_dir_all(rel.join("bin")).expect("mkdir");
        // Written so that a sibling test's fork never holds the script open for writing when it is run.
        fleetd_infra::fs::replace_unsynced(&rel.join("bin/fleetd"), b"#!/bin/sh\necho half\nexec sleep 60\n", fleetd_infra::fs::ReplaceOptions { mode: 0o755 }).expect("script");
        struct Bounded<'a> { real: RealHost<'a>, asked: Vec<u64> }
        impl Host for Bounded<'_> {
            fn run(&mut self, argv: &[String], cwd: &Path) -> (i32, String) { self.real.run(argv, cwd) }
            fn run_fenced_within(&mut self, argv: &[String], cwd: &Path, lock: &InheritedLock, limit_s: u64) -> (i32, String) {
                self.asked.push(limit_s);
                self.real.run_fenced_within(argv, cwd, lock, limit_s.min(1))
            }
            fn sleep(&mut self, _secs: u64) {}
            front_process!(none);
        }
        let mut host = Bounded { real: RealHost { timeout_s: 600, lag_page: &|_, _, _| Ok(()) }, asked: Vec::new() };
        let why = converge_units(&mut host, &lock, &rel, &global, CHANNEL_DEFAULT).expect_err("a killed child is a failure the flip line names");
        assert!(why.contains("killed past its 1 s bound; said: half"), "{why}");
        assert_eq!(host.asked, vec![450], "the shipped render timeout");
        let _ = std::fs::remove_dir_all(&root);
    }

    /// A rollback's put-back release can predate `flip-units` — every release before this one answers a usage
    /// error — so the child fails and the flip renders the units in this process instead: they name the release
    /// put back, the flip line still says the child failed and why, and the flip stands.
    #[test]
    fn a_put_back_release_without_the_verb_still_renders_the_units() {
        let root = test_dir();
        let mut s = make_settings(&root, LIVE);
        s.hook_homes = Some(root.join("_global"));
        // The release the rollback puts back: its binary knows `tick release follow` but not `flip-units`.
        let rel = s.estate_root.join("releases").join(OLD);
        std::fs::create_dir_all(&rel).expect("mkdir");
        let lock = InheritedLock::try_exclusive(&root.join("follow.lock")).expect("lock");
        struct PutBack;
        impl Host for PutBack {
            fn run(&mut self, _argv: &[String], _cwd: &Path) -> (i32, String) { (0, String::new()) }
            fn run_fenced(&mut self, _argv: &[String], _cwd: &Path, _lock: &InheritedLock) -> (i32, String) { (0, String::new()) }
            fn run_fenced_within(&mut self, argv: &[String], _cwd: &Path, _lock: &InheritedLock, _limit_s: u64) -> (i32, String) {
                if argv.iter().any(|a| a == "flip-units") {
                    (2, "usage: fleetd tick release follow flip-units --channel current --state-root DIR".to_owned())
                } else {
                    (0, String::new())
                }
            }
            fn sleep(&mut self, _secs: u64) {}
            front_process!(none);
        }
        let mut host = PutBack;
        let mut state = FollowState::default();
        let activation = Activation {
            from: LIVE.to_owned(), to: OLD.to_owned(), at: 1,
            prior_drop_in: Vec::new(), prior_drop_in_mode: 0o644, prior_image: String::new(),
            before: FrontIdentity { pid: 0, start_ticks: 0, boot_id: String::new(), restarts: 0 },
            reverts_breached_release: true, watch: None, row: None, phase: ActivationPhase::Prepared,
        };
        let said = complete_green(&s, &mut host, &lock, &mut state, &activation, &rel, &s.estate_root, 1, &TickClock::new(1)).expect("the flip stands");
        assert!(said.contains("units child render failed") && said.contains("exit 2"), "{said}");
        let unit = std::fs::read_to_string(s.unit_dir.join(format!("{}.service", unit_base(&s.channel)))).expect("the follower's unit");
        assert!(unit.contains(&format!("{}/bin/fleetd", rel.display())), "the units name the put-back release: {unit}");
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn hold_tick_reconciles_stale_live_symlink_after_hand_mint() {
        let root = test_dir();
        let s = make_settings(&root, LIVE);
        write_file(&s.estate_root.join("releases").join(OLD).join(SKILL), "old skill");
        write_file(&s.estate_root.join("releases").join(LIVE).join(SKILL), "hand-mint skill");
        ready_release(&s.estate_root.join("releases").join(LIVE));
        std::os::unix::fs::symlink(format!("releases/{OLD}"), s.estate_root.join(LIVE_LINK))
            .expect("seed stale live symlink");
        std::os::unix::fs::symlink(
            s.estate_root.join(LIVE_LINK).join("contrib/cultures/arc/skills/best-practices"),
            root.join("skills-hub/best-practices"),
        )
        .expect("seed hub link");

        let mut host = HoldHost { main: LIVE, tip: None };
        let said = run_tick(&s, &mut host, 6000).expect("hold tick");
        assert!(said.starts_with("hold:"), "{said}");
        assert_eq!(
            std::fs::read_link(s.estate_root.join(LIVE_LINK)).expect("live symlink"),
            PathBuf::from(format!("releases/{LIVE}")),
            "hold tick must reconcile drifted <estate>/live to match 30-front.conf"
        );
        assert_eq!(
            std::fs::read_to_string(root.join("skills-hub/best-practices/SKILL.md")).expect("hub skill"),
            "hand-mint skill"
        );
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn hold_tick_keeps_existing_live_symlink_when_target_release_dir_is_absent() {
        let root = test_dir();
        let s = make_settings(&root, MISSING);
        write_file(&s.estate_root.join("releases").join(OLD).join(SKILL), "old skill");
        std::os::unix::fs::symlink(format!("releases/{OLD}"), s.estate_root.join(LIVE_LINK))
            .expect("seed existing live symlink");

        let mut host = HoldHost { main: MISSING, tip: None };
        let said = run_tick(&s, &mut host, 6000).expect("hold tick");
        assert!(said.starts_with("hold:"), "{said}");
        assert_eq!(
            std::fs::read_link(s.estate_root.join(LIVE_LINK)).expect("live symlink"),
            PathBuf::from(format!("releases/{OLD}")),
            "must not replace working <estate>/live with a dangling link when target release dir is absent"
        );
        let _ = std::fs::remove_dir_all(&root);
    }
    #[test]
    fn a_quiet_window_hold_names_main_tip_and_when_the_next_commit_settles() {
        let root = test_dir();
        let s = make_settings(&root, LIVE);
        ready_release(&s.estate_root.join("releases").join(LIVE));
        let mut host = HoldHost { main: LIVE, tip: Some(TIP) };
        let said = run_tick(&s, &mut host, 6000).expect("hold tick");
        assert!(said.starts_with("hold: live bb5c95f30510 is the candidate (release bb5c95f30510 behind 0)"), "{said}");
        assert!(said.contains("main tip 3c2e5d5fb1d7 is 18 ahead of the candidate"), "{said}");
        assert!(said.contains("release.follow.quiet_s 1100") && said.contains("the next, 14ed566588aa, settles in 700 s"), "{said}");
        assert!(!said.contains("is main"), "{said}");
        let _ = std::fs::remove_dir_all(&root);
    }


    const P0: &str = "4e0c03e00e8e4f16c3e956109884a5fd2de98b61";
    const SETTLED: &str = "e5f6872e42d50acbb88ac19582e07c5aecdc5465";
    const NOW: u64 = 1_796_989_251;

    fn flipped_recently() -> FollowState {
        FollowState { last_flip_at: Some(NOW - 1527), ..FollowState::default() }
    }

    fn bare_settings() -> ReleaseFollowerSettings { make_settings(&std::env::temp_dir().join(format!("release-follower-decide-{}", std::process::id())), LIVE) }

    #[test]
    fn a_break_glass_intent_flips_inside_both_waits() {
        let s = bare_settings();
        let urgent = Urgency::BreakGlass { actor: "meta".to_owned() };
        match decide(LIVE, P0, 1, 0, NOW, &flipped_recently(), &s, Some(&urgent)) {
            Decision::Follow { sha, why } => { assert_eq!(sha, P0); assert!(why.starts_with("break glass by meta"), "{why}"); }
            held => panic!("break glass must not wait, got {held:?}"),
        }
        // A tried commit is never deployed twice, a cure or not.
        let tried = FollowState { tried: [P0.to_owned()].into(), ..flipped_recently() };
        assert!(matches!(decide(LIVE, P0, 91, 60, NOW, &tried, &s, Some(&urgent)), Decision::Hold(_)));
    }

    #[test]
    fn an_ordinary_range_still_holds_on_the_interval_and_the_quiet() {
        let s = bare_settings();
        match decide(LIVE, P0, 12, 5000, NOW, &flipped_recently(), &s, None) {
            Decision::Hold(why) => assert!(why.contains("under min_interval_s 1800") && why.contains("flip_at_behind 50"), "{why}"),
            f => panic!("an ordinary range waits on the clock, got {f:?}"),
        }
        assert!(matches!(decide(LIVE, P0, 12, 60, NOW, &FollowState::default(), &s, None), Decision::Hold(w) if w.contains("quiet_s")));
        assert!(matches!(decide(LIVE, P0, 12, 5000, NOW, &FollowState::default(), &s, None), Decision::Follow { .. }));
        // A head that is built waits for no quiet, and still for the interval; another head is as young as it was.
        let built = |sha: &str, last_flip_at| FollowState { prebuild: Some(Prebuild { sha: sha.to_owned(), job: None, at: NOW, watched: LIVE.to_owned() }), last_flip_at, ..FollowState::default() };
        assert!(matches!(decide(LIVE, P0, 12, 60, NOW, &built(P0, None), &s, None), Decision::Follow { sha, .. } if sha == P0));
        assert!(matches!(decide(LIVE, P0, 12, 60, NOW, &built(P0, Some(NOW - 1527)), &s, None), Decision::Hold(w) if w.contains("min_interval_s")));
        assert!(matches!(decide(LIVE, P0, 12, 60, NOW, &built(SETTLED, None), &s, None), Decision::Hold(w) if w.contains("quiet_s")));
    }

    #[test]
    fn the_backlog_trigger_flips_at_flip_at_behind_and_keeps_the_quiet() {
        let s = bare_settings();
        assert!(matches!(decide(LIVE, P0, 50, 5000, NOW, &flipped_recently(), &s, None), Decision::Follow { why, .. } if why.contains("flip_at_behind 50")));
        assert!(matches!(decide(LIVE, P0, 49, 5000, NOW, &flipped_recently(), &s, None), Decision::Hold(_)));
        assert!(matches!(decide(LIVE, P0, 500, 60, NOW, &flipped_recently(), &s, None), Decision::Hold(w) if w.contains("quiet_s")));
        let off = ReleaseFollowerSettings { flip_at_behind: 0, ..bare_settings() };
        assert!(matches!(decide(LIVE, P0, 500, 5000, NOW, &flipped_recently(), &off, None), Decision::Hold(_)));
    }

    /// The unix second of a host-local wall time (in the zone time.localtime reads, as choose() reads it), so the
    /// quiet-window tests place `now` inside and outside the window on whatever zone the host runs.
    fn now_at_wall(hh: u32, mm: u32) -> u64 {
        let zone = fleetd_infra::time::Zone::local();
        let local = 20000 * 86400 + i64::from(hh) * 3600 + i64::from(mm) * 60;
        u64::try_from(zone.wall_to_utc(local)).expect("a 2024 wall time")
    }

    fn quiet_windowed() -> ReleaseFollowerSettings {
        ReleaseFollowerSettings { quiet_start: "03:00".to_owned(), quiet_end: "04:40".to_owned(), ..bare_settings() }
    }

    /// The project lead's ask: a pair of quiet hours choose() respects and break glass passes, off by default.
    /// Well past quiet_s and with no flip before, only the window can hold the ordinary follow.
    #[test]
    fn an_ordinary_flip_holds_inside_the_quiet_window() {
        let s = quiet_windowed();
        let now = now_at_wall(3, 30);
        match decide(LIVE, P0, 12, 5000, now, &FollowState::default(), &s, None) {
            Decision::Hold(why) => assert!(why.contains("inside quiet window"), "{why}"),
            f => panic!("inside the window no ordinary flip starts, got {f:?}"),
        }
        // At the start edge the window is open, at the end edge it has closed.
        assert!(matches!(decide(LIVE, P0, 12, 5000, now_at_wall(3, 0), &FollowState::default(), &s, None), Decision::Hold(_)));
        assert!(matches!(decide(LIVE, P0, 12, 5000, now_at_wall(4, 40), &FollowState::default(), &s, None), Decision::Follow { .. }));
        // The backlog trigger is ordinary pacing, not a cure: the window holds it too.
        assert!(matches!(decide(LIVE, P0, 500, 5000, now, &flipped_recently(), &s, None), Decision::Hold(_)));
    }

    #[test]
    fn a_cure_passes_the_quiet_window() {
        let s = quiet_windowed();
        let now = now_at_wall(3, 30);
        let glass = Urgency::BreakGlass { actor: "meta".to_owned() };
        match decide(LIVE, P0, 12, 5000, now, &FollowState::default(), &s, Some(&glass)) {
            Decision::Follow { sha, .. } => assert_eq!(sha, P0),
            held => panic!("break glass passes the window as it passes the waits, got {held:?}"),
        }
    }

    #[test]
    fn the_quiet_window_is_off_unset_or_outside_it() {
        let now = now_at_wall(3, 30);
        // Unset (the default): the choice is unchanged.
        assert!(matches!(decide(LIVE, P0, 12, 5000, now, &FollowState::default(), &bare_settings(), None), Decision::Follow { .. }));
        // Set, but the clock is outside it.
        assert!(matches!(decide(LIVE, P0, 12, 5000, now_at_wall(5, 0), &FollowState::default(), &quiet_windowed(), None), Decision::Follow { .. }));
        // Equal ends are no window.
        let equal = ReleaseFollowerSettings { quiet_start: "03:00".to_owned(), quiet_end: "03:00".to_owned(), ..bare_settings() };
        assert!(matches!(decide(LIVE, P0, 12, 5000, now, &FollowState::default(), &equal, None), Decision::Follow { .. }));
        // An unparseable end is no window, never midnight.
        let bad = ReleaseFollowerSettings { quiet_start: "3am".to_owned(), quiet_end: "04:40".to_owned(), ..bare_settings() };
        assert!(matches!(decide(LIVE, P0, 12, 5000, now, &FollowState::default(), &bad, None), Decision::Follow { .. }));
    }

    #[test]
    fn the_quiet_window_wraps_overnight() {
        let s = ReleaseFollowerSettings { quiet_start: "23:00".to_owned(), quiet_end: "02:00".to_owned(), ..bare_settings() };
        assert!(matches!(decide(LIVE, P0, 12, 5000, now_at_wall(23, 30), &FollowState::default(), &s, None), Decision::Hold(_)));
        assert!(matches!(decide(LIVE, P0, 12, 5000, now_at_wall(1, 0), &FollowState::default(), &s, None), Decision::Hold(_)));
        assert!(matches!(decide(LIVE, P0, 12, 5000, now_at_wall(2, 30), &FollowState::default(), &s, None), Decision::Follow { .. }));
        assert!(matches!(decide(LIVE, P0, 12, 5000, now_at_wall(22, 59), &FollowState::default(), &s, None), Decision::Follow { .. }));
    }

    /// A tick's git, answered: tip TIP, the quiet pick SETTLED, main's first-parent line live..tip = [TIP, P0, SETTLED],
    /// each commit's time, and a worktree add that is refused (it names the sha the tick chose to follow).
    struct RangeHost { added: Vec<String> }

    impl Host for RangeHost {
        fn run(&mut self, argv: &[String], _cwd: &Path) -> (i32, String) {
            let has = |w: &str| argv.iter().any(|a| a == w);
            if has("fetch") { return (0, String::new()); }
            if has("merge-base") && has("--is-ancestor") { return (0, String::new()); }
            if has("rev-parse") { return (0, format!("{TIP}\n")); }
            if has("worktree") && has("add") { self.added.push(argv.last().cloned().unwrap_or_default()); return (1, "refused in test".to_owned()); }
            if has("rev-list") && has("--topo-order") { return (0, TIP.into()); }
            if has("rev-list") && has("--count") { return (0, "91\n".to_owned()); }
            if has("rev-list") && has("-1") { return (0, format!("{SETTLED}\n")); }
            if has("rev-list") && has("--reverse") { return (0, format!("{P0}\n{TIP}\n")); }
            if has("rev-list") && has("--first-parent") { return (0, format!("{TIP}\n{P0}\n{SETTLED}\n")); }
            if has("log") {
                let t = if has(SETTLED) { NOW - 4000 } else if has(P0) { NOW - 600 } else { NOW - 60 };
                return (0, format!("{t}\n"));
            }
            (1, format!("unexpected {argv:?}"))
        }
        fn sleep(&mut self, _secs: u64) {}
        front_process!(none);
    }

    #[test]
    fn a_quiet_hold_cannot_resurrect_the_reverted_prebuild() {
        /// Main, whose tip reverts SETTLED.
        struct Reverted { range: RangeHost }
        impl Host for Reverted {
            fn run(&mut self, args: &[String], cwd: &Path) -> (i32, String) {
                if args.iter().any(|a| a.starts_with("--grep=")) { return (0, format!("revert: a land\n\nThis reverts commit {SETTLED}.\n")); }
                if args.last().is_some_and(|a| *a == format!("{LIVE}..{SETTLED}")) { return (0, format!("{SETTLED}\n")); }
                self.range.run(args, cwd)
            }
            fn sleep(&mut self, _: u64) {}
            front_process!(range);
        }
        let root = test_dir();
        let s = ReleaseFollowerSettings { quiet_s: 120, ..make_settings(&root, LIVE) };
        let prebuild = Prebuild { sha: SETTLED.into(), job: Some(JOB.into()), at: NOW - 90, watched: LIVE.into() };
        save_state(&s.estate_root.join("follow-state.json"), &FollowState { prebuild: Some(prebuild), ..FollowState::default() }).unwrap();
        let mut host = Reverted { range: RangeHost { added: vec![] } };
        // TIP reverted SETTLED 60s ago. SETTLED is still the quiet pick on both ticks.
        for now in [NOW, NOW + 30] {
            let result = run_tick(&s, &mut host, now);
            assert!(host.range.added.is_empty(), "a second tick revived the stale build: {:?} {result:?}", host.range.added);
            assert!(result.unwrap().contains("under release.follow.quiet_s"));
        }
        let _ = run_tick(&s, &mut host, NOW + 61);
        assert_eq!(host.range.added, [TIP]);
        let _ = std::fs::remove_dir_all(root);
    }

    /// TIP contains LIVE through its second parent, but its quiet first parent SETTLED (and a pre-build of that branch)
    /// lost 37 commits.
    #[test]
    fn side_branch_first_parent_never_replaces_live() {
        struct Side { range: RangeHost, tip_result: i32 }
        impl Host for Side {
            fn run(&mut self, args: &[String], cwd: &Path) -> (i32, String) {
                if args.iter().any(|s| s == "--is-ancestor") {
                    assert_eq!(args[args.len() - 2], LIVE);
                    let candidate = args.last().unwrap();
                    return (if candidate == TIP { self.tip_result } else { 1 }, String::new());
                }
                self.range.run(args, cwd)
            }
            fn sleep(&mut self, _: u64) {}
            front_process!(range);
        }
        for (prebuilt, tip_result) in [(false, 0), (true, 0), (true, 1), (false, 128)] {
            let root = test_dir();
            let s = ReleaseFollowerSettings { quiet_s: 120, ..make_settings(&root, LIVE) };
            let path = s.estate_root.join("follow-state.json");
            let prebuild = prebuilt.then(|| Prebuild { sha: P0.into(), job: None, at: NOW - 90, watched: LIVE.into() });
            save_state(&path, &FollowState { prebuild, ..FollowState::default() }).unwrap();
            let mut host = Side { range: RangeHost { added: vec![] }, tip_result };
            let said = run_tick(&s, &mut host, NOW);
            assert!(host.range.added.is_empty(), "no side-branch build or early tip: {:?} {said:?}", host.range.added);
            if tip_result == 0 {
                assert!(said.unwrap().contains("under release.follow.quiet_s"));
                let state = load_state(&path).unwrap();
                assert_eq!(state.last.unwrap()["main"], TIP);
                assert!(state.prebuild.is_none());
                let _ = run_tick(&s, &mut host, NOW + 121);
                assert_eq!(host.range.added, [TIP]);
            } else {
                assert!(said.is_err(), "a divergent or unreadable main cannot be deployed: {said:?}");
            }
            let _ = std::fs::remove_dir_all(root);
        }
    }

    fn tick_with(s: &ReleaseFollowerSettings) -> (Result<String, String>, Vec<String>, FollowState) {
        save_state(&s.estate_root.join("follow-state.json"), &flipped_recently()).expect("seed state");
        let mut host = RangeHost { added: Vec::new() };
        let said = run_tick(s, &mut host, NOW);
        let state = load_state(&s.estate_root.join("follow-state.json")).expect("state");
        (said, host.added, state)
    }

    /// The bound is on the command, not on its first process: a member it left behind held the pipes, and the tick kept
    /// follow.lock for as long as that member lived.
    #[test]
    fn a_command_is_bounded_even_when_a_member_it_left_holds_its_pipes() {
        let host = RealHost { timeout_s: 600, lag_page: &|_, _, _| Ok(()) };
        for (tail, code) in [("exec sleep 12", -2), ("exit 0", 0)] {
            let root = test_dir();
            let script = format!("echo half; (sleep 12; echo > outlived) & {tail}");
            let (got, text) = host.run_command(&argv(&["sh", "-c", &script]), &root, None, 2);
            assert!(!root.join("outlived").exists(), "{tail}: the call returned only after the member it left had ended");
            assert!(got == code && text.contains("half"), "{tail}: {got} {text}");
            let _ = std::fs::remove_dir_all(&root);
        }
    }

    /// A command that ended normally can leave a member behind with follow.lock, with or without its pipes: no later tick got
    /// the lock while that member lived.
    #[test]
    fn a_member_a_fenced_command_left_does_not_keep_the_lock() {
        let host = RealHost { timeout_s: 600, lag_page: &|_, _, _| Ok(()) };
        for output in ["", ">/dev/null 2>&1"] {
            let root = test_dir();
            let path = root.join("follow.lock");
            let lock = InheritedLock::try_exclusive(&path).expect("the tick's lock");
            let (code, text) = host.run_command(&argv(&["sh", "-c", &format!("echo said; sleep 30 {output} & exit 0")]), &root, Some(&lock), 1);
            assert!(code == 0 && text.contains("said"), "{output:?}: {code} {text}");
            drop(lock);
            let next = fleetd_infra::fs::LockGuard::exclusive_until(&path, std::time::Instant::now() + std::time::Duration::from_secs(5), std::time::Duration::from_millis(5));
            assert!(next.is_ok(), "{output:?}: the next tick finds the lock taken");
            let _ = std::fs::remove_dir_all(&root);
        }
    }

    /// The front and `live` on two releases, and live cannot move: a note on a hold line was all that said so.
    #[test]
    fn a_split_between_the_front_and_live_that_cannot_heal_pages_once() {
        struct Paged { inner: HoldHost, pages: Vec<(String, String)> }
        impl Host for Paged {
            fn run(&mut self, argv: &[String], cwd: &Path) -> (i32, String) { self.inner.run(argv, cwd) }
            fn sleep(&mut self, _secs: u64) {}
            fn page_lag(&mut self, _: &str, text: &str, key: &str) -> Result<(), String> { self.pages.push((key.to_owned(), text.to_owned())); Ok(()) }
            front_process!(none);
        }
        // A release directory that is gone, and one that is there but not fit for seats.
        for (front, present) in [(MISSING, false), (LIVE, true)] {
            let root = test_dir();
            let mut s = make_settings(&root, front);
            s.page_seat = "release-owner".to_owned();
            if present { write_file(&s.estate_root.join("releases").join(front).join(SKILL), "unfit"); }
            write_file(&s.estate_root.join("releases").join(OLD).join(SKILL), "old skill");
            std::os::unix::fs::symlink(format!("releases/{OLD}"), s.estate_root.join(LIVE_LINK)).expect("seed live");
            let mut host = Paged { inner: HoldHost { main: front, tip: None }, pages: vec![] };
            for now in [6000, 6300] { run_tick(&s, &mut host, now).expect("a hold"); }
            let split: Vec<_> = host.pages.iter().filter(|(key, _)| key.starts_with("release-split/")).collect();
            assert_eq!(split.len(), 1, "{:?}", host.pages);
            assert!(split[0].1.contains(short(front)) && split[0].1.contains(short(OLD)), "{split:?}");
            let _ = std::fs::remove_dir_all(&root);
        }
    }

    /// Through the verb's ledger: an intent for a commit ahead of live deploys inside both waits, and its outcome row closes it.
    #[test]
    fn a_recorded_break_glass_intent_is_deployed_by_the_next_tick_and_closed() {
        let root = test_dir();
        let s = ReleaseFollowerSettings { flip_at_behind: 100, ..make_settings(&root, LIVE) };
        let req = crate::follow::BreakGlassRequest { sha: TIP.to_owned(), actor: "meta".to_owned(), reason: "crash cure".to_owned(), ttl_secs: None, now: false, proof: None };
        record_break_glass(&s, &req, NOW - 30).expect("intent");
        assert!(record_break_glass(&s, &crate::follow::BreakGlassRequest { actor: String::new(), ..req.clone() }, NOW).is_err());
        assert_eq!(open_intents(&s, NOW).expect("ledger").first().map(|i| i.sha.as_str()), Some(TIP));
        let (said, added, state) = tick_with(&s);
        assert_eq!(state.last_follow_decision.unwrap()["trigger"], serde_json::json!({
            "kind":"break_glass", "actor":"meta", "sha":TIP, "at":NOW - 30
        }));
        assert_eq!(added, vec![TIP.to_owned()], "{said:?}");
        assert!(said.expect_err("refused worktree").contains("break glass by meta"));
        assert_eq!(open_intents(&s, NOW).expect("ledger"), [], "the outcome row closes the intent");
        // An expired intent is owed to nobody.
        assert!(record_break_glass(&s, &crate::follow::BreakGlassRequest { ttl_secs: Some(2 * TICK_S - 1), ..req.clone() }, NOW).is_err(), "it could run out before a tick saw it");
        record_break_glass(&s, &crate::follow::BreakGlassRequest { ttl_secs: Some(2 * TICK_S), ..req }, NOW - 2 * TICK_S).expect("intent");
        assert_eq!(open_intents(&s, NOW).expect("ledger"), []);
        let _ = std::fs::remove_dir_all(&root);
    }

    /// A repeat of an ask whose commit went live meanwhile stays open until it runs out. It hides no ask that still waits,
    /// and live, which carries its commit, never goes back to it. Of two that wait, one flip serves both.
    #[test]
    fn a_stale_repeat_of_an_ask_hides_no_other_and_never_takes_live_back() {
        // A commit live already carries, live itself, and main's line ahead of live: [TIP, P0, SETTLED].
        let old = OLD;
        for (asks, flips_to) in [
            (vec![(SETTLED, 90), (LIVE, 30)], Some(SETTLED)),
            (vec![(old, 60), (LIVE, 30)], None),
            (vec![(TIP, 90), (SETTLED, 30)], Some(TIP)),
        ] {
            let root = test_dir();
            let s = ReleaseFollowerSettings { flip_at_behind: 100, ..make_settings(&root, LIVE) };
            for (sha, ago) in &asks {
                let req = crate::follow::BreakGlassRequest { sha: (*sha).to_owned(), actor: "meta".to_owned(), reason: "a cure".to_owned(), ttl_secs: None, now: false, proof: None };
                record_break_glass(&s, &req, NOW - ago).expect("intent");
            }
            let (said, added, _) = tick_with(&s);
            assert_eq!(added, flips_to.into_iter().collect::<Vec<_>>(), "{asks:?}: {said:?}");
            assert_eq!(said.is_ok_and(|l| l.starts_with("hold: ")), flips_to.is_none(), "{asks:?}");
            let _ = std::fs::remove_dir_all(&root);
        }
    }

    /// A request nothing deployed in its time was dropped, and no row ever said so. The tick after it ran out answers it, once,
    /// and answers no request made since.
    /// danger: release: a cure somebody asked for by name is lost and nobody hears of it.
    #[test]
    fn a_request_that_ran_out_gets_its_outcome_row() {
        /// Live carries none of the commits asked for.
        struct Ahead(RangeHost);
        impl Host for Ahead {
            fn run(&mut self, argv: &[String], cwd: &Path) -> (i32, String) {
                if argv.iter().any(|a| a == "--is-ancestor") && argv.last().is_some_and(|a| a == LIVE) { return (1, String::new()); }
                self.0.run(argv, cwd)
            }
            fn sleep(&mut self, _: u64) {}
            front_process!(none);
        }
        let root = test_dir();
        let s = ReleaseFollowerSettings { flip_at_behind: 100, ..make_settings(&root, LIVE) };
        let ask = |sha: &str, at: u64| record_break_glass(&s, &crate::follow::BreakGlassRequest { sha: sha.to_owned(), actor: "meta".to_owned(), reason: "a cure".to_owned(), ttl_secs: Some(2 * TICK_S), now: false, proof: None }, at).expect("intent");
        let rows = || -> Vec<crate::follow::BreakGlassLedgerEntry> { std::fs::read_to_string(breakglass_ledger(&s)).expect("ledger").lines().map(|l| serde_json::from_str(l).expect("row")).collect() };
        let lost = ask(P0, NOW - 700);
        for _ in 0..2 {
            save_state(&s.estate_root.join("follow-state.json"), &flipped_recently()).expect("seed state");
            let said = run_tick(&s, &mut Ahead(RangeHost { added: Vec::new() }), NOW).expect("a hold");
            assert_eq!(rows().len(), 2, "one outcome, however many ticks: {said}");
        }
        let row = rows().pop().expect("outcome");
        assert_eq!((row.succeeded, row.sha.as_str(), row.ts), (Some(false), P0, lost.expires_at));
        assert!(row.detail.is_some_and(|d| d.starts_with(RAN_OUT)));
        ask(P0, NOW);
        assert_eq!(open_intents(&s, NOW).expect("ledger").len(), 1, "asked again, it waits again");
        let _ = std::fs::remove_dir_all(&root);
    }

    /// One release is judged at a time: with the watch on live still open, an ordinary candidate past every wait holds.
    #[test]
    fn an_open_watch_holds_an_ordinary_follow() {
        let root = test_dir();
        let s = ReleaseFollowerSettings { watch: WatchSettings { window_s: 1200, unanswered_ticks: 2, ..WatchSettings::off() }, ..make_settings(&root, LIVE) };
        let watch = Watch { sha: LIVE.to_owned(), previous: OLD.to_owned(), armed_at: NOW - 100, flipped_at: 0, pid: 7, restarts: 0, baseline: None, points: vec![], unanswered: 0, units: vec![], unit_floor: std::collections::BTreeMap::new(), unit_floor_known: true, unit_restarts: Default::default(), unit_points: std::collections::BTreeMap::new(), answer_mark: None, answer_mark_up: None, answer_mark_pid: 0, answer_streak: 0, health: Default::default(), over: None, board_since: None };
        save_state(&s.estate_root.join("follow-state.json"), &FollowState { watch: Some(watch), ..FollowState::default() }).expect("seed state");
        let mut host = RangeHost { added: Vec::new() };
        let said = run_tick(&s, &mut host, NOW).expect("a hold");
        assert!(said.starts_with("hold: the watch on bb5c95f30510 is open") && said.contains("held UNKNOWN"), "{said}");
        assert!(host.added.is_empty(), "{:?}", host.added);
        let state = load_state(&s.estate_root.join("follow-state.json")).expect("state");
        assert_eq!(state.watch.map(|w| w.sha), Some(LIVE.to_owned()), "an unread front keeps the watch armed");
        let _ = std::fs::remove_dir_all(&root);
    }

    fn watch_on(sha: &str, previous: &str, armed_at: u64) -> Watch {
        Watch { sha: sha.to_owned(), previous: previous.to_owned(), armed_at, flipped_at: 0, pid: 7, restarts: 0, baseline: None, points: vec![], unanswered: 0, units: vec![], unit_floor: std::collections::BTreeMap::new(), unit_floor_known: true, unit_restarts: Default::default(), unit_points: std::collections::BTreeMap::new(), answer_mark: None, answer_mark_up: None, answer_mark_pid: 0, answer_streak: 0, health: Default::default(), over: None, board_since: None }
    }

    // danger: release: with every watch ended early by the next version, the public export never finds a release to take
    #[test]
    fn a_watch_runs_whole_when_none_did_for_whole_every_s() {
        let s = WatchSettings { window_s: 1500, whole_every_s: 21_600, ..WatchSettings::off() };
        let due = |ended: u64, outcome, armed: u64| {
            let ends = [release_follow_watch::WatchEnd { sha: OLD.to_owned(), armed_at: ended - 1500, ended_at: ended, outcome }];
            release_follow_watch::whole_due(&ends, &watch_on(LIVE, OLD, armed), &s, NOW).is_some()
        };
        assert!(!due(NOW - 3600, WatchOutcome::Passed, NOW - 700), "one ran whole an hour ago");
        assert!(due(NOW - 21_600, WatchOutcome::Passed, NOW - 700), "the last whole one is six hours old");
        assert!(due(NOW - 3600, WatchOutcome::Stood, NOW - 700), "one replaced early is no whole one");
        // The window over by a second, the watch still open: it keeps holding for its own verdict, one tick past the clock.
        assert!(due(NOW - 21_600, WatchOutcome::Passed, NOW - 1501), "the window is over by a second, the watch is not closed");
        // Past the one-tick grace the hold ends with the clock, so a stretched watch never holds for ever.
        assert!(!due(NOW - 21_600, WatchOutcome::Passed, NOW - 1500 - crate::release_follower::TICK_S), "one tick past the window");
    }

    /// The record of ended watches outlives the flips after them (the proofs pass reads it). A flip inside an open watch
    /// records that watch cut.
    #[test]
    fn a_passed_watch_outlives_the_next_flip_and_a_flip_inside_an_open_watch_cuts_it() {
        let mut state = FollowState { last_flip_at: Some(NOW - 2000), ..FollowState::default() };
        let w = watch_on(OLD, MISSING, NOW - 1900);
        release_follow_watch::record_end(&mut state.watch_ends, &w, NOW - 600, WatchOutcome::Passed);
        // An ordinary flip OLD -> LIVE: no watch was open, so nothing is cut, and OLD's pass stays recorded.
        state.last_flip_at = Some(NOW - 500);
        let off = bare_settings();
        arm_watch(&off, &mut state, Some(watch_on(LIVE, OLD, NOW - 400)), NOW - 400);
        assert_eq!(state.watch_ends.len(), 1, "{:?}", state.watch_ends);
        // A cure flips LIVE -> TIP inside LIVE's open watch: LIVE was never live for its whole window.
        state.last_flip_at = Some(NOW - 100);
        arm_watch(&off, &mut state, Some(watch_on(TIP, LIVE, NOW - 50)), NOW - 50);
        let ends: Vec<_> = state.watch_ends.iter().map(|e| (e.sha.as_str(), e.outcome)).collect();
        assert_eq!(ends, vec![(OLD, WatchOutcome::Passed), (LIVE, WatchOutcome::Cut)]);
        assert_eq!(state.watch.as_ref().map(|w| w.sha.as_str()), Some(TIP));
        // A recovery replaying that flip re-arms the same watch: nothing is cut.
        arm_watch(&off, &mut state, Some(watch_on(TIP, LIVE, NOW - 50)), NOW);
        assert_eq!(state.watch_ends.len(), 2, "{:?}", state.watch_ends);
        // The record is bounded.
        for i in 0..(release_follow_watch::WATCH_ENDS_KEPT as u64 + 5) {
            release_follow_watch::record_end(&mut state.watch_ends, &w, NOW + i, WatchOutcome::Cut);
        }
        assert_eq!(state.watch_ends.len(), release_follow_watch::WATCH_ENDS_KEPT);
        assert_eq!(state.watch_ends.last().map(|e| e.ended_at), Some(NOW + release_follow_watch::WATCH_ENDS_KEPT as u64 + 4));
    }

    /// The one-slot record before `watch_ends` is read as the live release's pass, and never written again; what a follower wrote
    /// of the landing engine's steps is passed over.
    #[test]
    fn a_legacy_passed_watch_reads_as_the_live_releases_pass() {
        let root = test_dir();
        let path = root.join("follow-state.json");
        write_file(&path, &serde_json::json!({"last_flip_at": NOW - 900, "passed_watch": [LIVE, NOW - 800], "named": [{"sha": LIVE, "of": LIVE, "until": NOW}]}).to_string());
        let state = load_state(&path).expect("state");
        assert_eq!(state.watch_ends.last().map(|e| (e.sha.as_str(), e.armed_at)), Some((LIVE, NOW - 800)));
        let written = serde_json::to_value(&state).expect("json");
        assert!(written.get("passed_watch").is_none() && written["watch_ends"][0]["outcome"] == "passed", "{written}");
        let _ = std::fs::remove_dir_all(&root);
    }

    /// The watch's pre-build, through the tick: tip TIP, the quiet pick `settled` (it moves between ticks), every range 91
    /// commits, every commit old enough, the front's pid 7 with `restarts` restarts, a keyed fab submit answered with JOB under
    /// the key it was asked (fab's replay: one key, one job), that job SUCCEEDED, and no artifact tree (the follow ends there).
    /// A worktree add makes the candidate's go/client unless `refuse_worktree`. `undone`: the commit main has reverted since,
    /// itself the head of every range that ends on it.
    struct PrebuildHost { tip: &'static str, settled: &'static str, job: &'static str, undone: Option<&'static str>, restarts: u64, refuse_worktree: bool, calls: Vec<Vec<String>> }

    const JOB: &str = "job_0123456789abcdef01234567";
    const JOB2: &str = "job_fedcba9876543210fedcba98";

    impl PrebuildHost {
        fn new(settled: &'static str) -> Self { Self { tip: settled, settled, job: JOB, undone: None, restarts: 0, refuse_worktree: false, calls: Vec::new() } }
        fn submits(&self) -> Vec<String> {
            self.calls.iter().filter(|a| a.first().is_some_and(|w| w == "fab") && a.get(1).is_some_and(|w| w == "test"))
                .map(|a| a.windows(2).find(|w| w[0] == "--key").map(|w| w[1].clone()).unwrap_or_default())
                .collect()
        }
        fn added(&self) -> Vec<String> {
            self.calls.iter().filter(|a| a.iter().any(|w| w == "worktree") && a.iter().any(|w| w == "add")).filter_map(|a| a.last().cloned()).collect()
        }
        fn cancelled(&self) -> Vec<String> {
            self.calls.iter().filter(|a| a.len() > 3 && a[0] == "fab" && a[1] == "job" && a[2] == "cancel").map(|a| a[3].clone()).collect()
        }
        fn swapped_or_waited(&self) -> bool {
            self.calls.iter().any(|a| a.iter().any(|w| w == "scripts/front-swap" || w == "scripts/stage-fleetd")
                || (a.first().is_some_and(|w| w == "fab") && a.get(2).is_some_and(|w| w == "wait")))
        }
    }

    impl Host for PrebuildHost {
        fn run(&mut self, argv: &[String], _cwd: &Path) -> (i32, String) {
            self.calls.push(argv.to_vec());
            let has = |w: &str| argv.iter().any(|a| a == w);
            if has("systemctl") {
                if has("MainPID") { return (0, "7\n".to_owned()); }
                if has("NRestarts") { return (0, format!("{}\n", self.restarts)); }
                return (1, "unread in test".to_owned());
            }
            if argv.first().is_some_and(|w| w == "fab") {
                if has("test") {
                    let key = argv.windows(2).find(|w| w[0] == "--key").map(|w| w[1].clone()).unwrap_or_default();
                    return (0, format!("{}\n", serde_json::json!({"job": self.job, "project": "release", "key": key,
                        "receipt": {"outcome": "ACCEPTED", "receipt_id": "rcpt", "commit_seq": 3, "job_id": self.job}})));
                }
                if has("get") { return (0, format!("{}\n", serde_json::json!({"job_id": self.job, "project_id": "release", "terminal": true, "state": "SUCCEEDED"}))); }
                return (1, "no artifact tree in test".to_owned());
            }
            if argv.iter().any(|a| a.starts_with("FAB_ARTIFACT_DIR")) { return (1, "no artifact tree in test".to_owned()); }
            if has("fetch") { return (0, String::new()); }
            if has("merge-base") && has("--is-ancestor") { return (0, String::new()); }
            if has("--git-common-dir") { return (0, format!("{}/.git\n", argv[4])); }
            if has("rev-parse") { return (0, format!("{}\n", self.tip)); }
            if has("worktree") && has("remove") {
                // As git does: a checkout left behind would be taken for the next tick's own.
                let _ = std::fs::remove_dir_all(argv.last().expect("a path"));
                return (0, String::new());
            }
            if has("worktree") && has("add") {
                if self.refuse_worktree { return (1, "refused in test".to_owned()); }
                let wt = PathBuf::from(&argv[argv.len() - 2]);
                write_file(&wt.join("go/client/go.mod"), "module client\n");
                return (0, String::new());
            }
            if let Some(undone) = self.undone {
                if argv.iter().any(|a| a.starts_with("--grep=")) { return (0, format!("Revert \"a land\"\n\nThis reverts commit {}.\n", &undone[..10])); }
                if has("rev-list") && !has("--count") && argv.last().is_some_and(|a| a.ends_with(&format!("..{undone}"))) { return (0, format!("{undone}\n")); }
            }
            if has("rev-list") && has("--topo-order") { return (0, self.tip.into()); }
            if has("rev-list") && has("--count") { return (0, "91\n".to_owned()); }
            if has("rev-list") && has("-1") { return (0, format!("{}\n", self.settled)); }
            if has("rev-list") && has("--reverse") { return (0, format!("{TIP}\n")); }
            if has("log") { return (0, format!("{}\n", NOW - 4000)); }
            (1, format!("unexpected {argv:?}"))
        }
        fn sleep(&mut self, _secs: u64) {}
        front_process!(none);
    }

    /// An open watch on live (armed 100 s ago, window 1200 s, ops.stats unjudged), its flip 400 s ago: inside min_interval_s.
    fn watched(root: &Path) -> ReleaseFollowerSettings {
        let s = ReleaseFollowerSettings { min_interval_s: 900, flip_at_behind: 0, watch: WatchSettings { window_s: 1200, revert: true, unanswered_ticks: 0, ..WatchSettings::off() }, ..make_settings(root, LIVE) };
        let watch = Watch { sha: LIVE.to_owned(), previous: OLD.to_owned(), armed_at: NOW - 100, flipped_at: 0, pid: 7, restarts: 0, baseline: None, points: vec![], unanswered: 0, units: vec![], unit_floor: std::collections::BTreeMap::new(), unit_floor_known: true, unit_restarts: Default::default(), unit_points: std::collections::BTreeMap::new(), answer_mark: None, answer_mark_up: None, answer_mark_pid: 0, answer_streak: 0, health: Default::default(), over: None, board_since: None };
        // The steady state: the flip that armed the watch started its tick 400 s ago (a pre-built flip is its stage and
        // canary), so min_interval_s 900 still runs when the watch's first ticks come.
        save_state(&s.estate_root.join("follow-state.json"), &FollowState { watch: Some(watch), last_flip_at: Some(NOW - 400), ..FollowState::default() }).expect("seed state");
        s
    }

    #[test]
    fn the_interval_and_the_start_up_count_from_the_switch_not_from_the_end_of_the_trial() {
        let root = test_dir();
        let health = release_follow_watch::HealthBars::default();
        let s = ReleaseFollowerSettings { min_interval_s: 600, watch: WatchSettings { window_s: 1500, health, ..WatchSettings::off() }, ..make_settings(&root, LIVE) };
        let mut watch = watch_on(LIVE, OLD, NOW - 75);
        watch.flipped_at = NOW - 410;
        let fresh = FollowState { watch: Some(watch.clone()), ..FollowState::default() };
        assert_eq!(next_wake_deadline(&s, &fresh, LIVE, TIP, None, NOW), Some((11, NOW + 11)), "woken as the front's 420 s start-up ends");
        (watch.health.latency_judged, watch.health.errors_judged) = (true, true);
        let state = FollowState { watch: Some(watch), ..FollowState::default() };
        assert!(watch_holds(&s, &state, NOW + 189).is_some_and(|why| why.contains("599 s after its flip")), "{:?}", watch_holds(&s, &state, NOW + 189));
        let whole_off = ReleaseFollowerSettings { watch: WatchSettings { whole_every_s: 0, ..s.watch.clone() }, ..s };
        assert_eq!(watch_holds(&whole_off, &state, NOW + 190), None, "600 s after the switch");
        let _ = std::fs::remove_dir_all(&root);
    }

    /// What took a release back is on disk before live moves: the units that breached, and none when only the front did.
    /// fabd-node reads it to leave fabd on a release taken back for another fault than fabd's.
    #[test]
    fn a_release_taken_back_says_which_units_were_at_fault() {
        use release_follow_watch::UnitReading;
        for (front, fabd, want) in [(true, false, vec![]), (true, true, vec!["fleet-fabd.service".to_owned()]), (false, true, vec!["fleet-fabd.service".to_owned()])] {
            let root = test_dir();
            let mut s = watched(&root);
            s.watch.unit_crashes = 1;
            let mut host = PrebuildHost::new(SETTLED);
            host.refuse_worktree = true;
            let lock = InheritedLock::try_exclusive(&root.join("follow.lock")).expect("lock");
            let mut watch = watch_on(LIVE, OLD, NOW - 100);
            watch.units = vec!["fleet-other.service".to_owned(), "fleet-fabd.service".to_owned()];
            let mut state = FollowState { watch: Some(watch), ..FollowState::default() };
            let unit = |restarts| Some(UnitReading { cpu_s: 1.0, up_s: 50, restarts: Some(restarts), release: Some(LIVE.to_owned()) });
            let units = std::collections::BTreeMap::from([("fleet-other.service".to_owned(), unit(0)), ("fleet-fabd.service".to_owned(), unit(u64::from(fabd)))]);
            let read = Sample { pid: 7, restarts: u64::from(front), ..Sample::default() };
            let (_, ended) = watch_tick(&s, &mut host, &lock, &mut state, LIVE, Some(Ok(read)), Some(&units), &TickClock::new(NOW));
            assert!(ended.is_some(), "front {front} fabd {fabd}: the watch breaches");
            let on_disk = load_state(&s.estate_root.join("follow-state.json")).expect("the state written before the flip");
            for back in [state.taken_back, on_disk.taken_back] {
                assert_eq!(back, Some(TakenBack { sha: LIVE.to_owned(), relief: OLD.to_owned(), units: want.clone(), at: NOW }), "front {front} fabd {fabd}");
            }
            assert!(on_disk.watch.is_some_and(|w| w.sha == LIVE), "a tick that dies in the flip judges again");
            let _ = std::fs::remove_dir_all(&root);
        }
    }

    /// A build begun right after a flip would go live as old as the whole interval: it begins PREBUILD_LEAD_S before the flip may.
    #[test]
    fn a_held_candidates_build_begins_shortly_before_the_flip_may_come() {
        let root = test_dir();
        let s = ReleaseFollowerSettings { min_interval_s: 1200, ..watched(&root) };
        let mut host = PrebuildHost::new(SETTLED);
        run_tick(&s, &mut host, NOW).expect("a hold");
        assert_eq!(host.submits().len(), 0, "400 s after the flip");
        let mut state = load_state(&s.estate_root.join("follow-state.json")).expect("state");
        state.wake_at = None;
        assert_eq!(next_wake_deadline(&s, &state, LIVE, TIP, None, NOW), Some((201, NOW + 201)), "woken to begin it");
        run_tick(&s, &mut host, NOW + 201).expect("a hold");
        assert_eq!(host.submits().len(), 1, "601 s after the flip");
        let _ = std::fs::remove_dir_all(&root);
    }

    /// Release lag from serialized waits: the follow held for the whole watch and only then started its 610-1057 s
    /// build, so flips sat ~35-40 min apart. With the watch open and a candidate past every wait, the tick submits that
    /// candidate's release build and moves nothing; when the watch passes and the tip is unchanged, the follow replays
    /// the submitted job (one key, no wait) rather than starting a second build.
    #[test]
    fn an_open_watch_prebuilds_its_held_candidate_and_the_flip_after_it_replays_that_build() {
        let root = test_dir();
        let s = ReleaseFollowerSettings { build_min_cores: 12, ..watched(&root) };
        let mut host = PrebuildHost::new(SETTLED);
        let said = run_tick(&s, &mut host, NOW).expect("a hold");
        assert!(said.starts_with("hold: last flip 400 s ago"), "{said}");
        let built = host.submits();
        assert_eq!(built.len(), 1, "the held candidate's build is submitted during the watch: {said}");
        assert!(host.calls.iter().any(|a| a.windows(2).any(|w| w == ["--cores", "12:64"])));
        assert!(built[0].starts_with(&format!("current-follow-{SETTLED}-")), "{built:?}");
        assert!(host.added().is_empty() && !host.swapped_or_waited(), "nothing staged, swapped or waited on while the watch is open: {:?}", host.calls);

        // Another tick inside the watch: the same candidate, no second submit, while main is unchanged.
        let mut host = PrebuildHost::new(SETTLED);
        let said = run_tick(&s, &mut host, NOW + 600).expect("a hold");
        assert!(said.starts_with("hold: the watch on bb5c95f30510 is open") && said.contains("pre-built meanwhile"), "{said}");
        assert!(host.submits().is_empty(), "one pre-build per watch: {:?}", host.submits());

        // The watch passes: the tick flips the pre-built candidate, still the tip, and its build replays the key.
        let mut host = PrebuildHost::new(SETTLED);
        let said = run_tick(&s, &mut host, NOW + 1200);
        assert_eq!(host.added(), vec![SETTLED.to_owned()], "{said:?}");
        let pick = &status(&s, NOW).unwrap()["last_follow_decision"];
        assert_eq!(pick["trigger"]["kind"], "ordinary");
        assert_eq!(pick["prebuild_selected"], true);
        assert_eq!(pick["candidate"], SETTLED);
        assert_eq!(pick["settled"], SETTLED);
        assert_eq!(host.submits(), built, "the flip replays the pre-build's key: fab answers with the same job, no second build");
        assert!(!host.calls.iter().any(|a| a.first().is_some_and(|w| w == "fab") && a.iter().any(|w| w == "wait")), "a finished pre-build is never waited on");
        let said = said.expect_err("the test host publishes no artifact tree");
        assert!(said.contains("pre-built during the watch on bb5c95f30510"), "{said}");
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn a_reverted_prebuild_never_goes_ahead_of_the_tip_even_when_still_an_ancestor() {
        // Both ancestry checks succeed, as on 8ab30e0084..7ba1bc6e51. Also cover a quiet pick that has not
        // caught up to the revert yet. The tip still passes through the ordinary quiet and ancestry guards:
        // (1) if the revert arrives after the watch (so prebuild is still SETTLED), SETTLED is skipped and TIP deploys;
        // (2) if the revert lands during the watch, SETTLED's build is cancelled and TIP's takes its place.
        for settled in [SETTLED, TIP] {
            let root = test_dir();
            let s = watched(&root);
            let mut initial = PrebuildHost::new(SETTLED);
            run_tick(&s, &mut initial, NOW).unwrap();
            assert_eq!(initial.submits().len(), 1);
            // Case 1: revert lands right as the watch closes; the pre-built SETTLED must be skipped for TIP.
            let mut late = PrebuildHost { tip: TIP, undone: Some(SETTLED), ..PrebuildHost::new(settled) };
            run_tick(&s, &mut late, NOW + 1200).expect_err("fixture publishes no artifacts");
            assert_eq!(late.added(), [TIP]);
            let pick = &status(&s, NOW).unwrap()["last_follow_decision"];
            assert_eq!(pick["prebuild_selected"], false);
            assert_eq!(pick["prebuild"]["sha"], SETTLED);
            assert_eq!(pick["candidate"], TIP);
            let _ = std::fs::remove_dir_all(root);

            // Case 2: the revert lands during the open watch; TIP is pre-built instead (SETTLED never deploys).
            let root = test_dir();
            let s = watched(&root);
            let mut initial = PrebuildHost::new(SETTLED);
            run_tick(&s, &mut initial, NOW).unwrap();
            let mut host = PrebuildHost { tip: TIP, undone: Some(SETTLED), ..PrebuildHost::new(settled) };
            run_tick(&s, &mut host, NOW + 600).unwrap();
            assert_eq!(host.cancelled(), [JOB]);
            assert_eq!(host.submits().len(), 1);
            assert!(host.submits()[0].starts_with(&format!("current-follow-{TIP}-")));
            assert!(host.added().is_empty());
            run_tick(&s, &mut host, NOW + 1200).expect_err("fixture publishes no artifacts");
            assert_eq!(host.added(), [TIP]);
            let pick = &status(&s, NOW).unwrap()["last_follow_decision"];
            assert_eq!(pick["prebuild_selected"], true);
            assert_eq!(pick["prebuild"]["sha"], TIP);
            assert_eq!(pick["candidate"], TIP);
            let _ = std::fs::remove_dir_all(root);
        }
    }

    /// A breach drops the pre-build: after the revert, the next ordinary follow takes main's quiet pick, not the commit the
    /// watch was building.
    #[test]
    fn a_breach_drops_the_prebuilt_candidate() {
        let root = test_dir();
        let s = watched(&root);
        let mut host = PrebuildHost::new(SETTLED);
        run_tick(&s, &mut host, NOW).expect("a hold");
        assert_eq!(host.submits().len(), 1);

        let mut host = PrebuildHost { restarts: 1, refuse_worktree: true, ..PrebuildHost::new(P0) };
        let said = run_tick(&s, &mut host, NOW + 300);
        assert!(said.as_ref().is_err_and(|l| l.contains("the front crashed")), "{said:?}");
        assert_eq!(host.added(), vec![OLD.to_owned()], "the breach flips back to the previous release: {said:?}");

        let mut host = PrebuildHost { refuse_worktree: true, ..PrebuildHost::new(P0) };
        let said = run_tick(&s, &mut host, NOW + 600);
        assert_eq!(host.added(), vec![P0.to_owned()], "the dropped pre-build is no longer the candidate: {said:?}");
        let _ = std::fs::remove_dir_all(&root);
    }

    struct RealGit;
    impl Host for RealGit {
        fn run(&mut self, argv: &[String], cwd: &Path) -> (i32, String) {
            let out = std::process::Command::new(&argv[0]).args(&argv[1..]).current_dir(cwd).output().expect("git runs");
            (out.status.code().unwrap_or(-1), String::from_utf8_lossy(&out.stdout).into_owned() + &String::from_utf8_lossy(&out.stderr))
        }
        fn sleep(&mut self, _: u64) {}
        front_process!(none);
    }

    /// danger: release: a commit known to be bad goes to everybody, or nothing goes at all.
    #[test]
    fn one_bad_commit_holds_back_only_the_versions_that_carry_it() {
        use release_follow_rows::{drop_row, record, refuses, settle, standing, Ask};
        let root = test_dir();
        let repo = root.join("main");
        std::fs::create_dir_all(&repo).unwrap();
        let git_ = |words: &[&str]| git(&mut RealGit, &repo, words).unwrap();
        git_(&["init", "-q", "."]);
        let commit = |message: &str| { git_(&["-c", "user.name=t", "-c", "user.email=t@example.invalid", "commit", "-q", "--allow-empty", "-m", message]); git_(&["rev-parse", "HEAD"]) };
        let [live, good, bad, later, cure, last] = ["live", "good", "bad", "later", "the cure of bad", "last"].map(commit);
        let main_at = |sha: &str| git_(&["update-ref", "refs/remotes/origin/main", sha]);
        main_at(&last);
        let mut s = make_settings(&root, &live);
        (s.repo, s.stop_reds, s.stop_new_reds) = (repo.clone(), 0, 0);
        s.hook_homes = Some(root.join("_global"));
        write_file(&root.join("_global/settings.json"), "{\"release.watch\": \"none\"}");
        std::fs::create_dir_all(&s.estate_root).unwrap();
        let (mut host, mut state) = (RealGit, FollowState::default());
        let pick = |host: &mut RealGit, state: &FollowState, sha: &str| older_head(&s, host, state, &live, sha, &last);
        assert_eq!(pick(&mut host, &state, &last), None, "no row, no change");

        // The cure is not known yet: the newest commit before the bad one goes, whichever head is asked.
        let ask = |bad: Option<&str>, cure: Option<&str>| record(&s, &mut RealGit, &Ask { bad: bad.map(|b| &b[..12]), cure, actor: "a-seat", reason: "it refuses wildcards", ttl_s: Some(3600) }, NOW);
        let said = ask(Some(&bad), None).expect("recorded");
        assert!(said.contains("without a cure") && said.contains(&format!("{}, 4 behind its tip", short(&good))), "{said}");
        for head in [&bad, &later, &last] {
            let (why, older) = pick(&mut host, &state, head).expect("kept back");
            assert!(why.contains("a-seat") && why.contains("it refuses wildcards"), "{why}");
            assert_eq!(older.as_deref(), Some(good.as_str()));
        }
        // An ask by name obeys, and is told the row and what goes.
        let named = taken_since(&s, &mut host, &live, &later, &last).unwrap().expect("refused");
        assert!(named.contains("a-seat") && named.contains(&format!("{} is the newest that fits", short(&good))), "{named}");
        // Its cure is named: a head with both goes, one between them does not.
        ask(Some(&bad), Some(&cure)).expect("the same row, with its cure");
        assert_eq!(standing(&s).unwrap().len(), 1);
        assert_eq!((pick(&mut host, &state, &last), pick(&mut host, &state, &cure)), (None, None));
        assert_eq!(pick(&mut host, &state, &later).and_then(|(_, c)| c).as_deref(), Some(good.as_str()));
        // Live without the bad commit is not past the row; live with the cure is.
        assert_eq!(settle(&s, &mut host, &mut state, &good, NOW), "");
        assert!(settle(&s, &mut host, &mut state, &last, NOW).contains("live is past it") && standing(&s).unwrap().is_empty());

        // "needs": nothing goes before it.
        ask(None, Some(&cure)).expect("recorded");
        assert_eq!((pick(&mut host, &state, &later).map(|(_, c)| c), pick(&mut host, &state, &cure)), (Some(None), None));
        assert!(drop_row(&s, &cure[..12], "a-seat", "not needed", NOW).is_ok() && standing(&s).unwrap().is_empty());

        // Main takes the bad one out: the undo is the cure, with nobody to name it.
        ask(Some(&bad), None).expect("recorded");
        let undo = commit(&format!("Revert \"bad\"\n\nThis reverts commit {bad}.\n"));
        main_at(&undo);
        let rows = standing(&s);
        assert!(refuses(&rows, &mut host, &repo, &last).is_some() && refuses(&rows, &mut host, &repo, &undo).is_none());
        // An undo that was undone took nothing out, by git's words, and where a merge had landed it: the bad one is back.
        let again = commit(&format!("Revert \"Revert bad\"\n\nThis reverts commit {undo}.\n"));
        assert!(refuses(&rows, &mut host, &repo, &again).is_some(), "undone in a line");
        git_(&["reset", "-q", "--hard", &last]);
        git_(&["checkout", "-q", "-b", "side"]);
        commit(&format!("Revert \"bad\"\n\nThis reverts commit {bad}.\n"));
        git_(&["checkout", "-q", "-"]);
        git_(&["-c", "user.name=t", "-c", "user.email=t@example.invalid", "merge", "-q", "--no-ff", "-m", "land the undo", "side"]);
        let landed = git_(&["rev-parse", "HEAD"]);
        assert!(refuses(&rows, &mut host, &repo, &landed).is_none(), "the merge brought the undo");
        let back = commit(&format!("Revert \"land the undo\"\n\nThis reverts commit {landed}, reversing changes made to {last}.\n"));
        assert!(refuses(&rows, &mut host, &repo, &back).is_some(), "the merge that brought the undo is undone");
        assert_eq!(reverted_since(&mut host, &repo, &live, &last, &back).unwrap(), None, "main carries the bad one again: nothing was taken back");
        git_(&["reset", "-q", "--hard", &last]);
        let gone = commit(&format!("Revert \"the cure of bad\"\n\nThis reverts commit {cure}.\n"));
        ask(Some(&bad), Some(&cure)).expect("recorded");
        let rows = standing(&s);
        assert!(refuses(&rows, &mut host, &repo, &last).is_none() && refuses(&rows, &mut host, &repo, &gone).is_some());
        // A cure that is named later goes into the row that waits for one, also by a commit that the bad landing brought.
        let named = |bad: &str| release_follow_rows::name_cure(&s, &mut RealGit, bad, &cure, "a-reader", NOW).unwrap();
        assert_eq!(named(&bad), None, "no row waits");
        git_(&["reset", "-q", "--hard", &good]);
        git_(&["checkout", "-q", "-b", "lane"]);
        let part = commit("a part of a lane");
        git_(&["checkout", "-q", "-"]);
        git_(&["-c", "user.name=t", "-c", "user.email=t@example.invalid", "merge", "-q", "--no-ff", "-m", "land lane/x\n\nLand-Record: {}", "lane"]);
        let brought = git_(&["rev-parse", "HEAD"]);
        ask(Some(&brought), None).expect("recorded");
        assert!(named(&later).is_none() && named(&part).is_some_and(|row| row.contains(&format!("{} without {}", short(&brought), short(&cure)))));
        drop_row(&s, &brought[..12], "a-seat", "done", NOW).unwrap();
        // At its end the row lapses and says so, once.
        // A row whose end let go in the pass that said so gave its asker no time: he hears of it a quarter of its life ahead.
        let mut look = |now: u64| {
            let said = settle(&s, &mut host, &mut state, &live, now);
            (said, state.owed_pages.values().filter(|p| p.body.contains("asked by a-seat")).count(), refuses(&standing(&s), &mut host, &repo, &later).is_some())
        };
        assert_eq!(look(NOW + 2600), (String::new(), 0, true));
        for (at, told) in [(2701, 1), (3000, 1), (3601, 2)] { let (said, pages, held) = look(NOW + at); assert!(pages == told && held, "{at}: {said}"); }
        let (said, pages, held) = look(NOW + 3901);
        assert!(said.contains("its time is over") && pages == 2 && !held, "{said}");
        assert_eq!(look(NOW + 4200).0, "");
        // A row that does not read holds everything back, for it may be about any commit, and the land lead hears of it once.
        let bad_row = s.estate_root.join("not-without/x.json");
        write_file(&bad_row, "{");
        let unread = |state: &FollowState| state.owed_pages.iter().filter(|(k, p)| k.starts_with(ROWS_KEY) && p.body.contains("x.json")).count();
        for _ in 0..2 { assert!(settle(&s, &mut host, &mut state, &live, NOW + 4300).contains("nothing new goes live")); assert_eq!(unread(&state), 1); }
        assert!(refuses(&standing(&s), &mut host, &repo, &good).is_some());
        std::fs::remove_file(&bad_row).unwrap();
        assert_eq!((settle(&s, &mut host, &mut state, &live, NOW + 4400).as_str(), unread(&state)), ("", 0));
        let _ = std::fs::remove_dir_all(&root);
    }

    /// danger: revert: a release that is not the live one, or whose way back is no longer proven, is taken back by
    /// hand.
    #[test]
    fn a_release_asked_back_by_hand_goes_by_the_same_revert_and_only_the_live_one_under_its_watch() {
        let root = test_dir();
        let mut s = watched(&root);
        s.watch.revert = false;
        let ask = |sha: &str, reason: &str| ask_take_back(&s, sha, "a-seat", reason, NOW);
        assert!(ask(OLD, "the clock stands").is_err_and(|e| e.contains("is not the live release")));
        assert!(ask(LIVE, " ").is_err_and(|e| e.contains("--reason")));
        assert!(!take_back_path(&s).exists(), "a refused ask leaves nothing behind");
        ask(LIVE, "the clock stands").expect("recorded");
        let mut host = PrebuildHost { refuse_worktree: true, ..PrebuildHost::new(P0) };
        let said = run_tick(&s, &mut host, NOW);
        assert!(said.as_ref().is_err_and(|l| l.contains("asked for by a-seat: the clock stands")), "{said:?}");
        assert_eq!(host.added(), vec![OLD.to_owned()], "the way back is the revert's own: {said:?}");
        assert!(!take_back_path(&s).exists() && ask(LIVE, "again").is_err_and(|e| e.contains("no watch is open")));
        let _ = std::fs::remove_dir_all(&root);
    }

    /// An ask whose watch closed before the next pass, or that a stuck flip outlasted, ended in silence.
    /// danger: revert: its asker believes the release went back, and it still serves.
    #[test]
    fn a_take_back_that_no_pass_can_take_any_more_is_told_once() {
        for (open, asked_at, why) in [(false, NOW, "no watch is open"), (true, NOW - TAKE_BACK_S, "within 30 minutes")] {
            let root = test_dir();
            let s = watched(&root);
            ask_take_back(&s, LIVE, "a-seat", "the clock stands", asked_at).expect("recorded");
            if !open { save_state(&s.estate_root.join("follow-state.json"), &FollowState { last_flip_at: Some(NOW - 400), ..FollowState::default() }).expect("the watch closed"); }
            let mut host = PrebuildHost { refuse_worktree: true, ..PrebuildHost::new(SETTLED) };
            for now in [NOW, NOW + 60] { let _ = run_tick(&s, &mut host, now); }
            let state = load_state(&s.estate_root.join("follow-state.json")).expect("state");
            let told: Vec<_> = state.owed_pages.iter().filter(|(k, _)| k.starts_with("take-back-lapsed/")).collect();
            assert!(told.len() == 1 && told[0].1.body.contains(why) && told[0].1.body.contains("asked by a-seat"), "{told:?}");
            assert!(!take_back_path(&s).exists() && !host.added().contains(&OLD.to_owned()), "dropped, and nothing went back");
            let _ = std::fs::remove_dir_all(&root);
        }
    }

    /// The front that stands cannot. danger: reached-people: landings and every timed duty stop, and nobody hears of
    /// it.
    #[test]
    fn a_standing_look_loop_is_told_to_the_land_lead_once_until_it_moves_again() {
        let root = test_dir();
        let board = root.join("board.json");
        let mut s = make_settings(&root, LIVE);
        s.watch.look_board = Some(board.clone());
        s.watch.board_page_s = 300;
        let mut state = FollowState::default();
        let mut look = |wrote: Option<u64>, now: u64| {
            write_file(&board, &wrote.map_or("{".to_owned(), |at| serde_json::json!({"at": at as f64 + 0.5}).to_string()));
            tell_board(&s, &mut state, now);
            (state.owed_pages.len(), state.owed_pages.values().next().map(|p| p.body.clone()).unwrap_or_default())
        };
        assert_eq!(look(Some(NOW - 290), NOW).0, 0);
        let (n, said) = look(Some(NOW - 301), NOW);
        assert!(n == 1 && said.contains("look loop stands since") && said.contains("(5 minutes)"), "{said}");
        assert_eq!((look(Some(NOW - 200), NOW + 300).0, look(None, NOW + 600).0), (1, 1), "still standing, then unread: neither a second page nor its end");
        assert_eq!(look(Some(NOW + 880), NOW + 900).0, 0);
        let _ = std::fs::remove_dir_all(&root);
    }

    /// The rollback: with release.follow.prebuild_during_watch off the open watch only holds, as before.
    #[test]
    fn prebuild_during_watch_off_holds_without_a_build() {
        let root = test_dir();
        let s = ReleaseFollowerSettings { prebuild_during_watch: false, ..watched(&root) };
        let mut host = PrebuildHost::new(SETTLED);
        let said = run_tick(&s, &mut host, NOW).expect("a hold");
        assert!(said.starts_with("hold: last flip 400 s ago") && !said.contains("pre-build"), "{said}");
        assert!(host.submits().is_empty() && host.added().is_empty(), "{:?}", host.calls);
        let _ = std::fs::remove_dir_all(&root);
    }

    /// 12:54:47 incident + immediate-tip prebuild: when main tip is ahead of the quiet pick and still inside
    /// quiet_s during a watch, never pre-build the dead-on-arrival ancestor behind it — pre-build TIP immediately
    /// as a cache instead, and do not submit a second time once TIP settles.
    #[test]
    fn prebuild_skips_dead_on_arrival_ancestor_behind_unquiet_tip() {
        struct UnquietTipHost { tip_at: u64, inner: PrebuildHost }
        impl Host for UnquietTipHost {
            fn run(&mut self, argv: &[String], cwd: &Path) -> (i32, String) {
                let has = |w: &str| argv.iter().any(|a| a == w);
                if has("log") && has(TIP) {
                    self.inner.calls.push(argv.to_vec());
                    return (0, format!("{}\n", self.tip_at));
                }
                self.inner.run(argv, cwd)
            }
            fn sleep(&mut self, secs: u64) { self.inner.sleep(secs); }
            front_process!(inner);
        }
        let root = test_dir();
        let s = ReleaseFollowerSettings { quiet_s: 120, ..watched(&root) };
        let mut host = UnquietTipHost {
            tip_at: NOW - 60,
            inner: PrebuildHost { tip: TIP, ..PrebuildHost::new(SETTLED) },
        };
        let said1 = run_tick(&s, &mut host, NOW).expect("hold with immediate tip prebuild");
        let submits1 = host.inner.submits();
        assert_eq!(submits1.len(), 1, "must pre-build unquiet tip immediately, not skip it: {said1}");
        assert!(submits1[0].starts_with(&format!("current-follow-{TIP}-")), "must pre-build TIP, never dead-on-arrival ancestor SETTLED: {submits1:?}");
        assert!(host.inner.added().is_empty() && !host.inner.swapped_or_waited());
        assert_eq!(load_state(&s.estate_root.join("follow-state.json")).unwrap().prebuild.as_ref().map(|p| p.sha.as_str()), Some(TIP));

        // Once TIP settles past quiet_s during the same watch, do not submit a duplicate build.
        host.inner.settled = TIP;
        let said2 = run_tick(&s, &mut host, NOW + 61).expect("hold with cached tip prebuild");
        assert_eq!(host.inner.submits().len(), 1, "must not double-submit already pre-built TIP: {said2}");
        assert!(said2.contains("pre-built meanwhile"), "{said2}");
        let _ = std::fs::remove_dir_all(&root);
    }

    /// Follow-up cure: a build is only a cache, so pre-building an unquiet tip during an open watch starts
    /// immediately (saving quiet_s = 300 s and preventing empty pre-builds on a busy main), and quiet_s does not hold
    /// the flip of what is built once the watch closes.
    #[test]
    fn unquiet_tip_prebuilds_immediately_during_watch_and_flips_as_the_watch_ends() {
        struct TimedTipHost { tip_at: u64, inner: PrebuildHost }
        impl Host for TimedTipHost {
            fn run(&mut self, argv: &[String], cwd: &Path) -> (i32, String) {
                let has = |w: &str| argv.iter().any(|a| a == w);
                if has("log") && has(self.inner.tip) {
                    self.inner.calls.push(argv.to_vec());
                    return (0, format!("{}\n", self.tip_at));
                }
                self.inner.run(argv, cwd)
            }
            fn sleep(&mut self, secs: u64) { self.inner.sleep(secs); }
            front_process!(inner);
        }
        let root = test_dir();
        // watched() arms at NOW - 100 with window_s = 1200 => watch ends at NOW + 1100.
        let s = ReleaseFollowerSettings { quiet_s: 300, ..watched(&root) };
        let tip_at = NOW + 980; // 20 s old at NOW + 1000; settles at NOW + 1280.
        let mut host = TimedTipHost {
            tip_at,
            inner: PrebuildHost { tip: TIP, ..PrebuildHost::new(LIVE) },
        };

        // Tick at NOW + 1000 (watch open, TIP is only 20 s old < quiet_s 300): pre-build TIP immediately, no flip.
        let said1 = run_tick(&s, &mut host, NOW + 1000).expect("hold with immediate prebuild");
        let built = host.inner.submits();
        assert_eq!(built.len(), 1, "unquiet tip (20 s < quiet_s 300) must pre-build immediately: {said1}");
        assert!(built[0].starts_with(&format!("current-follow-{TIP}-")), "{built:?}");
        assert!(host.inner.added().is_empty() && !host.inner.swapped_or_waited());
        assert_eq!(load_state(&s.estate_root.join("follow-state.json")).unwrap().prebuild.as_ref().map(|p| p.sha.as_str()), Some(TIP));

        // Tick at NOW + 1101: the watch passes, TIP is only 121 s old, and its build is replayed without waiting.
        let said3 = run_tick(&s, &mut host, NOW + 1101).expect_err("fixture publishes no artifacts");
        assert_eq!(host.inner.added(), vec![TIP.to_owned()], "{said3}");
        assert_eq!(host.inner.submits().last(), Some(&built[0]), "flip must replay the pre-built key");
        assert!(
            !host.inner.calls.iter().any(|a| a.first().is_some_and(|w| w == "fab") && a.iter().any(|w| w == "wait")),
            "finished pre-build must never call fab job wait: {:?}",
            host.inner.calls
        );
        let pick = &status(&s, NOW).unwrap()["last_follow_decision"];
        assert_eq!(pick["prebuild_selected"], true);
        assert_eq!(pick["candidate"], TIP);
        let _ = std::fs::remove_dir_all(&root);
    }

    /// An hour of that main: every watch ends in a flip of the one head built during it, and nothing is cancelled.
    #[test]
    fn a_main_that_moves_every_minute_still_flips_after_each_watch_with_one_build_each() {
        /// Main's newest commit is named by its minute, and so is as old as the seconds past it.
        struct BusyHost { now: u64, inner: PrebuildHost }
        fn head(minute: u64) -> String { format!("{minute:040x}") }
        impl Host for BusyHost {
            fn run(&mut self, argv: &[String], cwd: &Path) -> (i32, String) {
                let has = |w: &str| argv.iter().any(|a| a == w);
                let said = if has("rev-parse") || (has("rev-list") && has("--topo-order")) { head(self.now / 60) }
                    else if has("rev-list") && has("-1") { head((self.now - 300) / 60) }
                    else if has("log") && has("--format=%ct") { u64::from_str_radix(argv.last().unwrap(), 16).map_or(NOW - 4000, |minute| minute * 60).to_string() }
                    else { return self.inner.run(argv, cwd) };
                (0, said)
            }
            fn sleep(&mut self, _: u64) {}
            front_process!(inner);
        }
        let root = test_dir();
        let mut s = ReleaseFollowerSettings { quiet_s: 300, ..watched(&root) };
        let path = s.estate_root.join("follow-state.json");
        let start = NOW - 100;
        let mut host = BusyHost { now: start, inner: PrebuildHost::new(LIVE) };
        let (mut flips, mut submits) = (Vec::new(), 0);
        for now in (start..=start + 3600).step_by(TICK_S as usize) {
            host.now = now;
            let said = run_tick(&s, &mut host, now);
            let Some(flipped) = host.inner.added().get(flips.len()).cloned() else {
                assert!(said.as_ref().is_ok_and(|l| l.starts_with("hold:")), "{said:?}");
                // One build while the watch is open, whatever has landed since.
                assert_eq!(host.inner.submits().len(), submits + 1, "{said:?}");
                continue;
            };
            // The flip replays the key of the build that ran, and is the head that was main's when it began.
            let built = host.inner.submits();
            assert_eq!(built.len(), submits + 2, "{said:?}");
            assert_eq!(built[submits], built[submits + 1]);
            assert!(built[submits].contains(&flipped), "{built:?} {flipped}");
            submits += 2;
            flips.push(flipped.clone());
            // The fixture publishes no artifacts: say what a green flip leaves.
            s = ReleaseFollowerSettings { quiet_s: s.quiet_s, min_interval_s: s.min_interval_s, watch: s.watch.clone(), ..make_settings(&root, &flipped) };
            let mut state = load_state(&path).unwrap();
            assert!(state.prebuild.is_none());
            state.watch = Some(watch_on(&flipped, LIVE, now));
            state.last_flip_at = Some(now);
            save_state(&path, &state).unwrap();
        }
        assert_eq!(flips.len(), 3, "a watch of 1200 s ends three times in the hour: {flips:?}");
        assert!(host.inner.cancelled().is_empty(), "{:?}", host.inner.cancelled());
        let _ = std::fs::remove_dir_all(&root);
    }

    /// The land engine takes a change out of main in a commit that says so only in its own record, not in git's words. The two
    /// take-outs below are what the engine wrote through its own door (Door::undo) in a store of its own, with the commits
    /// named {gone}: a change taken out for a red test, and that take-out taken out by a word.
    #[test]
    fn a_take_out_of_the_land_engine_keeps_the_head_it_was_in_from_going_live() {
        const LANDED: &str = r#"land lane/bad-1223

Land-Record: {"change":"lane/bad-1223","author":"ann","asked_at_ms":12,"undoes":null,"because":null}"#;
        const OUT: &str = r#"take out lane/bad-1223: lib suite works is red

Land-Record: {"change":"undo {gone} of lane/bad-1223","author":"ann","asked_at_ms":34,"undoes":"lane/bad-1223","because":{"test":["lib","suite","works"]}}"#;
        const BACK: &str = r#"take out undo {landed} of lane/bad-1223: ann said so

Land-Record: {"change":"undo {gone} of undo {landed} of lane/bad-1223","author":"ann","asked_at_ms":48,"undoes":"undo {landed} of lane/bad-1223","because":{"word":{"by":"ann","why":"it is slow"}}}"#;
        let repo = test_dir().join("main");
        std::fs::create_dir_all(&repo).unwrap();
        git(&mut RealGit, &repo, &["init", "-q", "."]).unwrap();
        let commit = |message: &str| {
            git(&mut RealGit, &repo, &["-c", "user.name=t", "-c", "user.email=t@example.invalid", "commit", "-q", "--allow-empty", "-m", message]).unwrap();
            git(&mut RealGit, &repo, &["rev-parse", "HEAD"]).unwrap()
        };
        let [live, landed, head] = ["live", LANDED, "land another"].map(commit);
        let out = commit(&OUT.replace("{gone}", &landed));
        let after = commit("land a third");
        let back = commit(&BACK.replace("{gone}", &out).replace("{landed}", &landed));
        let since = |live: &str, head: &str, tip: &str| reverted_since(&mut RealGit, &repo, live, head, tip).unwrap();
        let took_back = |sha: &str| Some(format!("main took {} back since", short(sha)));
        for tip in [&out, &after] { assert_eq!(since(&live, &head, tip), took_back(&landed)); }
        assert_eq!(since(&landed, &head, &after), None, "live runs the change already: this head does not bring it");
        assert_eq!(since(&live, &live, &head), None, "a landing takes nothing back");
        assert_eq!(since(&live, &head, &back), None, "the take-out was taken out: main carries the change");
        // It lacks the change, and brings nothing.
        assert_eq!(since(&live, &after, &back), None, "a take-out adds nothing that could be taken back");
        let again = commit(&format!("Revert \"take out lane/bad-1223\"\n\nThis reverts commit {out}.\n"));
        assert_eq!(since(&live, &after, &again), None, "nor when git's words undo it");
        // The taken-out lane comes back cured, and its landing names the take-out it brings back, or the lane reverted it itself:
        // the first landing stays out. danger: release: a head with the broken first landing reads as sound.
        git(&mut RealGit, &repo, &["reset", "-q", "--hard", &after]).unwrap();
        let named = format!("land lane/bad-1223\n\nThis reverts commit {out}.\n\nLand-Record: {}", LANDED.split_once("Land-Record: ").unwrap().1);
        git(&mut RealGit, &repo, &["checkout", "-q", "-b", "returns"]).unwrap();
        let own = commit(&format!("Revert \"take out lane/bad-1223\"\n\nThis reverts commit {out}.\n"));
        git(&mut RealGit, &repo, &["checkout", "-q", "-"]).unwrap();
        for by_lane in [false, true] {
            let returned = if by_lane {
                git(&mut RealGit, &repo, &["-c", "user.name=t", "-c", "user.email=t@example.invalid", "merge", "-q", "--no-ff", "-m", LANDED, &own]).unwrap();
                git(&mut RealGit, &repo, &["rev-parse", "HEAD"]).unwrap()
            } else { commit(&named) };
            let last = commit("land one more");
            for sha in [&landed, &head] { assert_eq!(since(&live, sha, &last), took_back(&landed), "by_lane {by_lane}: it holds the first landing and not the return"); }
            for sha in [&out, &after, &returned, &last] { assert_eq!(since(&live, sha, &last), None, "by_lane {by_lane}: out, or back and cured"); }
            // A row about the change holds on: the return brought it back, and only the row's cure says that it is sound.
            let row = |cure: Option<&String>| Ok(vec![release_follow_rows::Row { bad: Some(landed.clone()), cure: cure.cloned(), actor: "a".into(), reason: "b".into(), at: 1, until: 2 }]);
            assert!(release_follow_rows::refuses(&row(None), &mut RealGit, &repo, &after).is_none() && release_follow_rows::refuses(&row(None), &mut RealGit, &repo, &last).is_some());
            assert!(release_follow_rows::refuses(&row(Some(&returned)), &mut RealGit, &repo, &last).is_none());
            git(&mut RealGit, &repo, &["reset", "-q", "--hard", &after]).unwrap();
        }
        git(&mut RealGit, &repo, &["reset", "-q", "--hard", &back]).unwrap();
        // A record that does not read may be a take-out of anything: the head waits, whatever it carries.
        let whole = OUT.replace("{gone}", &landed);
        for unread in [whole[..whole.len() - 9].to_owned(), whole.replace(&landed, "abc"), whole.replace(r#""undoes":"lane/bad"#, r#""undoes":"lane/other"#)] {
            let tip = commit(&unread);
            let said = since(&live, &back, &tip).expect("held");
            assert!(said.contains(short(&tip)) && said.contains("does not read"), "{said}");
            git(&mut RealGit, &repo, &["reset", "-q", "--hard", &back]).unwrap();
        }
        let _ = std::fs::remove_dir_all(repo.parent().unwrap());
    }

    /// A pre-build that ended red does not hold the rest of its watch: main's newer tip is built instead.
    #[test]
    fn a_red_prebuild_gives_way_to_the_newer_tip() {
        struct RedHost { inner: PrebuildHost }
        impl Host for RedHost {
            fn run(&mut self, argv: &[String], cwd: &Path) -> (i32, String) {
                let (code, said) = self.inner.run(argv, cwd);
                (code, if argv.iter().any(|a| a == "get") { said.replace("SUCCEEDED", "FAILED") } else { said })
            }
            fn sleep(&mut self, _: u64) {}
            front_process!(inner);
        }
        let root = test_dir();
        let s = watched(&root);
        run_tick(&s, &mut PrebuildHost::new(SETTLED), NOW).unwrap();
        let mut host = RedHost { inner: PrebuildHost { tip: TIP, ..PrebuildHost::new(SETTLED) } };
        let said = run_tick(&s, &mut host, NOW + 600).unwrap();
        assert!(said.contains("its build ended red"), "{said}");
        assert_eq!(load_state(&s.estate_root.join("follow-state.json")).unwrap().prebuild.unwrap().sha, TIP);
        let _ = std::fs::remove_dir_all(&root);
    }

    /// Hard invariants: dropping quiet_s from watch pre-build must NEVER bypass state.tried, carries_live,
    /// or enabled — a rolled-back tip or one not carrying live is never pre-built.
    #[test]
    fn unquiet_tip_prebuild_still_refuses_tried_and_non_ancestor_tips() {
        struct GuardHost { tip_at: u64, tip_ancestor_rc: i32, inner: PrebuildHost }
        impl Host for GuardHost {
            fn run(&mut self, argv: &[String], cwd: &Path) -> (i32, String) {
                let has = |w: &str| argv.iter().any(|a| a == w);
                if has("merge-base") && has("--is-ancestor") && argv.last().is_some_and(|a| a == self.inner.tip) {
                    self.inner.calls.push(argv.to_vec());
                    return (self.tip_ancestor_rc, String::new());
                }
                if has("log") && has(self.inner.tip) {
                    self.inner.calls.push(argv.to_vec());
                    return (0, format!("{}\n", self.tip_at));
                }
                self.inner.run(argv, cwd)
            }
            fn sleep(&mut self, secs: u64) { self.inner.sleep(secs); }
            front_process!(inner);
        }

        // 1. Tip in state.tried must NEVER be pre-built.
        let root_tried = test_dir();
        let s_tried = ReleaseFollowerSettings { quiet_s: 300, ..watched(&root_tried) };
        let path_tried = s_tried.estate_root.join("follow-state.json");
        let mut st = load_state(&path_tried).unwrap();
        st.tried.insert(TIP.to_owned());
        save_state(&path_tried, &st).unwrap();
        let mut host_tried = GuardHost {
            tip_at: NOW - 20,
            tip_ancestor_rc: 0,
            inner: PrebuildHost { tip: TIP, ..PrebuildHost::new(SETTLED) },
        };
        let said_tried = run_tick(&s_tried, &mut host_tried, NOW).expect("hold");
        assert!(host_tried.inner.submits().is_empty(), "tried tip must never pre-build: {said_tried}");
        assert!(load_state(&path_tried).unwrap().prebuild.is_none());

        // 2. Tip that does NOT carry live (exit 1) or whose ancestry check errors (exit 128) must NEVER be pre-built.
        for rc in [1, 128] {
            let root_anc = test_dir();
            let s_anc = ReleaseFollowerSettings { quiet_s: 300, ..watched(&root_anc) };
            let mut host_anc = GuardHost {
                tip_at: NOW - 20,
                tip_ancestor_rc: rc,
                inner: PrebuildHost { tip: TIP, ..PrebuildHost::new(SETTLED) },
            };
            let said_anc = run_tick(&s_anc, &mut host_anc, NOW).expect("hold");
            assert!(host_anc.inner.submits().is_empty(), "tip with merge-base rc={rc} must never pre-build: {said_anc}");
            assert!(load_state(&s_anc.estate_root.join("follow-state.json")).unwrap().prebuild.is_none());
            let _ = std::fs::remove_dir_all(&root_anc);
        }

        // 3. Follower disabled (enabled: false) must NEVER pre-build.
        let root_off = test_dir();
        let s_off = ReleaseFollowerSettings { enabled: false, quiet_s: 300, ..watched(&root_off) };
        let mut host_off = GuardHost {
            tip_at: NOW - 20,
            tip_ancestor_rc: 0,
            inner: PrebuildHost { tip: TIP, ..PrebuildHost::new(SETTLED) },
        };
        let said_off = run_tick(&s_off, &mut host_off, NOW).expect("hold");
        assert!(host_off.inner.submits().is_empty(), "disabled follower must never pre-build: {said_off}");
        assert!(load_state(&s_off.estate_root.join("follow-state.json")).unwrap().prebuild.is_none());

        for d in [root_tried, root_off] {
            let _ = std::fs::remove_dir_all(&d);
        }
    }

    struct UrgentPrebuildHost {
        inner: PrebuildHost,
        cancel_rc: i32,
    }

    impl UrgentPrebuildHost {
        fn new(tip: &'static str, settled: &'static str, job: &'static str) -> Self {
            Self {
                inner: PrebuildHost { tip, job, ..PrebuildHost::new(settled) },
                cancel_rc: 0,
            }
        }
        fn cancel_pos(&self, job: &str) -> Option<usize> {
            self.inner.calls.iter().position(|a| {
                a.first().is_some_and(|w| w == "fab")
                    && a.get(1).is_some_and(|w| w == "job")
                    && a.get(2).is_some_and(|w| w == "cancel")
                    && a.get(3).is_some_and(|w| w == job)
            })
        }
        fn submit_pos(&self, sha: &str) -> Option<usize> {
            let prefix = format!("current-follow-{sha}-");
            self.inner.calls.iter().position(|a| {
                a.first().is_some_and(|w| w == "fab")
                    && a.get(1).is_some_and(|w| w == "test")
                    && a.windows(2).any(|w| w[0] == "--key" && w[1].starts_with(&prefix))
            })
        }
    }

    impl Host for UrgentPrebuildHost {
        fn run(&mut self, argv: &[String], cwd: &Path) -> (i32, String) {
            let has = |w: &str| argv.iter().any(|a| a == w);
            if argv.first().is_some_and(|w| w == "fab") && has("cancel") {
                self.inner.calls.push(argv.to_vec());
                return (self.cancel_rc, String::new());
            }
            if has("rev-list") && has("--first-parent") && !has("-1") && !has("--reverse") && !has("--topo-order") && !has("--count") {
                self.inner.calls.push(argv.to_vec());
                return (0, format!("{TIP}\n{P0}\n{SETTLED}\n"));
            }
            self.inner.run(argv, cwd)
        }
        fn sleep(&mut self, secs: u64) { self.inner.sleep(secs); }
        fn front_stats(&mut self, _: &Path) -> Result<serde_json::Value, String> { Ok(serde_json::json!({"pid": 7, "uptime_s": 400})) }
        front_process!(inner);
    }

    /// [`UrgentPrebuildHost`] whose release build still runs.
    struct Building { inner: UrgentPrebuildHost }

    impl Host for Building {
        fn run(&mut self, argv: &[String], cwd: &Path) -> (i32, String) {
            let said = self.inner.run(argv, cwd);
            if argv.first().is_some_and(|w| w == "fab") && argv.iter().any(|w| w == "get") {
                return (0, said.1.replace("\"terminal\":true", "\"terminal\":false").replace("SUCCEEDED", "RUNNING"));
            }
            said
        }
        fn sleep(&mut self, secs: u64) { self.inner.sleep(secs); }
        fn front_stats(&mut self, sock: &Path) -> Result<serde_json::Value, String> { self.inner.front_stats(sock) }
        front_process!(inner);
    }

    /// [`watched`], and that release has stood: every bar judged it and min_interval_s is over, so the next one may build.
    fn stood(root: &Path) -> ReleaseFollowerSettings {
        let mut s = watched(root);
        s.min_interval_s = 0;
        s.watch.health = release_follow_watch::HealthBars { samples: 1, p95_ms: 1e9, ..Default::default() };
        let path = s.estate_root.join("follow-state.json");
        let mut state = load_state(&path).expect("state");
        state.watch.as_mut().expect("a watch").health.latency_judged = true;
        state.watch.as_mut().expect("a watch").health.errors_judged = true;
        save_state(&path, &state).expect("seed state");
        s
    }

    /// The build runs beside the watch: a breach meanwhile takes the release back, and with none the first tick after
    /// the build flips without a wait.
    #[test]
    fn a_build_runs_while_the_watch_goes_on_judging_the_live_release() {
        for breach in [true, false] {
            let root = test_dir();
            let s = stood(&root);
            let path = s.estate_root.join("follow-state.json");
            let mut host = Building { inner: UrgentPrebuildHost::new(TIP, SETTLED, JOB) };
            for at in [NOW, NOW + 300] {
                let said = run_tick(&s, &mut host, at);
                assert!(!host.inner.inner.swapped_or_waited(), "the tick must not wait for the build: {said:?}");
                assert!(said.as_ref().is_ok_and(|l| l.starts_with("yield: ") && l.contains(JOB)), "{said:?}");
                let state = load_state(&path).unwrap();
                assert!(state.watch.is_some_and(|w| w.sha == LIVE) && state.build_wait_s.is_empty());
                assert_eq!(state.prebuild.map(|p| p.sha).as_deref(), Some(SETTLED), "a cure can cancel it");
            }
            let mut host = UrgentPrebuildHost::new(TIP, SETTLED, JOB);
            (host.inner.restarts, host.inner.refuse_worktree) = (u64::from(breach), breach);
            let said = run_tick(&s, &mut host, NOW + 600).expect_err("the fixture completes neither flip");
            assert_eq!(said.contains("the front crashed"), breach, "{said}");
            assert_eq!(host.inner.added(), [if breach { OLD } else { SETTLED }], "{said}");
            assert!(!host.inner.swapped_or_waited(), "{said}");
            let _ = std::fs::remove_dir_all(&root);
        }
    }

    /// The next release pays no wait for the timer: the tick that leaves its build running asks to be woken when that very job ends.
    #[test]
    fn a_tick_that_leaves_a_build_running_is_woken_when_it_ends() {
        struct Woken { inner: Building, asked: Vec<String> }
        impl Host for Woken {
            fn run(&mut self, argv: &[String], cwd: &Path) -> (i32, String) { self.inner.run(argv, cwd) }
            fn sleep(&mut self, secs: u64) { self.inner.sleep(secs); }
            fn front_stats(&mut self, sock: &Path) -> Result<serde_json::Value, String> { self.inner.front_stats(sock) }
            fn wake_when_built(&mut self, _: &str, job: &str) -> Result<bool, String> { self.asked.push(job.to_owned()); Ok(true) }
            front_process!(inner);
        }
        let root = test_dir();
        let s = stood(&root);
        let mut host = Woken { inner: Building { inner: UrgentPrebuildHost::new(TIP, SETTLED, JOB) }, asked: Vec::new() };
        let said = run_tick(&s, &mut host, NOW).expect("the build runs on");
        assert_eq!(host.asked, [JOB], "{said}");
        assert!(said.contains("woken when it ends"), "{said}");
        let words = wake_when_built_argv(CHANNEL_DEFAULT, JOB);
        assert!(words.contains(&format!("--unit={}-{JOB}", wake_unit_prefix(CHANNEL_DEFAULT))), "one unit a job: {words:?}");
        assert_eq!(words[words.len() - 2..], [JOB.to_owned(), format!("{}.service", unit_base(CHANNEL_DEFAULT))], "{words:?}");
        let _ = std::fs::remove_dir_all(&root);
    }

    /// A cure that replaces a release its watch never judged says so on the record and to the land lead; one that was judged
    /// so far is only cut.
    #[test]
    fn a_cure_that_cuts_a_watch_which_judged_nothing_pages() {
        let root = test_dir();
        let mut s = watched(&root);
        s.watch = WatchSettings { health: release_follow_watch::HealthBars::default(), ..WatchSettings::off() };
        for judged in [false, true] {
            let pages = !judged;
            let mut open = watch_on(LIVE, OLD, NOW - 1300);
            open.health.latency_judged = judged;
            let mut state = FollowState { watch: Some(open), ..FollowState::default() };
            arm_watch(&s, &mut state, Some(watch_on(TIP, LIVE, NOW)), NOW);
            let end = state.watch_ends.last().expect("an end");
            assert_eq!((end.outcome == WatchOutcome::NotJudged, end.ended_at), (pages, NOW), "judged {judged}");
            let page = state.owed_pages.get(&format!("release-not-judged/{}-{}", short(LIVE), NOW - 1300));
            assert_eq!(page.is_some_and(|p| p.body.contains("1300 s after its flip")), pages, "{:?}", state.owed_pages);
        }
    }

    /// The same guarantee when another hand flips the front under an open watch (a hand mint, a later flip this follower did
    /// not make): the tick finds the watched release no longer live and closes the watch; one that judged nothing is recorded
    /// not judged and pages, and one already judged is only cut.
    #[test]
    fn a_flip_of_another_hand_that_cuts_a_watch_which_judged_nothing_pages_too() {
        let root = test_dir();
        let mut s = watched(&root);
        s.watch = WatchSettings { health: release_follow_watch::HealthBars::default(), ..WatchSettings::off() };
        let lock = InheritedLock::try_exclusive(&root.join("follow.lock")).expect("lock");
        struct NoHost;
        impl Host for NoHost {
            fn run(&mut self, _argv: &[String], _cwd: &Path) -> (i32, String) { (0, String::new()) }
            fn run_fenced(&mut self, _argv: &[String], _cwd: &Path, _lock: &InheritedLock) -> (i32, String) { (0, String::new()) }
            fn run_fenced_within(&mut self, _argv: &[String], _cwd: &Path, _lock: &InheritedLock, _limit_s: u64) -> (i32, String) { (0, String::new()) }
            fn sleep(&mut self, _secs: u64) {}
            front_process!(none);
        }
        for judged in [false, true] {
            let pages = !judged;
            let mut open = watch_on(LIVE, OLD, NOW - 1300);
            open.health.latency_judged = judged;
            let mut state = FollowState { watch: Some(open), ..FollowState::default() };
            let (note, reverted) = watch_tick(&s, &mut NoHost, &lock, &mut state, TIP, None, None, &TickClock::new(NOW));
            assert!(reverted.is_none(), "{reverted:?}");
            let end = state.watch_ends.last().expect("an end");
            assert_eq!((end.outcome == WatchOutcome::NotJudged, end.ended_at), (pages, NOW), "judged {judged}");
            let page = state.owed_pages.get(&format!("release-not-judged/{}-{}", short(LIVE), NOW - 1300));
            assert_eq!(page.is_some_and(|p| p.body.contains("1300 s after") && p.body.contains(short(TIP))), pages, "{:?}", state.owed_pages);
            assert!(note.contains("the front runs") && note.contains(short(TIP)), "{note}");
            assert_eq!(note.contains("not judged"), pages, "{note}");
        }
    }

    /// A break-glass cure targeting C while a watch pre-build for another commit B is recorded cancels B's job best-effort (a
    /// non-zero cancel exit still lets the cure proceed) and clears state.prebuild before starting C's build.
    #[test]
    fn urgent_break_glass_cancels_superseded_prebuild_before_building_cure() {
        for cancel_rc in [0, 1] {
            let root = test_dir();
            let s = watched(&root);
            let mut tick1 = UrgentPrebuildHost::new(SETTLED, SETTLED, JOB);
            run_tick(&s, &mut tick1, NOW).expect("watch hold with prebuild");
            assert_eq!(tick1.inner.submits().len(), 1);

            let req = crate::follow::BreakGlassRequest {
                sha: TIP.to_owned(),
                actor: "meta".to_owned(),
                reason: "cure while prebuild runs".to_owned(),
                ttl_secs: None,
                now: false,
                proof: None,
            };
            record_break_glass(&s, &req, NOW + 250).expect("intent");

            let mut tick2 = UrgentPrebuildHost { cancel_rc, ..UrgentPrebuildHost::new(TIP, SETTLED, JOB2) };
            let said2 = run_tick(&s, &mut tick2, NOW + 300).expect_err("fixture publishes no artifacts");
            let cancel_idx = tick2.cancel_pos(JOB).expect("must cancel superseded pre-build JOB on break-glass cure");
            let submit_idx = tick2.submit_pos(TIP).expect("must submit break-glass cure build");
            assert!(cancel_idx < submit_idx, "cancel ({cancel_idx}) must run before break-glass build submit ({submit_idx}): {:?}", tick2.inner.calls);
            assert_eq!(tick2.inner.added(), vec![TIP.to_owned()], "{said2}");
            assert!(load_state(&s.estate_root.join("follow-state.json")).unwrap().prebuild.is_none(), "stale prebuild must be cleared");
            let pick = &status(&s, NOW).unwrap()["last_follow_decision"];
            assert_eq!(pick["prebuild_selected"], false);
            assert_eq!(pick["prebuild"]["sha"], SETTLED);
            assert_eq!(pick["trigger"]["kind"], "break_glass");
            assert_eq!(pick["candidate"], TIP);
            let _ = std::fs::remove_dir_all(&root);
        }
    }

    /// When a cure targets the SAME commit already in state.prebuild,
    /// it must NOT cancel that pre-build and must reuse it (same replay key, no fab job wait).
    #[test]
    fn urgent_targeting_same_prebuild_commit_reuses_it_without_cancelling() {
        let root = test_dir();
        let s = watched(&root);
        let mut tick1 = UrgentPrebuildHost::new(SETTLED, SETTLED, JOB);
        run_tick(&s, &mut tick1, NOW).expect("watch hold with prebuild");
        let built = tick1.inner.submits();
        assert_eq!(built.len(), 1);

        let req = crate::follow::BreakGlassRequest {
            sha: SETTLED.to_owned(),
            actor: "meta".to_owned(),
            reason: "cure matches prebuild".to_owned(),
            ttl_secs: None,
            now: false,
            proof: None,
        };
        record_break_glass(&s, &req, NOW + 250).expect("intent");

        let mut tick2 = UrgentPrebuildHost::new(SETTLED, SETTLED, JOB);
        let said2 = run_tick(&s, &mut tick2, NOW + 300).expect_err("fixture publishes no artifacts");
        assert_eq!(tick2.cancel_pos(JOB), None, "matching pre-build must never be cancelled: {:?}", tick2.inner.calls);
        assert_eq!(tick2.inner.added(), vec![SETTLED.to_owned()], "{said2}");
        assert_eq!(tick2.inner.submits(), built, "cure must replay the matching pre-build key");
        assert!(
            !tick2.inner.calls.iter().any(|a| a.first().is_some_and(|w| w == "fab") && a.iter().any(|w| w == "wait")),
            "reused finished pre-build must never wait: {:?}",
            tick2.inner.calls
        );
        assert!(said2.contains("pre-built during the watch on"), "{said2}");
        assert!(load_state(&s.estate_root.join("follow-state.json")).unwrap().prebuild.is_none());
        let pick = &status(&s, NOW).unwrap()["last_follow_decision"];
        assert_eq!(pick["prebuild_selected"], true);
        assert_eq!(pick["candidate"], SETTLED);
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn watch_end_schedules_one_shot_wake_without_300s_tick_wait_and_backs_off_when_idle_or_past_deadline() {
        struct WakeHost {
            inner: PrebuildHost,
            wakes: Vec<(u64, String)>,
            tip_at: Option<u64>,
            fetch_fail: bool,
        }
        impl Host for WakeHost {
            fn run(&mut self, argv: &[String], cwd: &Path) -> (i32, String) {
                let has = |w: &str| argv.iter().any(|a| a == w);
                if self.fetch_fail && has("fetch") {
                    return (128, "fatal: network error".to_owned());
                }
                if let Some(at) = self.tip_at {
                    if has("log") && has(TIP) {
                        self.inner.calls.push(argv.to_vec());
                        return (0, format!("{at}\n"));
                    }
                }
                self.inner.run(argv, cwd)
            }
            fn sleep(&mut self, secs: u64) { self.inner.sleep(secs); }
            fn schedule_wake(&mut self, delay_s: u64, unit: &str) -> Result<bool, String> {
                self.wakes.push((delay_s, unit.to_owned()));
                Ok(true)
            }
            front_process!(inner);
        }

        let root = test_dir();
        let s = ReleaseFollowerSettings { quiet_s: 120, min_interval_s: 0, ..watched(&root) };
        // watched() armed at NOW - 100 with window_s = 1200 => watch_end = NOW + 1100.
        let watch_end = NOW + 1100;
        let mut host = WakeHost { inner: PrebuildHost::new(TIP), wakes: Vec::new(), tip_at: None, fetch_fail: false };

        // 500 s left (> TICK_S 300): regular 300 s timer will fire before watch_end, so no one-shot wake yet.
        run_tick(&s, &mut host, NOW + 600).expect("hold");
        assert!(host.wakes.is_empty(), "must not schedule wake more than TICK_S before watch_end: {:?}", host.wakes);

        // 200 s left (<= TICK_S 300) with newer tip waiting: schedule one-shot wake at watch_end + 1 (delay 201 s).
        let said = run_tick(&s, &mut host, NOW + 900).expect("hold with wake");
        assert_eq!(host.wakes, vec![(201, format!("{}-{}", wake_unit_prefix(CHANNEL_DEFAULT), watch_end + 1))], "{said}");
        assert_eq!(load_state(&s.estate_root.join("follow-state.json")).unwrap().wake_at, Some(watch_end + 1));

        // Another tick 100 s later (e.g. land kick mid-window): same wake_at already scheduled => no duplicate!
        run_tick(&s, &mut host, NOW + 1000).expect("hold");
        assert_eq!(host.wakes.len(), 1, "must not double-schedule wake for the same watch_end: {:?}", host.wakes);

        // Wake fires right at watch_end + 1 (NOW + 1101, NOT NOW + 1200!): watch passes and deploys TIP immediately!
        let _ = run_tick(&s, &mut host, watch_end + 1).expect_err("fixture publishes no artifacts");
        assert_eq!(host.inner.added(), vec![TIP.to_owned()], "must flip immediately at watch_end + 1");
        assert_eq!(host.wakes.len(), 1, "no wake scheduled when deploying");

        // Idle (tip == LIVE) inside final 300 s of watch: back off cleanly, zero wake scheduled.
        let root_idle = test_dir();
        let s_idle = watched(&root_idle);
        let mut idle_host = WakeHost { inner: PrebuildHost::new(LIVE), wakes: Vec::new(), tip_at: None, fetch_fail: false };
        run_tick(&s_idle, &mut idle_host, NOW + 950).expect("idle hold");
        assert!(idle_host.wakes.is_empty(), "idle watch must not schedule wake: {:?}", idle_host.wakes);

        // Fetch error inside final 300 s of watch: back off cleanly to periodic timer, zero wake scheduled.
        let root_err = test_dir();
        let s_err = watched(&root_err);
        let mut err_host = WakeHost { inner: PrebuildHost::new(TIP), wakes: Vec::new(), tip_at: None, fetch_fail: true };
        assert!(run_tick(&s_err, &mut err_host, NOW + 950).is_err());
        assert!(err_host.wakes.is_empty(), "error tick must not schedule fast wake: {:?}", err_host.wakes);

        // Watch breach/revert inside final 300 s: back off cleanly, zero wake scheduled.
        let root_rev = test_dir();
        let s_rev = watched(&root_rev);
        let mut rev_host = WakeHost {
            inner: PrebuildHost { restarts: 1, refuse_worktree: true, ..PrebuildHost::new(TIP) },
            wakes: Vec::new(),
            tip_at: None,
            fetch_fail: false,
        };
        assert!(run_tick(&s_rev, &mut rev_host, NOW + 950).is_err());
        assert!(rev_host.wakes.is_empty(), "revert tick must not schedule wake: {:?}", rev_host.wakes);

        // Watch closed, short quiet_s hold (50 s left <= TICK_S) with newer tip waiting: schedule wake in 51 s.
        let root_q = test_dir();
        let s_q = ReleaseFollowerSettings { quiet_s: 120, ..make_settings(&root_q, LIVE) };
        let mut q_host = WakeHost {
            inner: PrebuildHost { tip: TIP, ..PrebuildHost::new(TIP) },
            wakes: Vec::new(),
            tip_at: Some(NOW - 70),
            fetch_fail: false,
        };
        let said_q = run_tick(&s_q, &mut q_host, NOW).expect("quiet hold");
        assert_eq!(q_host.wakes, vec![(51, format!("{}-{}", wake_unit_prefix(CHANNEL_DEFAULT), NOW + 51))], "{said_q}");

        // Tried/rolled-back tip and keep_open past watch_end (now >= watch_end): zero wake (no spin-loop).
        let tried_state = FollowState {
            watch: Some(Watch { sha: LIVE.to_owned(), previous: OLD.to_owned(), armed_at: NOW - 100, flipped_at: 0, pid: 7, restarts: 0, baseline: None, points: vec![], unanswered: 0, units: vec![], unit_floor: Default::default(), unit_floor_known: true, unit_restarts: Default::default(), unit_points: Default::default(), answer_mark: None, answer_mark_up: None, answer_mark_pid: 0, answer_streak: 0, health: Default::default(), over: None, board_since: None }),
            tried: [TIP.to_owned()].into(),
            ..FollowState::default()
        };
        assert_eq!(next_wake_deadline(&s, &tried_state, LIVE, TIP, Some(100), NOW + 950), None);
        let past_watch_state = FollowState { tried: Default::default(), ..tried_state };
        assert_eq!(next_wake_deadline(&s, &past_watch_state, LIVE, TIP, Some(100), watch_end), None);
        assert_eq!(next_wake_deadline(&s, &past_watch_state, LIVE, TIP, Some(100), watch_end + 10), None);

        for d in [root, root_idle, root_err, root_rev, root_q] {
            let _ = std::fs::remove_dir_all(&d);
        }
    }

    #[test]
    fn wake_argv_uses_accurate_oneshot_transient_timer_and_nonblocking_start() {
        let args = wake_argv(201, "fleet-release-follow-wake-999");
        assert_eq!(
            args,
            vec![
                "systemd-run", "--user", "--quiet", "--collect",
                "--slice=fleet.slice",
                "--unit=fleet-release-follow-wake-999",
                "--on-active=201s",
                "--timer-property=AccuracySec=1s",
                "--",
                "systemctl", "--user", "start", "--no-block", "fleet-release-follow.service",
            ]
        );
    }

    fn toy_landing(root: &Path, log_path: &Path) -> PathBuf {
        let settings_path = root.join("toy.json");
        let settings = serde_json::json!({
            "project": {
                "name": "toy", "url": "https://example.invalid/repo", "trunk": "main",
                "secrets": [], "types": [], "test": [], "parts": [], "tests": [], "proof": "",
                "door_core_ms": 0, "chosen_core_ms": 0
            },
            "log": log_path,
            "door": {"check_ms": 1, "swaps": 1, "names": 1, "road_after": 1},
            "engine": {
                "again_ms": 1,
                "behind": {"round_ms": 1, "wall_ms": 1, "at_once": 1, "budget_ms": 1, "floor_ms": 1, "slow_ms": 1},
                "out": {"apart_ms": 1, "wall_ms": 1, "flaky": 1}
            }
        });
        std::fs::write(&settings_path, settings.to_string()).unwrap();
        settings_path
    }

    /// danger: release: the watch may pre-build a listed head with open tests, but public release still needs every answer.
    #[test]
    fn the_watch_builds_the_newest_head_whose_tests_were_all_asked_and_the_tip_where_none_is_near() {
        const LISTED: &str = "7777777777777777777777777777777777777777";
        struct MainHost { listed_at: u64, inner: PrebuildHost }
        impl Host for MainHost {
            fn run(&mut self, argv: &[String], cwd: &Path) -> (i32, String) {
                if argv.iter().any(|a| a == "--first-parent") && argv.iter().any(|a| a == "log") {
                    return (0, format!("{TIP} {}\n{LISTED} {}\n", NOW - 10, self.listed_at));
                }
                self.inner.run(argv, cwd)
            }
            fn sleep(&mut self, _: u64) {}
            front_process!(inner);
        }
        for (answer, listed_at, takes) in [("passed", NOW - 1200, LISTED), ("passed", NOW - 1300, TIP), ("failed", NOW - 1200, TIP)] {
            let root = test_dir();
            let (log, place) = (root.join("toy.jsonl"), serde_json::json!({"commit": LISTED, "tree": LISTED, "parent": LIVE}));
            let test = serde_json::json!(["part", "suite", "one"]);
            let rows = [serde_json::json!({"listed": {"place": place, "reads": [[test, null], [["part", "suite", "two"], "*"]]}}),
                serde_json::json!({"answered": {"check": {"test": test}, "place": place, "answer": answer, "runner": "r", "job": "j", "started_ms": 1, "ended_ms": 2, "core_ms": 1}})];
            let text: String = rows.iter().enumerate().map(|(n, e)| format!("{}\n", serde_json::json!({"seq": n + 1, "at_ms": listed_at * 1000, "event": e}))).collect();
            let s = ReleaseFollowerSettings { land_settings: toy_landing(&root, &log), ..watched(&root) };
            std::fs::write(&log, text).unwrap();
            let mut host = MainHost { listed_at, inner: PrebuildHost { tip: TIP, ..PrebuildHost::new(LIVE) } };
            let said = run_tick(&s, &mut host, NOW).expect("the watch holds");
            assert_eq!(load_state(&s.estate_root.join("follow-state.json")).unwrap().prebuild.map(|p| p.sha).as_deref(), Some(takes), "{answer}: {said}");
            assert_eq!(said.contains("no red; 1 test without an answer at this head"), takes == LISTED, "{said}");
            let _ = std::fs::remove_dir_all(&root);
        }
    }

    /// danger: release: a held main is built, staged and played once in the time, and nothing live moves for it.
    #[test]
    fn a_held_main_is_rehearsed_once_in_the_time() {
        const NEXT: &str = "8f1c5d5fb1d7dbf0ceec1008f901187da4bde7ab";
        struct HeldHost { inner: PrebuildHost, main: &'static str, units: Vec<Vec<String>>, staged: Vec<String> }
        impl Host for HeldHost {
            fn run(&mut self, argv: &[String], cwd: &Path) -> (i32, String) {
                let first = argv.first().map_or("", String::as_str);
                if first == "systemd-run" {
                    self.units.push(argv.to_vec());
                    return (0, String::new());
                }
                // The staging run of the first commit goes on; the measurement ends at once.
                if argv.iter().any(|a| a == "is-active") {
                    let on = argv.iter().any(|a| a.contains(release_follow_proof::UNIT)) && self.units.iter().flatten().any(|a| a.ends_with(release_follow_proof::UNIT));
                    return if on { (0, "active\n".to_owned()) } else { (3, "inactive\n".to_owned()) };
                }
                if first == "env" && argv.iter().any(|a| a.starts_with("FAB_ARTIFACT_DIR")) {
                    for name in ["fleetd", "fabd", "fab-gate-mint", "fleet-land"] {
                        let path = cwd.join(".fab-artifacts").join(JOB).join("out").join(name);
                        write_file(&path, "x");
                        std::fs::set_permissions(&path, std::os::unix::fs::PermissionsExt::from_mode(0o755)).unwrap();
                    }
                    return (0, format!("fab: artifacts in .fab-artifacts/{JOB}\n"));
                }
                if argv.get(1).is_some_and(|w| w == "scripts/stage-fleetd") {
                    let rel = PathBuf::from(argv.last().expect("a release"));
                    write_file(&rel.join("bin/fleetd"), "x");
                    write_file(&rel.join("lander/release-cost-live"), "x");
                    self.staged.push(rel.file_name().unwrap().to_string_lossy().into_owned());
                    return (0, String::new());
                }
                if argv.iter().any(|a| a == "origin/main") && !argv.iter().any(|a| a == "fetch") { return (0, format!("{}\n", self.main)); }
                if argv.iter().any(|a| a == "--first-parent") && !argv.iter().any(|a| a == "--count") { return (0, format!("{}\n", self.main)); }
                self.inner.run(argv, cwd)
            }
            fn sleep(&mut self, _: u64) {}
            front_process!(inner);
        }
        let root = test_dir();
        let s = ReleaseFollowerSettings { hold_rehearsal_s: 7200, cost_cleanroom: true, ..watched(&root) };
        write_file(&s.estate_root.join("not-without/row.json"), &serde_json::json!({"bad": OLD, "cure": null, "actor": "a", "reason": "stay", "at": NOW, "until": NOW + 86_400}).to_string());
        let mut host = HeldHost { inner: PrebuildHost::new(TIP), main: TIP, units: Vec::new(), staged: Vec::new() };
        for (after, main, staged) in [(0, TIP, vec![TIP]), (TICK_S, NEXT, vec![TIP]), (7199, NEXT, vec![TIP]), (7200, NEXT, vec![TIP, NEXT])] {
            host.main = main;
            let said = run_tick(&s, &mut host, NOW + after).unwrap_or_else(|e| e);
            assert_eq!(host.staged, staged, "{after} s: {said}");
            assert_eq!(front_live_sha(&s).as_deref(), Ok(LIVE), "{said}");
        }
        let started = |unit: &str| host.units.iter().filter(|a| a.contains(&format!("--unit={unit}"))).count();
        assert_eq!((started(crate::release_follow_cost::UNIT), started(release_follow_proof::UNIT)), (2, 1), "the run of the first is still awaited: {:?}", host.units);
        assert!(!host.inner.calls.iter().any(|a| a.iter().any(|w| w == "scripts/front-swap") || a.get(2).is_some_and(|w| w == "wait" || w == "cancel")), "{:?}", host.inner.calls);
        assert!(load_state(&s.estate_root.join("follow-state.json")).unwrap().release_proof.starts.is_empty(), "the live release's own proofs are not spent");
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn the_status_line_names_the_rehearsal_of_a_hold_and_no_stale_one() {
        let root = test_dir();
        let s = ReleaseFollowerSettings { hold_rehearsal_s: 7200, ..watched(&root) };
        write_file(&s.estate_root.join("not-without/row.json"), &serde_json::json!({"bad": OLD, "cure": null, "actor": "a", "reason": "stay", "at": NOW, "until": NOW + 86_400}).to_string());
        let place = |at: u64| save_state(&s.estate_root.join("follow-state.json"), &FollowState {
            rehearsal: Some(Rehearsal { sha: TIP.to_owned(), beside: LIVE.to_owned(), at, staged: true }), ..FollowState::default() }).expect("seed state");
        let says = |at: u64| status(&s, at).expect("status")["says"].as_str().unwrap_or_default().to_owned();
        place(NOW - 45);
        let fresh = says(NOW);
        assert!(fresh.contains(&format!("rehearsing {} beside {}", short(TIP), short(LIVE))), "{fresh}");
        assert!(fresh.contains("started") && fresh.contains("45s ago") && fresh.contains("staged"), "{fresh}");
        assert!(fresh.contains("proof not started"), "{fresh}");
        // The word the owner reads before he moves the switch: the record's own end, never the state's `settled`, which
        // stands for a pass, a red and no result alike.
        let record = s.estate_root.join(release_follow_proof::RECORD);
        let proofing = |started: u64, settled: bool| release_follow_proof::ReleaseProof { release: TIP.to_owned(), started, settled, ..Default::default() };
        let settled = |proof: release_follow_proof::ReleaseProof| save_state(&s.estate_root.join("follow-state.json"), &FollowState {
            rehearsal: Some(Rehearsal { sha: TIP.to_owned(), beside: LIVE.to_owned(), at: NOW - 45, staged: true }), release_proof: proof, ..FollowState::default() }).expect("seed state");
        let line = |started: u64, rows: &[(&'static str, u64)]| {
            settled(proofing(started, false));
            let body: String = rows.iter().map(|(end, at)| serde_json::json!({"release": TIP, "at": at, "exit": 1, "job": "job_abc123", "end": end}).to_string() + "\n").collect();
            std::fs::write(&record, body).unwrap();
            says(NOW)
        };
        // Settled stands for a pass, a red and no result alike, so each of the four has to read differently.
        assert!(line(NOW - 30, &[("pass", NOW - 30)]).contains("proof pass (job_abc123)"), "{}", says(NOW));
        assert!(line(NOW - 30, &[("red", NOW - 30)]).contains("proof red (job_abc123)"), "{}", says(NOW));
        assert!(line(NOW - 30, &[("none", NOW - 30)]).contains("proof none (job_abc123)"), "{}", says(NOW));
        // A "none" proof is retried once: during that retry the first run's row is still in the record, and reading it
        // names the dead run while the retry is live. The line reads from the run the state names.
        assert!(line(NOW - 10, &[("none", NOW - 30)]).contains("proof running"), "the retry names the dead run: {}", says(NOW));
        assert!(line(NOW - 10, &[("none", NOW - 30), ("red", NOW - 5)]).contains("proof red (job_abc123)"), "the retry's own row: {}", says(NOW));
        std::fs::remove_file(&record).unwrap();
        settled(proofing(NOW - 30, false));
        assert!(says(NOW).contains("proof running"), "{}", says(NOW));
        settled(proofing(NOW - 30, true));
        assert!(says(NOW).contains("proof left no result"), "{}", says(NOW));
        place(NOW - 7200);
        assert!(says(NOW).contains("started"), "the last second of the time is still the rehearsal");
        place(NOW - 7201);
        assert!(!says(NOW).contains("rehearsing"), "an older rehearsal names nothing: {}", says(NOW));
        std::fs::remove_dir_all(s.estate_root.join("not-without")).unwrap();
        place(NOW - 45);
        assert!(!says(NOW).contains("rehearsing"), "no row holds the switch: {}", says(NOW));
        let _ = std::fs::remove_dir_all(&root);
    }

    /// danger: release: what its own tests found broken goes to everybody.
    #[test]
    fn a_release_whose_own_tests_went_red_does_not_go_live() {
        struct MainHost { inner: PrebuildHost }
        impl Host for MainHost {
            fn run(&mut self, argv: &[String], cwd: &Path) -> (i32, String) {
                if argv.iter().any(|a| a == "--first-parent") && argv.iter().any(|a| a == "--reverse") { return (0, format!("{TIP}\n")); }
                self.inner.run(argv, cwd)
            }
            fn sleep(&mut self, _: u64) {}
            front_process!(inner);
        }
        // How many tests fail on the tip, whether they did on the live release already, and what comes of it.
        for (fails, before, stops) in [(5, false, true), (4, false, false), (5, true, false)] {
            let root = test_dir();
            let log = root.join("toy.jsonl");
            let place = |c: &str, p: &str| serde_json::json!({"commit": c, "tree": c, "parent": p});
            let landed = |c: &str, p: &str| serde_json::json!({"landed": {"change": c, "author": "a", "place": place(c, p), "touched": {"paths": [], "parts": []}, "chosen": [], "asked_at_ms": 1}});
            let ran = |n: usize, c: &str, p: &str, ok: bool| serde_json::json!({"answered": {"check": {"test": ["part", "suite", format!("t{n}")]}, "place": place(c, p),
                "answer": if ok { "passed" } else { "failed" }, "runner": "r", "job": "j", "started_ms": 1, "ended_ms": 2, "core_ms": 1}});
            let rows: Vec<serde_json::Value> = std::iter::once(landed(LIVE, OLD)).chain((0..5).map(|n| ran(n, LIVE, OLD, !before)))
                .chain([landed(TIP, LIVE)]).chain((0..5).map(|n| ran(n, TIP, LIVE, n >= fails))).collect();
            let text: String = rows.iter().enumerate().map(|(n, e)| format!("{}\n", serde_json::json!({"seq": n + 1, "at_ms": NOW * 1000, "event": e}))).collect();
            let s = ReleaseFollowerSettings { land_settings: toy_landing(&root, &log), ..watched(&root) };
            std::fs::write(&log, text).unwrap();
            let mut host = MainHost { inner: PrebuildHost { tip: TIP, ..PrebuildHost::new(LIVE) } };
            assert_eq!(red_in(&s, &mut host, LIVE, TIP).is_some(), stops, "{fails} red, before {before}");
            save_state(&s.estate_root.join("follow-state.json"), &FollowState { prebuild: Some(Prebuild { sha: TIP.to_owned(), job: None, at: NOW, watched: LIVE.to_owned() }), ..FollowState::default() }).expect("seed state");
            let said = run_tick(&s, &mut host, NOW).unwrap_or_else(|e| e);
            assert_eq!(said.contains("is not put live: 5 tests went red"), stops, "{fails} red, before {before}: {said}");
            let _ = std::fs::remove_dir_all(&root);
        }
    }

    /// danger: release: one bad hour on main shuts the way for everything that landed before it, and nobody is told.
    #[test]
    fn a_tip_kept_back_for_reds_leaves_the_way_to_an_older_commit_and_two_in_a_row_are_told_once() {
        const MID: &str = "6666666666666666666666666666666666666666";
        struct MainHost { inner: PrebuildHost }
        impl Host for MainHost {
            fn run(&mut self, argv: &[String], cwd: &Path) -> (i32, String) {
                if argv.iter().any(|a| a == "--first-parent") && argv.iter().any(|a| a == "--reverse") {
                    return (0, if argv.last().is_some_and(|a| a.ends_with(MID)) { format!("{MID}\n") } else { format!("{MID}\n{TIP}\n") });
                }
                self.inner.run(argv, cwd)
            }
            fn sleep(&mut self, _: u64) {}
            front_process!(inner);
        }
        // The commit the tests went red on, how many, whether that commit brought them itself, whether the middle one was
        // tried, how many are asked, and what is taken.
        for (broke, reds, own, tried, heads, takes) in [(TIP, 5, false, false, 40, Some(MID)), (MID, 5, false, false, 40, None), (TIP, 5, false, true, 40, None),
            (TIP, 5, false, false, 0, None), (TIP, 1, true, false, 40, Some(MID)), (MID, 1, true, false, 40, None), (MID, 1, false, false, 40, Some(TIP))] {
            let root = test_dir();
            let log = root.join("toy.jsonl");
            let place = |c: &str, p: &str| serde_json::json!({"commit": c, "tree": c, "parent": p});
            let landed = |c: &str, p: &str| serde_json::json!({"landed": {"change": c, "author": "a", "place": place(c, p), "touched": {"paths": [], "parts": []}, "chosen": [], "asked_at_ms": 1}});
            let ran = |n: usize, c: &str, p: &str, ok: bool| serde_json::json!({"answered": {"check": {"test": ["part", "suite", format!("t{n}")]}, "place": place(c, p),
                "answer": if ok { "passed" } else { "failed" }, "runner": "r", "job": "j", "started_ms": 1, "ended_ms": 2, "core_ms": 1}});
            // Every test there is, and what the commit brings: all of them where it brings its own, or one that was there.
            let listed = |c: &str, p: &str, from: usize, to: usize| serde_json::json!({"listed": {"place": place(c, p), "reads": (from..to).map(|n| serde_json::json!([["part", "suite", format!("t{n}")], null])).collect::<Vec<_>>()}});
            let new = |c: &str| if own && broke == c { (0, reds) } else { (9, 10) };
            let rows: Vec<serde_json::Value> = [listed(LIVE, OLD, if own { 9 } else { 0 }, 10), landed(LIVE, OLD), landed(MID, LIVE), listed(MID, LIVE, new(MID).0, new(MID).1)].into_iter()
                .chain((0..reds).filter(|_| broke == MID || !own).map(|n| ran(n, MID, LIVE, broke != MID)))
                .chain([landed(TIP, MID), listed(TIP, MID, new(TIP).0, new(TIP).1)]).chain((0..reds).map(|n| ran(n, TIP, MID, false))).collect();
            let text: String = rows.iter().enumerate().map(|(n, e)| format!("{}\n", serde_json::json!({"seq": n + 1, "at_ms": NOW * 1000, "event": e}))).collect();
            let s = ReleaseFollowerSettings { land_settings: toy_landing(&root, &log), stop_reds_heads: heads, ..watched(&root) };
            std::fs::write(&log, text).unwrap();
            let path = s.estate_root.join("follow-state.json");
            save_state(&path, &FollowState { tried: if tried { [MID.to_owned()].into() } else { BTreeSet::new() }, ..FollowState::default() }).expect("seed state");
            let mut host = MainHost { inner: PrebuildHost::new(TIP) };
            let mut told = Vec::new();
            for tick in 0..3 {
                let said = run_tick(&s, &mut host, NOW + tick * TICK_S).unwrap_or_else(|e| e);
                let state = load_state(&path).unwrap();
                let picked = state.last_follow_decision.as_ref().and_then(|d| d["candidate"].as_str()).map(str::to_owned);
                assert_eq!(picked.as_deref(), Some(takes.unwrap_or(TIP)), "{broke} own {own} tried {tried} heads {heads}: {said}");
                let why = if own { "1 tests that came with it are red and never passed" } else { "5 tests went red" };
                assert_eq!(said.starts_with(&format!("yield: {} is not put live: {why}", short(TIP))), takes.is_none(), "{said}");
                told.push(state.owed_pages.keys().filter(|k| k.starts_with(RED_KEY)).count());
            }
            assert_eq!(told, if takes.is_none() { [0, 1, 1] } else { [0; 3] }, "{broke} tried {tried} heads {heads}");
            let _ = std::fs::remove_dir_all(&root);
        }
    }

    // danger: release: first acceptance is neither the latest replay nor a lag sample.
    #[test]
    fn landed_to_live_uses_the_verified_gate_and_first_parent_landings_once() {
        let root = test_dir();
        let repo = root.join("repo");
        std::fs::create_dir_all(&repo).unwrap();
        let run = |args: &[&str]| git(&mut RealGit, &repo, args).unwrap();
        run(&["init", "-q", "-b", "main", "."]);
        let commit = |name: &str| {
            run(&["-c", "user.name=t", "-c", "user.email=t@example.invalid", "commit", "-q", "--allow-empty", "-m", name]);
            run(&["rev-parse", "HEAD"])
        };
        let base = commit("base");
        run(&["checkout", "-q", "-b", "side"]);
        let side = commit("side");
        run(&["checkout", "-q", "main"]);
        let middle = commit("middle");
        run(&["-c", "user.name=t", "-c", "user.email=t@example.invalid", "merge", "-q", "--no-edit", "side"]);
        let tip = run(&["rev-parse", "HEAD"]);
        let waiting = commit("still waiting");
        let unknown = commit("no landing row");
        run(&["update-ref", "refs/remotes/origin/main", &unknown]);
        let mut s = make_settings(&root, &base);
        let log = root.join("land/toy.jsonl");
        s.land_settings = toy_landing(&root, &log);
        let land = |sha: &str, at: u64| serde_json::json!({"at_ms": at, "event": {"landed": {"place": {"commit": sha}}}}).to_string();
        write_file(&log, &land(&middle, 100123));
        let mut state = FollowState::default();
        let _ = release_lag(&s, &mut RealGit, &mut state, FollowFact::Wait { why: None }, 110, 110);
        assert_eq!(state.pending_land_ms[&middle], 100123);
        // Middle rotates out; tip lands between samples.
        write_file(&log, &[land(&side, 90000), land(&tip, 110000), land(&tip, 111000), land(&waiting, 120500)].join("\n"));
        let path = s.front_state_root.join("serve-phase.json");
        let mut first = FrontIdentity { pid: 10, start_ticks: 100, boot_id: "boot".into(), restarts: 0 };
        write_file(&path, &serde_json::json!({"phase":"ready", "pid":10, "boot_id":"boot", "start_ticks":100, "since":124, "accepted_at":121.125}).to_string());
        let at = accepted_at(&path, &first, 120, 125);
        assert_eq!(at, Some(121.125));
        first.start_ticks += 1;
        assert_eq!(accepted_at(&path, &first, 120, 125), None);
        first.start_ticks -= 1;
        first.boot_id.clear();
        assert_eq!(accepted_at(&path, &first, 120, 125), None);
        state.acceptance = Some((base.clone(), tip.clone(), 120, at));
        let checkpoint = root.join("checkpoint");
        save_state(&checkpoint, &state).unwrap();
        state = load_state(&checkpoint).unwrap();
        record_acceptance(&s, &mut RealGit, &mut state);
        assert!(state.lag.as_ref().unwrap().get("pending_lands").is_none());
        state.acceptance = Some((base, tip.clone(), 420, Some(421.0)));
        record_acceptance(&s, &mut RealGit, &mut state);
        assert_eq!(state.landed_to_live.len(), 2);
        assert_eq!(state.landed_to_live[&middle], (100.123, 121.125));
        assert_eq!(state.landed_to_live[&tip], (110.0, 121.125));
        assert_eq!(state.landed_to_live_missing, 0);
        // The drop-in is back on base: the pager sees four commits, the meter only two.
        let (lag, _lock) = lag_reading(&s, &mut RealGit, &state, 500, 500).unwrap();
        assert_eq!(lag.behind, 4);
        assert_eq!(lag.pending_lands, BTreeMap::from([(waiting, 120500)]));
        assert_eq!(lag.pending_unknown, 1);
        state.acceptance = Some((tip, unknown, 500, None));
        record_acceptance(&s, &mut RealGit, &mut state);
        assert_eq!(state.landed_to_live_missing, 2);
        let _ = std::fs::remove_dir_all(&root);
    }

    // danger: release: optional observations must never gate a flip, even after a bad write.
    #[test]
    fn landed_to_live_is_optional_on_read_and_explicit_on_write() {
        for old in [serde_json::json!({}), serde_json::json!({
            "landed_to_live": {"broken": 0}, "landed_to_live_missing": "?", "acceptance": false
        })] {
            let state: FollowState = serde_json::from_value(old).unwrap();
            let disk = serde_json::to_value(state).unwrap();
            assert_eq!(disk["landed_to_live"], serde_json::json!({}));
            assert_eq!(disk["landed_to_live_missing"], 0);
        }
    }

    // danger: release: release_follower::arrivals drops compact catalog-indexed Landed rows when chosen holds integer indices
    #[test]
    fn arrivals_reads_mixed_legacy_and_compact_landed_rows() {
        use fleetd_land::kinds::{Answer, ChangeId, Check, Landed, Oid, Place, Proof, TestId};
        use fleetd_land::log::{Entry, Event, Log, Rows};

        let root = test_dir();
        let log_path = root.join("toy.jsonl");
        let settings_path = toy_landing(&root, &log_path);

        let oid = |c: char| Oid::try_from(c.to_string().repeat(40)).unwrap();
        let place = |c: char, p: char| Place { commit: oid(c), tree: oid(c), parent: oid(p) };
        let t1 = TestId::try_from(["crate-a".to_string(), "suite".into(), "a_one".into()]).unwrap();
        let t2 = TestId::try_from(["crate-a".to_string(), "suite".into(), "a_two".into()]).unwrap();

        // Write legacy rows first (inline TestId in chosen).
        let legacy = [
            Entry::new(1, 1_798_000_100_000, Event::Listed { place: place('1', 'a'), reads: vec![(t1.clone(), Some("d1".into())), (t2.clone(), Some("d2".into()))], guards: vec![], gone: vec![] }),
            Entry::new(2, 1_798_000_200_000, Event::Landed(Landed { chosen: vec![t1.clone()], ..Landed::plain(ChangeId("lane/legacy".into()), "a".into(), place('1', 'a'), 1_798_000_150_000) })),
        ];
        let mut raw = String::new();
        for e in &legacy {
            raw.push_str(&serde_json::to_string(e).unwrap());
            raw.push('\n');
        }
        std::fs::write(&log_path, raw).unwrap();

        // Append compact rows via default Rows::open (integer catalog indices in chosen + passed_batch).
        {
            let log = Rows::open(&log_path).unwrap();
            log.append_all(
                1_798_000_300_000,
                vec![
                    Event::Landed(Landed { chosen: vec![t2.clone(), t1.clone()], ..Landed::plain(ChangeId("lane/compact".into()), "b".into(), place('2', '1'), 1_798_000_250_000) }),
                    Event::Answered(Proof { check: Check::Test(t1.clone()), place: place('2', '1'), answer: Answer::Passed, inputs: Some("d1".into()), runner: "box".into(), job: "j2".into(), started_ms: 1_798_000_300_000, ended_ms: 1_798_000_300_100, core_ms: 10 , tests_ms: 0}),
                    Event::Answered(Proof { check: Check::Test(t2.clone()), place: place('2', '1'), answer: Answer::Passed, inputs: Some("d2".into()), runner: "box".into(), job: "j2".into(), started_ms: 1_798_000_300_000, ended_ms: 1_798_000_300_100, core_ms: 10 , tests_ms: 0}),
                ],
            )
            .unwrap();
        }
        let disk = std::fs::read_to_string(&log_path).unwrap();
        assert!(disk.contains("\"chosen\":[1,0]"), "compact landed row must carry catalog indices: {disk}");
        assert!(disk.contains("\"passed_batch\""), "fixture must include passed_batch: {disk}");

        let s1 = "1".repeat(40);
        let s2 = "2".repeat(40);
        let pending: BTreeSet<&str> = [s1.as_str(), s2.as_str()].into();
        let got = arrivals(&landing_times(&settings_path, &pending, ARRIVALS_TAIL), 1_798_000_500);
        assert_eq!(got.get(&s1), Some(&1_798_000_200), "legacy landed row missed: {got:?}");
        assert_eq!(got.get(&s2), Some(&1_798_000_300), "compact landed row missed: {got:?}");

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn multi_tick_dearer_kinds_on_one_release_page_under_distinct_keys() {
        use crate::release_follow_watch::{CostBars, CostByKind, Sample, WatchSettings};
        struct IdemPager { fail: bool, seen: BTreeMap<String, String>, delivered: Vec<String> }
        impl Host for IdemPager {
            front_process!(none);
            fn sleep(&mut self, _: u64) {}
            fn run(&mut self, _: &[String], _: &Path) -> (i32, String) { (0, String::new()) }
            fn page_lag(&mut self, _: &str, text: &str, key: &str) -> Result<(), String> {
                if self.fail { return Err("down".into()); }
                if let Some(prev) = self.seen.get(key) { return (prev == text).then_some(()).ok_or_else(|| format!("key reused: {key}")); }
                self.seen.insert(key.to_owned(), text.to_owned());
                self.delivered.push(key.to_owned());
                Ok(())
            }
        }
        let ws = WatchSettings { sustain_s: 300, warm_s: 420, cost: CostBars { ceiling: 4.0, x: 1.5, min_calls: 20, min_cores: 0.05 }, ..WatchSettings::off() };
        let at = |up: u64, pairs: &[(&str, u64, u64)]| Sample { pid: 7, up_s: Some(up), kinds: pairs.iter().map(|(k, n, us)| ((*k).to_owned(), [*n, n * us])).collect(), ..Sample::default() };
        let root = test_dir();
        let mut s = make_settings(&root, LIVE);
        s.page_seat = "lead".into();
        let mut c = CostByKind::default();
        assert_eq!((c.read(LIVE, &at(430, &[("chat.wait", 0, 100_000), ("task.list", 0, 100_000)]), &ws), c.read(LIVE, &at(730, &[("chat.wait", 30, 100_000), ("task.list", 30, 100_000)]), &ws)), (None, None));
        assert_eq!(c.read(TIP, &at(430, &[("chat.wait", 0, 2_000_000), ("task.list", 0, 2_000_000)]), &ws), None);
        let d1 = c.read(TIP, &at(730, &[("chat.wait", 25, 2_000_000), ("task.list", 10, 2_000_000)]), &ws).expect("tick 1 names chat.wait");
        let d2 = c.read(TIP, &at(760, &[("chat.wait", 26, 2_000_000), ("task.list", 25, 2_000_000)]), &ws).expect("tick 2 names task.list");
        // Delivered separately: distinct keys, no idempotency collision or stuck owed_pages.
        let (mut state, mut host) = (FollowState::default(), IdemPager { fail: false, seen: BTreeMap::new(), delivered: Vec::new() });
        for (d, now) in [(&d1, 1_000), (&d2, 1_030)] { let _ = name_dearer(&s, &mut host, &mut state, d, now); let _ = deliver_owed(&s, &mut host, &mut state); assert!(state.owed_pages.is_empty(), "{:?}", state.owed_pages); }
        let prefix = format!("release-dearer/{}/", short(TIP));
        assert!(host.delivered.len() == 2 && host.delivered[0] != host.delivered[1] && host.delivered.iter().all(|k| k.starts_with(&prefix)), "{:?}", host.delivered);
        // Queued while delivery is down: owe_page must keep both, then deliver both on recovery.
        let (mut state2, mut host2) = (FollowState::default(), IdemPager { fail: true, seen: BTreeMap::new(), delivered: Vec::new() });
        let _ = name_dearer(&s, &mut host2, &mut state2, &d1, 2_000);
        let _ = deliver_owed(&s, &mut host2, &mut state2);
        let _ = name_dearer(&s, &mut host2, &mut state2, &d2, 2_030);
        assert_eq!(state2.owed_pages.len(), 2, "{:?}", state2.owed_pages);
        host2.fail = false;
        let _ = deliver_owed(&s, &mut host2, &mut state2);
        assert!(state2.owed_pages.is_empty() && host2.delivered.len() == 2);
        let _ = std::fs::remove_dir_all(&root);
    }
