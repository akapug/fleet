
use super::*;

const SIGNIN: &[(&str, &str, &str)] = &[
    ("cx", "codex", "Choose how you want to use Codex"),
    ("ag", "agy", "Select login method"),
    ("me", "devin", "How would you like to log in"),
];

/// What the reboot killed, per seat: `Vendor` a vendor-cli record on the named `cli`, `Native` a claude-native one; the session id the record names, `None` for a seat that never reached a conversation.
enum Killed<'a> { Vendor(&'a str, Option<&'a str>), Native(Option<&'a str>) }

/// An estate whose box rebooted: every process of `seats` is dead, each a record `session` names or leaves out,
/// `started_at` before this boot (proc/stat btime 1000), and the pre-boot live set names them all, so each reads
/// CRASHED to the pass. The pane host is the double; each start it takes is seen by the census from then on, so
/// the pass's own proof reads the new process Running.
// writes: fleet's own
fn rebooted(tag: &str, seats: &[(&str, Killed<'_>)]) -> Env {
    let mut env = Env::new(tag, "", false, true, json!({}));
    fs::remove_dir_all(&env.host.old_proc).unwrap();
    let global = env.root.join("_global");
    fs::write(env.root.join("proc").join("stat"), "cpu  1 2 3\nbtime 1000\n").unwrap();
    let work = env.root.join("repo");
    let mut rows = Vec::new();
    for (i, (seat, killed)) in seats.iter().enumerate() {
        let (rec, comm, kind, cli) = match killed {
            Killed::Vendor(cli, session) => {
                let home = env.root.join(format!("home-{cli}"));
                fs::create_dir_all(&home).unwrap();
                let mut rec = json!({"seat": seat, "harness": "vendor-cli", "cli": cli, "pane_host": "double",
                                     "handle": format!("pane-{seat}"), "worktree": work.to_string_lossy(),
                                     "agent_cmd": cli, "config_home": home.to_string_lossy(), "started_at": 10});
                if let Some(s) = session { rec["session"] = json!(s); }
                (rec, (*cli).to_owned(), Kind::Vendor, "vendor")
            }
            Killed::Native(session) => {
                let cfg = env.root.join(format!("cfg-{seat}"));
                fs::create_dir_all(&cfg).unwrap();
                // A claude start's home already trusts its worktree, as every started seat's does (the boot tick's
                // own fixture writes the same row); a named session's transcript stands where Claude Code keeps it.
                fs::write(cfg.join(".claude.json"),
                          json!({"projects": {work.to_string_lossy(): {"hasTrustDialogAccepted": true}}}).to_string()).unwrap();
                if let Some(s) = session {
                    let tdir = cfg.join("projects").join(work.to_string_lossy().replace(['/', '.'], "-"));
                    fs::create_dir_all(&tdir).unwrap();
                    fs::write(tdir.join(format!("{s}.jsonl")), "{}\n").unwrap();
                }
                let mut rec = json!({"seat": seat, "harness": "claude-native", "pane_host": "double",
                                     "handle": format!("pane-{seat}"), "worktree": work.to_string_lossy(),
                                     "config_home": cfg.to_string_lossy(), "started_at": 10});
                if let Some(s) = session { rec["session"] = json!(s); }
                (rec, "claude".to_owned(), Kind::Anthropic, "claude")
            }
        };
        fs::write(global.join(format!("fleetd-front/seats/{seat}.json")), serde_json::to_vec(&rec).unwrap()).unwrap();
        let pid = 901 + i as i32;
        let dir = env.root.join("proc").join(pid.to_string());
        fs::create_dir_all(&dir).unwrap();
        let mut stat = vec!["S".to_owned(), "1".to_owned()];
        stat.extend((0..17).map(|_| "0".to_owned()));
        stat.extend(["77".to_owned(), "0".to_owned(), "0".to_owned()]);
        fs::write(dir.join("stat"), format!("{pid} ({comm}) {}", stat.join(" "))).unwrap();
        rows.push((seat.to_string(), Row {
            pid, ppid: LEADER, starttime: 77, comm, kind, cli,
            seat: Some((*seat).to_owned()), home: None, session: None, session_via: None, attribution: "env", family_env: None,
            session_shared: false, harness_pid: None, cwd: None, pane: Some("pane-new".into()), leader: Some(LEADER),
            parent_pid: None, headless: false, child: false,
        }));
    }
    let live_dir = global.join(".state").join("resume-live-set");
    fs::create_dir_all(&live_dir).unwrap();
    let named = seats.iter().map(|(s, _)| ((*s).to_owned(), json!({}))).collect::<serde_json::Map<_, _>>();
    fs::write(live_dir.join("before-the-cut.json"), json!({"seats": named}).to_string()).unwrap();
    let seen = env.host.seen.clone();
    env.duty.census_fn = Some(Arc::new(move |_| {
        let started: Vec<String> = seen.lock().unwrap().starts.iter().map(|s| s.seat.clone()).collect();
        let mut census = Census::default();
        for (seat, row) in rows.iter().filter(|(s, _)| started.contains(s)) {
            census.rows.push(row.clone());
            census.by_seat.insert(seat.clone(), vec![row.pid]);
        }
        census
    }));
    env
}

fn boot_cfg() -> crate::wake::boot::PassConfig {
    crate::wake::boot::PassConfig { btime: Some(1.0e9), now: 1.0e9, resume_tries_per_boot: 2, reattach_orphans: false, held: false, has_drain_manifest: false }
}

/// THE TASK'S SCENE: three vendor-cli seats (codex, agy, devin) meant to be awake die with the box while each stands
/// at its own sign-in page — none ever reached a conversation, so no record names a session. The next boot's pass
/// brings all three back, each the fresh start `fleet seat spawn` names: its pane ends at the same sign-in page, its
/// first turn is the spawn's "starting fresh", no key is pressed, and its record still names no session. A fourth
/// seat whose record DOES name a session resumes it with the restart's first turn, as today.
#[test]
fn signed_out_vendor_seats_come_back_to_their_sign_in_pages_after_a_reboot() {
    let env = rebooted("signin-boot", &[("cx", Killed::Vendor("codex", None)), ("ag", Killed::Vendor("agy", None)), ("me", Killed::Vendor("devin", None)), ("sv", Killed::Vendor("devin", Some(SID)))]);
    let cfgp = boot_cfg();
    // The pass's own judge-to-proof over each member in turn, its pane ending at that CLI's own sign-in page as it
    // starts (wake::boot::run_pass is the pass's core; boot_acts' wave bookkeeping is covered beside it).
    let mut rows = Vec::new();
    for seat in ["cx", "ag", "me", "sv"] {
        let page = SIGNIN.iter().find(|(s, _, _)| *s == seat).map(|(_, _, h)| *h).unwrap_or("");
        env.host.seen.lock().unwrap().screen = format!("{page}\n\u{276f} ");
        let members = vec![seat.to_owned()];
        let mut hooks = crate::waketick::tick_hooks(&env.duty, &members);
        rows.extend(crate::wake::boot::run_pass(env.duty.global(), "boot-after-the-cut", crate::waketick::BOOT_BY, &cfgp, &members, &mut hooks));
    }
    let seen = env.host.seen.lock().unwrap();
    let mut started: Vec<String> = seen.starts.iter().map(|s| s.seat.clone()).collect();
    started.sort();
    assert_eq!(started, vec!["ag".to_owned(), "cx".to_owned(), "me".to_owned(), "sv".to_owned()], "every pre-boot seat started: {rows:?}");
    for seat in ["cx", "ag", "me", "sv"] {
        let row = rows.iter().find(|r| r.seat == seat).expect("a row for each member");
        assert_eq!(row.action, crate::wake::boot::Action::Resumed, "{seat}: {rows:?}");
    }
    assert!(seen.send_attempts.is_empty(), "no key was pressed on any pane, sign-in pages included: {:?}", seen.events);
    for (seat, _, _) in SIGNIN {
        let start = seen.starts.iter().find(|s| s.seat == *seat).expect("the seat started");
        assert!(start.line.contains(&format!("starting fresh as seat {seat}")),
                "{seat} begins fresh, never 'back after a restart': {}", start.line);
        assert!(!start.line.contains(SID), "{seat} resumes nothing it never had: {}", start.line);
        let rec = env.duty.register().get_map(seat).unwrap().expect("the record stands");
        assert_eq!(rec["handle"], json!("pane-new"), "{seat}'s record points at the pane that waits");
        assert!(rec.get("session").and_then(Value::as_str).is_none_or(|s| s.trim().is_empty()),
                "{seat} still names no session: nothing was saved to resume");
    }
    let saved = seen.starts.iter().find(|s| s.seat == "sv").expect("the saved seat started");
    assert!(saved.line.contains(SID) && saved.line.contains("Back after a restart"),
            "a saved talk still resumes its session with the restart's first turn: {}", saved.line);
}

#[test]
fn a_restore_of_any_sessionless_seat_begins_fresh() {
    let env = rebooted("fresh-any", &[("cl", Killed::Native(None)), ("cv", Killed::Native(Some(SID)))]);
    let cfgp = boot_cfg();
    let mut rows = Vec::new();
    for seat in ["cl", "cv"] {
        env.host.seen.lock().unwrap().screen = "\u{276f} ".to_owned();
        let members = vec![seat.to_owned()];
        let mut hooks = crate::waketick::tick_hooks(&env.duty, &members);
        rows.extend(crate::wake::boot::run_pass(env.duty.global(), "boot-after-the-cut", crate::waketick::BOOT_BY, &cfgp, &members, &mut hooks));
    }
    let seen = env.host.seen.lock().unwrap();
    let mut started: Vec<String> = seen.starts.iter().map(|s| s.seat.clone()).collect();
    started.sort();
    assert_eq!(started, vec!["cl".to_owned(), "cv".to_owned()], "every pre-boot seat started: {rows:?}");
    for seat in ["cl", "cv"] {
        let row = rows.iter().find(|r| r.seat == seat).expect("a row for each member");
        assert_eq!(row.action, crate::wake::boot::Action::Resumed, "{seat}: {rows:?}");
    }
    assert!(seen.send_attempts.is_empty(), "no key was pressed on any pane: {:?}", seen.events);
    let fresh = seen.starts.iter().find(|s| s.seat == "cl").expect("the sessionless seat started");
    assert!(fresh.line.contains("starting fresh as seat cl") && !fresh.line.contains("Back after a restart"),
            "a sessionless seat of any family begins fresh on a restore, never 'back after a restart': {}", fresh.line);
    assert!(!fresh.line.contains(SID), "it resumes nothing it never had: {}", fresh.line);
    let rec = env.duty.register().get_map("cl").unwrap().expect("the record stands");
    assert_eq!(rec["handle"], json!("pane-new"), "cl's record points at the pane that waits");
    assert!(rec.get("session").and_then(Value::as_str).is_none_or(|s| s.trim().is_empty()),
            "cl still names no session: nothing was saved to resume");
    let saved = seen.starts.iter().find(|s| s.seat == "cv").expect("the saved seat started");
    assert!(saved.line.contains(SID) && saved.line.contains("Back after a restart"),
            "a named session still resumes with the restart's first turn: {}", saved.line);
}

#[test]
fn a_hand_resume_of_a_sessionless_seat_still_refuses_and_names_spawn() {
    let env = rebooted("signin-hand", &[("me", Killed::Vendor("devin", None))]);
    let (rc, text) = env.seat(&["resume", "me", "--no-first-turn"]);
    assert_eq!(rc, 1, "{text}");
    assert!(text.contains("seat session UNKNOWN") && text.contains("fleet seat spawn me"), "{text}");
    assert!(env.host.seen.lock().unwrap().starts.is_empty(), "a refused resume starts nothing");
}
