
use super::*;
use std::path::Path;

pub(super) fn git(dir: &Path, args: &[&str]) -> String {
    let out = std::process::Command::new("git").args(["-c", "user.name=t", "-c", "user.email=t@t", "-c", "init.defaultBranch=main"]).args(args)
        .current_dir(dir).env("GIT_CONFIG_GLOBAL", "/dev/null").env("GIT_CONFIG_NOSYSTEM", "1").output().unwrap();
    assert!(out.status.success(), "git {args:?} in {}: {}", dir.display(), String::from_utf8_lossy(&out.stderr));
    String::from_utf8_lossy(&out.stdout).trim().to_owned()
}

/// `me` running in a worktree three commits behind its trunk; the home's path.
pub(super) fn behind(env: &Env) -> PathBuf { behind_in(env, false) }

/// The same, or in the repository's main checkout on its trunk branch.
fn behind_in(env: &Env, main_checkout: bool) -> PathBuf {
    let (trunk, repo) = (env.root.join("trunk"), env.root.join("repo"));
    let home = if main_checkout { repo.clone() } else { env.root.join("desk") };
    fs::create_dir_all(&trunk).unwrap();
    git(&trunk, &["init", "-q"]);
    fs::write(trunk.join("a.txt"), "0").unwrap();
    git(&trunk, &["add", "a.txt"]);
    git(&trunk, &["commit", "-qm", "c0"]);
    git(&env.root, &["clone", "-q", trunk.to_str().unwrap(), repo.to_str().unwrap()]);
    if !main_checkout { git(&repo, &["worktree", "add", "-q", "--detach", home.to_str().unwrap()]); }
    for n in 1..=3 { fs::write(trunk.join("a.txt"), n.to_string()).unwrap(); git(&trunk, &["commit", "-qam", "c"]); }
    let path = env.root.join("_global/fleetd-front/seats/me.json");
    let mut rec: Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
    rec["worktree"] = json!(home);
    fs::write(&path, rec.to_string()).unwrap();
    home
}

type Told = Arc<Mutex<Vec<(String, String, String)>>>;

fn inbox() -> (fleetd_bones::bnw::Tell, Told) {
    let told: Told = Arc::default();
    let into = Arc::clone(&told);
    (Arc::new(move |to: &str, text: &str, key: &str| { into.lock().unwrap().push((to.to_owned(), text.to_owned(), key.to_owned())); Ok(()) }), told)
}

/// The seat waker's look, `later` seconds from now, at what the last pass left on disk.
fn look(env: &mut Env, later: f64) -> (Vec<String>, Told) {
    let (tell, told) = inbox();
    env.duty.seat_tell = Some(tell);
    (env.duty.desks_again_at(fleetd_infra::time::UtcTimestamp::now().unwrap().as_unix_f64() + later), told)
}

fn pass(env: &Env) -> (String, Told) {
    let (tell, told) = inbox();
    (crate::duty::desk::converge_desks_on(&env.duty, "r1", Instant::now() + Duration::from_secs(300), &tell), told)
}

/// What `me`'s hooks say, each edge in seconds ago; `more` is written beside them.
fn hooks_say(env: &Env, opened: f64, ended: f64, more: Value) {
    let now = fleetd_infra::time::UtcTimestamp::now().unwrap().as_unix_f64();
    let mut doc = json!({"call-at": now - opened + 1.0, "turn-opened-at": now - opened, "turn-ended-at": now - ended});
    for (k, v) in more.as_object().unwrap() { doc[k] = v.as_f64().map_or_else(|| v.clone(), |ago| json!(now - ago)); }
    let dir = env.root.join("_global/.state/reflex-state").join(SID);
    fs::create_dir_all(&dir).unwrap();
    fs::write(dir.join("counters.json"), doc.to_string()).unwrap();
}

