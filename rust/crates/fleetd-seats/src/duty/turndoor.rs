//! THE TURN DOOR: a waiting message starts the next turn of a seat that has no window.
use super::*;

/// The first words of a started turn's receipt, which the waker says in place of its own typed-line words.
const STARTED: &str = "started the next turn of";

/// The first words of the answer while a turn of the seat runs: the message goes in when it ends, so it is asked again soon.
pub const RUNS: &str = "a turn of it runs";

impl SeatsDuty {
    /// Start `seat`'s next turn on `line`, in the session it had. `Held`: not now, and the message stays owed (a turn of it
    /// runs, or somebody holds the seat). `Refused`: a start was tried and failed, in the start's own words.
    pub fn headless_turn(&self, seat: &str, line: &str) -> TypeAs {
        use crate::host::Holds as _;
        use crate::wake::relaunch::ProcessGone;
        let register = self.register();
        let record = match register.get_map(seat) {
            Ok(Some(record)) => record,
            Ok(None) => return TypeAs::Refused(format!("{seat} has no seat record")),
            Err(e) => return TypeAs::Held(format!("its seat record did not read: {e}")),
        };
        if !crate::recipe::headless(&record) {
            return TypeAs::Refused(format!("{seat} has a window: a line is typed there"));
        }
        if let Ok((Some(_), None)) = crate::record::archive_live(&self.global_dir, seat) {
            return TypeAs::Held(format!("{seat} is archived"));
        }
        if let Some(why) = crate::wake::rest::stop_words(&record) {
            return TypeAs::Held(why);
        }
        match (DutyHolds { duty: self, register: &register, now: None, asking: None }).hold_episode(seat) {
            Ok((None, _)) => {}
            Ok((Some(why), _)) => return TypeAs::Held(why),
            Err(e) => return TypeAs::Held(format!("its hold did not read: {e}")),
        }
        let running = || TypeAs::Held(format!("{RUNS}, and a message that comes meanwhile goes into the next one"));
        let census = self.walk_census();
        match crate::wake::relaunch::process_gone(seat, &record, &census, &self.proc_root) {
            ProcessGone::Gone => {}
            ProcessGone::Live => return running(),
            ProcessGone::Unknown => return TypeAs::Held(crate::wake::relaunch::unknown_why(seat, &record, &census, &self.proc_root)),
        }
        let said = as_kernel(crate::waketick::SENDER, |call| start::seat_next_turn(self, call, seat, line));
        self.invalidate_census_cache();
        match said {
            Ok(_) => TypeAs::Sent(format!("{STARTED} {seat}")),
            // Another start of it won between the look above and this one.
            Err(why) if [start::ALREADY_LIVE, start::STILL_STARTING].iter().any(|word| why.contains(word)) => running(),
            Err(why) => TypeAs::Refused(why),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    struct Estate { root: PathBuf, duty: SeatsDuty }
    impl Drop for Estate {
        fn drop(&mut self) {
            let _ = std::fs::remove_file(self.root.join("hold"));
            let _ = std::fs::remove_dir_all(&self.root);
        }
    }

    fn put(duty: &SeatsDuty, record: &Value) {
        let path = duty.register().own_path("bare");
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, record.to_string()).unwrap();
    }

    impl Estate {
        /// A windowless seat `bare` that runs a stand-in for `cli`: it notes its words and stays while `<root>/hold` stands.
        fn new(cli: &str) -> Estate {
            use std::os::unix::fs::PermissionsExt;
            let root = std::env::temp_dir().join(format!("turn-door-{cli}-{}", std::process::id()));
            let _ = std::fs::remove_dir_all(&root);
            let (global, state, wt) = (root.join("fleet/_global"), root.join("state"), root.join("wt"));
            for dir in [&global.join("seats"), &state, &wt] { std::fs::create_dir_all(dir).unwrap(); }
            let bin = root.join(cli);
            std::fs::write(&bin, format!("#!/bin/sh\nfor w in \"$@\"; do printf '%s|' \"$w\"; done | tr '\\n' ' ' >> {0}/starts\necho >> {0}/starts\nn=0\nwhile [ -e {0}/hold ] && [ $n -lt 300 ]; do sleep 0.1; n=$((n+1)); done\n", root.display())).unwrap();
            std::fs::set_permissions(&bin, std::fs::Permissions::from_mode(0o755)).unwrap();
            std::fs::write(global.join("settings.json"), json!({"seats.headless_state_root": state, "ram.work_tmp": ""}).to_string()).unwrap();
            let duty = SeatsDuty::new(&global, &state, Some(state.join("chat")));
            let record = json!({"seat": "bare", "harness": crate::recipe::VENDOR_CLI, "cli": cli, "family": cli, "pane_host": "headless",
                "agent_cmd": format!("exec {} --root-flag", bin.display()), "worktree": wt, "session": "ses-1"});
            put(&duty, &record);
            Estate { root, duty }
        }
        fn starts(&self) -> Vec<String> {
            std::fs::read_to_string(self.root.join("starts")).unwrap_or_default().lines().map(str::to_owned).collect()
        }
        fn turn(&self, line: &str) -> TypeAs { self.duty.headless_turn("bare", line) }
        /// The turn ends; the door reads it gone.
        fn ends(&self) {
            let _ = std::fs::remove_file(self.root.join("hold"));
            crate::testwait::until("the turn ended", || {
                let record = self.duty.register().get_map("bare").unwrap().unwrap();
                matches!(crate::wake::relaunch::process_gone("bare", &record, &self.duty.walk_census(), &self.duty.proc_root), crate::wake::relaunch::ProcessGone::Gone).then_some(())
            });
        }
    }

    #[test]
    fn a_message_starts_one_turn_in_the_seats_session_and_never_a_stopped_seat() {
        let e = Estate::new("codex");
        std::fs::write(e.root.join("hold"), "").unwrap();
        assert_eq!(e.turn("first message"), TypeAs::Sent("started the next turn of bare".into()));
        let starts = crate::testwait::until("the first start", || Some(e.starts()).filter(|s| !s.is_empty()));
        assert!(starts[0].starts_with("--root-flag|exec|resume|ses-1|first message"), "{starts:?}");
        assert!(matches!(e.turn("second message"), TypeAs::Held(ref w) if w.contains("a turn of it runs")));
        assert_eq!(e.starts().len(), 1);
        // It spoke in chat before it ended: that beat is no turn of it, or the next message waits 900 s.
        let beats = e.root.join("state/chat/state/seen");
        std::fs::create_dir_all(&beats).unwrap();
        std::fs::write(beats.join(format!(".seen.{}", crate::gather::seat_key("bare"))), "").unwrap();
        e.ends();
        let (seen, facts) = e.duty.verdict("bare").unwrap();
        assert_eq!(facts.program, crate::Fact::word(crate::state::NOT_RUNNING), "{}: {}", seen.state, seen.reason);
        assert_eq!(e.turn("second message"), TypeAs::Sent("started the next turn of bare".into()));
        crate::testwait::until("the second start", || (e.starts().len() == 2).then_some(()));
        e.ends();

        for (key, said) in [(crate::wake::rest::STOPPED, "stop"), ("desired_down", "down")] {
            let mut record = e.duty.register().get_map("bare").unwrap().unwrap();
            assert!(record.get(crate::wake::rest::STOPPED).is_none() || key == "desired_down");
            record.remove(crate::wake::rest::STOPPED);
            record.insert(key.into(), json!({"at": "2026-12-30T09:29:20Z", "by": "owner"}));
            put(&e.duty, &Value::Object(record));
            assert!(matches!(e.turn("third message"), TypeAs::Held(ref w) if w.contains(said)), "{key}");
        }
        assert_eq!(e.starts().len(), 2, "a stopped seat is never started");
    }

    #[test]
    fn a_claude_turn_that_ends_at_once_leaves_the_session_the_next_message_goes_on_in() {
        let mut e = Estate::new("claude");
        e.duty.timings.start_confirm_s = Some(0.0);
        let home = e.root.join("home");
        std::fs::create_dir_all(&home).unwrap();
        put(&e.duty, &json!({"seat": "bare", "harness": crate::recipe::CLAUDE_NATIVE, "claude_exe": e.root.join("claude"), "pane_host": "headless",
            "config_home": home, "worktree": e.root.join("wt"), "minted_home": {"config_home": home, "cwd": e.root.join("wt")}}));
        // The turn is over before anybody looks, as a short one is on a slow computer.
        e.duty = std::mem::replace(&mut e.duty, SeatsDuty::new(&e.root, &e.root, None)).with_runtime(PathBuf::from("/proc"), Arc::new(|_| crate::census::Census::default()), Arc::new(|| Ok(Vec::new())));
        let words = ["seat", "spawn", "bare", "--first-turn", "first message"].map(str::to_owned);
        let said = as_kernel("tester", |call| start::seat_start_verb(&e.duty, call, &words, &words[2..], StartMode::Spawn));
        assert_eq!(said["rc"], json!(0), "{said}");
        crate::testwait::until("the first turn", || Some(e.starts()).filter(|s| !s.is_empty()));
        let session = e.duty.register().get_map("bare").unwrap().unwrap()["session"].as_str().map(str::to_owned).expect("the record names the session of the first turn");
        assert!(e.starts()[0].contains(&format!("--session-id|{session}|")), "{:?}", e.starts());
        assert_eq!(e.turn("second message"), TypeAs::Sent("started the next turn of bare".into()));
        let starts = crate::testwait::until("the second turn", || Some(e.starts()).filter(|s| s.len() == 2));
        assert!(starts[1].contains(&format!("--resume|{session}|")) && starts[1].contains("second message") && !starts[1].contains("--session-id"), "{starts:?}");

        // A fresh relaunch begins a conversation: the id named for it makes it no restart of one, so it says what its plan says.
        let record = e.duty.register().get_map("bare").unwrap().unwrap();
        let turn = |dry| relaunch::build_relaunch_start(&e.duty, "bare", &record, &e.root.join("wt"), None, None, &BTreeMap::new(), dry, true).unwrap();
        let (plan, real) = (turn(true), turn(false));
        assert!(plan.session.is_none() && real.session.as_ref().is_some_and(|id| *id != session), "{:?}", real.session);
        assert_eq!(real.first_turn, plan.first_turn);
    }

    #[test]
    fn opencode_goes_on_in_its_session_by_its_run_word_and_a_start_that_cannot_be_is_refused_in_words() {
        let e = Estate::new("opencode");
        assert_eq!(e.turn("a message"), TypeAs::Sent("started the next turn of bare".into()));
        let starts = crate::testwait::until("the start", || Some(e.starts()).filter(|s| !s.is_empty()));
        assert!(starts[0].starts_with("run|--session|ses-1|--root-flag|a message"), "{starts:?}");
        e.ends();
        std::fs::remove_dir_all(e.root.join("wt")).unwrap();
        assert!(matches!(e.turn("a message"), TypeAs::Refused(ref w) if w.contains("No session was started") || w.contains("no session was started")));
    }
}
