//! One box runs several fleet homes at once, each free to hold a seat of the same name, and a census walks them
//! all. A process of another home that carries seat `me`'s name is not seat `me` here: no verb of this home freezes
//! it, closes its pane, rebinds the record to it, or reads the dead seat as live by it. One whose fleet home does
//! not read is touched by none of them either, and the seat reads UNKNOWN, naming the process, never gone. Each
//! tooth plants the namesake in a fake /proc and walks it as the duty walks /proc.

use super::*;
use std::os::unix::fs::symlink;
use std::path::Path;

const NAMESAKE: i32 = 7001;
/// The environ words that place a process in another fleet home, and those that place it in none that reads.
const ELSEWHERE: &str = "FLEET_HOME=/homes/other/.fleet";
const UNREAD: &str = "FLEET_HOME=rel/.fleet";

/// A devin main of seat `me` in the fake /proc: its fleet home by `home`, in pane `pane`, its session led by `leader`.
fn devin(env: &Env, pid: i32, home: &str, pane: &str, leader: i32) -> PathBuf {
    let dir = env.root.join("proc").join(pid.to_string());
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(dir.join("fd")).unwrap();
    let mut stat = vec!["S".to_owned(), "1".to_owned(), leader.to_string(), leader.to_string()];
    stat.extend((0..15).map(|_| "0".to_owned()));
    stat.extend(["50".to_owned(), "0".to_owned(), "0".to_owned()]);
    fs::write(dir.join("stat"), format!("{pid} (devin) {}", stat.join(" "))).unwrap();
    fs::write(dir.join("cmdline"), "devin\0").unwrap();
    fs::write(dir.join("environ"), format!("HOME=/homes/user\0FLEET_CHAT_NAME=me\0ORCA_TERMINAL_HANDLE={pane}\0{home}\0")).unwrap();
    symlink("/opt/devin/devin", dir.join("exe")).unwrap();
    symlink("/", dir.join("cwd")).unwrap();
    symlink("/dev/pts/9", dir.join("fd/0")).unwrap();
    dir
}

/// This home's own word, as every start of a seat writes it.
fn ours(env: &Env) -> String { format!("FLEET_HOME={}", env.root.display()) }

/// The census the duty reads is the walk of the fake /proc as it stands now.
fn walked(env: &Env) -> Census {
    let census = crate::census::walk(&crate::census::RealProc { root: env.root.join("proc") }, &env.duty.walk_options());
    *env.census.lock().unwrap() = census.clone();
    census
}

/// Seat `me` dead, and only a namesake placed by `home` running, in `pane` led by `leader`.
fn only_a_namesake(tag: &str, home: &str, pane: &str, leader: i32, settings: Value) -> Env {
    let env = Env::new(tag, "", true, true, settings);
    fs::remove_dir_all(&env.host.old_proc).unwrap();
    devin(&env, NAMESAKE, home, pane, leader);
    walked(&env);
    env
}

fn record(env: &Env) -> Map<String, Value> { env.duty.register().get_map("me").unwrap().unwrap() }

/// One cgroup of the fake kernel holding `pid`, and its freezer file.
fn cgroup(env: &Env, rel: &str, pid: i32) -> PathBuf {
    let dir = env.root.join("cg").join(rel);
    fs::create_dir_all(&dir).unwrap();
    fs::write(dir.join("cgroup.procs"), format!("{pid}\n")).unwrap();
    fs::write(dir.join("cgroup.freeze"), "0").unwrap();
    fs::write(env.root.join("proc").join(pid.to_string()).join("cgroup"), format!("0::/{rel}\n")).unwrap();
    dir.join("cgroup.freeze")
}

/// This home's freezer writes the fake kernel.
fn over_the_fake_kernel(env: &Env) {
    let settings = env.root.join("_global/settings.json");
    let mut map: Value = serde_json::from_slice(&fs::read(&settings).unwrap()).unwrap();
    map["seat_availability.cgroup_root"] = json!(env.root.join("cg"));
    map["proxy.freeze_verify_s"] = json!(0.1);
    fs::write(&settings, map.to_string()).unwrap();
}