#[test]
fn a_running_seats_clean_home_moves_when_a_release_goes_live_and_not_in_the_middle_of_a_turn() {
    let main = |env: &Env| git(&env.root.join("trunk"), &["rev-parse", "main"]);
    for (tag, main_checkout, stands) in [("desk-clean", false, "HEAD"), ("desk-mainco", true, "main")] {
        let mut env = Env::new(tag, "", false, false, json!({}));
        let home = behind_in(&env, main_checkout);
        let was = git(&home, &["rev-parse", "HEAD"]);
        let (said, told) = pass(&env);
        assert!(said.contains("1 mid-turn") && git(&home, &["rev-parse", "HEAD"]) == was, "{said}");
        assert!(look(&mut env, 0.0).0.is_empty() && git(&home, &["rev-parse", "HEAD"]) == was, "still in its turn");
        for (why, opened, ended, more) in [("a turn opened since", 5.0, 20.0, json!({})), ("a stop that was held", 60.0, 20.0, json!({"call-at": 5.0}))] {
            hooks_say(&env, opened, ended, more);
            assert!(look(&mut env, 0.0).0.is_empty() && git(&home, &["rev-parse", "HEAD"]) == was, "{why}");
        }
        // The next turn opens while the trunk is fetched.
        let (slow, counters) = (env.root.join("slow-upload-pack"), env.root.join("_global/.state/reflex-state").join(SID).join("counters.json"));
        fleetd_infra::fs::replace_unsynced(&slow, format!("#!/bin/sh\necho \"{{\\\"turn-opened-at\\\": $(date +%s)}}\" > '{}'\nexec git-upload-pack \"$@\"\n", counters.display()).as_bytes(), fleetd_infra::fs::ReplaceOptions { mode: 0o755 }).unwrap();
        git(&home, &["config", "remote.origin.uploadpack", slow.to_str().unwrap()]);
        hooks_say(&env, 60.0, 20.0, json!({}));
        assert!(look(&mut env, 0.0).0.is_empty() && git(&home, &["rev-parse", "HEAD"]) == was && fs::read_to_string(&counters).unwrap().starts_with("{\"turn-opened-at"), "a turn opened during the fetch");
        git(&home, &["config", "--unset", "remote.origin.uploadpack"]);
        // Its helper works on in another room; or an error ended the turn. A closer still waits for the first.
        hooks_say(&env, 60.0, 20.0, if main_checkout { json!({"turn-ended-error": "rate_limit"}) } else { json!({"helper-call-at": 1.0}) });
        assert!(crate::duty::relaunch::between_turns(&env.duty, "me").is_err());
        assert_eq!(look(&mut env, 0.0).0, ["me: its home moved to main at its turn end"]);
        assert_eq!(git(&home, &["rev-parse", "HEAD"]), main(&env), "three behind is enough");
        git(&env.root.join("trunk"), &["commit", "-q", "--allow-empty", "-m", "later"]);
        assert!(look(&mut env, 1e6).0.is_empty() && git(&home, &["rev-parse", "HEAD"]) != main(&env), "once a release");
        let (said, more) = pass(&env);
        assert!(said.starts_with("1 moved to main"), "{said}");
        assert_eq!(git(&home, &["rev-parse", "HEAD"]), main(&env));
        assert_eq!(git(&home, &["rev-parse", "--abbrev-ref", "HEAD"]), stands, "only a main checkout keeps its branch");
        assert!(told.lock().unwrap().is_empty() && more.lock().unwrap().is_empty());
    }
}

