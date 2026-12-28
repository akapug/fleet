
use super::*;

/// `me`, stopped, of the project toya, whose team has the lead lead-a and the worker mate; lead-b leads the project far.
/// The integrator setting names lead-b, whom no refusal may name for toya.
fn two_projects(tag: &str, settings: Value) -> Env {
    let mut map = json!({"seats.integrator_seat": "lead-b"});
    for (k, v) in settings.as_object().unwrap() { map[k] = v.clone(); }
    let env = Env::new(tag, "", false, true, map);
    fs::remove_dir_all(&env.host.old_proc).unwrap();
    *env.census.lock().unwrap() = Census::default();
    let global = env.root.join("_global");
    let (repo, far, room) = (env.root.join("repo"), env.root.join("repo/far"), env.root.join("room"));
    for dir in [repo.join(".git/worktrees/room"), far.join(".git"), room.clone(), env.root.join("forged")] { fs::create_dir_all(dir).unwrap(); }
    fs::write(repo.join(".git/worktrees/room/gitdir"), format!("{}/.git\n", room.display())).unwrap();
    for folder in ["room", "forged"] { fs::write(env.root.join(folder).join(".git"), format!("gitdir: {}/.git/worktrees/room\n", repo.display())).unwrap(); }
    fs::write(global.join("registry.json"), json!({"projects": {"toya": {"path": repo}, "far": {"path": far}}}).to_string()).unwrap();
    let team = |lead: &str| json!({"v": 1, "members": [{"seat": lead, "family": "codex", "role": "lead"}, {"seat": "mate", "family": "codex", "role": "builder"}]});
    fs::write(global.join("registry-authored.json"), json!({"projects": {"toya": {"path": repo, "team": team("lead-a")}, "far": {"path": far, "team": team("lead-b")}}}).to_string()).unwrap();
    for (seat, project) in [("lead-a", "toya"), ("mate", "toya"), ("lead-b", "far"), ("faraway", "far")] {
        fs::write(global.join(format!("fleetd-front/seats/{seat}.json")), json!({"seat": seat, "harness": "vendor-cli", "cli": "devin", "pane_host": "double",
            "worktree": repo, "session": SID, "project": project}).to_string()).unwrap();
    }
    record(&env, "project", json!("toya"));
    env
}

/// One field of `me`'s record; null takes it out.
fn record(env: &Env, key: &str, value: Value) {
    let path = env.root.join("_global/fleetd-front/seats/me.json");
    let mut me: Map<String, Value> = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
    if value.is_null() { me.remove(key); } else { me.insert(key.to_owned(), value); }
    fs::write(path, serde_json::to_vec(&me).unwrap()).unwrap();
}

/// `fleet seat WORDS` by `who`, whose key holds no seats.manage.
fn by(env: &Env, who: &str, words: &[&str]) -> (i64, String) {
    env.words_as(&json!({"name": who, "capabilities": ["chat.post", "cli.run"]}), &[&["seat"], words].concat(), None, Duration::from_secs(60))
}

const ACTS: [&[&str]; 4] = [&["start", "me", "--dry-run"], &["resume", "me", "--dry-run"], &["relaunch", "me", "--dry-run"], &["stop", "me", "--dry-run"]];

fn refused(env: &Env, who: &str, words: &[&str], says: &str) {
    let (rc, text) = by(env, who, words);
    assert!(rc != 0 && text.contains(says), "{who} {words:?} is refused with {says:?}: {rc} {text}");
}

#[test]
fn a_lead_starts_resumes_restarts_and_stops_its_own_projects_agent() {
    let env = two_projects("lead-own", json!({}));
    for words in ACTS {
        let (rc, text) = by(&env, "lead-a", words);
        assert_eq!(rc, 0, "{words:?}: {text}");
    }
    let (rc, text) = by(&env, "lead-a", &["resume", "me", "--no-first-turn"]);
    assert_eq!(rc, 0, "{text}");
    assert_eq!(env.events().iter().filter(|e| e.starts_with("start")).count(), 1, "{:?}", env.events());
}