/// What `freeze_seat` of `me` answered: "froze", or why not.
fn freeze(env: &Env) -> String {
    over_the_fake_kernel(env);
    let ask = crate::notes::Ask { by: "lead", asked: "to hold you", carry_on: "carry on", session: None, freeze_until: None };
    let now = crate::record::now_epoch();
    match env.duty.freeze_seat("me", now + 600.0, "a test's words", Some("lead"), &ask, false, now) {
        Ok(crate::freezer::Froze::Froze(_)) => "froze".to_owned(),
        Ok(crate::freezer::Froze::NoTarget(why)) | Err(why) => why,
    }
}

#[test]
fn a_freeze_never_freezes_a_namesakes_pane() {
    for home in [ELSEWHERE, UNREAD] {
        let env = only_a_namesake("namesake-freeze", home, "pane-9", NAMESAKE, json!({}));
        let frozen = cgroup(&env, "app.slice/pane-9.scope", NAMESAKE);
        let said = freeze(&env);
        assert_eq!(fs::read_to_string(&frozen).unwrap(), "0", "{home}: the namesake's scope was written: {said}");
        assert_ne!(said, "froze", "{home}");
        assert_eq!(said.contains(&NAMESAKE.to_string()), home == UNREAD, "{home}: an unproven process is named: {said}");
    }
}

#[test]
fn a_freeze_of_the_seats_slice_is_refused_while_a_namesake_runs_in_it() {
    // Every home of one user shares the user's slices, and a slice is named by the seat alone.
    for home in [ELSEWHERE, UNREAD] {
        let env = only_a_namesake("namesake-slice", home, "pane-9", NAMESAKE, json!({}));
        let frozen = cgroup(&env, "agents.slice/agents-me.slice/cli.scope", NAMESAKE);
        let said = freeze(&env);
        assert_eq!(fs::read_to_string(&frozen).unwrap(), "0", "{home}: the namesake's scope was written: {said}");
        assert!(said.contains(&NAMESAKE.to_string()), "{home}: the refusal names the process: {said}");
    }
}

#[test]
fn a_freeze_still_freezes_this_homes_own_seat() {
    let env = Env::new("own-freeze", "", true, true, json!({}));
    devin(&env, OLD_PID, &ours(&env), "pane-1", LEADER);
    walked(&env);
    let frozen = cgroup(&env, "app.slice/pane-1.scope", OLD_PID);
    assert_eq!((freeze(&env).as_str(), fs::read_to_string(&frozen).unwrap().as_str()), ("froze", "1"));
}

/// What each door of the wall answered to a freeze of `me`: "froze", or why not.
type WallDoor = fn(&Env) -> String;

/// The proxy front's own hold, as it freezes a seat whose request met a dated wall.
fn front_holds(env: &Env) -> String {
    use crate::wallfront::{Freezer, FrontSpec, NativeFreezer};
    over_the_fake_kernel(env);
    let now = crate::record::now_epoch();
    let spec = FrontSpec {
        seat: "me".into(), upstream_port: 0, port: 0, route: PathBuf::new(), fleet_home: env.root.clone(),
        state_root: env.root.join("_global/fleetd-front"), chat_dir: env.root.join("chat"), settings: Default::default(),
    };
    match (NativeFreezer { proc_root: env.root.join("proc") }).freeze(&spec, now + 600.0, crate::freezer::WALL_HOLD_REASON, now) {
        Ok(Some(_)) => "froze".to_owned(),
        Ok(None) => "no target".to_owned(),
        Err(why) => why,
    }
}

/// The wall park's freeze, tried before it closes a pane.
fn park_holds(env: &Env) -> String {
    over_the_fake_kernel(env);
    let (register, now) = (env.duty.register(), crate::record::now_epoch());
    let seams = super::super::ParkSeams::new(&env.duty, &register, None, None, None, now);
    let process = crate::wallpark::Birth { pid: i64::from(OLD_PID), starttime: 50 };
    crate::wallpark::Seams::freeze(&seams, "me", now + 600.0, "a dated wall", now, &record(env), process).map_or_else(|why| why, |()| "froze".to_owned())
}