#[test]
fn a_running_seats_changed_home_is_left_and_the_seat_told_once_with_the_command() {
    let mut env = Env::new("desk-dirty", "", false, false, json!({"seats.launch_stale_behind_max": 2}));
    let home = behind(&env);
    fs::write(home.join("note"), "mine").unwrap();
    let was = git(&home, &["rev-parse", "HEAD"]);
    assert!(pass(&env).1.lock().unwrap().is_empty(), "nothing is said into a turn");
    turn_ended(&env);
    let (said, late) = look(&mut env, 0.0);
    assert!(said == ["me: waits for its own refresh"] && late.lock().unwrap().len() == 1, "{said:?}");
    let (said, late) = look(&mut env, 1e6);
    assert!(said.is_empty() && late.lock().unwrap().is_empty(), "once a release: {said:?}");
    let ((said, first), (_, again)) = (pass(&env), pass(&env));
    assert!(said.contains("me: waits for its own refresh"), "{said}");
    assert_eq!((git(&home, &["rev-parse", "HEAD"]), fs::read_to_string(home.join("note")).unwrap()), (was, "mine".to_owned()));
    let (first, again) = (first.lock().unwrap().clone(), again.lock().unwrap().clone());
    assert!(first.len() == 1 && first[0].0 == "me" && first[0].1.contains("fleet seat refresh"), "{first:?}");
    assert_eq!(first[0].2, again[0].2, "one key for one stretch of staleness, so the inbox holds it once");
    assert!(first[0].1.contains("1 changed file") && first[0].1.contains("FAB_SCRATCH_DIR"), "{first:?}");
    // A repository fleet may not write in: the path that refuses is named, once however many releases go live.
    let lock = PathBuf::from(git(&home, &["rev-parse", "--absolute-git-dir"])).join("fleet-desk.lock");
    fs::remove_file(&lock).unwrap();
    fs::create_dir(&lock).unwrap();
    let refused = ["r2", "r3"].map(|release| {
        let (tell, told) = inbox();
        crate::duty::desk::converge_desks_on(&env.duty, release, Instant::now() + Duration::from_secs(300), &tell);
        let told = told.lock().unwrap().clone();
        assert!(told.len() == 1 && told[0].1.contains(lock.to_str().unwrap()), "{told:?}");
        told[0].2.clone()
    });
    assert_eq!(refused[0], refused[1], "one key, whatever release is live");
}

// danger: stuck: a home held by a watch of its seat that never ends would stay old for ever with nobody told; moved under
// that seat's build instead, it would lose the build's files; and not looked at again, it would stay old once the build ended.
#[test]
fn a_running_seats_home_its_own_process_holds_is_left_and_the_seat_told_once_which_one() {
    let mut env = Env::new("desk-held", "", false, false, json!({"seats.launch_stale_behind_max": 2}));
    let home = behind(&env);
    // The process may be a helper's: its turn is over, and its helper runs a command in the home.
    hooks_say(&env, 60.0, 20.0, json!({"helper-call-at": 1.0}));
    let proc = env.root.join("proc/4242");
    fs::create_dir_all(&proc).unwrap();
    std::os::unix::fs::symlink(&home, proc.join("cwd")).unwrap();
    for (name, text) in [("comm", "sleep\n"), ("cmdline", "sleep\0infinity\0"), ("environ", "FLEET_CHAT_NAME=me\0")] { fs::write(proc.join(name), text).unwrap(); }
    let was = git(&home, &["rev-parse", "HEAD"]);
    let ((said, first), (_, again)) = (pass(&env), pass(&env));
    assert_eq!(git(&home, &["rev-parse", "HEAD"]), was, "{said}");
    let (first, again) = (first.lock().unwrap().clone(), again.lock().unwrap().clone());
    assert!(first.len() == 1 && first[0].1.contains("pid 4242, sleep of me"), "{first:?}");
    assert_eq!(first[0].2, again[0].2, "one key, so the inbox holds it once");
    let (said, more) = look(&mut env, crate::duty::desk::HELD_S + 1.0);
    assert!(said.is_empty() && more.lock().unwrap().is_empty() && git(&home, &["rev-parse", "HEAD"]) == was, "still held, and said already: {said:?}");
    fs::remove_dir_all(&proc).unwrap();
    assert!(look(&mut env, 0.0).0.is_empty(), "not looked at at every look");
    assert_eq!(look(&mut env, 1e6).0, ["me: its home moved to main at its turn end"]);
}