#[test]
fn nobody_else_does_and_the_refusal_names_the_agents_own_lead() {
    let env = two_projects("lead-others", json!({}));
    for words in ACTS {
        for who in ["lead-b", "mate", "nobody"] { refused(&env, who, words, "holds no seats.manage; ask the lead, lead-a"); }
        let mut far = words.to_vec();
        far[1] = "faraway";
        refused(&env, "lead-a", &far, "holds no seats.manage; ask the lead, lead-b");
    }
    record(&env, "project", Value::Null);
    for words in ACTS { refused(&env, "lead-a", words, "lead-a holds no seats.manage; ask the person who runs this fleet"); }
}

#[test]
fn a_team_that_does_not_read_or_names_no_one_lead_here_gives_nothing() {
    let env = two_projects("lead-unread", json!({}));
    let path = env.root.join("_global/registry-authored.json");
    let good: Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
    let mut two = good.clone();
    two["projects"]["toya"]["team"]["members"][1]["role"] = json!("lead");
    let mut elsewhere = good.clone();
    elsewhere["projects"]["toya"]["path"] = json!(env.root.join("room"));
    let mut malformed = good.clone();
    malformed["projects"]["toya"]["team"]["v"] = json!("1");
    for (case, bytes) in [("no JSON", "{".to_owned()), ("two leads", two.to_string()), ("another folder's team", elsewhere.to_string()), ("no version", malformed.to_string())] {
        fs::write(&path, bytes).unwrap();
        for words in ACTS {
            let (rc, text) = by(&env, "lead-a", words);
            assert!(rc == 2 && text.contains("holds no seats.manage; ask the person who runs this fleet"), "{case}: {words:?}: {rc} {text}");
        }
    }
    fs::write(&path, good.to_string()).unwrap();
    assert_eq!(by(&env, "lead-a", ACTS[1]).0, 0, "control: the team as it was");
}

#[test]
fn a_lead_does_not_undo_the_owners_rest_or_stop_nor_a_strangers() {
    use crate::wake::rest;
    let env = two_projects("lead-held", json!({}));
    let global = env.root.join("_global");
    let closed = |by: &str, before: Option<&str>| {
        let mut extra = Map::from_iter([(rest::CLOSED.to_owned(), json!({"pane": "pane-1"}))]);
        let _ = fs::remove_file(crate::lifecycle::rest_path(&global, "me"));
        if let Some(by) = before { extra.insert(rest::BEFORE.to_owned(), json!({"by": by, "at": 1.0})); }
        rest::mark_with(&global, "me", "set down", by, "owner", None, crate::record::now_epoch(), extra).unwrap();
    };
    for (by_whom, before, says) in [("owner", None, "rests by the word of owner"), ("lead-b", None, "rests by the word of lead-b"),
        ("somebody", None, "rests by the word of somebody"), ("mate", Some("owner"), "rests by the word of owner")] {
        closed(by_whom, before);
        for words in ACTS { refused(&env, "lead-a", words, says); }
        let (rc, text) = env.words(&["seat", "resume", "me", "--dry-run"]);
        assert!(if says.ends_with("owner") { rc == 1 && text.contains("own hand") } else { rc == 0 }, "seats.manage, {by_whom} {before:?}: {rc} {text}");
    }
    for (by_whom, before) in [("lead-a", None), ("mate", None), ("mate", Some(crate::walldoor::BY))] {
        closed(by_whom, before);
        let (rc, text) = by(&env, "lead-a", &["resume", "me", "--dry-run"]);
        assert_eq!(rc, 0, "{by_whom} {before:?}: {text}");
    }
    fs::write(crate::lifecycle::rest_path(&global, "me"), "{").unwrap();
    refused(&env, "lead-a", &["resume", "me", "--dry-run"], "UNKNOWN");
    fs::remove_file(crate::lifecycle::rest_path(&global, "me")).unwrap();
    let frozen = crate::lifecycle::freeze_path(&global, crate::lifecycle::FREEZE_RECORD_DIR, "me");
    fs::create_dir_all(frozen.parent().unwrap()).unwrap();
    fs::write(&frozen, json!({"seat": "me", "until": crate::record::now_epoch() + 600.0}).to_string()).unwrap();
    refused(&env, "lead-a", ACTS[1], "me is frozen");
    fs::remove_file(&frozen).unwrap();
    for (mark, says) in [(json!({"by": "owner", "at": "then"}), Some("was stopped by owner")), (json!({"by": "lead-b", "at": "then"}), Some("was stopped by lead-b")),
        (json!(true), Some("was stopped by nobody it names")), (json!({"by": "mate", "at": "then"}), None)] {
        record(&env, rest::STOPPED, mark);
        match says {
            Some(says) => refused(&env, "lead-a", ACTS[1], says),
            None => assert_eq!(by(&env, "lead-a", ACTS[1]).0, 0, "a stop by the project's own agent"),
        }
    }
}

