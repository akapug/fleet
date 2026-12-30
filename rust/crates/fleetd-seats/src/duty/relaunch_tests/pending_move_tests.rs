//! A busy seat's `fleet seat set <seat> --cwd NEW --move` waits as pending and applies at its next relaunch.

use super::*;
use std::collections::BTreeMap;
use std::path::Path;

fn git(dir: &Path, args: &[&str]) -> String {
    let out = std::process::Command::new("git").args(["-c", "user.name=t", "-c", "user.email=t@t", "-c", "init.defaultBranch=main"]).args(args)
        .current_dir(dir).env("GIT_CONFIG_GLOBAL", "/dev/null").env("GIT_CONFIG_NOSYSTEM", "1").output().unwrap();
    assert!(out.status.success(), "git {args:?} in {}: {}", dir.display(), String::from_utf8_lossy(&out.stderr));
    String::from_utf8_lossy(&out.stdout).into_owned()
}

/// [`Env`]'s seat with its room at `rooms/me` (a linked worktree of `main`), the integrator `operator`, every row told
/// kept, and a census that follows the fake /proc: once the old process has ended, the walk lists nothing of the seat.
struct Rooms { env: Env, repo: PathBuf, old: String, new: String, told: Arc<Mutex<Vec<(String, String)>>> }

impl Rooms {
    // writes: fleet's own
    fn new(tag: &str, exits: bool, closes: bool) -> Rooms {
        let mut env = Env::new(tag, "", exits, closes, json!({"seats.integrator_seat": "operator"}));
        let (repo, old, new) = (env.root.join("main"), env.root.join("rooms/me"), env.root.join("moved/me"));
        fs::create_dir_all(&repo).unwrap();
        git(&repo, &["init", "-q"]);
        git(&repo, &["commit", "-q", "--allow-empty", "-m", "i"]);
        git(&repo, &["worktree", "add", "-q", "-b", "seat/me", old.to_str().unwrap()]);
        let (old, new) = (old.to_string_lossy().into_owned(), new.to_string_lossy().into_owned());
        let path = env.root.join("_global/fleetd-front/seats/me.json");
        let mut rec: Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
        rec["worktree"] = json!(old);
        fs::write(&path, rec.to_string()).unwrap();
        let (gone, shared) = (env.host.old_proc.clone(), Arc::clone(&env.census));
        env.duty.census_fn = Some(Arc::new(move |_| if gone.exists() { shared.lock().unwrap().clone() } else { Census::default() }));
        let told: Arc<Mutex<Vec<(String, String)>>> = Arc::default();
        let into = Arc::clone(&told);
        env.duty.seat_tell = Some(Arc::new(move |to: &str, text: &str, _key: &str| { into.lock().unwrap().push((to.to_owned(), text.to_owned())); Ok(()) }));
        Rooms { env, repo, old, new, told }
    }
    fn record(&self) -> Value {
        serde_json::from_slice(&fs::read(self.env.root.join("_global/fleetd-front/seats/me.json")).unwrap()).unwrap()
    }
    fn registered(&self, path: &str) -> bool {
        git(&self.repo, &["worktree", "list", "--porcelain"]).lines().any(|l| l.strip_prefix("worktree ") == Some(path))
    }
    fn start_cwds(&self) -> Vec<String> {
        self.env.host.seen.lock().unwrap().starts.iter().map(|s| s.cwd.clone()).collect()
    }
    /// `--cwd NEW --move` asked while the seat runs: nothing moves, and the move waits on its record.
    fn pend(&self) {
        let (rc, text) = self.env.seat(&["set", "me", "--cwd", &self.new, "--move"]);
        assert_eq!(rc, 0, "{text}");
        assert!(text.contains("never moved under a running seat") && text.contains("pending_move") && text.contains("next relaunch or start"), "{text}");
        let rec = self.record();
        assert_eq!((rec["worktree"].as_str(), rec["pending_move"]["to"].as_str()), (Some(self.old.as_str()), Some(self.new.as_str())), "{rec}");
        assert!(self.registered(&self.old) && fs::symlink_metadata(&self.new).is_err(), "nothing moved yet");
        assert!(self.env.events().is_empty(), "nothing was typed, stopped or started: {:?}", self.env.events());
    }
}

