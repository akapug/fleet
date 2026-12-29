
use super::*;

fn rest_me(env: &Env, seat: &str) {
    let now = crate::record::now_epoch();
    crate::wake::rest::mark_with(&env.duty.global_dir, seat, "retired for good", "lead", "owner", None, now, Map::new()).expect("rest");
}

/// The agent, the verb, its real words, its dry words, what both answer, the dry run's code.
type Case<'a> = (&'a Env, &'a str, &'a [&'a str], &'a [&'a str], &'a str, i64);

#[test]
fn a_dry_run_is_refused_in_the_real_runs_words() {
    let guest = Env::new("said-guest", "", false, true, json!({"seats.guest_sessions": ["me=3"]}));
    fs::create_dir_all(guest.root.join("remote-seat/gates")).unwrap();
    fs::write(guest.root.join("remote-seat/gates/me.json"), "{}").unwrap();
    fs::remove_dir_all(&guest.host.old_proc).unwrap();
    *guest.census.lock().unwrap() = Census::default();
    let resting = stopped("said-rest");
    rest_me(&resting, "me");
    let live = Env::new("said-live", "", false, true, json!({}));
    let (busy, _con, helpers) = promised_restart_tests::devin("said-helpers");
    helpers.store(2, std::sync::atomic::Ordering::SeqCst);
    let table: [Case; 4] = [
        (&guest, "relaunch", &[], &["--dry-run"], "me runs on another computer", 1),
        (&busy, "stop", &[], &["--dry-run"], "Its end cuts them, so nothing was written, closed or stopped", 1),
        // A plan of a resting agent is shown on purpose, under the refusal.
        (&resting, "relaunch", &[], &["--dry-run"], "refusing to relaunch me: me is RESTING", 0),
        (&live, "resume", &[], &["--dry-run"], "REFUSED - me is already live", 1),
    ];
    let mut wrong = Vec::new();
    for (env, verb, real, dry, says, code) in table {
        for (words, want) in [(dry, code), (real, 1)] {
            let (rc, text) = env.words(&[&["seat", verb, "me"], words].concat());
            if rc != want || !text.lines().next().is_some_and(|line| line.contains(says)) { wrong.push(format!("{verb} {words:?}: {rc} {text}")); }
        }
    }
    assert!(wrong.is_empty(), "{}", wrong.join("\n\n"));
    let (_, plan) = resting.relaunch(&["--dry-run"]);
    assert!(plan.contains("after the rest ends, plan (nothing changed): "), "{plan}");
    // Typed on live: an agent that rests and lacks what a plan needs too. Its dry run still says the rest first.
    record_folder(&resting, &resting.root.join("gone"));
    let (rc, said) = resting.relaunch(&["--dry-run"]);
    assert!(rc == 1 && said.lines().next().is_some_and(|line| line.contains("me is RESTING")) && said.contains("is not there"), "{rc} {said}");
}

#[test]
fn the_list_offers_no_start_of_an_agent_that_rests() {
    let env = stopped("said-list");
    let new = json!({"seat": "fresh", "harness": "vendor-cli", "cli": "devin", "ts": "2026-01-01T00:00:00Z", "worktree": env.root.join("repo")});
    fs::write(env.root.join("_global/fleetd-front/seats/fresh.json"), new.to_string()).unwrap();
    let row = |env: &Env| env.seat(&["list", "--all"]).1.lines().find(|l| l.starts_with("fresh ")).unwrap_or_default().to_owned();
    assert!(row(&env).contains("`fleet seat spawn fresh` starts it"), "{}", row(&env));
    rest_me(&env, "fresh");
    assert!(row(&env).contains("fresh is RESTING") && !row(&env).contains("starts it"), "{}", row(&env));
}

#[test]
fn a_gone_folder_in_no_room_directory_names_no_move() {
    let env = stopped("said-gone");
    record_folder(&env, &env.root.join("gone"));
    let (rc, text) = env.relaunch(&[]);
    assert!(rc == 1 && text.contains("is not there") && text.contains("--cwd DIR") && !text.contains("--move"), "{rc} {text}");
    // Under a repository's room directory the move makes it, and is still named.
    let main = env.root.join("proj");
    assert!(std::process::Command::new("git").args(["init", "-q"]).arg(&main).status().is_ok_and(|s| s.success()));
    record_folder(&env, &env.root.join("proj-wt/seats/me"));
    let (rc, text) = env.relaunch(&[]);
    assert!(rc == 1 && text.contains("--move"), "{rc} {text}");
}

fn record_folder(env: &Env, folder: &std::path::Path) {
    let path = env.root.join("_global/fleetd-front/seats/me.json");
    let mut me: Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
    me["worktree"] = json!(folder);
    fs::write(path, me.to_string()).unwrap();
}

#[test]
fn a_refused_close_wrote_nothing() {
    let env = Env::new("said-close", "", false, true, json!({}));
    let path = env.root.join("_global/fleetd-front/seats/me.json");
    let mut me: Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
    me.as_object_mut().unwrap().remove("session");
    fs::write(&path, me.to_string()).unwrap();
    let sessions = env.root.join("devin-cli/config/sessions");
    fs::create_dir_all(&sessions).unwrap();
    fs::write(sessions.join(format!("{OLD_PID}.json")), json!({"sessionId": SID}).to_string()).unwrap();
    let (rc, text) = env.words(&["seat", "close", "me", "--because", "done"]);
    assert!(rc == 1 && text.contains("nothing was written"), "{rc} {text}");
    let after: Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
    assert_eq!(after, me, "{text}");
}