#[test]
fn a_lead_gives_no_argument_test_mark_session_or_folder_from_outside() {
    let env = two_projects("lead-beyond", json!({}));
    let at = |folder: &str| env.root.join(folder).to_string_lossy().into_owned();
    let (room, sub, far, forged, out) = (at("room"), at("repo/.git"), at("repo/far"), at("forged"), at("proc"));
    refused(&env, "lead-a", &["start", "me", "--dry-run", "--", "--yolo"], "a program argument after -- is not a lead's to give; ask the person who runs this fleet");
    refused(&env, "lead-a", &["start", "me", "--dry-run", "--test", "--test-until", "1h"], "a test mark (--test) is not a lead's to give");
    refused(&env, "lead-a", &["start", "me", "--approve-start"], "not a flag it takes");
    refused(&env, "lead-a", &["resume", "me", "--dry-run", "--resume", "another-session"], "is not the one me's record names");
    refused(&env, "lead-a", &["relaunch", "me", "--dry-run", "--session", "another-session"], "is not the one me's record names");
    refused(&env, "lead-a", &["relaunch", "me", "--node-local", "--node-session", SID], "a word of the wire between two computers");
    for verb in ["start", "relaunch"] {
        for folder in [&far, &forged, &out, &"repo".to_owned()] {
            refused(&env, "lead-a", &[verb, "me", "--dry-run", "--cwd", folder], "is neither the checkout of toya nor a room of it");
        }
        for folder in [&room, &sub] {
            let (rc, text) = by(&env, "lead-a", &[verb, "me", "--dry-run", "--cwd", folder]);
            assert_eq!(rc, 0, "{verb} in {folder}: {text}");
        }
    }
    // A record that names no folder starts in the caller's, which the call chose.
    record(&env, "worktree", Value::Null);
    let lead = json!({"name": "lead-a", "capabilities": []});
    let (rc, text) = env.words_as(&lead, &["seat", "resume", "me", "--dry-run"], Some(&out), Duration::from_secs(60));
    assert!(rc == 2 && text.contains("is neither the checkout of toya"), "{rc} {text}");
}

#[test]
fn every_other_verb_and_an_emptied_or_struck_right_stay_with_seats_manage() {
    let env = two_projects("lead-verbs", json!({}));
    fs::create_dir_all(env.root.join("_global/keys")).unwrap();
    fs::write(env.root.join("_global/keys/me.json"), "{}").unwrap(); // spawn asks for a key file before it asks who may
    for words in [&["spawn", "me"][..], &["launch", "me"], &["close", "me", "--because", "done"], &["archive", "me", "--because", "done"], &["set", "me", "--model", "m"],
        &["down", "me"], &["up", "me"], &["freeze", "me"], &["fold", "me"], &["add", "me", "--harness", "vendor-cli", "--approve-start"], &["rehome", "me", "--config-home", "/srv/acme"], &["key", "me", "enter"]] {
        refused(&env, "lead-a", words, "seats.manage");
    }
    for settings in [json!({"seats.lead_acts": []}), json!({"seats.denied_capabilities": ["seats.manage"]})] {
        let env = two_projects("lead-off", settings.clone());
        for words in ACTS {
            let (rc, text) = by(&env, "lead-a", words);
            assert!(rc == 2 && text.contains("lead-a holds no seats.manage; ask the person who runs this fleet"), "{settings}: {words:?}: {rc} {text}");
        }
    }
}