impl Rooms {
    /// `me` as a claude seat whose own home trusts only its old room: no entry for NEW nor for the repository that holds it.
    // writes: fleet's own
    fn claude(tag: &str) -> Rooms {
        let r = Rooms::new(tag, true, false);
        let cfg = r.env.root.join("claude-cfg");
        fs::create_dir_all(&cfg).unwrap();
        fs::write(cfg.join(".claude.json"), json!({"projects": {r.old.clone(): {"hasTrustDialogAccepted": true}}}).to_string()).unwrap();
        let path = r.env.root.join("_global/fleetd-front/seats/me.json");
        let mut doc: Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
        let m = doc.as_object_mut().unwrap();
        for k in ["cli", "agent_cmd"] { m.remove(k); }
        m.insert("harness".into(), json!("claude-native"));
        m.insert("family".into(), json!("claude"));
        m.insert("config_home".into(), json!(cfg.to_string_lossy()));
        fs::write(&path, serde_json::to_vec(&doc).unwrap()).unwrap();
        r
    }
}

#[test]
fn a_pending_move_to_an_untrusted_claude_folder_starts_in_the_old_room() {
    let r = Rooms::claude("pend-untrusted");
    let (rc, text) = r.env.seat(&["set", "me", "--cwd", &r.new, "--move"]);
    assert_eq!(rc, 0, "{text}");
    assert!(text.contains("is not trusted in this home; the move waits") && text.contains("starts in"), "{text}");
    let rec = r.record();
    assert_eq!((rec["worktree"].as_str(), rec["pending_move"]["to"].as_str()), (Some(r.old.as_str()), Some(r.new.as_str())), "queued, nothing moved: {rec}");
    assert!(r.told.lock().unwrap().iter().any(|(_, t)| t.contains("is not trusted in this home; the move waits")), "{:?}", r.told.lock().unwrap());
    let (rc, text) = r.env.relaunch(&["--now"]);
    assert_eq!(rc, 0, "{text}");
    assert_eq!(r.start_cwds(), [r.old.as_str()], "the seat starts in its old room: {text}");
    let rec = r.record();
    assert_eq!(rec["worktree"].as_str(), Some(r.old.as_str()), "{rec}");
    assert_eq!(rec["pending_move"]["to"].as_str(), Some(r.new.as_str()), "the move stays queued: {rec}");
    assert!(r.registered(&r.old) && !r.registered(&r.new), "nothing moved: {text}");
    let doc: Value = serde_json::from_slice(&fs::read(r.env.root.join("claude-cfg/.claude.json")).unwrap()).unwrap();
    let trusts = |p: &str| doc["projects"][p]["hasTrustDialogAccepted"] == json!(true);
    assert!(trusts(&r.old) && !trusts(&r.new) && !trusts(r.repo.to_str().unwrap()), "the old room stays trusted and no trust is given for NEW or its repository: {doc}");
}