/// `me` runs in the home that `twin` is registered in too: `twin` may not move it, until `me` has ended.
#[test]
fn a_home_another_running_seat_lives_in_is_left_alone_until_that_seat_ends() {
    let env = Env::new("desk-shared", "", false, false, json!({}));
    let home = behind(&env);
    fs::write(home.join("note"), "me at work").unwrap();
    let seats = env.root.join("_global/fleetd-front/seats");
    let mut rec: Value = serde_json::from_slice(&fs::read(seats.join("me.json")).unwrap()).unwrap();
    // No pane of its own, so what holds the home back below can only be the seat that runs.
    for key in ["handle", "session"] { rec.as_object_mut().unwrap().remove(key); }
    let mut twin = rec.clone();
    twin["seat"] = json!("twin");
    fs::write(seats.join("twin.json"), twin.to_string()).unwrap();
    let ask = || env.words_as(&json!({"name": "twin"}), &["seat", "refresh"], None, Duration::from_secs(60));
    let was = git(&home, &["rev-parse", "HEAD"]);

    let (rc, said) = ask();
    assert!(rc == 1 && said.contains("stays as it was, because me lives in it too"), "{rc} {said}");
    assert_eq!((git(&home, &["rev-parse", "HEAD"]), git(&home, &["status", "--porcelain"])), (was, "?? note".to_owned()));
    assert_eq!(git(&home, &["for-each-ref", "refs/heads/desk"]), "", "nothing was saved either");

    *env.census.lock().unwrap() = Census::default();
    fs::remove_dir_all(env.root.join("proc").join(OLD_PID.to_string())).unwrap();
    fs::write(seats.join("me.json"), rec.to_string()).unwrap();
    git(&home, &["config", "user.name", "seat"]);
    git(&home, &["config", "user.email", "seat@test"]);
    let (rc, said) = ask();
    assert_eq!((rc, git(&home, &["rev-parse", "HEAD"])), (0, git(&env.root.join("trunk"), &["rev-parse", "main"])), "{said}");
}

// danger: stuck: an always-on seat never starts anew, so a start's refresh never runs and its changed files sit for ever
// with nobody told; said at every look it would fill its inbox, and said to a seat whose home holds nothing it would be noise.
#[test]
fn a_home_that_waits_over_a_day_is_told_once_a_day_with_what_it_holds() {
    let mut env = Env::new("desk-wait", "", false, false, json!({"seats.launch_stale_behind_max": 2, "seats.desk_wait_tell_s": 86400}));
    let home = behind(&env);
    // The telling reads local refs only, as a start's staleness does: the trunk's own commits reach the home by a fetch.
    git(&home, &["fetch", "-q", "origin"]);
    let was = git(&home, &["rev-parse", "HEAD"]);
    turn_ended(&env);
    let (tell, told) = inbox();
    env.duty.seat_tell = Some(tell);
    let now = fleetd_infra::time::UtcTimestamp::now().unwrap().as_unix_f64();
    assert!(env.duty.desk_waits_at(now).is_empty() && told.lock().unwrap().is_empty(), "nothing to a seat that has no changed files");
    fs::write(home.join("note"), "mine").unwrap();
    let said = env.duty.desk_waits_at(now + 3600.0);
    assert!(said.is_empty() && told.lock().unwrap().is_empty(), "the judged home is read no more inside its window: {said:?}");
    let said = env.duty.desk_waits_at(now + 86_400.0);
    let rows = told.lock().unwrap().clone();
    assert_eq!(rows.len(), 1, "{said:?} {rows:?}");
    assert_eq!(rows[0].0, "me");
    assert!(rows[0].1.contains("1 changed file"), "{}", rows[0].1);
    assert!(rows[0].1.contains("3 commits behind origin/main"), "{}", rows[0].1);
    assert!(rows[0].1.contains("fleet seat refresh"), "{}", rows[0].1);
    assert!(rows[0].2.starts_with("desk-wait:me:"), "{}", rows[0].2);
    // Once a day: the next look inside the window says nothing, the next window's does.
    told.lock().unwrap().clear();
    assert!(env.duty.desk_waits_at(now + 86_400.0 + 3600.0).is_empty() && told.lock().unwrap().is_empty(), "once a day: the same window");
    told.lock().unwrap().clear();
    assert_eq!(env.duty.desk_waits_at(now + 2.0 * 86_400.0).len(), 1, "once a day: the next window");
    assert_eq!(told.lock().unwrap().len(), 1);
    // Nothing moved: the telling is a line, not a refresh.
    assert_eq!(git(&home, &["rev-parse", "HEAD"]), was, "nothing moved under it");
}

