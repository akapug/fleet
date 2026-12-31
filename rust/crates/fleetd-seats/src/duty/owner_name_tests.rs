use super::*;
use std::fs;
use std::time::{Duration, Instant};

struct NoRoster;
impl fleetd_infra::duty::Roster for NoRoster {
    fn known(&self, _: &str) -> Option<bool> { Some(false) }
}

struct Estate { root: PathBuf, duty: SeatsDuty }

impl Drop for Estate {
    fn drop(&mut self) { let _ = fs::remove_dir_all(&self.root); }
}

impl Estate {
    fn new(tag: &str, settings: &str) -> Self {
        Self::with_chat(tag, settings, false)
    }

    fn with_chat(tag: &str, settings: &str, has_chat: bool) -> Self {
        let root = std::env::temp_dir().join(format!("fleetd-owner-name-{tag}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        let global = root.join("_global");
        let state = global.join("front");
        let chat = has_chat.then(|| root.join("chat"));
        for dir in [state.join("seats"), root.join("proc"), root.join("tree")] { fs::create_dir_all(dir).unwrap(); }
        if let Some(dir) = &chat { fs::create_dir_all(dir).unwrap(); }
        fs::write(global.join("settings.json"), settings).unwrap();
        let duty = SeatsDuty::new(&global, &state, chat)
            .with_runtime(root.join("proc"), Arc::new(|_| crate::census::Census::default()), Arc::new(|| Ok(vec![])));
        Estate { root, duty }
    }

    fn call(&self, op: &str, request: Value) -> Result<Value, Refusal> {
        let caller = json!({"name": "seat-lead", "principal_id": "p-lead", "project_id": "proj", "session_id": "s-lead", "capabilities": ["seats.manage", "identity.add"]});
        self.duty.call(&Call { op, request: request.as_object().unwrap(), caller: Some(&caller), roster: &NoRoster, deadline: Instant::now() + Duration::from_secs(60) })
    }

    /// `fleet seat <words>`. -> (rc, every line and note).
    fn seat(&self, words: &[&str]) -> (i64, String) {
        let words = [&["seat"][..], words].concat();
        let ans = self.call(WORDS_OP, json!({"op": WORDS_OP, "words": words, "cwd": self.root.join("tree")})).expect("answered");
        let text = ["lines", "notes"].iter().filter_map(|k| ans.get(*k).and_then(Value::as_array)).flatten().filter_map(Value::as_str).collect::<Vec<_>>().join("\n");
        (ans["rc"].as_i64().unwrap_or(-1), text)
    }

    fn add(&self, seat: &str, plan: bool) -> (i64, String) {
        let tree = self.root.join("tree");
        let mut words = vec!["add", seat, "--harness", "vendor-cli", "--family", "duck", "--agent-cmd", "/bin/true", "--pane-host", "headless", "--cwd", tree.to_str().unwrap()];
        if plan { words.push("--dry-run"); }
        self.seat(&words)
    }

    fn records(&self) -> usize { self.duty.register().names().unwrap().len() }

    fn hold(&self, seat: &str) {
        let mut rec = json!({"seat": seat, "harness": "vendor-cli", "family": "duck", "agent_cmd": "/bin/true", "pane_host": "headless", "worktree": self.root.join("tree")});
        record::put_map(&self.duty.register(), seat, rec.as_object_mut().unwrap()).unwrap();
    }
}

const NAMED: &str = r#"{"chat.owner_names": ["Robin"], "seats.pane_host": "headless"}"#;
/// His names in any case, and names that are nobody's but an agent's: one only contains his.
const HIS: [&str; 5] = ["Robin", "robin", "ROBIN", "owner", "Owner"];
const NOT_HIS: [&str; 4] = ["seat-a", "robin-2", "not-robin", "admin-2"];

fn refused_as_his(said: &str, name: &str) -> bool { said.contains(&format!("{name} is a name of the owner, no agent can carry it; take another name")) }

// danger: login: a new agent that takes a key file left under its name acts as the agent the file also belongs to
#[test]
fn an_add_never_takes_a_key_that_another_name_holds() {
    let estate = Estate::new("shared-key", NAMED);
    let global = estate.root.join("_global");
    for (holds, left) in [("keys/seat-b.json", "keys/seat-a.json"), ("seats/seat-b/agent-mcp-key", "seats/seat-a/agent-mcp-key")] {
        let (holds, left) = (global.join(holds), global.join(left));
        for path in [&holds, &left] { fs::create_dir_all(path.parent().unwrap()).unwrap(); }
        fs::write(&holds, "made up").unwrap();
        fs::hard_link(&holds, &left).unwrap();
        for plan in [true, false] {
            let (rc, said) = estate.add("seat-a", plan);
            assert!(rc == 1 && said.contains("another name's key"), "{rc} {said}");
        }
        assert_eq!(estate.records(), 0);
        fs::remove_file(&left).unwrap();
    }
    assert_eq!(estate.add("seat-a", false).0, 0);
}

// danger: login: reusing a renamed agent's former name steals its live seats/<old>/claude home or collides with its active chat rename_alias / lineage / case-variant record
#[test]
fn an_add_refuses_a_renamed_seats_former_name_home_and_active_alias() {
    // 1. Resting/unstarted rename whose keys were unlinked (old_links_go == true):
    //    seats/seat-a/.renamed-to names seat-b, and seat-b still exists in the register.
    let estate = Estate::new("renamed-mark", NAMED);
    estate.hold("seat-b");
    let old_dir = estate.root.join("_global/seats/seat-a");
    fs::create_dir_all(old_dir.join("claude")).unwrap();
    fs::write(old_dir.join(".renamed-to"), "seat-b\n").unwrap();
    for candidate in ["seat-a", "Seat-A"] {
        for plan in [true, false] {
            let (rc, said) = estate.add(candidate, plan);
            assert!(rc == 1, "{candidate} plan={plan} must refuse: {rc} {said}");
        }
    }
    // Even claude-native (which would otherwise adopt seats/seat-a/claude) is refused.
    let tree = estate.root.join("tree");
    let (rc, said) = estate.seat(&["add", "seat-a", "--harness", "claude-native", "--family", "claude", "--pane-host", "headless", "--cwd", tree.to_str().unwrap()]);
    assert!(rc == 1, "claude-native must not steal seats/seat-a/claude: {rc} {said}");
    assert_eq!(estate.records(), 1, "only seat-b may exist");

    // 2. Peer seat record's config_home or directory points under seats/<old> (no .renamed-to, no actors.json).
    let estate = Estate::new("peer-home", NAMED);
    let mut rec = json!({
        "seat": "seat-b", "harness": "claude-native", "family": "claude",
        "pane_host": "headless", "worktree": estate.root.join("tree"),
        "config_home": estate.root.join("_global/seats/seat-a/claude"),
    });
    record::put_map(&estate.duty.register(), "seat-b", rec.as_object_mut().unwrap()).unwrap();
    for candidate in ["seat-a", "Seat-A"] {
        for plan in [true, false] {
            let (rc, said) = estate.add(candidate, plan);
            assert!(rc == 1, "peer config_home {candidate} plan={plan}: {rc} {said}");
        }
    }
    let mut rec_dir = json!({
        "seat": "seat-d", "harness": "vendor-cli", "family": "duck",
        "agent_cmd": "/bin/true", "pane_host": "headless", "worktree": estate.root.join("tree"),
        "directory": estate.root.join("_global/seats/seat-e"),
    });
    record::put_map(&estate.duty.register(), "seat-d", rec_dir.as_object_mut().unwrap()).unwrap();
    for plan in [true, false] {
        let (rc, said) = estate.add("seat-e", plan);
        assert!(rc == 1, "peer directory seat-e plan={plan}: {rc} {said}");
    }
    assert_eq!(estate.records(), 2);

    // 3. Active chat rename_alias in .roster.json (resting renamed seat, keys unlinked, no .renamed-to),
    //    plus fail-closed on unreadable .roster.json.
    let estate = Estate::with_chat("active-alias", NAMED, true);
    estate.hold("seat-b");
    let roster_doc = json!({
        "seat-b": {
            "session": "s-b",
            "renamed": {"old": "seat-a", "at": "2026-12-28T00:00:00Z", "until": "2099-01-01T00:00:00Z", "prior": []}
        }
    });
    fs::write(estate.root.join("chat/.roster.json"), roster_doc.to_string()).unwrap();
    for candidate in ["seat-a", "Seat-A"] {
        for plan in [true, false] {
            let (rc, said) = estate.add(candidate, plan);
            assert!(rc == 1, "active rename_alias {candidate} plan={plan}: {rc} {said}");
        }
    }
    fs::write(estate.root.join("chat/.roster.json"), "{not-json").unwrap();
    let (rc, said) = estate.add("seat-fresh", true);
    assert!(rc == 1 && said.contains("active alias"), "unreadable roster must fail closed: {rc} {said}");
    assert_eq!(estate.records(), 1);

    // 4. Unstarted renamed seat recorded in actors.json lineage (no roster row, no .renamed-to, no shared key).
    let estate = Estate::new("lineage-unstarted", NAMED);
    estate.hold("seat-b");
    let lineage = estate.root.join("_global/.state/actors.json");
    fs::create_dir_all(lineage.parent().unwrap()).unwrap();
    let doc = json!({
        "v": 1,
        "actors": {"a1": {"canonical_name": "seat-b", "aliases": ["seat-a"]}},
        "by_name": {"seat-a": "a1", "seat-b": "a1"}
    });
    fs::write(&lineage, doc.to_string()).unwrap();
    for candidate in ["seat-a", "Seat-A"] {
        for plan in [true, false] {
            let (rc, said) = estate.add(candidate, plan);
            assert!(rc == 1, "actors.json lineage {candidate} plan={plan}: {rc} {said}");
        }
    }
    assert_eq!(estate.records(), 1);

    // 5. Case-insensitive collision against an existing seat in the register.
    let estate = Estate::new("case-register", NAMED);
    estate.hold("seat-a");
    for plan in [true, false] {
        let (rc, said) = estate.add("Seat-A", plan);
        assert!(rc == 1, "case-variant register Seat-A plan={plan}: {rc} {said}");
    }
    assert_eq!(estate.records(), 1);
    assert_eq!(estate.add("seat-c", false).0, 0, "unrelated fresh seat still adds");
}

// danger: login: shared_key must fail closed on invalid key settings/dirs and refuse case-variant key files
#[test]
fn shared_key_fails_closed_on_invalid_settings_and_refuses_case_variants() {
    // 1. Invalid seats.key_dir (non-string) fails closed instead of silently returning Ok(None).
    let estate = Estate::new("bad-keydir", r#"{"seats.pane_host": "headless", "seats.key_dir": 123}"#);
    for plan in [true, false] {
        let (rc, said) = estate.add("seat-a", plan);
        assert!(rc == 1 && said.contains("whether a key file already holds the name is not known"), "bad key_dir plan={plan}: {rc} {said}");
    }
    assert_eq!(estate.records(), 0);

    // 2. Invalid agentmint.key_file (path traversal) fails closed.
    let estate = Estate::new("bad-agentkey", r#"{"seats.pane_host": "headless", "agentmint.key_file": "../bad"}"#);
    for plan in [true, false] {
        let (rc, said) = estate.add("seat-a", plan);
        assert!(rc == 1 && said.contains("whether a key file already holds the name is not known"), "bad agentmint.key_file plan={plan}: {rc} {said}");
    }
    assert_eq!(estate.records(), 0);

    // 3. Explicit empty seats.key_dir ("no key") is permitted.
    let estate = Estate::new("empty-keydir", r#"{"seats.pane_host": "headless", "seats.key_dir": ""}"#);
    assert_eq!(estate.add("seat-a", true).0, 0);

    // 4. Case-variant key file (keys/Seat-A.json or seats/Seat-A/agent-mcp-key) refuses adding seat-a.
    let estate = Estate::new("case-key", NAMED);
    let global = estate.root.join("_global");
    for other in ["keys/Seat-A.json", "seats/Seat-A/agent-mcp-key"] {
        let path = global.join(other);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(&path, "made up").unwrap();
        for plan in [true, false] {
            let (rc, said) = estate.add("seat-a", plan);
            assert!(rc == 1 && said.contains("another name's key"), "{other} plan={plan}: {rc} {said}");
        }
        assert_eq!(estate.records(), 0);
        fs::remove_file(&path).unwrap();
    }
    assert_eq!(estate.add("seat-a", false).0, 0);
}

// danger: login: a relaunch takes an agent for the owner, or refuses him
#[test]
fn the_relaunch_door_takes_the_same_names_for_the_owner() {
    let estate = Estate::new("door", NAMED);
    for name in HIS { assert!(relaunch::is_the_owner(&estate.duty, name), "{name}"); }
    for name in NOT_HIS.into_iter().chain(["", "@robin", " robin "]) { assert!(!relaunch::is_the_owner(&estate.duty, name), "{name:?}"); }
}

// danger: login: an agent that carries a name of the owner is taken for him at every door that asks for his name alone
#[test]
fn no_door_gives_an_agent_a_name_of_the_owner() {
    let estate = Estate::new("doors", NAMED);
    for name in HIS {
        for plan in [true, false] {
            let (rc, said) = estate.add(name, plan);
            assert!(rc != 0 && said.contains("fleet seat add: ") && refused_as_his(&said, name), "add {name}: {said}");
        }
        for request in [json!({"kind": "seat", "name": name}), json!({"kind": "human", "name": format!("@{name}")}), json!({"kind": "seat", "name": format!(" {name} ")})] {
            let said = format!("{:?}", estate.call("identity.add", request.clone()).expect_err("no key is enrolled under his name"));
            assert!(said.contains("is a name of the owner, no agent can carry it"), "{request}: {said}");
        }
        let said = format!("{:?}", estate.call(crate::identity::store::scope::ISSUE, json!({"name": "seat-node", "revoker_name": name})).expect_err("nor by a scope"));
        assert!(said.contains("is a name of the owner, no agent can carry it"), "scope {name}: {said}");
    }
    assert_eq!(estate.records(), 0, "nothing was written");
    for name in NOT_HIS {
        let (rc, said) = estate.add(name, true);
        assert!(rc == 0 && !said.contains("name of the owner"), "add {name}: {said}");
        let said = format!("{:?}", estate.call("identity.add", json!({"kind": "seat", "name": name})));
        assert!(!said.contains("name of the owner"), "enrol {name}: {said}");
    }
    estate.hold("seat-a");
    for name in HIS {
        let (rc, said) = estate.seat(&["rename", "seat-a", name]);
        assert!(rc != 0 && refused_as_his(&said, name) && said.contains("nothing was written"), "rename {name}: {said}");
    }
    let (_, said) = estate.seat(&["rename", "seat-a", "robin-2"]);
    assert!(!said.contains("name of the owner"), "{said}");
    // A record that is there all the same (an old folder, a hand) starts nothing.
    estate.hold("robin");
    for verb in ["spawn", "start", "resume", "relaunch"] {
        let (rc, said) = estate.seat(&[verb, "robin", "--dry-run"]);
        assert!(rc != 0 && refused_as_his(&said, "robin"), "{verb}: {said}");
        let (_, said) = estate.seat(&[verb, "seat-a", "--dry-run"]);
        assert!(!said.contains("name of the owner"), "{verb}: {said}");
    }
}

/// Settings that do not read leave his names unknown, so no name is given out.
// danger: login: a name of the owner is given out while his list does not read
#[test]
fn unread_settings_give_no_name_out() {
    let estate = Estate::new("unread", "{");
    let why = record::owner_name_refusal(&estate.root.join("_global"), "seat-a").expect("no name is free");
    assert!(why.contains("the names of the owner did not read"), "{why}");
    let err = record::admit_new_seat(&estate.duty.global_dir, &estate.duty.register(), "seat-new", &mut Map::new(), false).unwrap_err();
    assert!(format!("{err:?}").contains("the names of the owner did not read"));
    assert_eq!(estate.records(), 0);
}

// danger: refusal: the name check alone must not strand a standing seat when settings break.
#[test]
fn unread_names_do_not_reserve_every_standing_seat() {
    let estate = Estate::new("standing", "{");
    // cli.run independently refuses malformed capability policy. Exercise the handlers that
    // internal wakes use: the ordinary name must get as far as the next (expired test) guard.
    for seat in ["seat-a", "owner"] {
        let mut rec = json!({"seat": seat, "test": record::test_mark_value(None, 1.0)});
        record::put_map(&estate.duty.register(), seat, rec.as_object_mut().unwrap()).unwrap();
        let words = ["seat", "start", seat, "--dry-run"].map(str::to_owned);
        let answers = as_kernel("tester", |call| [
            start::seat_start_verb(&estate.duty, call, &words, &words[2..], StartMode::Start),
            relaunch::seat_relaunch(&estate.duty, call, &words[2..]).to_value(),
        ]);
        for answer in answers {
            let said = answer.to_string();
            if seat == "owner" { assert!(refused_as_his(&said, seat), "{said}"); }
            else { assert!(said.contains("seat-a's test ended"), "{said}"); }
        }
    }
}

// danger: login: a newcomer is given a seat that never signs in, and nothing says why it does nothing.
#[test]
fn an_add_of_a_cli_that_signs_in_in_its_own_window_says_so_with_its_way() {
    let estate = Estate::new("signin-way", NAMED);
    let tree = estate.root.join("tree");
    for (cli, way) in [("codex", "In its window choose 2, Device Code."), ("agy", "Choose 1, open the link on your other computer, paste the code back."), ("devin", "In its window choose 2, Paste a token manually.")] {
        for plan in [true, false] {
            let words = ["add", "seat-a", "--harness", "vendor-cli", "--cli", cli, "--family", cli, "--agent-cmd", "/bin/true", "--pane-host", "tmux", "--cwd", tree.to_str().unwrap()];
            let words: Vec<&str> = if plan { [&words[..], &["--dry-run"][..]].concat() } else { words.to_vec() };
            let (rc, said) = estate.seat(&words);
            assert_eq!(rc, 0, "{cli} plan={plan}: {said}");
            assert!(said.contains(&format!("sign in: {cli} signs in in its own window")) && said.contains(way), "{cli} plan={plan}: {said}");
            assert!(said.contains("tmux attach -t seat-seat-a"), "{cli} plan={plan}: {said}");
            if !plan {
                let rec = estate.duty.register().get_map("seat-a").unwrap().unwrap();
                assert_eq!(rec["cli"].as_str(), Some(cli), "{cli}: the record names its own cli");
                fs::remove_dir_all(estate.root.join("_global/seats/seat-a")).ok();
                fs::remove_file(estate.duty.global().join("front/seats/seat-a.json")).ok();
            }
        }
    }
    // A program with no way of its own is not told of one, and the add still goes in.
    let (rc, said) = estate.add("seat-a", true);
    assert_eq!(rc, 0, "{said}");
    assert!(!said.contains("sign in:"), "{said}");
}

#[test]
fn an_add_that_records_a_seat_names_the_command_that_runs_it() {
    let estate = Estate::new("next-command", "{}");
    let (rc, said) = estate.add("seat-a", false);
    assert_eq!(rc, 0, "{said}");
    assert!(said.contains("next: fleet seat start seat-a") && said.contains("fleet seat launch seat-a"), "the add must name what to run next: {said}");
    let (rc, plan) = estate.add("seat-b", true);
    assert_eq!(rc, 0, "{plan}");
    assert!(!plan.contains("next: fleet seat start"), "a plan writes nothing and names no next command: {plan}");
}