#[test]
fn a_pending_move_proceeds_when_blocking_prompts_answers_trust_for_registered_repo() {
    let all_trust = json!([
        "Do you trust the files in this folder? => option: Yes, proceed",
        "Quick safety check: Is this a project you created or one you trust? => option: Yes, I trust this folder",
        "Trust this folder? => option: Yes, I trust this folder",
        "Trust this repository? => option: Yes, I trust this repository",
    ]);
    let write_settings = |r: &Rooms, rows: &Value| {
        let p = r.env.root.join("_global/settings.json");
        let mut s: Value = serde_json::from_slice(&fs::read(&p).unwrap()).unwrap();
        s["seats.blocking_prompts"] = rows.clone();
        fs::write(&p, s.to_string()).unwrap();
    };
    let register_repo = |r: &Rooms| {
        let base = fs::canonicalize(&r.repo).unwrap();
        let entry = json!({"projects": {"acme": {"path": base}}}).to_string();
        fs::write(r.env.root.join("_global/registry.json"), &entry).unwrap();
        fs::write(r.env.root.join("_global/registry-authored.json"), &entry).unwrap();
    };

    // 1. Registered repo + blocking_prompts answers all trust headings -> move proceeds at relaunch, no trust wait/page.
    let mut r = Rooms::claude("pend-trust-answered");
    r.env.duty.timings.blocking_prompt_watch_s = Some(1.0);
    write_settings(&r, &all_trust);
    register_repo(&r);
    r.pend();
    assert!(r.told.lock().unwrap().is_empty(), "answered trust must not page anyone: {:?}", r.told.lock().unwrap());
    let (rc, text) = r.env.relaunch(&["--now"]);
    assert_eq!(rc, 0, "{text}");
    assert_eq!(r.start_cwds(), [r.new.as_str()], "relaunch moves and starts in NEW: {text}");
    assert!(r.registered(&r.new) && !r.registered(&r.old), "room moved to NEW");
    assert!(r.told.lock().unwrap().is_empty(), "no trust escalation after relaunch: {:?}", r.told.lock().unwrap());

    // 2. Unregistered repo + blocking_prompts answers trust -> MUST STILL WAIT.
    let mut r = Rooms::claude("pend-trust-unregistered");
    r.env.duty.timings.blocking_prompt_watch_s = Some(1.0);
    write_settings(&r, &all_trust);
    let (rc, text) = r.env.seat(&["set", "me", "--cwd", &r.new, "--move"]);
    assert_eq!(rc, 0, "{text}");
    assert!(text.contains("is not trusted in this home; the move waits"), "unregistered repo must still wait: {text}");

    // 3. Registered repo + blocking_prompts answers trust + explicit decline in .claude.json -> MUST STILL WAIT.
    let mut r = Rooms::claude("pend-trust-declined");
    r.env.duty.timings.blocking_prompt_watch_s = Some(1.0);
    write_settings(&r, &all_trust);
    register_repo(&r);
    let repo_real = fs::canonicalize(&r.repo).unwrap();
    fs::write(
        r.env.root.join("claude-cfg/.claude.json"),
        json!({"projects": {
            r.old.clone(): {"hasTrustDialogAccepted": true},
            repo_real.to_string_lossy().into_owned(): {"hasTrustDialogAccepted": false},
        }}).to_string(),
    ).unwrap();
    let (rc, text) = r.env.seat(&["set", "me", "--cwd", &r.new, "--move"]);
    assert_eq!(rc, 0, "{text}");
    assert!(text.contains("is not trusted in this home; the move waits"), "explicit decline must still wait: {text}");
}

#[test]
fn pending_move_never_moves_a_replacement_worktree() {
    let r = Rooms::new("pend-rebind", true, false);
    r.pend();
    let other = r.env.root.join("rooms/other");
    let other = other.to_str().unwrap();
    git(&r.repo, &["worktree", "add", "-q", "--detach", other]);
    let (rc, text) = r.env.seat(&["set", "me", "--cwd", other]);
    assert_eq!(rc, 0, "{text}");
    let (rc, text) = r.env.relaunch(&["--now"]);
    assert_eq!(rc, 0, "{text}");
    assert_eq!(r.start_cwds(), [other], "{text}");
    assert!(r.registered(&r.old) && r.registered(other) && !r.registered(&r.new), "{text}");
}