// danger: stuck: the daily telling read every registered home at every look of the seat waker, four or more git
// calls each, though a seat hears its telling at most once a day; on the hub the look ran 13 s longer than on an
// idle node. Cured by the record of the last look, by two homes a look, and by leaving a seat that does not run
// alone.
#[test]
fn the_daily_telling_judges_two_homes_a_look_and_nothing_between_two_tellings() {
    const SEATS: usize = 5;
    let root = std::env::temp_dir().join(format!("t14700-desk-{}", std::process::id()));
    let _ = fs::remove_dir_all(&root);
    let (global, state_root, proc_root) = (root.join("_global"), root.join("_global/fleetd-front"), root.join("proc"));
    for dir in [&global, &state_root, &state_root.join("seats"), &proc_root, &global.join(".state")] {
        fs::create_dir_all(dir).unwrap();
    }
    fs::write(global.join("settings.json"), json!({"seats.desk_wait_tell_s": 86_400, "seats.launch_stale_behind_max": 2}).to_string()).unwrap();
    // One shared trunk; every home is cloned from it before the trunk moves on, so each reads its distance behind locally.
    let trunk = root.join("trunk");
    fs::create_dir_all(&trunk).unwrap();
    git(&trunk, &["init", "-q"]);
    fs::write(trunk.join("a.txt"), "0").unwrap();
    git(&trunk, &["add", "a.txt"]);
    git(&trunk, &["commit", "-qm", "c0"]);

    let mut census = Census::default();
    let reg = crate::duty::register_at(&global, &state_root);
    let mut live = Vec::new();
    for i in 0..SEATS {
        let (seat, sess) = (format!("s{i}"), format!("sess-s{i}"));
        let home = root.join("homes").join(&seat);
        fs::create_dir_all(root.join("homes")).unwrap();
        git(&root.join("homes"), &["clone", "-q", trunk.to_str().unwrap(), home.to_str().unwrap()]);
        git(&home, &["fetch", "-q", "origin"]);
        let dir = global.join(".state/reflex-state").join(&sess);
        fs::create_dir_all(&dir).unwrap();
        let now = fleetd_infra::time::UtcTimestamp::now().unwrap().as_unix_f64();
        fs::write(dir.join("counters.json"), json!({"call-at": now - 20.0, "turn-opened-at": now - 30.0, "turn-ended-at": now - 10.0}).to_string()).unwrap();
        let mut rec = Map::new();
        rec.insert("v".into(), json!(2));
        rec.insert("seat".into(), json!(seat.clone()));
        rec.insert("harness".into(), json!("claude-native"));
        rec.insert("worktree".into(), json!(home.to_string_lossy()));
        rec.insert("session".into(), json!(sess));
        crate::record::put_map(&reg, &seat, &mut rec).unwrap();
        let pid = 1000 + i as i32;
        census.rows.push(Row {
            pid, ppid: 1, starttime: 777, comm: "claude".into(), kind: Kind::Anthropic, cli: "claude",
            seat: Some(seat.clone()), home: None, session: Some(sess), session_via: None, attribution: "env",
            family_env: None, session_shared: false, harness_pid: None, cwd: None, pane: None, leader: None,
            parent_pid: None, headless: false, child: false,
        });
        census.by_seat.insert(seat, vec![pid]);
        live.push(home);
    }
    for n in 1..=3 { fs::write(trunk.join("a.txt"), n.to_string()).unwrap(); git(&trunk, &["commit", "-qam", "c"]); }
    let census = Arc::new(Mutex::new(census));
    let read = Arc::clone(&census);
    let listed: Arc<Mutex<Vec<crate::wake::rebind::PaneInfo>>> = Arc::default();
    let panes = Arc::clone(&listed);
    let mut duty = SeatsDuty::new(&global, &state_root, None)
        .with_runtime(proc_root, Arc::new(move |_| read.lock().unwrap().clone()), Arc::new(move || Ok(panes.lock().unwrap().clone())));
    let (tell, told) = inbox();
    duty.seat_tell = Some(tell);
    let judged = || serde_json::from_slice::<Map<String, Value>>(&fs::read(global.join(".state/desk-looks.json")).unwrap_or_default()).ok()
        .and_then(|doc| doc.get("judged").and_then(Value::as_object).cloned()).unwrap_or_default();
    let now = fleetd_infra::time::UtcTimestamp::now().unwrap().as_unix_f64();
    // Three commits behind the trunk on the local ref alone, as the telling reads them; the homes hold no work yet.
    let behind = |home: &Path| git(home, &["fetch", "-q", "origin", "main:refs/remotes/origin/main"]);

    // Five homes due and none judged: two of them, the oldest looked-at first, and no line, for a home holds no work.
    assert!(duty.desk_waits_at(now).is_empty() && told.lock().unwrap().is_empty());
    let first = judged();
    assert_eq!(first.len(), 2, "two homes a look, of {SEATS} due: {first:?}");
    assert!(first.contains_key("s0") && first.contains_key("s1"), "{first:?}");
    // Inside the window: the two just judged are not read again, and the two never judged are, oldest first.
    assert!(duty.desk_waits_at(now + 60.0).is_empty() && told.lock().unwrap().is_empty());
    let second = judged();
    for seat in ["s0", "s1"] {
        assert_eq!(second.get(seat).and_then(crate::facts::num), first.get(seat).and_then(crate::facts::num), "{seat} read again inside its window");
    }
    assert!(second.contains_key("s2") && second.contains_key("s3"), "{second:?}");
    // s1 runs on no process from here, so it is not judged at any look and its first look stands.
    let mut held = census.lock().unwrap();
    held.rows.retain(|row| row.seat.as_deref() != Some("s1"));
    held.by_seat.remove("s1");
    drop(held);
    // The next window: of the four due, the two oldest are judged, and s4's home holds work, so its seat is told.
    let next = now + 86_400.0;
    behind(&live[4]);
    fs::write(live[4].join("note"), "mine").unwrap();
    let said = duty.desk_waits_at(next);
    let state = format!("s4 status {:?} judged {:?}", git(&live[4], &["status", "--porcelain"]), judged());
    assert_eq!(said.len(), 1, "{state}");
    let rows = told.lock().unwrap().clone();
    assert_eq!(rows.len(), 1, "{rows:?}");
    assert_eq!(rows[0].0, "s4", "{rows:?}");
    let third = judged();
    assert_eq!(third.get("s4").and_then(crate::facts::num), Some(next), "{third:?}");
    assert_eq!(third.get("s1").and_then(crate::facts::num), first.get("s1").and_then(crate::facts::num), "a seat that does not run was judged");
    assert_eq!(third.get("s1").and_then(crate::facts::num), first.get("s1").and_then(crate::facts::num), "a seat that does not run was judged");
    duty.watches.stop();
    let _ = fs::remove_dir_all(&root);
}

