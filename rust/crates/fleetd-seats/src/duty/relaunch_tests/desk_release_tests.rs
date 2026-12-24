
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