#[test]
fn pending_move_preserves_the_closed_session_on_resume() {
    let r = Rooms::new("pend-close", true, true);
    r.pend();
    let (rc, text) = r.env.seat(&["close", "me", "--because", "set down", "--force"]);
    assert_eq!(rc, 0, "{text}");
    let mut rec = r.record();
    rec.as_object_mut().unwrap().remove("session");
    fs::write(r.env.root.join("_global/fleetd-front/seats/me.json"), rec.to_string()).unwrap();
    let (rc, text) = r.env.seat(&["resume", "me", "--no-first-turn"]);
    assert!(r.registered(&r.new), "{text}");
    assert_eq!(rc, 0, "{text}");
    assert_eq!(r.start_cwds(), [r.new.as_str()]);
    assert!(r.env.host.seen.lock().unwrap().starts[0].line.contains(SID) && text.contains("its rest ended"), "{text}");
}

/// THE RED TOOTH: a running seat's --move records the move pending (it refused before), and its next relaunch, `--now`
/// here, ends the old process, moves the room, and starts the seat in NEW.
#[test]
fn a_running_seats_move_waits_pending_and_its_relaunch_starts_it_in_new() {
    let r = Rooms::new("pend-now", true, false);
    r.pend();
    let (rc, again) = r.env.seat(&["set", "me", "--cwd", &r.new, "--move"]);
    assert_eq!((rc, again.contains("already waiting to move")), (0, true), "asking again is Unchanged: {again}");
    let (rc, text) = r.env.relaunch(&["--now"]);
    let ev = r.env.events();
    assert_eq!(rc, 0, "{text} {ev:?}");
    assert_eq!(ev.iter().filter(|e| e.starts_with("start")).collect::<Vec<_>>(), ["start old_alive=false"], "one start, after the old process ended: {ev:?}");
    assert_eq!(r.start_cwds(), vec![r.new.as_str()], "the seat starts in NEW: {text}");
    assert!(text.contains("its pending move applied") && text.contains(&format!("room moved from {} to {}", r.old, r.new)), "{text}");
    let rec = r.record();
    assert_eq!(rec["worktree"].as_str(), Some(r.new.as_str()), "{rec}");
    assert!(rec.get("pending_move").is_none(), "the move is done, so nothing waits: {rec}");
    assert!(r.registered(&r.new) && !r.registered(&r.old) && fs::read_link(&r.old).ok().as_deref() == Some(Path::new(&r.new)), "the room moved through its repository and left OLD -> NEW for the vendor CLI");
    assert!(r.told.lock().unwrap().is_empty(), "a move that applied tells nobody: {:?}", r.told.lock().unwrap());
}

/// A room among another repository's rooms: git moves no worktree there, so the restart makes a fresh one at that
/// repository's main.
// danger: lost-data: what stands uncommitted in the old home would go with a home that is moved or taken away
#[test]
fn a_move_to_another_repositorys_rooms_makes_a_fresh_one_and_leaves_the_old_home_whole() {
    let mut r = Rooms::new("pend-other", true, false);
    let other = r.env.root.join("other");
    fs::create_dir_all(&other).unwrap();
    git(&other, &["init", "-q"]);
    git(&other, &["commit", "-q", "--allow-empty", "-m", "o"]);
    git(&other, &["remote", "add", "origin", r.repo.to_str().unwrap()]);
    git(&other, &["update-ref", "refs/remotes/origin/main", "HEAD"]);
    r.new = r.env.root.join("other-wt/seats/me").to_string_lossy().into_owned();
    fs::write(Path::new(&r.old).join("note"), "mine").unwrap();
    r.pend();
    let (rc, text) = r.env.relaunch(&["--now"]);
    assert_eq!(rc, 0, "{text}");
    assert_eq!(r.start_cwds(), [r.new.as_str()], "{text}");
    assert!(git(&other, &["worktree", "list", "--porcelain"]).contains(&r.new) && r.registered(&r.old), "{text}");
    assert_eq!(fs::read_to_string(Path::new(&r.old).join("note")).unwrap(), "mine");
    let rec = r.record();
    assert!(rec["worktree"] == json!(r.new) && rec.get("pending_move").is_none() && r.told.lock().unwrap().is_empty(), "{rec}");
}