#[test]
fn a_wall_never_freezes_a_namesake_in_the_seats_slice() {
    for (door, hold) in [("front", front_holds as WallDoor), ("park", park_holds)] {
        for home in [ELSEWHERE, UNREAD] {
            let env = only_a_namesake("namesake-wall", home, "pane-9", NAMESAKE, json!({}));
            let frozen = cgroup(&env, "agents.slice/agents-me.slice/cli.scope", NAMESAKE);
            let said = hold(&env);
            assert_eq!(fs::read_to_string(&frozen).unwrap(), "0", "{door}, {home}: the namesake's scope was written: {said}");
            assert!(said.contains(&NAMESAKE.to_string()), "{door}, {home}: the refusal names the process: {said}");
            assert!(crate::lifecycle::read_freeze(&env.root.join("_global"), "freeze", "me").0.is_none(), "{door}, {home}: no freeze record stands");
        }
        // The seat's own process in that slice is frozen, whatever a namesake runs elsewhere.
        let env = Env::new("own-wall", "", true, true, json!({}));
        devin(&env, OLD_PID, &ours(&env), "pane-1", LEADER);
        devin(&env, NAMESAKE, ELSEWHERE, "pane-9", NAMESAKE);
        let frozen = cgroup(&env, "agents.slice/agents-me.slice/cli.scope", OLD_PID);
        assert_eq!((hold(&env).as_str(), fs::read_to_string(&frozen).unwrap().as_str()), ("froze", "1"), "{door}");
    }
}

#[test]
fn a_stop_never_closes_a_namesakes_pane() {
    for home in [ELSEWHERE, UNREAD] {
        // The namesake runs in the very pane this seat's record names: a handle is reused after its host restarts.
        let env = only_a_namesake("namesake-stop", home, "pane-1", LEADER, json!({}));
        let (rc, said) = env.seat(&["stop", "me"]);
        assert!(env.events().is_empty(), "{home}: nothing may be typed or closed: {:?} ({said})", env.events());
        assert_eq!(rc, 1, "{home}: {said}");
        assert!(said.contains(&NAMESAKE.to_string()), "{home}: the refusal names the process: {said}");
    }
}

#[test]
fn a_stop_still_ends_this_homes_own_seat_beside_a_namesake() {
    let env = Env::new("own-stop", "", true, true, json!({}));
    devin(&env, OLD_PID, &ours(&env), "pane-1", LEADER);
    devin(&env, NAMESAKE, ELSEWHERE, "pane-9", NAMESAKE);
    walked(&env);
    let (rc, said) = env.seat(&["stop", "me"]);
    assert_eq!((rc, env.old_alive()), (0, false), "{said}: {:?}", env.events());
    assert!(env.root.join("proc").join(NAMESAKE.to_string()).exists());
}

#[test]
fn a_wall_park_never_stops_a_namesakes_pane() {
    for home in [ELSEWHERE, UNREAD] {
        let env = only_a_namesake("namesake-park", home, "pane-1", LEADER, json!({}));
        *env.panes.lock().unwrap() = vec![PaneInfo { handle: "pane-1".into(), alive: true, leader: Some(LEADER), title: None }];
        let register = env.duty.register();
        let seams = super::super::ParkSeams::new(&env.duty, &register, None, None, None, crate::record::now_epoch());
        let answer = crate::wallpark::Seams::stop_pane(&seams, "me", &record(&env));
        assert!(env.events().is_empty(), "{home}: nothing may be closed: {:?}", env.events());
        let why = answer.expect_err("a park over a namesake's pane is refused");
        assert!(why.contains(&NAMESAKE.to_string()), "{home}: the refusal names the process: {why}");
    }
}

#[test]
fn a_dead_seat_is_not_read_live_by_a_namesake_and_only_a_whole_census_reads_it_gone() {
    use crate::wake::relaunch::{process_gone, unknown_why, ProcessGone};
    let read = |env: &Env, census: &Census| process_gone("me", &record(env), census, &env.root.join("proc"));

    let env = only_a_namesake("namesake-gone", ELSEWHERE, "pane-9", NAMESAKE, json!({}));
    let mut census = walked(&env);
    assert_eq!(read(&env, &census), ProcessGone::Gone, "the seat's own process is missing from a whole census");
    census.unclassified.push(1);
    assert_eq!(read(&env, &census), ProcessGone::Unknown, "an absence in a census that did not read whole is no proof");

    let env = only_a_namesake("namesake-unread", UNREAD, "pane-9", NAMESAKE, json!({}));
    let census = walked(&env);
    assert_eq!(read(&env, &census), ProcessGone::Unknown, "it may be this seat");
    let why = unknown_why("me", &record(&env), &census, &env.root.join("proc"));
    assert!(why.contains(&NAMESAKE.to_string()), "the reason names the process: {why}");

    // The seat's own process beside either one is live, by its own evidence.
    devin(&env, OLD_PID, &ours(&env), "pane-1", LEADER);
    assert_eq!(read(&env, &walked(&env)), ProcessGone::Live);
}