// danger: stuck: dead seats with worktrees starve live seats in desk_waits_at forever while waking /proc and settings every 30 s.
#[test]
fn dead_seats_do_not_starve_live_seats_in_desk_waits_and_judged_survives_release() {
    let root = std::env::temp_dir().join(format!("t14093-desk-starve-{}", std::process::id()));
    let _ = fs::remove_dir_all(&root);
    let (global, state_root, proc_root) = (root.join("_global"), root.join("_global/fleetd-front"), root.join("proc"));
    for dir in [&global, &state_root, &state_root.join("seats"), &proc_root, &global.join(".state")] {
        fs::create_dir_all(dir).unwrap();
    }
    fs::write(global.join("settings.json"), json!({"seats.desk_wait_tell_s": 86_400, "seats.launch_stale_behind_max": 2}).to_string()).unwrap();

    let trunk = root.join("trunk");
    fs::create_dir_all(&trunk).unwrap();
    git(&trunk, &["init", "-q"]);
    fs::write(trunk.join("a.txt"), "0").unwrap();
    git(&trunk, &["add", "a.txt"]);
    git(&trunk, &["commit", "-qm", "c0"]);

    let reg = crate::duty::register_at(&global, &state_root);
    // 10 dead seats sorting alphabetically BEFORE the live seat "z-live".
    for i in 0..10 {
        let seat = format!("a-dead-{i:02}");
        let mut rec = Map::new();
        rec.insert("v".into(), json!(2));
        rec.insert("seat".into(), json!(seat.clone()));
        rec.insert("harness".into(), json!("claude-native"));
        rec.insert("worktree".into(), json!(root.join("missing").join(&seat).to_string_lossy()));
        rec.insert("session".into(), json!(format!("sess-{seat}")));
        let fds = proc_root.join((9000 + i).to_string()).join("fd");
        fs::create_dir_all(&fds).unwrap();
        std::os::unix::fs::symlink(root.join(format!("sess-{seat}.jsonl")), fds.join("3")).unwrap();
        crate::record::put_map(&reg, &seat, &mut rec).unwrap();
    }

    let live_seat = "z-live";
    let sess = "sess-z-live";
    let home = root.join("homes").join(live_seat);
    fs::create_dir_all(root.join("homes")).unwrap();
    git(&root.join("homes"), &["clone", "-q", trunk.to_str().unwrap(), home.to_str().unwrap()]);
    for n in 1..=3 {
        fs::write(trunk.join("a.txt"), n.to_string()).unwrap();
        git(&trunk, &["commit", "-qam", "c"]);
    }
    git(&home, &["fetch", "-q", "origin", "main:refs/remotes/origin/main"]);
    fs::write(home.join("dirty.txt"), "work").unwrap();

    let now = fleetd_infra::time::UtcTimestamp::now().unwrap().as_unix_f64();
    let dir = global.join(".state/reflex-state").join(sess);
    fs::create_dir_all(&dir).unwrap();
    fs::write(dir.join("counters.json"), json!({"call-at": now - 20.0, "turn-opened-at": now - 30.0, "turn-ended-at": now - 10.0}).to_string()).unwrap();
    let mut rec = Map::new();
    rec.insert("v".into(), json!(2));
    rec.insert("seat".into(), json!(live_seat));
    rec.insert("harness".into(), json!("claude-native"));
    rec.insert("worktree".into(), json!(home.to_string_lossy()));
    rec.insert("session".into(), json!(sess));
    crate::record::put_map(&reg, live_seat, &mut rec).unwrap();

    let mut census = Census::default();
    census.rows.push(Row {
        pid: 4242, ppid: 1, starttime: 777, comm: "claude".into(), kind: Kind::Anthropic, cli: "claude",
        seat: Some(live_seat.into()), home: None, session: Some(sess.into()), session_via: None, attribution: "env",
        family_env: None, session_shared: false, harness_pid: None, cwd: None, pane: None, leader: None,
        parent_pid: None, headless: false, child: false,
    });
    census.by_seat.insert(live_seat.into(), vec![4242]);
    let census = Arc::new(Mutex::new(census));
    let read = Arc::clone(&census);
    let mut duty = SeatsDuty::new(&global, &state_root, None)
        .with_runtime(proc_root, Arc::new(move |_| read.lock().unwrap().clone()), Arc::new(|| Ok(Vec::new())));
    let (tell, told) = inbox();
    duty.seat_tell = Some(Arc::clone(&tell));

    let said = duty.desk_waits_at(now);
    assert_eq!(said.len(), 1, "live seat z-live must not be starved by 10 dead a-dead-* seats: {said:?}");
    assert_eq!(told.lock().unwrap().len(), 1);
    assert_eq!(told.lock().unwrap()[0].0, live_seat);

    // Release convergence must preserve `judged` so live seats are not re-judged on every deploy.
    let _ = crate::duty::desk::converge_desks_on(&duty, "rel-72", Instant::now() + Duration::from_secs(120), &tell);
    let doc: Map<String, Value> = serde_json::from_slice(&fs::read(global.join(".state/desk-looks.json")).unwrap()).unwrap();
    let judged_ts = doc.get("judged").and_then(Value::as_object).and_then(|j| j.get(live_seat)).and_then(crate::facts::num);
    assert_eq!(judged_ts, Some(now), "converge_desks_on wiped `judged`: {doc:?}");

    duty.watches.stop();
    let _ = fs::remove_dir_all(&root);
}