/// Moving a Claude seat to ANOTHER repository whose main checkout is NOT trusted in `.claude.json` must wait
/// even when the old repository IS trusted — both when the seat is running (at ask and at relaunch) and when stopped.
#[test]
fn a_move_to_another_untrusted_repo_waits_even_when_old_repo_is_trusted() {
    let make_other = |root: &Path, origin: &Path| {
        let other = root.join("other");
        fs::create_dir_all(&other).unwrap();
        git(&other, &["init", "-q"]);
        git(&other, &["commit", "-q", "--allow-empty", "-m", "o"]);
        git(&other, &["remote", "add", "origin", origin.to_str().unwrap()]);
        git(&other, &["update-ref", "refs/remotes/origin/main", "HEAD"]);
        other
    };
    let trust_old_repo = |r: &Rooms| {
        let cfg = r.env.root.join("claude-cfg/.claude.json");
        let old_repo = fs::canonicalize(&r.repo).unwrap();
        fs::write(&cfg, json!({"projects": {
            r.old.clone(): {"hasTrustDialogAccepted": true},
            old_repo.to_string_lossy().into_owned(): {"hasTrustDialogAccepted": true},
        }}).to_string()).unwrap();
    };

    // 1. Running seat: old repo is trusted, other repo is NOT -> ask waits on trust, and relaunch stays in OLD.
    let mut r = Rooms::claude("pend-other-untrusted-run");
    trust_old_repo(&r);
    let other = make_other(&r.env.root, &r.repo);
    r.new = r.env.root.join("other-wt/seats/me").to_string_lossy().into_owned();
    let (rc, text) = r.env.seat(&["set", "me", "--cwd", &r.new, "--move"]);
    assert_eq!(rc, 0, "{text}");
    assert!(text.contains("is not trusted in this home; the move waits"), "running ask must wait on trust: {text}");
    let (rc, text) = r.env.relaunch(&["--now"]);
    assert_eq!(rc, 0, "{text}");
    assert_eq!(r.start_cwds(), [r.old.as_str()], "relaunch must stay in OLD: {text}");
    let rec = r.record();
    assert_eq!((rec["worktree"].as_str(), rec["pending_move"]["to"].as_str()), (Some(r.old.as_str()), Some(r.new.as_str())), "{rec}");
    assert!(!git(&other, &["worktree", "list", "--porcelain"]).contains(&r.new), "no room made in untrusted repo");

    // 2. Stopped seat: old repo is trusted, other repo is NOT -> ask waits on trust instead of calling room_make.
    let mut r = Rooms::claude("pend-other-untrusted-stop");
    trust_old_repo(&r);
    let other = make_other(&r.env.root, &r.repo);
    r.new = r.env.root.join("other-wt/seats/me").to_string_lossy().into_owned();
    fs::remove_dir_all(&r.env.host.old_proc).unwrap();
    let (rc, text) = r.env.seat(&["set", "me", "--cwd", &r.new, "--move"]);
    assert_eq!(rc, 0, "{text}");
    assert!(text.contains("is not trusted in this home; the move waits"), "stopped ask must wait on trust: {text}");
    let rec = r.record();
    assert_eq!((rec["worktree"].as_str(), rec["pending_move"]["to"].as_str()), (Some(r.old.as_str()), Some(r.new.as_str())), "{rec}");
    assert!(!git(&other, &["worktree", "list", "--porcelain"]).contains(&r.new), "no room made in untrusted repo");
}