#[test]
fn a_process_is_placed_by_the_home_its_environ_names() {
    use crate::wake::relaunch::{process_gone, ProcessGone};
    let cases = [
        ("FLEET_CLI_DISABLED=", ProcessGone::Unknown, "no fleet word, and its HOME is another one: a CLI's own HOME moves it too"),
        ("FLEETD_SOCK=/homes/other/run/fleetd.sock", ProcessGone::Gone, "the socket alone names another home"),
        ("MELD_HOME=/homes/other/.fleet", ProcessGone::Gone, "the older word for the home"),
    ];
    for (home, want, why) in cases {
        let env = only_a_namesake("namesake-words", home, "pane-9", NAMESAKE, json!({}));
        let census = walked(&env);
        assert_eq!(process_gone("me", &record(&env), &census, &env.root.join("proc")), want, "{home}: {why}");
    }
}

#[test]
fn the_cached_read_of_a_process_never_answers_for_another_home() {
    // One process may look for two homes over one per-pid cache: the cache keeps the process's words, never whose it is.
    let env = only_a_namesake("namesake-cache", ELSEWHERE, "pane-9", NAMESAKE, json!({}));
    let proc = crate::census::RealProc { root: env.root.join("proc") };
    let elsewhere = crate::census::WalkOptions { global_dir: Some("/homes/other/.fleet/_global".into()), ..env.duty.walk_options() };
    let mut cache = crate::census::WalkPidCache::default();
    for theirs in [false, true, false] {
        let options = if theirs { elsewhere.clone() } else { env.duty.walk_options() };
        let census = crate::census::walk_with_pid_cache(&proc, &options, &mut cache);
        assert_eq!((census.by_seat.contains_key("me"), census.stranger(NAMESAKE)), (theirs, !theirs), "{:?}", census.rows);
    }
}

#[test]
fn a_restart_goes_past_a_namesake_and_waits_on_an_unproven_one() {
    let env = only_a_namesake("namesake-restart", ELSEWHERE, "pane-9", NAMESAKE, json!({}));
    let (_, said) = env.relaunch(&[]);
    assert!(env.events().iter().any(|e| e.starts_with("start")), "a dead seat starts beside a namesake: {said}");
    assert!(!env.events().iter().any(|e| e.starts_with("stop") || e.starts_with("send \"/exit")), "nothing is ended: {:?}", env.events());

    let env = only_a_namesake("unread-restart", UNREAD, "pane-9", NAMESAKE, json!({}));
    let (rc, said) = env.relaunch(&[]);
    assert!(env.events().is_empty(), "no second agent starts beside what may be the seat: {:?}", env.events());
    assert!(rc != 0 && said.contains(&NAMESAKE.to_string()), "the refusal names the process: {said}");
}

#[test]
fn a_rebind_never_binds_the_record_to_a_namesake() {
    use crate::wake::rebind::{rebind_seat, refresh_process, RebindOutcome, Refreshed};
    for home in [ELSEWHERE, UNREAD] {
        let env = only_a_namesake("namesake-rebind", home, "pane-9", NAMESAKE, json!({}));
        // It holds the very session the record names, as a copied estate's does, so the seatless adoption is asked too.
        symlink(format!("/x/presence/{SID}.lock"), env.root.join("proc").join(NAMESAKE.to_string()).join("fd/7")).unwrap();
        let census = walked(&env);
        let before = record(&env);
        let panes = [PaneInfo { handle: "pane-9".into(), alive: true, leader: Some(NAMESAKE), title: None }];
        let proc_root = env.root.join("proc");
        let out = rebind_seat(&env.duty.register(), "me", &census, &panes, &proc_root, true, || {});
        assert!(matches!(&out, RebindOutcome::Refused(why) if why.contains(&NAMESAKE.to_string()) || home == ELSEWHERE), "{home}: {out:?}");
        let refreshed = refresh_process(&env.duty.register(), "me", &census, Path::new(&proc_root));
        assert!(!matches!(refreshed, Ok(Refreshed::Bound(_))), "{home}: {refreshed:?}");
        assert_eq!(record(&env), before, "{home}: the record stands as it was");
    }
}