/// The Orca roll's path: a draining relaunch queues, the seat's own exit ends it, and the seat waker's look fires the
/// queue; the fire finds the process gone and moves the room before it reads the cwd.
#[test]
fn a_queued_relaunch_that_fires_after_the_exit_moves_the_room_first() {
    let r = Rooms::new("pend-queue", false, false);
    r.pend();
    let records = r.env.root.join("_global/fleetd-front/seats");
    let pids = BTreeMap::from([(OLD_PID, None)]);
    let args = vec!["me".to_owned(), "--no-first-turn".to_owned()];
    crate::relaunchqueue::write(&records, "me", &crate::relaunchqueue::record("me", &args, "orca-roll", "2026-12-21T00:00:00Z", "pane-1", "/exit", &pids, false)).unwrap();
    fs::remove_dir_all(&r.env.host.old_proc).unwrap();
    let said = r.env.duty.queued_relaunches_as_kernel();
    assert!(said.iter().any(|l| l.contains("queued relaunch fired")), "{said:?} {:?}", r.env.events());
    assert_eq!(r.start_cwds(), vec![r.new.as_str()], "the fired relaunch starts it in NEW: {said:?}");
    let rec = r.record();
    assert_eq!(rec["worktree"].as_str(), Some(r.new.as_str()), "{rec}");
    assert!(rec.get("pending_move").is_none(), "{rec}");
    assert!(r.registered(&r.new), "the room moved");
}

/// A move that fails in the window (NEW was made since the ask) never leaves a half-moved room: the seat starts in OLD,
/// the move stays pending with why, and the integrator gets one row.
#[test]
fn a_move_that_fails_at_the_relaunch_starts_the_seat_in_old_and_stays_pending() {
    let r = Rooms::new("pend-fail", true, false);
    r.pend();
    fs::create_dir_all(&r.new).unwrap();
    fs::write(Path::new(&r.new).join("someone-elses"), "x").unwrap();
    let (rc, text) = r.env.relaunch(&["--now"]);
    let ev = r.env.events();
    assert_eq!(rc, 0, "{text} {ev:?}");
    assert_eq!(r.start_cwds(), vec![r.old.as_str()], "the seat starts in OLD: {text}");
    assert!(text.contains("did not apply") && text.contains("already there"), "the answer says the move failed and why: {text}");
    let rec = r.record();
    assert_eq!((rec["worktree"].as_str(), rec["pending_move"]["to"].as_str()), (Some(r.old.as_str()), Some(r.new.as_str())), "{rec}");
    assert!(rec["pending_move"]["failed"].as_str().is_some_and(|f| f.contains("already there")) && rec["pending_move"]["tries"] == json!(1), "{rec}");
    assert!(r.registered(&r.old) && Path::new(&r.new).join("someone-elses").is_file(), "OLD stands and NEW is untouched");
    let told = r.told.lock().unwrap().clone();
    assert_eq!(told.len(), 1, "{told:?}");
    assert!(told[0].0 == "operator" && told[0].1.contains("did not apply") && told[0].1.contains(&r.new), "{told:?}");
    // A second relaunch hitting the same failure reason must not spam the integrator again.
    let (rc, text2) = r.env.relaunch(&["--now"]);
    assert_eq!(rc, 0, "{text2}");
    assert_eq!(r.told.lock().unwrap().len(), 1, "same failure reason must not send a second row");
    assert_eq!(r.record()["pending_move"]["tries"], json!(1), "tries stays 1 for the same reason");
    let (rc, status) = r.env.seat(&["status", "me"]);
    assert!(rc == 0 && status.contains(&format!("move to {} pending", r.new)) && status.contains("its last try failed"), "{status}");
    // --cwd OLD --move withdraws it.
    let (rc, text) = r.env.seat(&["set", "me", "--cwd", &r.old, "--move"]);
    assert!(rc == 0 && text.contains("withdrawn"), "{text}");
    assert!(r.record().get("pending_move").is_none(), "{}", r.record());
}

/// Bug 1: a rehomed seat (`rehomed_from`) that also has a pending room move must carry its final transcript from
/// `rehomed_from` under OLD's slug BEFORE moving the room to NEW; moving first makes `carry_session` look under
/// `OLD_HOME/projects/<slug(NEW)>` which does not exist and wedges the seat permanently.
#[test]
fn a_rehomed_seat_with_a_pending_move_carries_its_session_before_moving() {
    let r = Rooms::new("pend-rehome", true, false);
    let old_home = r.env.root.join("old-home");
    let new_home = r.env.root.join("new-home");
    let old_proj = PathBuf::from(crate::census::claude_project(old_home.to_str().unwrap(), &r.old));
    fs::create_dir_all(&old_proj).unwrap();
    fs::create_dir_all(&new_home).unwrap();
    fs::write(old_proj.join(format!("{SID}.jsonl")), "{\"turn\":1}\n").unwrap();
    let path = r.env.root.join("_global/fleetd-front/seats/me.json");
    let mut rec = r.record();
    rec["config_home"] = json!(new_home.to_string_lossy());
    rec["rehomed_from"] = json!(old_home.to_string_lossy());
    fs::write(&path, rec.to_string()).unwrap();

    r.pend();
    let (rc, text) = r.env.relaunch(&["--now"]);
    assert_eq!(rc, 0, "{text} {:?}", r.env.events());
    assert_eq!(r.start_cwds(), vec![r.new.as_str()], "seat starts in NEW: {text}");
    let rec = r.record();
    assert_eq!(rec["worktree"].as_str(), Some(r.new.as_str()), "{rec}");
    assert!(rec.get("pending_move").is_none(), "{rec}");
    assert!(rec.get("rehomed_from").is_none(), "rehomed_from cleared once carried: {rec}");
    let new_transcript = PathBuf::from(crate::census::claude_project(new_home.to_str().unwrap(), &r.new)).join(format!("{SID}.jsonl"));
    assert_eq!(fs::read_to_string(&new_transcript).unwrap_or_default(), "{\"turn\":1}\n", "carried transcript followed to NEW");
}

/// Bug 4a: a refused `--expect-pid` relaunch on a stopped seat must not apply a pending move as a side effect.
#[test]
fn a_relaunch_with_expect_pid_refusal_does_not_apply_a_pending_move() {
    let r = Rooms::new("pend-expect-refuse", false, false);
    r.pend();
    fs::remove_dir_all(&r.env.host.old_proc).unwrap();
    let (rc, text) = r.env.relaunch(&["--expect-pid", "999999"]);
    assert_eq!(rc, 1, "expect-pid must refuse: {text}");
    assert!(r.registered(&r.old) && fs::symlink_metadata(&r.new).is_err(), "refused relaunch must not move the room: {text}");
    let rec = r.record();
    assert_eq!(rec["worktree"].as_str(), Some(r.old.as_str()), "{rec}");
    assert_eq!(rec["pending_move"]["to"].as_str(), Some(r.new.as_str()), "pending_move must remain intact: {rec}");
}

/// Bug 4b: if another process of the seat appears after `stop_first`, `relaunch_finish` must not move the room under it.
#[test]
fn relaunch_finish_does_not_move_the_room_when_a_new_process_appears_after_stop() {
    let mut r = Rooms::new("pend-race-live", true, false);
    r.pend();
    // Simulate a racing new process (pid 999) showing up in census as soon as OLD_PID ends.
    let gone = r.env.host.old_proc.clone();
    let shared = Arc::clone(&r.env.census);
    r.env.duty.census_fn = Some(Arc::new(move |_| {
        if gone.exists() {
            shared.lock().unwrap().clone()
        } else {
            let mut c = Census::default();
            c.by_seat.insert("me".into(), vec![999]);
            c
        }
    }));
    let (rc, text) = r.env.relaunch(&["--now"]);
    assert_eq!(rc, 1, "must refuse when another process is live: {text}");
    assert!(r.registered(&r.old) && fs::symlink_metadata(&r.new).is_err(), "room must not move under the racing live process: {text}");
    let rec = r.record();
    assert_eq!(rec["worktree"].as_str(), Some(r.old.as_str()), "{rec}");
    assert_eq!(rec["pending_move"]["to"].as_str(), Some(r.new.as_str()), "pending_move stays pending: {rec}");
}
